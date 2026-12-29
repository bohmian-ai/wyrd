//! What was published of scheduled occurrences that were already decided.
//!
//! A replayed admission whose job no longer has a live queue row can learn
//! its original execution only here. [`PriorOccurrences`] reads the published
//! lifecycle versions of exactly the asked bindings and windows, in one
//! statement however many are asked. Publication lags the queue, so finding
//! nothing proves nothing: an occurrence without a match stays unresolved and
//! is never taken as leave to admit it again.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use arrow::array::AsArray;
use arrow::datatypes::Int64Type;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use tokio_util::sync::CancellationToken;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::{AuthorizedQueryRunner, Bifrost, TABLE_NOT_FOUND};
use wyrd_server_foundation::postgres::ServerPostgres;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{BindingId, ExecutionId};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::verification::DriftWindow;

use crate::drift::ObservationWindow;
use crate::published::EXECUTIONS_TABLE;

/// Longest one read may take. The tenant's other candidates wait behind it,
/// and an occurrence it does not answer is only left unresolved.
const DEADLINE: Duration = Duration::from_secs(5);

/// One scheduled occurrence: its binding and exact window.
pub(crate) type Occurrence = (BindingId, DriftWindow);

/// The published executions of scheduled occurrences.
pub(crate) struct PriorOccurrences {
    /// Resolves the tenant's SYSTEM read authority.
    postgres: Arc<ServerPostgres>,
    /// Holds the published lifecycle versions.
    bifrost: Arc<Bifrost>,
}

impl PriorOccurrences {
    /// Published occurrences of `bifrost`, read under authority `postgres`
    /// grants.
    pub(crate) const fn new(postgres: Arc<ServerPostgres>, bifrost: Arc<Bifrost>) -> Self {
        Self { postgres, bifrost }
    }

    /// The execution published for each of `occurrences`, by position, read
    /// as `tenant`'s SYSTEM principal `system`.
    ///
    /// An occurrence nothing is published for, or whose versions name
    /// different executions, is left out.
    ///
    /// # Errors
    /// Returns the authority, admission, query, or decode failure, which
    /// says nothing of any occurrence.
    #[tracing::instrument(
        name = "verification.schedule.prior.published",
        skip_all,
        fields(%tenant, occurrences = occurrences.len())
    )]
    pub(crate) async fn published(
        &self,
        tenant: DataTenantId,
        system: PrincipalId,
        occurrences: &[Occurrence],
    ) -> Result<BTreeMap<usize, ExecutionId>, String> {
        let read = SystemReadAuthority::resolve(
            &self.bifrost,
            &self.postgres,
            tenant,
            Some(system),
            &[TableRef::new(
                BifrostNamespace::Verification,
                EXECUTIONS_TABLE,
            )],
        )
        .await
        .map_err(|error| error.to_string())?;
        if read.context().principal.effective_permissions.is_empty() {
            return Ok(BTreeMap::new());
        }
        let runner = AuthorizedQueryRunner::new(
            Arc::clone(&self.bifrost),
            read.into_context(),
            CancellationToken::new(),
        );
        let mut found: BTreeMap<usize, Option<ExecutionId>> = BTreeMap::new();
        let run = runner.run_with(statement(occurrences), |batch| {
            let malformed = || WyrdError::from(BifrostError::QueryStreamProtocol);
            let positions = batch
                .column_by_name("occurrence")
                .and_then(|column| column.as_primitive_opt::<Int64Type>())
                .ok_or_else(malformed)?;
            let executions = batch
                .column_by_name("execution_id")
                .and_then(|column| column.as_string_opt::<i32>())
                .ok_or_else(malformed)?;
            for row in 0..batch.num_rows() {
                let position = usize::try_from(positions.value(row)).map_err(|_| malformed())?;
                let execution = executions.value(row).parse().map_err(|_| malformed())?;
                found
                    .entry(position)
                    .and_modify(|named| *named = named.filter(|named| *named == execution))
                    .or_insert(Some(execution));
            }
            Ok(())
        });
        match run.await {
            Ok(_) => {}
            Err(error) if error.code() == TABLE_NOT_FOUND => {}
            Err(error) => return Err(error.to_string()),
        }
        Ok(found
            .into_iter()
            .filter_map(|(position, execution)| Some((position, execution?)))
            .collect())
    }
}

/// The one statement naming every execution published for each of
/// `occurrences`, by position. An execution is admitted only once its window
/// closed, so the earliest window start bounds the admission days it reads.
fn statement(occurrences: &[Occurrence]) -> BifrostQueryRequest {
    let matches: Vec<String> = occurrences
        .iter()
        .map(|(binding_id, window)| {
            format!(
                "(binding_id = {} AND window_start = {} AND window_end = {})",
                ObservationWindow::text(&binding_id.to_string()),
                ObservationWindow::instant(window.start),
                ObservationWindow::instant(window.end),
            )
        })
        .collect();
    let positions: Vec<String> = matches
        .iter()
        .enumerate()
        .map(|(position, matched)| format!("WHEN {matched} THEN {position}"))
        .collect();
    let since = occurrences
        .iter()
        .map(|(_, window)| window.start)
        .min()
        .unwrap_or_default();
    BifrostQueryRequest {
        sql: format!(
            "SELECT DISTINCT CASE {} END AS occurrence, execution_id \
             FROM bifrost.verification.{EXECUTIONS_TABLE} \
             WHERE origin = 'schedule' AND admission_at >= {} AND ({})",
            positions.join(" "),
            ObservationWindow::instant(since),
            matches.join(" OR "),
        ),
        params: Vec::new(),
        deadline_ms: i64::try_from(DEADLINE.as_millis()).ok(),
        profile: false,
        row_limit: None,
    }
}
