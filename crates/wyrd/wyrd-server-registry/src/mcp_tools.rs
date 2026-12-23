//! Canonical MCP tool descriptors and typed argument decoders for the registry
//! domain (Cards and Experiment Tracking).
//!
//! Consumed by both hosted verification tools (`wyrd-server-verification`) and
//! the inbound `/mcp` adapter (`wyrd-server-mcp`) so there is one source of
//! truth for tool names, schemas, and argument decoding.

/// Card discovery and exact-read MCP tool contracts.
pub mod cards {
    use rmcp::model::Tool;
    use schemars::JsonSchema;
    use serde::Deserialize;
    use wyrd_server_auth::Caller;
    use wyrd_server_http::mcp_schema::tool;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::reference::CardRef;
    use wyrd_spec::registry::{
        CardLookupRequest, CardLookupResponse, GetCardResponse, ListCardsRequest,
        ListCardsResponse, ListRepositoriesRequest, ListRepositoriesResponse, RelatedCardsRequest,
        RelatedCardsResponse,
    };

    use crate::cards::{get_card_by_ref_for, get_card_for};
    use crate::state::RegistryState;

    /// Wire name of the one Card read, by exact reference or kind-qualified UID.
    pub const GET: &str = "cards.get";
    /// Wire name of filtered Card discovery.
    pub const LIST: &str = "cards.list";
    /// Wire name of the bounded batch read of exact Cards.
    pub const LOOKUP: &str = "cards.lookup";
    /// Wire name of the paged read of one Card's related Cards.
    pub const RELATED: &str = "cards.related";
    /// Wire name of the joined Repository listing.
    pub const REPOSITORIES: &str = "cards.repositories";

    /// One Card selector: an exact `card_ref` alone, or `kind` with `card_uid`.
    #[derive(Debug, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct GetCardArgs {
        /// Exact versioned Card identity; use alone.
        #[serde(default)]
        pub card_ref: Option<CardRef>,
        /// Card kind namespace of `card_uid`; use with `card_uid`.
        #[serde(default)]
        pub kind: Option<CardKind>,
        /// Server-minted Card UID; use with `kind`.
        #[serde(default)]
        pub card_uid: Option<CardUid>,
    }

    impl GetCardArgs {
        /// Read the selected Card through the HTTP read's authorization and audit.
        ///
        /// # Errors
        /// Returns [`WyrdError::Validation`] for an ambiguous or partial selector,
        /// then the read owner's permission, not-found, or registry errors.
        pub async fn read(
            self,
            state: &RegistryState,
            caller: &Caller,
        ) -> Result<GetCardResponse, WyrdError> {
            match (self.card_ref, self.kind, self.card_uid) {
                (Some(card_ref), None, None) => get_card_by_ref_for(state, caller, &card_ref).await,
                (None, Some(kind), Some(card_uid)) => {
                    get_card_for(state, caller, &kind, &card_uid).await
                }
                _ => Err(WyrdError::Validation {
                    message: format!(
                        "{GET} takes either card_ref alone or kind with card_uid, not both or part"
                    ),
                    details: serde_json::json!({ "tool": GET }),
                }),
            }
        }
    }

    /// Advertise the Card reads; each operation still enforces `cards:read` when called.
    #[must_use]
    pub fn descriptors() -> Vec<Tool> {
        vec![
            tool::<GetCardArgs, GetCardResponse>(
                GET,
                "Read a Card",
                "Read one Card in this caller's tenant by an exact versioned card_ref, \
                 or by kind with card_uid; pass exactly one form. card.status.verification \
                 carries a Verifier's PSI/SPC baseline status and an owner Card's derived \
                 binding_ids. card.relationships.outbound_refs holds the exact Cards it \
                 references in each edge's ref field; follow them with cards.get by card_ref. \
                 The Cards referencing it are paged by cards.related with direction inbound. \
                 Requires cards:read.",
                true,
            ),
            tool::<ListCardsRequest, ListCardsResponse>(
                LIST,
                "List Cards",
                "Discover Cards in this caller's tenant by the existing filters. Returns metadata \
                 summaries and an opaque next_cursor; choose an explicit version before reading. \
                 No fuzzy search or automatic version selection. Requires cards:read.",
                true,
            ),
            tool::<CardLookupRequest, CardLookupResponse>(
                LOOKUP,
                "Look up Cards",
                "Read up to 1000 exact Cards in one call, by exact card_ref (kind, name, version) \
                 and by card_uid. Returns each live, readable match once as a summary, with its \
                 spec when include_spec and its first 50 readable inbound Card refs when \
                 include_inbound (more_inbound when there are more; page them with cards.related). \
                 A missing, deleted or unreadable Card is omitted, never an error. More than 1000 \
                 refs and UIDs together is refused. Requires cards:read.",
                true,
            ),
            tool::<RelatedCardsRequest, RelatedCardsResponse>(
                RELATED,
                "List related Cards",
                "Page the live, readable Cards related to one exact card_ref: direction inbound \
                 lists the Cards whose specs reference it, outbound the Cards it references. \
                 Optional kinds filter; include_spec and include_inbound as in cards.lookup. Rows \
                 are ordered by kind, name, version and UID, at most 50 per page; follow next_cursor unchanged for the next page. An absent or unreadable \
                 card_ref yields an empty page. Requires cards:read.",
                true,
            ),
            tool::<ListRepositoriesRequest, ListRepositoriesResponse>(
                REPOSITORIES,
                "List Repositories",
                "List Repository Card families joined to the tenant's GitHub connection: each \
                 family's version count, selected version, selected bindings and readiness, then \
                 reachable repositories with no Card when the caller may read the connection \
                 (undeclared_included). Filter by query text, show (ready, inactive, undeclared), \
                 repository_id or reachable; total counts rows before filters. Follow next_cursor \
                 unchanged for the next page. Requires cards:read.",
                true,
            ),
        ]
    }
}

/// Experiment tracking MCP tool contracts.
pub mod experiments {
    use rmcp::model::Tool;
    use schemars::JsonSchema;
    use serde::Deserialize;
    use serde::de::DeserializeOwned;
    use serde_json::{Map as JsonMap, Value as JsonValue};
    use wyrd_server_http::mcp_schema::{parse_args, tool};
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::experiment::{
        EndRunRequest, MetricHistoryQuery, MetricPoint, Page, RecordRunRequest, RecordRunResponse,
        RunArtifact, RunArtifactsQuery, RunQuery, RunRecord, RunSummary, StartRunRequest,
    };
    use wyrd_spec::vala::ids::RunId;

    /// Wire name of the Run read.
    pub const GET_RUN: &str = "experiments.get_run";
    /// Wire name of the Run search.
    pub const SEARCH_RUNS: &str = "experiments.search_runs";
    /// Wire name of the metric history read.
    pub const GET_METRIC_HISTORY: &str = "experiments.get_metric_history";
    /// Wire name of the named output listing.
    pub const LIST_ARTIFACTS: &str = "experiments.list_artifacts";
    /// Wire name of the Run start.
    pub const START: &str = "experiments.start";
    /// Wire name of the Run resume.
    pub const RESUME: &str = "experiments.resume";
    /// Wire name of the recording batch.
    pub const RECORD: &str = "experiments.record";
    /// Wire name of the Run end.
    pub const END: &str = "experiments.end";

    /// Every tracking tool, read and write.
    pub const TOOLS: [&str; 8] = [
        GET_RUN,
        SEARCH_RUNS,
        GET_METRIC_HISTORY,
        LIST_ARTIFACTS,
        START,
        RESUME,
        RECORD,
        END,
    ];

    /// Arguments naming one Run.
    #[derive(Debug, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct RunArgs {
        /// Run id returned by `experiments.start` or `experiments.search_runs`.
        pub run_id: RunId,
    }

    /// Arguments of a tool about one Run: the HTTP path's Run and the HTTP body
    /// or query beside it.
    #[derive(JsonSchema)]
    struct ForRun<T> {
        /// Run id returned by `experiments.start` or `experiments.search_runs`.
        #[expect(dead_code, reason = "the field shapes the advertised schema")]
        run_id: RunId,
        /// The operation's own members.
        #[serde(flatten)]
        #[expect(dead_code, reason = "the field shapes the advertised schema")]
        body: T,
    }

    /// Arguments of `experiments.get_metric_history`: the HTTP path and query.
    #[derive(JsonSchema)]
    struct MetricHistoryArgs {
        /// Metric name, as recorded.
        #[expect(dead_code, reason = "the field shapes the advertised schema")]
        name: String,
        /// The Run and the page.
        #[serde(flatten)]
        #[expect(dead_code, reason = "the field shapes the advertised schema")]
        page: ForRun<MetricHistoryQuery>,
    }

    /// Split `tool`'s arguments into the Run they name and the operation's own
    /// members, decoded exactly as the HTTP body or query.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when `run_id` is absent or malformed or
    /// the remaining members are not a valid `T`.
    pub fn for_run<T: DeserializeOwned>(
        arguments: Option<JsonMap<String, JsonValue>>,
        tool_name: &str,
    ) -> Result<(RunId, T), WyrdError> {
        let mut arguments = arguments.unwrap_or_default();
        let run: RunArgs = parse_args(
            arguments
                .remove("run_id")
                .map(|run_id| JsonMap::from_iter([("run_id".to_owned(), run_id)])),
            tool_name,
        )?;
        Ok((run.run_id, parse_args(Some(arguments), tool_name)?))
    }

    /// The read tools every authenticated caller may be shown; hosted Agents
    /// declare `experiments.search_runs` and `experiments.list_artifacts` with
    /// these same descriptions and schemas.
    #[must_use]
    pub fn descriptors_unscoped() -> Vec<Tool> {
        vec![
            tool::<RunArgs, RunRecord>(
                GET_RUN,
                "Read an Experiment Run",
                "Read one Run: its exact Experiment, status, labels, parameters, the latest point \
                 of each metric series, producing source, registered Cards and hardware state. \
                 A Run becomes readable shortly after its start is accepted; until then the read \
                 answers 404 run not found, so retry. Reading never starts or resumes a Run. \
                 Requires cards:read.",
                true,
            ),
            tool::<RunQuery, Page<RunSummary>>(
                SEARCH_RUNS,
                "Search Experiment Runs",
                "Search Experiment Runs newest-finished first (pass experiment, statuses [finished], \
                 and limit 1 for the latest finished Run). Filters by experiment (a name or exact \
                 reference), statuses, labels and parameters by equality, metrics by comparison (eq, \
                 ne, lt, le, gt, ge) of each series' latest value, registered cards, source \
                 repository and commit, and parent_run_id; a Run without a metric satisfies no \
                 comparison on it. Sort may override ordering by started_at, ended_at, or a metric \
                 with direction (missing values sort last); pass next_cursor back as cursor to \
                 continue (limit defaults to 50, at most 200). Requires cards:read.",
                true,
            ),
            tool::<MetricHistoryArgs, Page<MetricPoint>>(
                GET_METRIC_HISTORY,
                "Read a Run's metric history",
                "Page every recorded sample of one metric of a Run in the order it was accepted, \
                 each with its value, step and observation time. Pass next_cursor back as cursor \
                 to continue; limit defaults to 50, at most 200. Requires \
                 cards:read.",
                true,
            ),
            tool::<ForRun<RunArtifactsQuery>, Page<RunArtifact>>(
                LIST_ARTIFACTS,
                "List a Run's outputs",
                "Page the file/plot and native table output references a Run recorded under \
                 logical paths (with card_ref and relative_path ready for direct artifacts.open), \
                 the current selection of each path first; path narrows to a prefix and history \
                 also lists earlier selections. File items include card_ref and relative_path \
                 (usable directly with artifacts.open, or artifacts.download when /work script \
                 processing is needed) alongside storage_path; table items carry table_uid and \
                 table_name. No bytes are returned. Requires cards:read.",
                true,
            ),
        ]
    }

    /// The write tools shown only to a caller who may write Cards.
    #[must_use]
    pub fn write_descriptors() -> Vec<Tool> {
        vec![
            tool::<StartRunRequest, RunSummary>(
                START,
                "Start an Experiment Run",
                "Start one fresh Run in an Experiment named by experiment: a name selects the \
                 latest active version and declares a minimal Experiment when none exists; an \
                 exact reference is used as given. idempotency_key is a UUID you choose: \
                 repeating the call with the same key and content returns the same Run, and the \
                 same key with other content is refused (409 request conflict). Requires \
                 cards:write.",
                false,
            ),
            tool::<RunArgs, RunSummary>(
                RESUME,
                "Resume an unfinished Run",
                "Continue recording on a Run that has not ended, keeping its metadata, parameters \
                 and outputs, and return it. Only one writer \
                 records on a Run at a time; an ended Run is refused (409 run closed). Requires \
                 cards:write.",
                false,
            ),
            tool::<ForRun<RecordRunRequest>, RecordRunResponse>(
                RECORD,
                "Record on a running Run",
                "Record one batch on a running Run: metrics (each with its observation timestamp), \
                 hardware_measurements, parameters (each value typed, as {type: int, value: 8}), \
                 labels, a description change, registered Cards and output artifact references, \
                 accepted as a whole or not at all. idempotency_key is a UUID you choose per \
                 batch: repeating the same batch records nothing twice, and the same key with \
                 other content is refused (409 request conflict). Accepted records are durable \
                 and become readable shortly after. Requires cards:write.",
                false,
            ),
            tool::<ForRun<EndRunRequest>, RunSummary>(
                END,
                "End a Run",
                "End a running Run as finished, failed or killed. Ending again with the status the \
                 Run has returns the ended Run; another status is refused (409 status conflict), \
                 and any later record or resume is refused (409 run closed). Requires \
                 cards:write.",
                false,
            ),
        ]
    }
}
