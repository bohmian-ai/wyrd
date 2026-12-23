//! `bifrost.github.pull_request_reviews` — one row per Verifier execution
//! admitted for a pull request review generation.
//!
//! Owns the table's authored schema, physical layout and row encoding; the
//! GitHub component stages a generation's rows through Scribe without
//! waiting for them, and the pull request page reads them back.

use std::sync::{Arc, LazyLock};

use arrow::array::{ArrayRef, StringBuilder, StructBuilder};
use arrow::datatypes::{DataType, Field, Fields, Schema, SchemaRef};
use arrow::error::ArrowError;

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::tables::fields::{int64, ts_us_utc, utf8};
use crate::tables::staged::{Cell, StagedRow};
use crate::tables::{
    ATTRIBUTION_BLOOMS, DomainTable, daily_layout, sort_asc, sort_desc, with_shared_dimensions,
};
use wyrd_spec::reference::CardRef;
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};

/// `bifrost.github.pull_request_reviews` — one immutable row per Verifier
/// execution admitted for one review generation of one pull request,
/// reserved and refused executions alike.
///
/// `host`, `repository_id` and `pr_number` name the pull request by its
/// provider host, stable base repository id and number. `head_sha` is the
/// reviewed head commit. `title` and `full_name` are the PR title and base
/// repository `owner/name` GitHub reported at admission, frozen for display
/// so a later rename or edit never changes the retained page.
/// `admission_cause` is the delivered `pull_request` action that admitted
/// the generation, or `fresh_review` for an explicit request. `generation`
/// is the admission's opaque identity, never decoded as time. `observed_at`
/// is the admission's frozen PostgreSQL observation time: the newest one is
/// the pull request's latest generation, `generation` breaking ties.
/// `repository_policy_ref` is the exact selected Repository Card version,
/// also the row's managed subject and so its read parent. `request_key` and
/// `delivery_id` are the explicit review request or the provider delivery
/// that admitted it; at most one is set. Every row of a generation repeats
/// these facts.
///
/// `execution_id` is the row's execution, `verifier_ref` its exact Verifier
/// and `verifier_card_uid` that reference's UID, projected for joins with
/// `bifrost.verification`. `admission_disposition` is the immutable
/// admission decision, `reserved` or `refused`, with the refusal's code and
/// message on a refused row. Execution status, results and verdicts stay in
/// `bifrost.verification`. Only the server writes the table; Gate refuses
/// public appends.
pub struct PullRequestReviewsTable;

impl PullRequestReviewsTable {
    /// Whether `table` is `bifrost.github.pull_request_reviews`.
    #[must_use]
    pub fn is(table: &TableRef) -> bool {
        table.namespace == BifrostNamespace::Github && table.name == Self::NAME
    }
}

/// The children of a frozen Card reference: kind, name, exact version, UID.
fn card_ref_fields() -> Fields {
    Fields::from(vec![
        utf8("kind", false),
        utf8("name", false),
        utf8("version", false),
        utf8("uid", false),
    ])
}

/// Whether admission reserved an execution to run or settled it refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionDisposition {
    /// Reserved under accepted authority; it runs once handed off.
    Reserved,
    /// Refused at admission; it settled `errored` and never runs.
    Refused,
}

impl AdmissionDisposition {
    /// The stored `admission_disposition` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Refused => "refused",
        }
    }
}

/// One execution admitted for a review generation, as its row records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenMember<'a> {
    /// The execution.
    pub execution_id: String,
    /// Its exact Verifier.
    pub verifier: &'a CardRef,
    /// How admission decided it.
    pub disposition: AdmissionDisposition,
    /// The refusal code and message of a refused execution.
    pub refusal: Option<(&'a str, &'a str)>,
}

/// One admitted review generation: the facts every one of its rows repeats
/// and the executions it admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestReview<'a> {
    /// Provider web host.
    pub host: &'a str,
    /// Stable base repository id.
    pub repository_id: &'a str,
    /// Pull request number.
    pub pr_number: i64,
    /// Reviewed head commit.
    pub head_sha: &'a str,
    /// The PR title at admission.
    pub title: &'a str,
    /// The base repository's `owner/name` at admission.
    pub full_name: &'a str,
    /// What admitted the generation.
    pub admission_cause: &'a str,
    /// Opaque admission identity.
    pub generation: String,
    /// Frozen observation time, UTC microseconds.
    pub observed_at_micros: i64,
    /// Exact selected Repository Card.
    pub repository: &'a CardRef,
    /// The explicit review request that admitted it.
    pub request_key: Option<&'a str>,
    /// The provider delivery that admitted it.
    pub delivery_id: Option<&'a str>,
    /// Every admitted execution, one row each.
    pub members: Vec<FrozenMember<'a>>,
}

/// The schema a staged row carries: the authored columns plus the
/// attribution columns Scribe resolves the subject dimensions from, built
/// once.
static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = PullRequestReviewsTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// The UID text of `card`; empty when the reference carries none.
fn uid_of(card: &CardRef) -> &str {
    card.uid.as_ref().map_or("", |uid| uid.as_str())
}

impl PullRequestReview<'_> {
    /// The one-row Card reference column of `card`.
    fn ref_column(card: &CardRef) -> ArrayRef {
        let mut builder = StructBuilder::from_fields(card_ref_fields(), 1);
        let version = card.version.to_string();
        for (index, value) in [
            card.kind.wire_name(),
            card.name.as_str(),
            version.as_str(),
            uid_of(card),
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(child) = builder.field_builder::<StringBuilder>(index) {
                child.append_value(value);
            }
        }
        builder.append(true);
        Arc::new(builder.finish())
    }

    /// Stage this generation as one table row per admitted execution, each
    /// repeating the generation's facts, its managed subject the selected
    /// Repository.
    ///
    /// # Errors
    ///
    /// Returns [`ArrowError`] when a row does not fit the table's schema,
    /// which only a drifted declaration causes.
    pub fn rows(&self) -> Result<Vec<StagedRow>, ArrowError> {
        let repository = Self::ref_column(self.repository);
        self.members
            .iter()
            .map(|member| self.row(member, &repository))
            .collect()
    }

    /// The row of `member`, sharing the generation's `repository` column.
    ///
    /// # Errors
    ///
    /// As [`Self::rows`].
    fn row(
        &self,
        member: &FrozenMember<'_>,
        repository: &ArrayRef,
    ) -> Result<StagedRow, ArrowError> {
        let cells = SCHEMA
            .fields()
            .iter()
            .map(|field| match field.name().as_str() {
                "host" => Cell::text(Some(self.host)),
                "repository_id" => Cell::text(Some(self.repository_id)),
                "pr_number" => Cell::Int(Some(self.pr_number)),
                "head_sha" => Cell::text(Some(self.head_sha)),
                "title" => Cell::text(Some(self.title)),
                "full_name" => Cell::text(Some(self.full_name)),
                "admission_cause" => Cell::text(Some(self.admission_cause)),
                "generation" => Cell::text(Some(self.generation.as_str())),
                "observed_at" => Cell::Micros(Some(self.observed_at_micros)),
                "repository_policy_ref" => Cell::Nested(Arc::clone(repository)),
                "request_key" => Cell::text(self.request_key),
                "delivery_id" => Cell::text(self.delivery_id),
                "execution_id" => Cell::text(Some(member.execution_id.as_str())),
                "verifier_card_uid" => Cell::text(Some(uid_of(member.verifier))),
                "verifier_ref" => Cell::Nested(Self::ref_column(member.verifier)),
                "admission_disposition" => Cell::text(Some(member.disposition.as_str())),
                "refusal_code" => Cell::text(member.refusal.map(|(code, _)| code)),
                "refusal_message" => Cell::text(member.refusal.map(|(_, message)| message)),
                // The Repository, from which Scribe stamps the subject
                // dimensions and the row's trusted read parent.
                SUBJECT_CARD_UID => Cell::text(Some(uid_of(self.repository))),
                // Shared dimensions and the workload and run columns.
                _ => Cell::text(None::<&str>),
            })
            .collect();
        StagedRow::new(Arc::clone(&SCHEMA), cells)
    }
}

impl DomainTable for PullRequestReviewsTable {
    /// Lives in `bifrost.github`, the namespace the catalog registers it under.
    const NAMESPACE: &'static str = "github";
    /// Table segment of the fixed `bifrost.github.pull_request_reviews` FQN.
    const NAME: &'static str = "pull_request_reviews";

    /// Authored columns in order; managed correlation and system columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8("host", false),
            utf8("repository_id", false),
            int64("pr_number", false),
            utf8("head_sha", false),
            utf8("title", false),
            utf8("full_name", false),
            utf8("admission_cause", false),
            utf8("generation", false),
            ts_us_utc("observed_at", false),
            Field::new(
                "repository_policy_ref",
                DataType::Struct(card_ref_fields()),
                false,
            ),
            utf8("request_key", true),
            utf8("delivery_id", true),
            utf8("execution_id", false),
            utf8("verifier_card_uid", false),
            Field::new("verifier_ref", DataType::Struct(card_ref_fields()), false),
            utf8("admission_disposition", false),
            utf8("refusal_code", true),
            utf8("refusal_message", true),
        ])
    }

    /// Daily partitions on `observed_at`, sorted so one pull request's
    /// generations cluster newest first, `generation` breaking a tie on
    /// `observed_at` as a page's `ORDER BY` does, Bloom-pruned on the shared
    /// attribution set and every scalar a lookup selects by.
    fn physical_layout() -> PhysicalLayoutWire {
        let blooms: Vec<&str> = ATTRIBUTION_BLOOMS
            .iter()
            .copied()
            .chain([
                "host",
                "repository_id",
                "pr_number",
                "head_sha",
                "generation",
                "request_key",
                "delivery_id",
                "execution_id",
                "verifier_card_uid",
            ])
            .collect();
        daily_layout(
            "observed_at",
            vec![
                sort_asc("host"),
                sort_asc("repository_id"),
                sort_asc("pr_number"),
                sort_desc("observed_at"),
                sort_desc("generation"),
            ],
            &blooms,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array, AsArray};

    /// A generation of a reserved and a refused execution stages two rows
    /// that repeat its frozen facts and differ only in their execution,
    /// Verifier and admission decision; each projects its Verifier UID from
    /// its own reference, names the Repository as subject, and the schema
    /// keeps the approved authored order before the shared dimensions.
    ///
    /// # Panics
    /// Panics when a row loses a shared fact, a member field or the subject.
    #[test]
    fn each_admitted_execution_is_one_row_repeating_the_generation() {
        let card = |kind: &str, name: &str, uid: &str| -> CardRef {
            serde_json::from_value(serde_json::json!({
                "kind": kind, "name": name, "version": "1.0.0",
                "uid": format!("0190b6a4-0000-7000-8000-00000000000{uid}"),
            }))
            .expect("the reference decodes")
        };
        let repository = card("Repository", "api", "1");
        let (review, lint) = (
            card("Verifier", "review", "2"),
            card("Verifier", "lint", "3"),
        );
        let generation = PullRequestReview {
            host: "github.com",
            repository_id: "42",
            pr_number: 7,
            head_sha: "h",
            title: "Add a feature",
            full_name: "acme/app",
            admission_cause: "fresh_review",
            generation: "g".to_owned(),
            observed_at_micros: 1,
            repository: &repository,
            request_key: Some("k"),
            delivery_id: None,
            members: vec![
                FrozenMember {
                    execution_id: "e1".to_owned(),
                    verifier: &review,
                    disposition: AdmissionDisposition::Reserved,
                    refusal: None,
                },
                FrozenMember {
                    execution_id: "e2".to_owned(),
                    verifier: &lint,
                    disposition: AdmissionDisposition::Refused,
                    refusal: Some(("denied", "no")),
                },
            ],
        };
        let batch = StagedRow::project(&generation.rows().expect("the rows fit"))
            .expect("the rows project");
        assert_eq!(batch.num_rows(), 2);
        let text = |name: &str| -> Vec<Option<String>> {
            let column = batch.column_by_name(name).expect(name).as_string::<i32>();
            (0..column.len())
                .map(|row| column.is_valid(row).then(|| column.value(row).to_owned()))
                .collect()
        };
        let both = |value: &str| vec![Some(value.to_owned()); 2];
        for (name, value) in [
            ("host", "github.com"),
            ("repository_id", "42"),
            ("head_sha", "h"),
            ("title", "Add a feature"),
            ("full_name", "acme/app"),
            ("admission_cause", "fresh_review"),
            ("generation", "g"),
            ("request_key", "k"),
            (SUBJECT_CARD_UID, "0190b6a4-0000-7000-8000-000000000001"),
        ] {
            assert_eq!(text(name), both(value), "{name}");
        }
        assert_eq!(text("delivery_id"), [None, None]);
        assert_eq!(
            text("execution_id"),
            [Some("e1".to_owned()), Some("e2".to_owned())]
        );
        assert_eq!(
            text("verifier_card_uid"),
            [
                Some("0190b6a4-0000-7000-8000-000000000002".to_owned()),
                Some("0190b6a4-0000-7000-8000-000000000003".to_owned()),
            ]
        );
        assert_eq!(
            text("admission_disposition"),
            [Some("reserved".to_owned()), Some("refused".to_owned())]
        );
        assert_eq!(text("refusal_code"), [None, Some("denied".to_owned())]);
        assert_eq!(text("refusal_message"), [None, Some("no".to_owned())]);
        let names = batch
            .column_by_name("verifier_ref")
            .expect("verifier_ref")
            .as_struct()
            .column(1)
            .as_string::<i32>();
        assert_eq!((names.value(0), names.value(1)), ("review", "lint"));
        let repositories = batch
            .column_by_name("repository_policy_ref")
            .expect("repository_policy_ref")
            .as_struct()
            .column(1)
            .as_string::<i32>();
        assert_eq!(
            (repositories.value(0), repositories.value(1)),
            ("api", "api")
        );
    }

    /// The schema keeps the approved authored column order and nullability
    /// before the shared dimensions.
    ///
    /// # Panics
    /// Panics when the authored column order or nullability drifts.
    #[test]
    fn schema_keeps_authored_column_order_and_nullability() {
        let fields = PullRequestReviewsTable::arrow_fields();
        let authored: Vec<&str> = fields[..18]
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        assert_eq!(
            authored,
            [
                "host",
                "repository_id",
                "pr_number",
                "head_sha",
                "title",
                "full_name",
                "admission_cause",
                "generation",
                "observed_at",
                "repository_policy_ref",
                "request_key",
                "delivery_id",
                "execution_id",
                "verifier_card_uid",
                "verifier_ref",
                "admission_disposition",
                "refusal_code",
                "refusal_message",
            ]
        );
        let nullable: Vec<&str> = fields[..18]
            .iter()
            .filter(|field| field.is_nullable())
            .map(|field| field.name().as_str())
            .collect();
        assert_eq!(
            nullable,
            [
                "request_key",
                "delivery_id",
                "refusal_code",
                "refusal_message"
            ]
        );
    }
}
