//! Authenticated `DataFusion` physical-plan extension codec for Oracle followers.

use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::error::Result as DataFusionResult;
use datafusion::physical_expr::PhysicalExpr;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use arrow::datatypes::SchemaRef;
use datafusion::common::{DataFusionError, Result};
use datafusion::execution::TaskContext;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties, SendableRecordBatchStream,
};
use datafusion_proto::physical_plan::PhysicalExtensionCodec;
use prost::Message;
use sha2::{Digest as _, Sha256};

/// Version of the private Oracle physical extension envelope.
pub const ORACLE_PHYSICAL_CODEC_VERSION: u32 = 2;
/// Only extension type accepted by the Oracle follower.
pub const ORACLE_REMOTE_SCAN_TAG: &str = "wyrd.oracle.remote_scan";

/// The pinned `DataFusion` fork revision every Oracle peer must be built from.
///
/// Physical plans and stage bodies are `DataFusion`'s own protobuf encodings,
/// whose meaning changes with the engine build. Both peer digests commit to
/// this revision, so a worker built from another revision refuses the plan at
/// preflight instead of decoding it differently. It must equal the
/// `datafusion` revision in the workspace `[patch.crates-io]`.
pub const ORACLE_DATAFUSION_REVISION: &str = "2d7d592bfdbfabbaabe91feb5ffe2123d2a645b4";

/// The pinned Vortex fork revision every Oracle peer must be built from.
///
/// A stage plan carries its Vortex scans in `vortex-datafusion`'s own
/// encoding, whose meaning changes with that build as `DataFusion`'s does
/// with its own. It must equal the `vortex-datafusion` revision in the
/// workspace manifest.
pub const ORACLE_VORTEX_REVISION: &str = "abd79986d482c898c92631575abccc0f9a19ace6";

/// Commits `revision` and [`ORACLE_VORTEX_REVISION`], each length-prefixed,
/// to a peer digest.
///
/// The one place both peer digests ([`physical_plan_fingerprint`] and
/// [`super::peer::stage_body_digest`]) bind the engine build they were
/// produced by.
pub(super) fn bind_datafusion_revision(digest: &mut Sha256, revision: &str) {
    for revision in [revision, ORACLE_VORTEX_REVISION] {
        digest.update((revision.len() as u64).to_be_bytes());
        digest.update(revision.as_bytes());
    }
}

/// Fingerprints the exact versioned physical-plan bytes shared by all followers.
#[must_use]
pub fn physical_plan_fingerprint(bytes: &[u8]) -> String {
    physical_plan_fingerprint_at(ORACLE_DATAFUSION_REVISION, bytes)
}

/// Fingerprints physical-plan bytes as a peer built from the `DataFusion`
/// `revision` would.
///
/// [`physical_plan_fingerprint`] is this at [`ORACLE_DATAFUSION_REVISION`];
/// tests use another revision to prove a mismatched build is refused.
pub(super) fn physical_plan_fingerprint_at(revision: &str, bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"wyrd.oracle.physical-plan.v1\0");
    digest.update(ORACLE_PHYSICAL_CODEC_VERSION.to_be_bytes());
    bind_datafusion_revision(&mut digest, revision);
    digest.update(bytes);
    format!("sha256:{:x}", digest.finalize())
}

/// Encodes one follower subtree into the exact bytes dispatched to a worker,
/// together with the codec fingerprint bound into its ticket and footer.
///
/// The leader and any harness that dispatches a fragment must produce
/// byte-identical output, because the fingerprint is what a follower checks
/// the received plan against. Keeping the encoder and the fingerprint in one
/// operation is what makes that impossible to get wrong at a call site.
///
/// # Errors
///
/// Returns the `DataFusion` error raised when the subtree contains a node the
/// Oracle extension codec cannot encode.
pub fn encode_follower_subtree(plan: Arc<dyn ExecutionPlan>) -> Result<(Vec<u8>, String)> {
    let bytes = datafusion_proto::bytes::physical_plan_to_bytes_with_extension_codec(
        plan,
        &OraclePhysicalExtensionCodec::encoder(),
    )?
    .to_vec();
    let fingerprint = physical_plan_fingerprint(&bytes);
    Ok((bytes, fingerprint))
}

/// Versioned extension envelope stored in a `DataFusion` extension node.
#[derive(Clone, PartialEq, Message)]
struct OracleExtensionEnvelope {
    /// Private codec version.
    #[prost(uint32, tag = "1")]
    codec_version: u32,
    /// Stable extension type identifier.
    #[prost(string, tag = "2")]
    type_tag: String,
    /// Type-specific prost payload.
    #[prost(bytes, tag = "3")]
    payload: Vec<u8>,
}

/// Identity and read requirements of one remote scan placeholder.
///
/// The requirements are expressions over the signed closure schema, which the
/// follower parses only against the closure it derives from its own
/// authenticated schema, so the plan fingerprint binds what the data owner
/// evaluates.
#[derive(Clone, PartialEq, Message)]
pub struct RemoteScanPayload {
    /// Stable request-local scan identifier.
    #[prost(string, tag = "1")]
    pub(crate) scan_id: String,
    /// Fingerprint of the expected provider schema.
    #[prost(string, tag = "2")]
    pub(crate) schema_fingerprint: String,
    /// Exact filter the data owner applies before producing any row.
    #[prost(message, optional, tag = "3")]
    pub(crate) filter: Option<datafusion_proto::protobuf::PhysicalExprNode>,
    /// Ordered outputs the data owner produces in place of the closure;
    /// absent means the closure itself.
    #[prost(message, optional, tag = "4")]
    pub(crate) outputs: Option<RemoteScanOutputs>,
}

/// Ordered output expressions of one remote scan and their names.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct RemoteScanOutputs {
    /// Output expressions over the signed closure schema, in output order.
    #[prost(message, repeated, tag = "1")]
    pub(crate) exprs: Vec<datafusion_proto::protobuf::PhysicalExprNode>,
    /// Output field names, index-aligned with `exprs`.
    #[prost(string, repeated, tag = "2")]
    pub(crate) names: Vec<String>,
}

/// Leaf a live Scribe fragment carries in place of the Scribe's own source.
///
/// The leader encodes it; the Scribe decodes it by substituting the provider
/// it resolved from the signed assignment with the same `scan_id`.
#[derive(Debug, Clone)]
pub struct RemoteSourcePlaceholderExec {
    /// Stable request-local identity.
    scan_id: String,
    /// Expected provider schema fingerprint.
    schema_fingerprint: String,
    /// Exact filter over the closure the data owner applies.
    filter: Option<Arc<dyn PhysicalExpr>>,
    /// Ordered outputs over the closure the data owner produces, or `None`
    /// for the closure itself.
    outputs: Option<datafusion::physical_expr::projection::ProjectionExprs>,
    /// Empty executable carrying the placeholder schema and plan properties.
    empty: datafusion::physical_plan::empty::EmptyExec,
}

impl RemoteSourcePlaceholderExec {
    /// Creates one remote source placeholder.
    #[must_use]
    pub fn new(
        scan_id: impl Into<String>,
        schema_fingerprint: impl Into<String>,
        schema: SchemaRef,
    ) -> Self {
        Self {
            scan_id: scan_id.into(),
            schema_fingerprint: schema_fingerprint.into(),
            filter: None,
            outputs: None,
            empty: datafusion::physical_plan::empty::EmptyExec::new(schema),
        }
    }

    /// Makes the data owner apply `filter` exactly and produce `outputs`,
    /// both over this placeholder's closure schema, which then becomes the
    /// schema of `outputs`.
    ///
    /// # Errors
    ///
    /// Returns a plan error when `outputs` do not plan over the closure.
    pub(crate) fn with_requirements(
        mut self,
        filter: Option<Arc<dyn PhysicalExpr>>,
        outputs: Option<datafusion::physical_expr::projection::ProjectionExprs>,
    ) -> Result<Self> {
        if let Some(outputs) = &outputs {
            let schema = outputs.project_schema(&self.empty.schema())?;
            self.empty = datafusion::physical_plan::empty::EmptyExec::new(Arc::new(schema));
        }
        self.filter = filter;
        self.outputs = outputs;
        Ok(self)
    }

    /// Returns the stable scan identity.
    #[must_use]
    pub fn scan_id(&self) -> &str {
        &self.scan_id
    }

    /// Returns the expected provider schema fingerprint carried to the follower.
    ///
    /// This identifies the table's *complete* canonical physical schema and
    /// never narrows with the projection closure: a follower validates its own
    /// resolved catalog schema against this value, then derives the leaf
    /// closure schema from that schema plus the signed column names.
    #[must_use]
    pub fn schema_fingerprint(&self) -> &str {
        &self.schema_fingerprint
    }
}

impl DisplayAs for RemoteSourcePlaceholderExec {
    /// Formats only non-secret placeholder identity.
    ///
    /// # Errors
    /// Returns the formatter error if the destination cannot accept the identity.
    fn fmt_as(
        &self,
        _display: DisplayFormatType,
        formatter: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(formatter, "RemoteSourcePlaceholderExec: {}", self.scan_id)
    }
}

impl ExecutionPlan for RemoteSourcePlaceholderExec {
    /// Visits the filter, then every output expression, that the data owner
    /// evaluates.
    ///
    /// # Errors
    /// Returns the visitor's error.
    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        let outputs = self
            .outputs
            .iter()
            .flat_map(datafusion::physical_expr::projection::ProjectionExprs::iter);
        for expr in self.filter.iter().chain(outputs.map(|output| &output.expr)) {
            if f(expr)? == TreeNodeRecursion::Stop {
                return Ok(TreeNodeRecursion::Stop);
            }
        }
        Ok(TreeNodeRecursion::Continue)
    }

    /// Returns the stable diagnostic operator name.
    fn name(&self) -> &'static str {
        "RemoteSourcePlaceholderExec"
    }
    /// Returns the placeholder's cached physical properties.
    fn properties(&self) -> &Arc<PlanProperties> {
        self.empty.properties()
    }
    /// A remote scan is always a leaf.
    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }
    /// Rejects children and preserves the immutable leaf.
    ///
    /// # Errors
    /// Returns a plan error when a caller attempts to attach any child.
    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if children.is_empty() {
            Ok(self)
        } else {
            Err(DataFusionError::Plan(
                "remote scan must remain a leaf".to_owned(),
            ))
        }
    }
    /// Executes as empty; only the follower's substituted provider reads rows.
    ///
    /// # Errors
    /// Returns the wrapped empty plan's execution error for an invalid partition
    /// or task context.
    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        self.empty.execute(partition, context)
    }
}

/// Physical extension codec that encodes placeholders and consumes prebuilt providers.
#[derive(Default)]
pub struct OraclePhysicalExtensionCodec {
    /// Complete role-local provider registry, consumed once per scan.
    providers: Mutex<HashMap<String, Arc<dyn ExecutionPlan>>>,
}

impl std::fmt::Debug for OraclePhysicalExtensionCodec {
    /// Redacts provider internals while preserving codec shape.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OraclePhysicalExtensionCodec")
            .finish_non_exhaustive()
    }
}

impl OraclePhysicalExtensionCodec {
    /// Creates an encoding-only codec.
    #[must_use]
    pub fn encoder() -> Self {
        Self::default()
    }

    /// Creates a decoding codec with the complete validated provider registry.
    #[must_use]
    pub fn decoder(providers: HashMap<String, Arc<dyn ExecutionPlan>>) -> Self {
        Self {
            providers: Mutex::new(providers),
        }
    }

    /// Requires the native decoder to consume every authenticated provider exactly once.
    ///
    /// # Errors
    /// Returns a plan error when the decoded tree did not reference every preflighted scan.
    pub fn require_complete_consumption(&self) -> Result<()> {
        let providers = self
            .providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if providers.is_empty() {
            Ok(())
        } else {
            Err(DataFusionError::Plan(format!(
                "decoded physical plan left {} authenticated provider(s) unused",
                providers.len()
            )))
        }
    }

    /// Validates one envelope without constructing or resolving providers.
    ///
    /// # Errors
    /// Returns a plan error for malformed, unsupported, empty, or duplicate identities.
    pub fn preflight(envelopes: &[Vec<u8>]) -> Result<Vec<(String, String)>> {
        let mut seen = HashSet::new();
        envelopes
            .iter()
            .map(|bytes| {
                let payload = Self::preflight_extension(bytes)?;
                if payload.scan_id.is_empty()
                    || payload.schema_fingerprint.is_empty()
                    || !seen.insert(payload.scan_id.clone())
                {
                    return Err(DataFusionError::Plan(
                        "invalid or duplicate remote scan identity".to_owned(),
                    ));
                }
                Ok((payload.scan_id, payload.schema_fingerprint))
            })
            .collect()
    }

    /// Decodes the one supported extension, a remote scan, for the follower's
    /// IO-free preflight.
    ///
    /// # Errors
    /// Returns a plan error when the envelope or payload is invalid, or the
    /// extension is not a remote scan.
    pub(crate) fn preflight_extension(bytes: &[u8]) -> Result<RemoteScanPayload> {
        let envelope = OracleExtensionEnvelope::decode(bytes).map_err(|error| {
            DataFusionError::Plan(format!("invalid Oracle extension envelope: {error}"))
        })?;
        if envelope.codec_version != ORACLE_PHYSICAL_CODEC_VERSION {
            return Err(DataFusionError::Plan(
                "unsupported Oracle extension version".to_owned(),
            ));
        }
        if envelope.type_tag != ORACLE_REMOTE_SCAN_TAG {
            return Err(DataFusionError::Plan(
                "unsupported Oracle physical extension type".to_owned(),
            ));
        }
        RemoteScanPayload::decode(envelope.payload.as_slice())
            .map_err(|error| DataFusionError::Plan(format!("invalid remote scan payload: {error}")))
    }
}

/// Test-only observation of the exact filter a remote scan placeholder ships.
///
/// Decodes `bytes`, a placeholder's extension node, through the same
/// preflight the follower runs, so a journey outside the crate can inspect
/// the signed filter without the payload's other contents becoming public.
/// Present only under `test-support`.
///
/// # Errors
/// Returns the preflight's plan error when `bytes` is not a valid remote scan
/// extension.
#[cfg(feature = "test-support")]
pub fn remote_scan_filter_for_test(
    bytes: &[u8],
) -> Result<Option<datafusion_proto::protobuf::PhysicalExprNode>> {
    Ok(OraclePhysicalExtensionCodec::preflight_extension(bytes)?.filter)
}

impl PhysicalExtensionCodec for OraclePhysicalExtensionCodec {
    /// Reconstructs only a pre-resolved role-local provider for the authenticated scan.
    ///
    /// # Errors
    /// Returns a plan error for a non-leaf envelope, malformed payload, or absent
    /// authenticated provider.
    fn try_decode(
        &self,
        buf: &[u8],
        inputs: &[Arc<dyn ExecutionPlan>],
        _ctx: &TaskContext,
        _proto_converter: &dyn datafusion_proto::physical_plan::PhysicalProtoConverterExtension,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let payload = Self::preflight_extension(buf)?;
        if !inputs.is_empty() {
            return Err(DataFusionError::Plan(
                "remote scan extension must be a leaf".to_owned(),
            ));
        }
        self.providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&payload.scan_id)
            .ok_or_else(|| {
                DataFusionError::Plan(format!(
                    "missing authenticated provider for scan {}",
                    payload.scan_id
                ))
            })
    }

    /// Encodes only the Wyrd remote-scan placeholder, with its requirements,
    /// in the fixed envelope.
    ///
    /// # Errors
    /// Returns a plan error for any other extension type or protobuf failure.
    fn try_encode(
        &self,
        node: Arc<dyn ExecutionPlan>,
        buf: &mut Vec<u8>,
        _proto_converter: &dyn datafusion_proto::physical_plan::PhysicalProtoConverterExtension,
    ) -> Result<()> {
        let Some(scan) = node.downcast_ref::<RemoteSourcePlaceholderExec>() else {
            return Err(DataFusionError::Plan(
                "unsupported Oracle physical extension".to_owned(),
            ));
        };
        let encode = |expr: &Arc<dyn PhysicalExpr>| {
            datafusion_proto::physical_plan::to_proto::serialize_physical_expr(expr, self)
        };
        let outputs = scan
            .outputs
            .as_ref()
            .map(|outputs| {
                Ok::<_, DataFusionError>(RemoteScanOutputs {
                    exprs: outputs
                        .iter()
                        .map(|output| encode(&output.expr))
                        .collect::<Result<_>>()?,
                    names: outputs.iter().map(|output| output.alias.clone()).collect(),
                })
            })
            .transpose()?;
        OracleExtensionEnvelope {
            codec_version: ORACLE_PHYSICAL_CODEC_VERSION,
            type_tag: ORACLE_REMOTE_SCAN_TAG.to_owned(),
            payload: RemoteScanPayload {
                scan_id: scan.scan_id.clone(),
                schema_fingerprint: scan.schema_fingerprint.clone(),
                filter: scan.filter.as_ref().map(encode).transpose()?,
                outputs,
            }
            .encode_to_vec(),
        }
        .encode(buf)
        .map_err(|error| {
            DataFusionError::Plan(format!("Oracle extension encoding failed: {error}"))
        })
    }
}

#[cfg(test)]
mod tests {
    //! Behavioral proof for physical-plan encoding and provider ownership.
    use super::*;
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::datasource::MemTable;
    use datafusion::execution::context::SessionContext;
    use datafusion::physical_plan::execution_plan::{
        ChildrenPropertiesMode, ReplaceChildrenOptions,
    };
    use datafusion::physical_plan::{collect, displayable};
    use datafusion_proto::bytes::{
        physical_plan_from_bytes_with_extension_codec, physical_plan_to_bytes_with_extension_codec,
    };
    use datafusion_proto::protobuf::{
        AggregateExecNode, PhysicalExtensionNode, PhysicalPlanNode,
        physical_plan_node::PhysicalPlanType,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A protected output projection survives physical-plan serialization.
    #[tokio::test]
    async fn registered_output_guard_round_trips_on_a_peer() {
        use arrow::array::{Array, ArrayRef, StructArray};
        use datafusion::catalog::{
            CatalogProvider, CatalogProviderList, MemoryCatalogProvider, MemoryCatalogProviderList,
            MemorySchemaProvider,
        };
        use datafusion::logical_expr::col;

        let catalog = MemoryCatalogProvider::new();
        catalog
            .register_schema("public", Arc::new(MemorySchemaProvider::new()))
            .expect("register schema");
        let catalogs = MemoryCatalogProviderList::new();
        catalogs.register_catalog("datafusion".to_owned(), Arc::new(catalog));
        let session = SessionContext::new_with_state(
            super::super::session::OracleSessionTemplate::shared().session_with_catalog(
                datafusion::prelude::SessionConfig::new(),
                Arc::new(catalogs),
            ),
        );
        let documents: ArrayRef = Arc::new(StringArray::from(vec![
            r#"{"requirements":[{"statement":"ordinary"}]}"#,
            r#"{"registered_requirements":true,"requirements":[{"statement":"private"}]}"#,
        ]));
        let variants: ArrayRef = parquet_variant_compute::json_to_variant(&documents)
            .expect("encode variants")
            .into();
        let variants =
            arrow::compute::cast(&variants, &wyrd_types::variant::variant_storage_type())
                .expect("canonical variant storage");
        let schema = Arc::new(Schema::new(vec![wyrd_types::variant::variant_field(
            "output", false,
        )]));
        let batch =
            RecordBatch::try_new(Arc::clone(&schema), vec![variants]).expect("fixture batch");
        session
            .register_table(
                "source",
                Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("fixture table")),
            )
            .expect("register table");
        let native = session
            .table("source")
            .await
            .expect("table")
            .select(vec![super::super::registered_output::guarded_output(col(
                "output",
            ))])
            .expect("projection")
            .create_physical_plan()
            .await
            .expect("physical plan");
        let local = collect(Arc::clone(&native), session.task_ctx())
            .await
            .expect("local execution");
        let mut source = None;
        let outbound = replace_source(native, &mut source).expect("replace source");
        let bytes = physical_plan_to_bytes_with_extension_codec(
            outbound,
            &OraclePhysicalExtensionCodec::encoder(),
        )
        .expect("encode guard");
        let codec = OraclePhysicalExtensionCodec::decoder(HashMap::from([(
            "scan".to_owned(),
            source.expect("source captured"),
        )]));
        let task = session.task_ctx();
        let decoded = physical_plan_from_bytes_with_extension_codec(&bytes, &task, &codec)
            .expect("decode guard");
        codec
            .require_complete_consumption()
            .expect("source consumed");
        let peer = collect(decoded, task).await.expect("peer execution");
        assert_eq!(local, peer);
        let output = local[0]
            .column(0)
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("variant");
        assert!(output.is_valid(0));
        assert!(output.is_null(1));
    }

    /// The plan fingerprint commits to the `DataFusion` revision, and that
    /// revision and the Vortex revision are the ones the workspace pins.
    ///
    /// # Panics
    ///
    /// Panics when another revision fingerprints the same bytes identically,
    /// or either constant drifts from the root manifest's pin.
    #[test]
    fn plan_fingerprint_binds_the_pinned_datafusion_revision() {
        assert_ne!(
            physical_plan_fingerprint(b"plan"),
            physical_plan_fingerprint_at("another-revision", b"plan")
        );
        let manifest = include_str!("../../../../../Cargo.toml");
        let pin = format!("rev = \"{ORACLE_DATAFUSION_REVISION}\" }}");
        assert!(
            manifest
                .lines()
                .any(|line| line.starts_with("datafusion = { git = \"") && line.ends_with(&pin)),
            "ORACLE_DATAFUSION_REVISION must equal the root Cargo.toml datafusion rev"
        );
        let pin = format!("rev = \"{ORACLE_VORTEX_REVISION}\" }}");
        assert!(
            manifest
                .lines()
                .any(|line| line.starts_with("vortex-datafusion = { git = \"")
                    && line.ends_with(&pin)),
            "ORACLE_VORTEX_REVISION must equal the root Cargo.toml vortex-datafusion rev"
        );
    }

    /// Provider wrapper whose destruction proves failed decode releases acquired state.
    #[derive(Debug)]
    struct DropObservedExec {
        /// Executable empty provider delegated by this wrapper.
        empty: datafusion::physical_plan::empty::EmptyExec,
        /// Number of wrapper drops.
        drops: Arc<AtomicUsize>,
        /// Number of physical execution attempts.
        executions: Arc<AtomicUsize>,
    }

    impl DropObservedExec {
        /// Creates a provider with one observable ownership token.
        #[must_use]
        fn new(schema: SchemaRef, drops: Arc<AtomicUsize>, executions: Arc<AtomicUsize>) -> Self {
            Self {
                empty: datafusion::physical_plan::empty::EmptyExec::new(schema),
                drops,
                executions,
            }
        }
    }

    impl Drop for DropObservedExec {
        /// Records release of the acquired provider.
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl DisplayAs for DropObservedExec {
        /// Formats the non-secret test provider identity.
        ///
        /// # Errors
        /// Returns the formatter error if the destination cannot accept the identity.
        fn fmt_as(
            &self,
            _display: DisplayFormatType,
            formatter: &mut fmt::Formatter<'_>,
        ) -> fmt::Result {
            formatter.write_str("DropObservedExec")
        }
    }

    impl ExecutionPlan for DropObservedExec {
        /// Visits every physical expression this plan owns.
        ///
        /// This plan owns no `PhysicalExpr`, so the traversal reports
        /// [`TreeNodeRecursion::Continue`] without invoking `f`.
        ///
        /// # Errors
        /// Never returns an error; the signature is fixed by the trait.
        fn apply_expressions(
            &self,
            _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
        ) -> DataFusionResult<TreeNodeRecursion> {
            Ok(TreeNodeRecursion::Continue)
        }

        /// Returns the stable test operator name.
        fn name(&self) -> &'static str {
            "DropObservedExec"
        }
        /// Delegates cached properties.
        fn properties(&self) -> &Arc<PlanProperties> {
            self.empty.properties()
        }
        /// This provider is a leaf.
        fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
            Vec::new()
        }
        /// Preserves the leaf only when no children are supplied.
        ///
        /// # Errors
        /// Returns a plan error when a caller supplies a child.
        fn with_new_children(
            self: Arc<Self>,
            children: Vec<Arc<dyn ExecutionPlan>>,
        ) -> Result<Arc<dyn ExecutionPlan>> {
            if children.is_empty() {
                Ok(self)
            } else {
                Err(DataFusionError::Plan(
                    "drop-observed provider must remain a leaf".to_owned(),
                ))
            }
        }
        /// Delegates physical execution to the empty provider.
        ///
        /// # Errors
        /// Returns the delegated `DataFusion` execution error.
        fn execute(
            &self,
            partition: usize,
            context: Arc<TaskContext>,
        ) -> Result<SendableRecordBatchStream> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            self.empty.execute(partition, context)
        }
    }

    /// Encodes one canonical extension envelope for focused codec tests.
    fn envelope(scan_id: &str) -> Vec<u8> {
        OracleExtensionEnvelope {
            codec_version: ORACLE_PHYSICAL_CODEC_VERSION,
            type_tag: ORACLE_REMOTE_SCAN_TAG.to_owned(),
            payload: RemoteScanPayload {
                scan_id: scan_id.to_owned(),
                schema_fingerprint: "sha256:schema".to_owned(),
                filter: None,
                outputs: None,
            }
            .encode_to_vec(),
        }
        .encode_to_vec()
    }

    /// Replaces the single physical source leaf with an Oracle extension placeholder.
    ///
    /// # Errors
    /// Returns a plan error if the native tree cannot accept reconstructed children.
    fn replace_source(
        plan: Arc<dyn ExecutionPlan>,
        source: &mut Option<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let children = plan.children();
        if children.is_empty() {
            if source.is_some() {
                return Err(DataFusionError::Plan(
                    "test aggregate tree unexpectedly has multiple source leaves".to_owned(),
                ));
            }
            *source = Some(Arc::clone(&plan));
            return Ok(Arc::new(RemoteSourcePlaceholderExec::new(
                "scan",
                super::super::assignment_schema_fingerprint(plan.schema().as_ref()),
                plan.schema(),
            )));
        }
        let replaced = children
            .into_iter()
            .map(|child| replace_source(Arc::clone(child), source))
            .collect::<Result<Vec<_>>>()?;
        plan.replace_children(
            replaced,
            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
        )
    }

    /// A real native aggregate/sort/limit tree round-trips and executes identically.
    ///
    /// # Panics
    /// Panics if fixture construction, physical planning, codec round-trip, or
    /// execution violates its test invariant.
    #[tokio::test]
    async fn physical_plan_round_trip_preserves_aggregate_sort_and_limit() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("group_name", DataType::Utf8, false),
            Field::new("value", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "a", "b"])),
                Arc::new(Int64Array::from(vec![2, 5, 3])),
            ],
        )
        .expect("valid aggregate input");
        let context = SessionContext::new();
        context
            .register_table(
                "source",
                Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("valid table")),
            )
            .expect("table registration succeeds");
        let native = context
            .sql("SELECT group_name, SUM(value) AS total FROM source GROUP BY group_name ORDER BY total DESC LIMIT 1")
            .await
            .expect("valid aggregate SQL")
            .create_physical_plan()
            .await
            .expect("physical planning succeeds");
        let mut source = None;
        let outbound = replace_source(native, &mut source).expect("source replacement succeeds");
        let display = displayable(outbound.as_ref()).indent(true).to_string();
        assert!(display.contains("AggregateExec"));
        assert!(display.contains("SortExec"));
        assert!(
            display.contains("GlobalLimitExec") || display.contains("fetch=1"),
            "limit is absent from {display}"
        );
        assert!(display.contains("RemoteSourcePlaceholderExec"));
        let bytes = physical_plan_to_bytes_with_extension_codec(
            outbound,
            &OraclePhysicalExtensionCodec::encoder(),
        )
        .expect("native plan encodes");
        let providers = HashMap::from([(
            "scan".to_owned(),
            source.expect("one source leaf was captured"),
        )]);
        let codec = OraclePhysicalExtensionCodec::decoder(providers);
        let task = context.task_ctx();
        let decoded = physical_plan_from_bytes_with_extension_codec(&bytes, &task, &codec)
            .expect("native plan decodes");
        codec
            .require_complete_consumption()
            .expect("provider is consumed once");
        let rows = collect(decoded, task).await.expect("decoded plan executes");
        assert_eq!(rows.iter().map(RecordBatch::num_rows).sum::<usize>(), 1);
        let totals = rows[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("aggregate total is int64");
        assert_eq!(totals.value(0), 7);
    }

    /// A family reader's masked verification plan, encoded for a peer and
    /// decoded there, returns exactly what it returns locally: the row filter
    /// and column masking travel inside the native plan, and a masked Variant
    /// keeps its values and its extension type, whole or read by key.
    ///
    /// # Panics
    /// Panics if planning, the codec round trip or execution fails, or the
    /// peer's rows or output fields differ from the local ones.
    #[tokio::test]
    async fn a_masked_verification_plan_executes_identically_on_a_peer() {
        use super::super::tests::{payload_context, statement, verification_session};
        use wyrd_runtime::{CardPermissionScope, Permission, PermissionScope};
        use wyrd_spec::envelope::CardKind;
        use wyrd_spec::ids::CardName;

        let family = payload_context(&[
            Permission::bifrost_query_read(),
            Permission::executions_read_any().at(PermissionScope::Card(
                CardPermissionScope::family(
                    CardKind::Repository,
                    CardName::new("payments").expect("name"),
                ),
            )),
        ]);
        let session = verification_session();
        // One query's single output column, locally and through the peer codec.
        let both = async |sql: &str| {
            let plan =
                super::super::Oracle::plan_logical(&session, &family, &statement(sql), &[], None)
                    .await
                    .expect("plan builds");
            let native = session
                .state()
                .create_physical_plan(&plan)
                .await
                .expect("physical planning succeeds");
            let local = collect(Arc::clone(&native), session.task_ctx())
                .await
                .expect("local plan executes");
            let mut source = None;
            let outbound =
                replace_source(native, &mut source).expect("source replacement succeeds");
            let bytes = physical_plan_to_bytes_with_extension_codec(
                outbound,
                &OraclePhysicalExtensionCodec::encoder(),
            )
            .expect("masked plan encodes");
            let codec = OraclePhysicalExtensionCodec::decoder(HashMap::from([(
                "scan".to_owned(),
                source.expect("one source leaf was captured"),
            )]));
            let task = session.task_ctx();
            let decoded = physical_plan_from_bytes_with_extension_codec(&bytes, &task, &codec)
                .expect("masked plan decodes");
            codec
                .require_complete_consumption()
                .expect("provider is consumed once");
            let peer = collect(decoded, task).await.expect("peer plan executes");
            let column = |batches: Vec<RecordBatch>| {
                let schema = batches[0].schema();
                let batch = datafusion::arrow::compute::concat_batches(&schema, &batches)
                    .expect("batches concatenate");
                (schema.field(0).clone(), Arc::clone(batch.column(0)))
            };
            (column(local), column(peer))
        };
        let text = |column: &datafusion::arrow::array::ArrayRef| {
            datafusion::arrow::compute::cast(column, &datafusion::arrow::datatypes::DataType::Utf8)
                .expect("text column")
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8")
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect::<Vec<_>>()
        };

        let (local, peer) = both("SELECT result_id FROM bifrost.verification.results").await;
        assert_eq!(text(&local.1), [Some("p1".to_owned())]);
        assert_eq!(text(&peer.1), text(&local.1));

        // A key read of the masked Variant.
        let (local, peer) =
            both("SELECT detail -> 'head' ->> 'sha' FROM bifrost.verification.results").await;
        assert_eq!(text(&local.1), [Some("a1".to_owned())]);
        assert_eq!(text(&peer.1), text(&local.1));

        // A filter on a key of the masked Variant.
        let (local, peer) = both(
            "SELECT result_id FROM bifrost.verification.results \
             WHERE detail -> 'head' ->> 'sha' = 'a1'",
        )
        .await;
        assert_eq!(text(&local.1), [Some("p1".to_owned())]);
        assert_eq!(text(&peer.1), text(&local.1));

        // The whole Variant: one visible row, the same bytes, the same
        // extension-typed field on both sides.
        let (local, peer) = both("SELECT detail FROM bifrost.verification.results").await;
        assert_eq!(local.1.len(), 1);
        assert_eq!(
            local
                .0
                .metadata()
                .get("ARROW:extension:name")
                .map(String::as_str),
            Some("arrow.parquet.variant"),
            "{:?}",
            local.0
        );
        assert_eq!(peer.0, local.0);
        assert_eq!(peer.1.to_data(), local.1.to_data());
    }

    /// Every malformed tree or request-component contradiction fails before effects.
    ///
    /// # Panics
    /// Panics if malformed envelopes or any authenticated follower contradiction
    /// reaches resolver, decode, execution, or output effects.
    #[tokio::test]
    async fn preflight_rejects_malformed_tree_before_resolver_io() {
        assert!(OraclePhysicalExtensionCodec::preflight(&[vec![0]]).is_err());
        assert!(
            OraclePhysicalExtensionCodec::preflight(&[envelope("scan"), envelope("scan")]).is_err()
        );
        super::super::follower::tests::assert_complete_preflight_matrix().await;
    }

    /// A post-resolution native decode failure drops providers before execution/output.
    ///
    /// # Panics
    /// Panics if provider ownership or effect counters violate the fixture invariant.
    #[test]
    fn post_resolution_decode_failure_prevents_execution_and_output() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            true,
        )]));
        let drops = Arc::new(AtomicUsize::new(0));
        let executions = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn ExecutionPlan> = Arc::new(DropObservedExec::new(
            schema,
            Arc::clone(&drops),
            Arc::clone(&executions),
        ));
        let codec =
            OraclePhysicalExtensionCodec::decoder(HashMap::from([("scan".to_owned(), provider)]));
        let malformed = PhysicalPlanNode {
            physical_plan_type: Some(PhysicalPlanType::Aggregate(Box::new(AggregateExecNode {
                mode: 999,
                input: Some(Box::new(PhysicalPlanNode {
                    physical_plan_type: Some(PhysicalPlanType::Extension(PhysicalExtensionNode {
                        node: envelope("scan"),
                        inputs: Vec::new(),
                        plan_name: None,
                    })),
                })),
                ..Default::default()
            }))),
        }
        .encode_to_vec();
        let decoded = physical_plan_from_bytes_with_extension_codec(
            &malformed,
            &TaskContext::default(),
            &codec,
        );
        assert!(decoded.is_err());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(executions.load(Ordering::SeqCst), 0);
    }
}
