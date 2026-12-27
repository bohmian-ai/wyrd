//! A verification's target, read in one round trip.
//!
//! Every Verifier execution, direct or queued, needs its Verifier Card, that
//! Verifier's readiness, its subject Card, and the tenant's SYSTEM principal
//! before anything runs. [`VerificationTargets`] reads all of them through
//! `wyrd.verification_target`, which binds its own tenant for RLS, so the read
//! runs as one statement either on a plain connection with no transaction
//! around it, like Oracle's table cut, or inside a transaction already bound
//! to the same tenant. Several targets are read together by one set-wise
//! statement that binds its tenant the same way.
// raw-query grep allowlist: the function post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::collections::HashMap;

use sqlx::FromRow;
use sqlx::types::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::CardUid;
use wyrd_spec::verification::VerifierReadiness;

use crate::queries::verifier_executions::EnqueueRefusal;
use crate::row_types::cards::CardRow;

/// The rows a verification resolves before it runs.
///
/// A Card is `None` when no non-deleted Card has that UID in the tenant. A
/// present Card may still be pending, failed or expired, which `readiness`
/// refuses for the Verifier.
#[derive(Debug)]
pub struct VerificationTarget {
    /// The Verifier Card the request names.
    pub verifier: Option<CardRow>,
    /// `wyrd.verifier_readiness` of the Verifier: the one rule deciding
    /// whether it can run; [`VerifierReadiness::VerifierUnavailable`] when
    /// neither Card exists.
    pub readiness: VerifierReadiness,
    /// The Card under verification.
    pub subject: Option<CardRow>,
    /// The tenant's active SYSTEM principal, which executes the Verifier.
    pub system_principal: Option<Uuid>,
}

impl VerificationTarget {
    /// Why this target cannot run, or `None` when it can.
    ///
    /// Applies the database's answer in the precedence acceptance and every
    /// execution share: a Verifier that is not ready or absent, then an
    /// absent subject. Pure: no IO.
    #[must_use]
    pub fn refusal(&self) -> Option<EnqueueRefusal> {
        if self.readiness != VerifierReadiness::Ready {
            return Some(EnqueueRefusal::NotReady(self.readiness));
        }
        if self.verifier.is_none() {
            return Some(EnqueueRefusal::NotReady(
                VerifierReadiness::VerifierUnavailable,
            ));
        }
        self.subject
            .is_none()
            .then_some(EnqueueRefusal::SubjectUnavailable)
    }
}

/// One row of either read: a Card and the tenant's principal.
#[derive(FromRow)]
struct TargetRow {
    /// One of the requested Cards.
    #[sqlx(flatten)]
    card: CardRow,
    /// A stored [`VerifierReadiness`] name: the Verifier's, on both rows of one
    /// target, or this Card's own in [`READ_MANY`].
    readiness: String,
    /// The tenant's active SYSTEM principal, repeated on every row.
    system_principal_id: Option<Uuid>,
}

/// Every non-deleted Card of `$2` in tenant `$1`, once each, with its own
/// readiness and the tenant's SYSTEM principal.
///
/// `bound` binds the tenant for RLS as `wyrd.verification_target` does, and
/// the cast of its message refuses a connection bound to another. The rest is
/// a lateral subquery kept apart by `OFFSET 0`, and every table in it is
/// matched to `bound.tenant`, so PostgreSQL cannot plan or read one through its
/// policy before the binding. If it ever did, `wyrd.current_tenant()` would
/// fail the statement rather than show another tenant's rows.
///
/// The readiness is `wyrd.verifier_readiness` over a set, since calling that
/// function would read each Verifier again.
const READ_MANY: &str = "
WITH bound AS MATERIALIZED (
    SELECT CASE
               WHEN coalesce(current_setting('app.current_tenant', true), '') IN ('', $1::text)
                   THEN set_config('app.current_tenant', $1::text, true)
               ELSE 'verification target tenant differs from the bound tenant'
           END::uuid AS tenant
)
SELECT target.*
  FROM bound
 CROSS JOIN LATERAL (
    SELECT c.card_uid, c.data_tenant_id, c.kind, c.name, c.version,
           c.spec, c.spec_hash, c.artifact_hash, c.labels, c.annotations,
           c.status, c.sub_principal_id, c.act_principal_id, c.created_at,
           c.updated_at, c.card_blob_uri,
           CASE
               WHEN c.kind <> 'Verifier'
                 OR c.status NOT IN ('active', 'deprecated')
                 OR c.spec ? 'implementation'
                   THEN 'verifier_unavailable'
               WHEN EXISTS (
                   SELECT 1
                     FROM jsonb_array_elements(
                              coalesce(c.spec -> 'requirements', '[]'::jsonb)
                              || jsonb_path_query_array(
                                     c.spec, '$.steps[*].requirements[*]')) AS r
                    WHERE r #>> '{check,kind}' = 'drift'
                      AND r #>> '{check,method}' IN ('Psi', 'Spc')
                      AND ((c.card_uid, r ->> 'id') IN (
                              SELECT b.verifier_uid, b.requirement_id
                                FROM wyrd.drift_baselines b
                               WHERE b.data_tenant_id = bound.tenant
                                 AND b.verifier_uid = ANY($2)
                                 AND b.state = 'ready')) IS NOT TRUE)
                   THEN 'baseline_not_ready'
               ELSE 'ready'
           END AS readiness,
           (SELECT a.id
              FROM wyrd.auth_service_accounts a
             WHERE a.data_tenant_id = bound.tenant
               AND a.principal_kind = 'system'
               AND a.status = 'active'
             LIMIT 1) AS system_principal_id
      FROM wyrd.cards c
     WHERE c.data_tenant_id = bound.tenant
       AND c.card_uid = ANY($2)
       AND c.status <> 'deleted'
    OFFSET 0
 ) AS target";

/// Reads verification targets for one tenant on one connection.
///
/// The statement binds its tenant for RLS itself, so it runs as one
/// autocommit round trip on a plain connection, or inside the caller's
/// transaction bound to the same tenant; it takes no lock and writes nothing,
/// so nothing is released afterwards.
pub struct VerificationTargets<'conn> {
    /// Connection the statement runs on.
    conn: &'conn mut sqlx::PgConnection,
    /// Tenant the statement binds, scoping every row it reads.
    data_tenant_id: DataTenantId,
}

impl<'conn> VerificationTargets<'conn> {
    /// Binds the owner to one connection and the tenant it reads for.
    ///
    /// `conn` must not be inside a transaction bound to another tenant; the
    /// statement refuses that rather than rebinding.
    pub fn new(conn: &'conn mut sqlx::PgConnection, data_tenant_id: DataTenantId) -> Self {
        Self {
            conn,
            data_tenant_id,
        }
    }

    /// Reads the Verifier Card, its readiness, the subject Card, and the
    /// SYSTEM principal in one statement.
    ///
    /// When both UIDs name the same Card, it fills both sides. The readiness
    /// and principal are known only when at least one Card exists, which is
    /// the only case a caller can use them.
    ///
    /// # Errors
    /// Returns the database error when the statement fails, including the
    /// refusal of a connection already bound to another tenant, or a decode
    /// error when the stored readiness is unknown.
    pub async fn read(
        &mut self,
        verifier: &CardUid,
        subject: &CardUid,
    ) -> Result<VerificationTarget, sqlx::Error> {
        let rows: Vec<TargetRow> =
            sqlx::query_as("SELECT * FROM wyrd.verification_target($1, $2, $3)")
                .bind(self.data_tenant_id.as_uuid())
                .bind(verifier.as_uuid())
                .bind(subject.as_uuid())
                .fetch_all(&mut *self.conn)
                .await?;
        let mut target = VerificationTarget {
            verifier: None,
            readiness: VerifierReadiness::VerifierUnavailable,
            subject: None,
            system_principal: None,
        };
        for row in rows {
            target.readiness = row
                .readiness
                .parse()
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            target.system_principal = row.system_principal_id;
            let uid = row.card.card_uid;
            if uid == verifier.as_uuid() {
                if uid == subject.as_uuid() {
                    // A Verifier verifying itself: the one row fills both sides.
                    target.subject = Some(row.card.clone());
                }
                target.verifier = Some(row.card);
            } else {
                target.subject = Some(row.card);
            }
        }
        Ok(target)
    }

    /// Reads the target of each (Verifier, subject) pair of `pairs`, in their
    /// order, in one statement that reads each distinct Card once; none runs
    /// for no pairs.
    ///
    /// Each target is exactly what [`Self::read`] returns for its pair.
    ///
    /// # Errors
    /// As [`Self::read`].
    pub async fn read_many(
        &mut self,
        pairs: &[(CardUid, CardUid)],
    ) -> Result<Vec<VerificationTarget>, sqlx::Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let mut uids: Vec<Uuid> = pairs
            .iter()
            .flat_map(|(verifier, subject)| [verifier.as_uuid(), subject.as_uuid()])
            .collect();
        uids.sort_unstable();
        uids.dedup();
        let rows: Vec<TargetRow> = sqlx::query_as(READ_MANY)
            .bind(self.data_tenant_id.as_uuid())
            .bind(uids)
            .fetch_all(&mut *self.conn)
            .await?;
        let rows: HashMap<Uuid, TargetRow> = rows
            .into_iter()
            .map(|row| (row.card.card_uid, row))
            .collect();
        pairs
            .iter()
            .map(|(verifier, subject)| {
                let verifier = rows.get(&verifier.as_uuid());
                let subject = rows.get(&subject.as_uuid());
                let readiness = verifier.map(|row| row.readiness.parse()).transpose();
                Ok(VerificationTarget {
                    verifier: verifier.map(|row| row.card.clone()),
                    readiness: readiness
                        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?
                        .unwrap_or(VerifierReadiness::VerifierUnavailable),
                    subject: subject.map(|row| row.card.clone()),
                    system_principal: verifier.or(subject).and_then(|row| row.system_principal_id),
                })
            })
            .collect()
    }
}
