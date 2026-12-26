//! Bounded pre-ACK preparation for Scribe requests.

use super::ScribeImpl;
use crate::contracts::{
    FrameAdmission, IngressPayload, ScribeError, ScribeIngressFrame, StampedAttribution,
};
use crate::resources::scribe_memory::MemoryCategory;
use crate::scribe::material_plan::{MaterialPlan, ScribeIngressPlanner};
use crate::scribe::preprocess::{
    AdmittedAppend, AdmittedRows, NativeAdmittedRows, PreparedAppend, prepare_append,
};
use crate::scribe::profile::WriteProfile;

use std::sync::Arc;
use std::time::Instant;

use vala_sql::ValaPostgres;

use iceberg::spec::Schema;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PLATFORM_AUDIT_PRINCIPAL;
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::TableVersion;

/// Validates that one decoded request fits the persistence bucket that must own it.
///
/// The bound covers decoded Arrow ownership plus the measured transport frame.
/// Checked addition makes an unrepresentable request fail as oversized before
/// reservation growth, preprocessing, shard dispatch, or WAL work.
///
/// # Errors
///
/// Returns [`ScribeError::DecodedPayloadTooLarge`] when the combined byte count
/// overflows `usize` or exceeds `limit`.
fn validate_decoded_request_size(
    decoded_arrow_bytes: usize,
    wire_bytes: usize,
    limit: usize,
) -> Result<usize, ScribeError> {
    let bytes =
        decoded_arrow_bytes
            .checked_add(wire_bytes)
            .ok_or(ScribeError::DecodedPayloadTooLarge {
                bytes: usize::MAX,
                limit,
            })?;
    if bytes > limit {
        return Err(ScribeError::DecodedPayloadTooLarge { bytes, limit });
    }
    Ok(bytes)
}

/// Validates authenticated identity and the raw transport ceiling.
///
/// The system owner is admitted only for the server's internal writer: the
/// platform audit principal writing a system-owned table, the retained audit
/// log or the server's diagnostic spans.
/// Row-carried attribution is admitted only from the server-internal writer's
/// reserved transport principal, which no token can name, so a client frame
/// always stamps the one pair its token verified.
///
/// # Errors
///
/// Returns [`ScribeError::InvalidFrame`] for tenant mismatch, any other
/// system-owner frame, and [`ScribeError::PayloadTooLarge`] above the fixed request ceiling.
fn validate_logical_transport_frame(
    frame: &ScribeIngressFrame,
    request_limit_bytes: usize,
) -> Result<(), ScribeError> {
    let system_publication =
        frame.principal.id == PLATFORM_AUDIT_PRINCIPAL && frame.table.system_owned();
    if frame.authenticated_tenant != frame.principal.tenant_id
        || (frame.authenticated_tenant == wyrd_spec::DataTenantId::SYSTEM_OWNER
            && !system_publication)
    {
        return Err(ScribeError::InvalidFrame);
    }
    if frame.measured_wire_bytes > request_limit_bytes {
        return Err(ScribeError::PayloadTooLarge {
            bytes: frame.measured_wire_bytes,
            limit: request_limit_bytes,
        });
    }
    Ok(())
}

/// Takes the transport-decode owner a canonical payload may already hold.
///
/// Gate materializes canonical batches inside the capacity it reserved before
/// decoding, so that child moves here and is grown into Scribe's one complete
/// root. Native IPC, and canonical batches from engine-internal producers, have
/// no such reservation and acquire their root through ordinary admission.
fn take_transport_decode_owner(
    payload: &mut IngressPayload,
) -> Option<crate::contracts::OtlpDecodeOwner> {
    match payload {
        IngressPayload::Canonical(canonical) => canonical.owner.take(),
        IngressPayload::ArrowIpc(_) => None,
    }
}

/// Move-only context required to form one admitted row source.
struct AdmittedRowContext {
    /// The frame's data tenant, whose CPU lane service the decode counts as.
    tenant: wyrd_spec::DataTenantId,
    /// Source of the trusted subject/actor pair moved into the retained
    /// source.
    attribution: StampedAttribution,
    /// Verified workload Service release a frame-attributed write stamps.
    workload: Option<wyrd_spec::ids::CardUid>,
    /// Card UIDs every row's `subject_card_uid` is authorized against.
    card_scope: Option<Vec<wyrd_spec::ids::CardUid>>,
    /// Accepted context the shared Service, environment, and subject
    /// dimensions are stamped from; `None` keeps each row's own values.
    dimensions: Option<crate::tables::FrameDimensions>,
    /// Caller-supplied fingerprint required of the projected source schema;
    /// `None` leaves the selected definition's conformance as the only
    /// schema authority.
    expected_schema_fingerprint: Option<crate::schema::fingerprint::SchemaFingerprint>,
    /// Stable request identity moved into managed-column stamping.
    request_id: wyrd_spec::request_id::RequestId,
    /// Stable logical batch identity.
    batch_id: uuid::Uuid,
    /// One authoritative receipt time shared by planning and projection.
    receipt_micros: i64,
    /// Fixed material ceiling admitted for the current slice.
    material_limit: usize,
    /// Server-owned built-in whose declared physical contract the decode must
    /// preserve.
    ///
    /// `None` for a dynamic table.
    definition: Option<&'static crate::tables::BuiltinTableDefinition>,
    /// Registered Iceberg schema whose field ids every stamped batch carries.
    ///
    /// `None` only for the embedded engine seam, which has no catalog owner
    /// and writes objects that no registered table promotes.
    registered_schema: Option<Arc<Schema>>,
}

/// The registered contract Scribe resolves for one logical frame before it
/// plans any material.
///
/// Both halves come from the same control row: the schema the caller must
/// match, and the canonical layout that fixes how the rows are partitioned.
struct LogicalFrameContract {
    /// Caller-supplied fingerprint required of the caller-owned source
    /// schema; `None` leaves the selected definition's conformance as the
    /// only schema authority.
    expected_schema_fingerprint: Option<crate::schema::fingerprint::SchemaFingerprint>,
    /// Registered time axis every slice of this frame is bucketed by.
    partition_scheme: crate::catalog::PartitionScheme,
    /// Registered Iceberg schema whose field ids every stamped batch carries.
    ///
    /// `None` only for the embedded engine seam, which has no catalog owner
    /// and writes objects that no registered table promotes.
    registered_schema: Option<Arc<Schema>>,
    /// The table's current version when the frame named an older retained
    /// one: the frame is prepared under its own version but may only be
    /// acknowledged as an accepted retry, and is otherwise refused naming
    /// this version.
    retry_only: Option<TableVersion>,
}

/// Root admission state established before any scalable materialization.
struct RootAdmission {
    /// Caller-supplied fingerprint required of the caller-owned source
    /// schema; `None` leaves the selected definition's conformance as the
    /// only schema authority.
    expected_schema_fingerprint: Option<crate::schema::fingerprint::SchemaFingerprint>,
    /// Registered time axis applied to every prepared slice.
    partition_scheme: crate::catalog::PartitionScheme,
    /// Registered Iceberg schema whose field ids every stamped batch carries.
    ///
    /// `None` only for the embedded engine seam, which has no catalog owner
    /// and writes objects that no registered table promotes.
    registered_schema: Option<Arc<Schema>>,
    /// Current version a stale frame may only be acknowledged as a retry
    /// against; see [`LogicalFrameContract::retry_only`].
    retry_only: Option<TableVersion>,
    /// One authoritative receipt time shared by planning and projection.
    receipt_micros: i64,
    /// Complete immutable source-derived material plan.
    material_plan: MaterialPlan,
    /// Sole root lease retained through detached persistence work.
    memory: crate::resources::ScribeMemoryLease,
    /// Tenant-qualified physical binding constructed after root admission.
    binding: crate::catalog::TenantTableBinding,
    /// Pod-global item reservation transferred to the shard owner.
    reservation: crate::scribe::admission::InflightFrameReservation,
}

impl ScribeImpl {
    /// Resolves one authenticated logical frame under the Scribe catalog owner.
    ///
    /// The catalog owner is authoritative for both halves of the contract: the
    /// selected table version's native schema is the schema authority every
    /// batch conforms to, a caller-supplied fingerprint is additionally
    /// required when present, and the time axis always comes from the
    /// registered canonical layout so no ingest path can invent one. The embedded engine seam has no catalog owner: it takes
    /// a built-in table's axis from the built-in layout, falls back to hourly
    /// `wyrd_ingested_at` for any other table, and must supply its own
    /// fingerprint.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when no logical-ingress catalog exists and the
    /// frame carries no fingerprint, [`ScribeError::TableNotFound`] when the
    /// table — built-in or caller — is not registered for the tenant,
    /// [`BifrostError::TableVersionConflict`] when the frame names a version
    /// other than the table's current one, and the
    /// mapped catalog failure when the lookup fails or the registered layout is
    /// undecodable.
    async fn resolve_logical_frame(
        &self,
        frame: &ScribeIngressFrame,
    ) -> Result<LogicalFrameContract, ScribeError> {
        let builtin = Self::builtin_definition(&frame.table);
        let Some(catalog) = self.catalog.as_ref() else {
            let expected_schema_fingerprint = Some(frame.expected_schema_fingerprint.ok_or_else(
                || ScribeError::Internal {
                    detail: "Scribe logical ingress requires its catalog owner".to_owned(),
                },
            )?);
            return Ok(LogicalFrameContract {
                expected_schema_fingerprint,
                partition_scheme: builtin.map_or_else(
                    || {
                        Ok(crate::catalog::PartitionScheme::time_only(
                            crate::catalog::TimeAxis::new(
                                wyrd_spec::vala::WYRD_INGESTED_AT,
                                crate::catalog::TimeGranularity::Hour,
                            ),
                        ))
                    },
                    |definition| {
                        scheme_of(
                            &(definition.physical_layout)(),
                            crate::catalog::layout::BIFROST_PARTITION_SPEC_ID,
                        )
                    },
                )?,
                registered_schema: None,
                retry_only: None,
            });
        };
        let mut current = catalog
            .current_definition(&frame.table, frame.authenticated_tenant)
            .await
            .map_err(scribe_catalog_error)?;
        if frame
            .table_version
            .is_some_and(|version| version > current.table_version)
        {
            // Another node committed an edit this node has not heard of yet;
            // the writer described it, so reload once rather than refuse.
            catalog.evict_current_definition(&frame.table, frame.authenticated_tenant);
            current = catalog
                .current_definition(&frame.table, frame.authenticated_tenant)
                .await
                .map_err(scribe_catalog_error)?;
        }
        let (definition, retry_only) = match frame.table_version {
            Some(version) if version != current.table_version => {
                let conflict = || table_version_conflict(&frame.table, current.table_version);
                if version > current.table_version {
                    return Err(conflict());
                }
                let binding = crate::catalog::TenantTableBinding::resolve((
                    frame.authenticated_tenant,
                    frame.table.clone(),
                ))
                .map_err(|_| ScribeError::InvalidFrame)?;
                let retained = catalog
                    .retained_definition(&binding, version)
                    .await
                    .map_err(|error| match error {
                        crate::catalog::BifrostCatalogError::MetadataMismatch(_) => conflict(),
                        error => scribe_catalog_error(error),
                    })?;
                (retained, Some(current.table_version))
            }
            _ => (current, None),
        };
        Ok(LogicalFrameContract {
            expected_schema_fingerprint: frame.expected_schema_fingerprint,
            partition_scheme: definition.partition_scheme.clone(),
            registered_schema: Some(Arc::clone(&definition.schema)),
            retry_only,
        })
    }

    /// Resolves the registered UID Gate authorizes one record write against.
    ///
    /// Built-ins are provisioned eagerly with their tenant, so a missing
    /// registration — built-in or caller — is refused rather than created.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when Scribe has no catalog owner,
    /// [`ScribeError::TableNotFound`] for an unregistered table, and the
    /// mapped catalog failure otherwise.
    pub(super) async fn resolve_write_table_uid(
        &self,
        tenant: wyrd_spec::ids::DataTenantId,
        table: &crate::catalog::TableRef,
    ) -> Result<crate::catalog::TableUid, ScribeError> {
        let catalog = self.catalog.as_ref().ok_or_else(|| ScribeError::Internal {
            detail: "Scribe write authorization requires its catalog owner".to_owned(),
        })?;
        catalog
            .table_uid(table, tenant)
            .await
            .map_err(scribe_catalog_error)
    }

    /// Computes one immutable material plan before root admission or binding.
    ///
    /// # Errors
    ///
    /// Returns stable invalid, row, or material refusals when the borrowed
    /// native or typed OTLP payload cannot satisfy the closed V1 limits.
    fn plan_transport_payload(
        &self,
        frame: &ScribeIngressFrame,
    ) -> Result<MaterialPlan, ScribeError> {
        let planner = ScribeIngressPlanner::new(self.ingest_limits);
        let plan = match &frame.payload {
            IngressPayload::ArrowIpc(bytes) => planner.plan_native(bytes)?,
            IngressPayload::Canonical(canonical) => {
                let plan = planner.plan_canonical(&canonical.batches, frame.measured_wire_bytes)?;
                validate_decoded_request_size(
                    plan.current_material_bytes,
                    plan.request_len,
                    self.decoded_request_limit(),
                )?;
                plan
            }
        };
        Ok(plan)
    }

    /// Constructs and tenant-validates the physical binding after root admission.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::InvalidFrame`] when logical identity cannot form
    /// the canonical tenant-qualified binding or its tenant tripwire fails.
    fn construct_physical_binding(
        facts: crate::catalog::PhysicalBindingFacts<'_>,
        principal_tenant: wyrd_spec::DataTenantId,
    ) -> Result<crate::catalog::TenantTableBinding, ScribeError> {
        let binding = crate::catalog::TenantTableBinding::from_facts(facts)
            .map_err(|_| ScribeError::InvalidFrame)?;
        binding
            .validate_authenticated_tenant(principal_tenant)
            .map_err(|_| ScribeError::InvalidFrame)?;
        Ok(binding)
    }

    /// Converts one move-only transport payload into its retained row source.
    ///
    /// Native Arrow retains its preflight descriptors and decodes one source at
    /// a time on the persistence lane. Canonical batches are already
    /// materialized, so they are validated and stamped on the bounded ingress
    /// CPU lane before admission completes.
    ///
    /// # Errors
    ///
    /// Returns the bounded ingress decode or material-ceiling error for the
    /// selected payload.
    async fn prepare_admitted_rows(
        &self,
        payload: IngressPayload,
        context: AdmittedRowContext,
    ) -> Result<AdmittedRows, ScribeError> {
        let AdmittedRowContext {
            tenant,
            attribution,
            workload,
            card_scope,
            dimensions,
            expected_schema_fingerprint,
            request_id,
            batch_id,
            receipt_micros,
            material_limit,
            definition,
            registered_schema,
        } = context;
        match payload {
            IngressPayload::ArrowIpc(bytes) => {
                Ok(AdmittedRows::Native(Box::new(NativeAdmittedRows {
                    bytes,
                    attribution,
                    workload,
                    card_scope,
                    dimensions,
                    expected_schema_fingerprint,
                    request_id,
                    batch_id,
                    receipt_micros,
                    definition,
                    registered_schema,
                    conform: Arc::clone(self.ingress_cpu.conform_plans()),
                    expanded_limit_bytes: self.ingest_limits.expanded_bytes(),
                })))
            }
            IngressPayload::Canonical(canonical) => {
                let rows = self
                    .ingress_cpu
                    .decode(
                        Some(tenant),
                        IngressPayload::Canonical(canonical),
                        crate::scribe::execution_lanes::IngressDecodeInputs {
                            attribution,
                            workload,
                            card_scope,
                            dimensions,
                            expected_schema_fingerprint,
                            request_id,
                            receipt_micros,
                            definition,
                            registered_schema,
                        },
                    )
                    .await?;
                let decoded_request_bytes = rows.get_array_memory_size();
                if decoded_request_bytes > material_limit {
                    return Err(ScribeError::DecodedPayloadTooLarge {
                        bytes: decoded_request_bytes,
                        limit: material_limit,
                    });
                }
                Ok(AdmittedRows::Projected(rows))
            }
        }
    }

    /// Validates, plans, and charges the bytes one logical frame already holds.
    ///
    /// A transport-decode owner is transferred when present; otherwise Scribe
    /// opens an empty lease on the shared root. The lease is then sized to the
    /// materialized Arrow the payload holds now. Future decode, WAL, and
    /// persistence output is charged only when it is materialized. Physical
    /// binding and shard attachment happen after the charge is admitted.
    ///
    /// # Errors
    ///
    /// Returns the stable transport, catalog, material, memory, admission, or
    /// shard-attachment refusal before row materialization begins.
    async fn admit_transport_frame(
        &self,
        frame: &mut ScribeIngressFrame,
    ) -> Result<RootAdmission, ScribeError> {
        validate_logical_transport_frame(frame, self.ingest_limits.otlp.request_bytes)?;
        let decode_owner = take_transport_decode_owner(&mut frame.payload);
        let LogicalFrameContract {
            expected_schema_fingerprint,
            partition_scheme,
            registered_schema,
            retry_only,
        } = self.resolve_logical_frame(frame).await?;
        let receipt_micros = self.admission_instant(frame.principal.tenant_id).await?;
        let binding_facts =
            crate::catalog::TenantTableBinding::facts(&frame.authenticated_tenant, &frame.table)
                .map_err(|_| ScribeError::InvalidFrame)?;
        let material_plan = self.plan_transport_payload(frame)?;
        let held_bytes = material_plan.held_material_bytes;
        let mut memory = match decode_owner {
            Some(owner) => owner.complete(),
            None => self.memory.try_reserve_ingress(MemoryCategory::Raw, 0)?,
        };
        self.resize_after_pressure_seal(&mut memory, held_bytes, &frame.table.name)?;
        let binding = Self::construct_physical_binding(binding_facts, frame.principal.tenant_id)?;
        let shard = self
            .shards
            .lane_for(frame.principal.tenant_id, &binding.table_ref);
        self.refuse_at_memtable_budget(&binding.table_ref)?;
        let reservation = self.admission.try_reserve(binding.table_ref.fqn())?;
        memory.attach_shard(shard)?;
        #[cfg(any(test, feature = "test-support"))]
        self.pause_admitted_ingest_for_test(&binding.table_ref.fqn())
            .await;
        Ok(RootAdmission {
            expected_schema_fingerprint,
            partition_scheme,
            registered_schema,
            retry_only,
            receipt_micros,
            material_plan,
            memory,
            binding,
            reservation,
        })
    }

    /// Reads the one ingestion instant a transport frame is admitted under.
    ///
    /// The instant comes from [`AdmissionClock`], is read once per batch,
    /// stamped on every row as `wyrd_ingested_at`, and stored on the
    /// batch-commit fence. A test-support owner adds the offset installed by
    /// `shift_receipt_clock_for_test`.
    ///
    /// # Errors
    ///
    /// Returns the clock's `PostgreSQL` or system-clock error.
    async fn admission_instant(&self, tenant: DataTenantId) -> Result<i64, ScribeError> {
        let micros = self.admission_clock.now_micros(tenant).await?;
        #[cfg(any(test, feature = "test-support"))]
        let micros = micros.saturating_add(
            self.receipt_offset_micros_for_test
                .load(std::sync::atomic::Ordering::Acquire),
        );
        Ok(micros)
    }

    /// Transfers an admitted memory lease through decode into prepared ownership.
    ///
    /// # Errors
    ///
    /// Returns the resource owner's typed category-transition failure.
    fn mark_memory_prepared(
        memory: &mut crate::resources::ScribeMemoryLease,
    ) -> Result<(), ScribeError> {
        memory.transfer_category(MemoryCategory::Decode)?;
        memory.transfer_category(MemoryCategory::Prepared)
    }

    /// Resolve the server-owned built-in one logical table names, when it is one.
    ///
    /// Every built-in resolves here, not only the canonical signal tables: the
    /// definition is what carries the table's declared correlation policy and
    /// past-event-time exemption, and a table that appends no correlation
    /// envelope must be stamped as such or its physical object would carry
    /// columns its registered schema does not. Every built-in's value validator
    /// runs from it, and the narrower canonical contract — the ledger order and
    /// the canonical physical fingerprint — is keyed off `canonical_fields` at
    /// its own sites. A dynamic table resolves to
    /// `None` and keeps the default envelope.
    fn builtin_definition(
        table: &crate::catalog::TableRef,
    ) -> Option<&'static crate::tables::BuiltinTableDefinition> {
        crate::tables::builtin_table(
            table
                .namespace
                .as_str()
                .strip_prefix("bifrost.")
                .unwrap_or_default(),
            &table.name,
        )
    }

    /// Preprocess one admitted append on the ingress CPU lane.
    ///
    /// Preprocessing is pre-ACK request work, so it shares the decode lane
    /// rather than the persistence lane, where a long staging encode or claim
    /// merge would hold every write behind it.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the ingress queue is saturated
    /// and any preprocessing error from [`prepare_append`].
    async fn preprocess(&self, admitted: AdmittedAppend) -> Result<PreparedAppend, ScribeError> {
        let tenant = admitted.tenant;
        let encoders = Arc::clone(self.ingress_cpu.encoders());
        self.ingress_cpu
            .run(Some(tenant), move || prepare_append(admitted, &encoders))
            .await
    }

    /// Prepares one request and dispatches its owned packet to its fixed shard.
    ///
    /// The global item reservation is acquired before decoding and remains
    /// attached to the `AdmittedAppend`. The request's [`WriteProfile`] times
    /// admission, decode, and preprocessing here, travels with the append to
    /// its shard, and is emitted once this waiter and the shard both drop it. The ingress CPU lane bounds decoding,
    /// while the bounded shard mailbox controls retained work.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when tenant validation, request bounds, memory or
    /// admission reservation, decoding, preparation, dispatch, or durable ACK
    /// completion fails.
    ///
    /// # Cancellation
    ///
    /// Cancellation before dispatch releases local reservations. Cancellation
    /// after dispatch may leave the accepted append in the shard queue; the
    /// shard owns its eventual completion and retry semantics.
    pub(super) async fn prepare_and_dispatch(
        &self,
        mut frame: ScribeIngressFrame,
    ) -> Result<FrameAdmission, ScribeError> {
        if frame.table_version.is_none() {
            frame.table_version = self.shards.committed_version(
                frame.principal.tenant_id,
                frame.batch_id,
                &frame.table.fqn(),
            );
        }
        let mut retained = frame.table_version.is_none().then(|| RetainedSource {
            frame: unclaimed_retry(&frame),
            memory: None,
        });
        let table = frame.table.clone();
        let dispatched = self
            .prepare_and_dispatch_under(frame, false, retained.as_mut())
            .await?;
        // The retained input is either answered now or prepared again under
        // its own admission charge, so its held charge ends here.
        let retry = retained.map(RetainedSource::into_frame);
        match dispatched {
            Dispatched::Admitted(admission) => Ok(admission),
            Dispatched::Refused(refusal) => {
                let Some(mut retry) = retry else {
                    return Err(refusal);
                };
                let Some(version) = self.accepted_version(&retry).await? else {
                    return Err(refusal);
                };
                retry.table_version = Some(version);
                settle_verification(
                    self.prepare_and_dispatch_under(retry, true, None).await,
                    refusal,
                )
            }
            Dispatched::AcceptedUnder(accepted) => {
                let conflict = table_version_conflict(&table, accepted.version);
                let Some(mut retry) = retry else {
                    let _ = accepted.verdict.send(false);
                    return Err(conflict);
                };
                retry.table_version = Some(accepted.version);
                let verified = self.prepare_and_dispatch_under(retry, true, None).await;
                let _ = accepted
                    .verdict
                    .send(matches!(verified, Ok(Dispatched::Admitted(_))));
                settle_verification(verified, conflict)
            }
        }
    }

    /// The table version whose durable fence accepted `frame`'s batch id.
    ///
    /// The exceptional recovery for a request stating no version that the
    /// current definition refused: one tenant-scoped fence read, never on
    /// fresh ingest. `None` means no fence names one, and the caller keeps its
    /// refusal; so does a runtime with no control Postgres.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the tenant connection or the read fails.
    async fn accepted_version(
        &self,
        frame: &ScribeIngressFrame,
    ) -> Result<Option<TableVersion>, ScribeError> {
        let Some(postgres) = self.control_postgres.as_ref() else {
            return Ok(None);
        };
        let mut conn = postgres.tenant_conn(frame.principal.tenant_id).await?;
        let version = vala_sql::queries::scribe_batch_commits::accepted_version(
            &mut conn,
            &frame.table.fqn(),
            frame.batch_id,
        )
        .await?;
        conn.commit().await?;
        Ok(version)
    }

    /// Prepares one request under the version it claims, or the current one,
    /// and dispatches it to its fixed shard.
    ///
    /// [`Dispatched::AcceptedUnder`] reports a batch id the durable fence
    /// already spent under another version: its rows were suppressed, nothing
    /// was acknowledged, and the shard holds its tenant group for the verdict.
    /// [`Dispatched::Refused`] carries a contract refusal raised while
    /// preparing admitted rows, which an accepted batch id may still answer.
    ///
    /// With `verify`, the frame is never dispatched: it is answered only as
    /// an exact retry of the batch a fence accepted under its stated version,
    /// as a stale-version retry is. A `retained` source shared with `frame`
    /// is charged, before dispatch, for every allocation the prepared slices
    /// do not alias, and holds that charge until its owner drops it.
    ///
    /// A new `bifrost.metrics.points` batch is dispatched only after
    /// [`Self::admit_series_first`] has made its series rows durable.
    ///
    /// # Errors
    ///
    /// Returns the failures [`Self::prepare_and_dispatch`] documents, and a
    /// points batch's series admission failure.
    async fn prepare_and_dispatch_under(
        &self,
        mut frame: ScribeIngressFrame,
        verify: bool,
        retained: Option<&mut RetainedSource>,
    ) -> Result<Dispatched, ScribeError> {
        let append_started = Instant::now();
        let profile = Arc::new(WriteProfile::default());
        let admission = profile.admission.timer();
        let RootAdmission {
            expected_schema_fingerprint,
            partition_scheme,
            registered_schema,
            retry_only,
            receipt_micros,
            material_plan,
            mut memory,
            binding,
            reservation,
        } = self.admit_transport_frame(&mut frame).await?;
        let retry_only = retry_only.or(frame.table_version.filter(|_| verify));
        admission.done();
        let decode = profile.decode.timer();
        let tenant = frame.principal.tenant_id;
        let builtin_definition = Self::builtin_definition(&frame.table);
        let request_id = request_uuid(&frame.request_id)?;
        let series = super::series_index::SeriesFrame::for_points(&frame);
        let rows = match self
            .prepare_admitted_rows(
                frame.payload,
                AdmittedRowContext {
                    tenant,
                    card_scope: frame
                        .attributed_cards
                        .or_else(|| frame.principal.card_scope().map(<[_]>::to_vec)),
                    attribution: frame.attribution,
                    workload: frame.workload,
                    dimensions: frame.dimensions,
                    expected_schema_fingerprint,
                    request_id: frame.request_id,
                    batch_id: frame.batch_id,
                    receipt_micros,
                    material_limit: material_plan.current_material_bytes,
                    definition: builtin_definition,
                    registered_schema,
                },
            )
            .await
        {
            Err(error) if is_contract_refusal(&error) => return Ok(Dispatched::Refused(error)),
            rows => rows?,
        };
        Self::mark_memory_prepared(&mut memory)?;
        decode.done();

        let (durable_tx, durable_rx) = tokio::sync::oneshot::channel();
        let admitted = AdmittedAppend {
            batch_id: frame.batch_id,
            request_id,
            ingested_at_micros: receipt_micros,
            rows,
            measured_wire_bytes: frame.measured_wire_bytes,
            reservation,
            memory,
            tenant,
            table: binding.table_ref,
            partition_scheme,
            queued_at: Instant::now(),
            durable_ack: Some(durable_tx),
            profile: Arc::clone(&profile),
        };
        let preprocess = profile.preprocess.timer();
        let mut prepared = match self.preprocess(admitted).await {
            Err(error) if is_contract_refusal(&error) => return Ok(Dispatched::Refused(error)),
            prepared => prepared?,
        };
        let duplicate_rows = self
            .duplicate_or_charge(&mut prepared, retry_only, retained)
            .await?;
        preprocess.done();
        if let Some(rows) = duplicate_rows {
            // An honest retry of a fenced, visible batch: answer it now. The
            // append and its reservations drop here, and nothing is rewritten.
            drop(prepared);
            return Ok(answer_retry(
                frame.batch_id,
                rows,
                receipt_micros,
                append_started,
            ));
        }
        if let Some(series) = series {
            self.admit_series_first(series, &prepared).await?;
        }
        let metered_bytes = prepared.metered_bytes;
        let completion = self.send_and_await_durable(prepared, durable_rx).await?;
        self.record_ingress_usage(tenant, receipt_micros, metered_bytes, &completion);
        Ok(answer_durable(
            completion,
            frame.batch_id,
            receipt_micros,
            append_started,
            &profile,
        ))
    }

    /// Notifies the installed ingress observer for a newly committed non-empty
    /// batch.
    fn record_ingress_usage(
        &self,
        tenant: DataTenantId,
        receipt_micros: i64,
        metered_bytes: u64,
        completion: &super::preprocess::DurableCompletion,
    ) {
        if completion.accepted_under.is_none()
            && completion.first_commit
            && metered_bytes > 0
            && let Some(observer) = self.ingress_observer.get()
        {
            observer.record(tenant, receipt_micros, metered_bytes);
        }
    }

    /// Queues `prepared` on its shard and waits for its durable completion:
    /// the WAL fsync and the batch fence commit.
    ///
    /// # Errors
    ///
    /// Returns the shard queue's refusal, recorded as a `queue` rejection, the
    /// shard's durable failure, and an internal error when the shard owner
    /// drops the completion.
    async fn send_and_await_durable(
        &self,
        prepared: PreparedAppend,
        durable_rx: tokio::sync::oneshot::Receiver<
            Result<super::preprocess::DurableCompletion, ScribeError>,
        >,
    ) -> Result<super::preprocess::DurableCompletion, ScribeError> {
        self.shards
            .try_send(prepared)
            .inspect_err(|_| super::record_scribe_rejection("queue"))?;
        durable_rx.await.map_err(|_| ScribeError::Internal {
            detail: "shard owner dropped durable batch completion".to_owned(),
        })?
    }

    /// Returns the rows of `prepared` when it is a retry of an accepted batch,
    /// or charges a new batch's prepared bytes and returns `None`.
    ///
    /// A batch the committed index holds is a duplicate. A `retry_only` batch
    /// the index no longer holds is answered from its durable fence, or
    /// refused as a table-version conflict. A new batch is charged before
    /// dispatch, with a `retained` source charged for every allocation the
    /// prepared slices do not alias.
    ///
    /// # Errors
    ///
    /// Returns the table-version conflict of an unaccepted `retry_only` batch,
    /// a failed fence read, and a failed memory charge.
    async fn duplicate_or_charge(
        &self,
        prepared: &mut PreparedAppend,
        retry_only: Option<TableVersion>,
        retained: Option<&mut RetainedSource>,
    ) -> Result<Option<u64>, ScribeError> {
        let mut duplicate_rows = self.shards.committed_duplicate_rows(prepared);
        if let (None, Some(current)) = (duplicate_rows, retry_only) {
            duplicate_rows = Some(
                self.accepted_retry_rows(prepared)
                    .await?
                    .ok_or_else(|| table_version_conflict(&prepared.table, current))?,
            );
        }
        if duplicate_rows.is_none() {
            match retained {
                Some(retained) => {
                    let bytes = retained.unshared_bytes(prepared);
                    retained.memory = self.charge_prepared(prepared, bytes)?;
                }
                None => {
                    self.charge_prepared(prepared, 0)?;
                }
            }
        }
        Ok(duplicate_rows)
    }

    /// Rows of `append` when its durable fence accepted exactly this batch
    /// under the table version it was prepared at.
    ///
    /// The exceptional recovery for a retry that may not be admitted as a new
    /// batch and that the committed index no longer holds: one
    /// tenant-scoped fence read, never on fresh ingest. `None` means no fence
    /// accepted this version and logical identity, and the caller keeps its
    /// refusal; so does a runtime with no control Postgres.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the tenant connection or the read fails.
    async fn accepted_retry_rows(
        &self,
        append: &PreparedAppend,
    ) -> Result<Option<u64>, ScribeError> {
        let Some(postgres) = self.control_postgres.as_ref() else {
            return Ok(None);
        };
        let (Some((slice_set_digest, slice_count, rows)), Some(table_version)) =
            (append.logical_identity(), append.table_version())
        else {
            return Ok(None);
        };
        let Ok(slice_count) = i32::try_from(slice_count) else {
            return Ok(None);
        };
        let mut conn = postgres.tenant_conn(append.tenant).await?;
        let accepted = vala_sql::queries::scribe_batch_commits::is_accepted(
            &mut conn,
            &vala_sql::queries::scribe_batch_commits::AcceptedScribeBatch {
                logical_table_fqn: append.table.fqn(),
                batch_id: append.batch_id,
                table_version,
                slice_set_digest,
                slice_count,
            },
        )
        .await?;
        conn.commit().await?;
        Ok(accepted.then_some(rows))
    }

    /// Charges the bytes one prepared append actually holds before WAL/ACK,
    /// plus `retained_bytes` a retained recovery source keeps alive beside it.
    ///
    /// Preprocessing materialized the memtable slices and their WAL records;
    /// the admitted lease grows or shrinks to cover that set and the retained
    /// source together before either charge moves, then the source's share is
    /// split into its own decode-category owner. A refusal drops the append
    /// and its owners before any WAL or ACK.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the shared cap cannot cover the
    /// charged bytes after one pressure seal, and an internal error when the
    /// prepared append lost its lease, the sum overflows, or root accounting is
    /// poisoned.
    fn charge_prepared(
        &self,
        prepared: &mut PreparedAppend,
        retained_bytes: usize,
    ) -> Result<Option<crate::resources::ScribeMemoryLease>, ScribeError> {
        let overflow = || ScribeError::Internal {
            detail: "prepared and retained bytes overflow".to_owned(),
        };
        let bytes = prepared
            .prepared_bytes
            .checked_add(retained_bytes)
            .ok_or_else(overflow)?;
        let table = prepared.table.name.clone();
        let memory = prepared
            .memory
            .as_mut()
            .ok_or_else(|| ScribeError::Internal {
                detail: "prepared append lost its memory lease".to_owned(),
            })?;
        self.resize_after_pressure_seal(memory, bytes, &table)?;
        if retained_bytes == 0 {
            return Ok(None);
        }
        let mut source = memory
            .split(retained_bytes)
            .map_err(|error| ScribeError::Internal {
                detail: format!("retained source split failed: {error}"),
            })?;
        source.transfer_category(MemoryCategory::Decode)?;
        Ok(Some(source))
    }

    /// Returns the decoded-request ceiling for the current production or test owner.
    #[must_use]
    fn decoded_request_limit(&self) -> usize {
        #[cfg(any(test, feature = "test-support"))]
        {
            let override_bytes = self
                .decoded_request_limit_for_test
                .load(std::sync::atomic::Ordering::Acquire);
            if override_bytes != 0 {
                return override_bytes;
            }
        }
        self.memory.ingress_limit_bytes()
    }

    /// Moves the receipt instant of every later transport frame `ahead`.
    ///
    /// Lets a bounded journey replay an already-committed batch on a later
    /// receipt day without waiting for one. Frames already admitted keep their
    /// receipt; the shift replaces, rather than accumulates, any earlier one.
    ///
    /// # Panics
    ///
    /// Panics when `ahead` does not fit in signed microseconds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn shift_receipt_clock_for_test(&self, ahead: std::time::Duration) {
        let micros = i64::try_from(ahead.as_micros()).expect("receipt shift fits i64 micros");
        self.receipt_offset_micros_for_test
            .store(micros, std::sync::atomic::Ordering::Release);
    }

    /// Shifts Scribe's stamped `wyrd_ingested_at` clock backward by `behind`
    /// for boundary-crossing watermark tests.
    ///
    /// # Panics
    ///
    /// Panics when `behind` does not fit in signed microseconds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn shift_receipt_clock_back_for_test(&self, behind: std::time::Duration) {
        let micros = i64::try_from(behind.as_micros()).expect("receipt shift fits i64 micros");
        self.receipt_offset_micros_for_test
            .store(-micros, std::sync::atomic::Ordering::Release);
    }

    /// Overrides the decoded-request ceiling for one bounded test owner.
    ///
    /// Production construction always leaves the atomic at zero and therefore
    /// uses the active-bucket target. The override affects subsequent requests
    /// only and does not mutate reservations already in flight.
    ///
    /// # Panics
    ///
    /// Panics when `bytes` is zero because zero is reserved to select the
    /// production ceiling.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_decoded_request_limit_for_test(&self, bytes: usize) {
        assert!(bytes != 0, "decoded request test limit must be nonzero");
        self.decoded_request_limit_for_test
            .store(bytes, std::sync::atomic::Ordering::Release);
    }

    /// Resizes one ingress lease, retrying once after a coordinated pressure seal.
    ///
    /// This is the admission-side realization of the D83 flush-first contract:
    /// when the shared root refuses the resize, request a shard-count-invariant
    /// pressure seal toward the low-water mark
    /// ([`ScribeImpl::request_pressure_seal`]), then retry
    /// exactly once. A process memory ledger with no room for the growth is held
    /// by other capabilities a Scribe seal cannot relieve, so it returns
    /// `IngestBusy` without a retry.
    /// A retry that still fails records the rejection labelled by the ceiling
    /// that tripped (D84, via [`super::record_scribe_ceiling_rejection`]) and
    /// returns `IngestBusy`, deferring to D71 client backoff. There is no
    /// busy-wait: freezing and persistence proceed asynchronously between the
    /// seal request and retry. A refused resize leaves the lease unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the process ledger is exhausted or
    /// when the single post-seal retry still cannot fit under the shared cap,
    /// and an internal error when root accounting is poisoned.
    pub(super) fn resize_after_pressure_seal(
        &self,
        lease: &mut crate::resources::ScribeMemoryLease,
        bytes: usize,
        table: &str,
    ) -> Result<(), ScribeError> {
        if lease.resize_ingress(bytes).is_ok() {
            return Ok(());
        }
        if self
            .memory
            .process_memory_exhausted(bytes.saturating_sub(lease.bytes()))
        {
            super::record_scribe_ceiling_rejection(
                crate::scribe::memory::ScribeRejectionCeiling::ProcessMemory,
            );
            return Err(ScribeError::IngestBusy {
                table: table.to_owned(),
            });
        }
        self.request_pressure_seal();
        match lease.resize_ingress(bytes) {
            Ok(()) => Ok(()),
            Err(ScribeError::IngestBusy { .. }) => {
                let growth = bytes.saturating_sub(lease.bytes());
                super::record_scribe_ceiling_rejection(
                    if self.memory.ingress_sublimit_exceeded(growth) {
                        crate::scribe::memory::ScribeRejectionCeiling::IngressSublimit
                    } else {
                        crate::scribe::memory::ScribeRejectionCeiling::BifrostParent
                    },
                );
                Err(ScribeError::IngestBusy {
                    table: table.to_owned(),
                })
            }
            Err(error) => Err(error),
        }
    }

    /// Requests a pressure seal past 7/8 of the pod memtable budget, and
    /// refuses the write into `table` once writable keys and frozen keys
    /// awaiting staging or upload hold all of it.
    ///
    /// The seal is fire-and-forget, so a refused caller retries after
    /// persistence releases frozen bytes. Both categories are Scribe's own,
    /// so freezing and persistence always relieve them.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] naming `table` when held memtable
    /// bytes have reached the memtable budget.
    fn refuse_at_memtable_budget(
        &self,
        table: &crate::catalog::TableRef,
    ) -> Result<(), ScribeError> {
        let writable = self
            .memory
            .category_bytes(MemoryCategory::Active)
            .saturating_add(self.memory.category_bytes(MemoryCategory::Immutable));
        if self
            .geometry
            .memtable_pressure_release_bytes(writable)
            .is_none()
        {
            return Ok(());
        }
        self.request_pressure_seal();
        if !self.geometry.memtable_budget_full(writable) {
            return Ok(());
        }
        super::record_scribe_rejection("memtable_budget");
        Err(ScribeError::IngestBusy { table: table.fqn() })
    }

    /// Pause one admitted write into `table` at the deterministic
    /// test-support barrier, when the armed barrier names no table or names
    /// `table`. A one-shot barrier is consumed by this write; a held one stays
    /// armed for the next.
    #[cfg(any(test, feature = "test-support"))]
    async fn pause_admitted_ingest_for_test(&self, table: &str) {
        if let Some(stall) = self.ingest_stall.lock().ok().and_then(|mut current| {
            let armed = current
                .as_ref()
                .filter(|stall| stall.table.as_deref().is_none_or(|only| only == table))?;
            if armed.held {
                Some(Arc::clone(armed))
            } else {
                current.take()
            }
        }) {
            stall.enter();
            let _completion = super::IngestStallCompletion(&stall);
            stall.wait_released().await;
        }
    }
}

/// Builds the partition scheme new admission writes `layout` under `spec_id`.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the layout's partition declaration
/// does not form a scheme, which a catalog-resolved layout never does.
fn scheme_of(
    layout: &wyrd_spec::vala::api::PhysicalLayoutWire,
    spec_id: i32,
) -> Result<crate::catalog::PartitionScheme, ScribeError> {
    crate::catalog::PartitionScheme::of_wire(layout, spec_id).map_err(|error| {
        ScribeError::Internal {
            detail: format!("registered partition layout is invalid: {error}"),
        }
    })
}

/// Outcome of one preparation and dispatch under one table version.
enum Dispatched {
    /// The batch is durable and acknowledged.
    Admitted(FrameAdmission),
    /// The durable fence spent this batch id under another table version,
    /// and the shard waits on the verdict.
    AcceptedUnder(crate::scribe::preprocess::AcceptedUnder),
    /// Preparing the admitted rows raised this contract refusal.
    Refused(ScribeError),
}

/// Whether `error` refuses the rows under the selected definition, rather
/// than the caller's identity, permission, size, or a resource.
///
/// Only such a refusal of a request stating no version may be answered by
/// the definition that accepted its batch id; the retry still runs every
/// admission check.
fn is_contract_refusal(error: &ScribeError) -> bool {
    matches!(
        error,
        ScribeError::InvalidFrame
            | ScribeError::ContractViolation(_)
            | ScribeError::FingerprintMismatch { .. }
    )
}

/// Answers a verification retry: its acknowledgement when it proved the
/// accepted batch, otherwise `refusal`, unless the retry itself failed for
/// a reason other than the rows' contract.
///
/// # Errors
///
/// Returns `refusal` when the retry is not that batch, and the retry's own
/// error when it could not be compared.
fn settle_verification(
    verified: Result<Dispatched, ScribeError>,
    refusal: ScribeError,
) -> Result<FrameAdmission, ScribeError> {
    match verified {
        Ok(Dispatched::Admitted(admission)) => Ok(admission),
        Err(error) if !is_contract_refusal(&error) => Err(error),
        Ok(_) | Err(_) => Err(refusal),
    }
}

/// The input of a request stating no table version, retained so it can be
/// prepared again under the version a durable fence names.
///
/// While the first attempt waits for its durable completion, `memory`
/// charges the allocations the retained input keeps alive that the prepared
/// slices do not share. Dropping the source or taking its frame releases that
/// charge exactly once.
struct RetainedSource {
    /// Shared-buffer copy of the request.
    frame: ScribeIngressFrame,
    /// Charge for the allocations only this source keeps alive.
    memory: Option<crate::resources::ScribeMemoryLease>,
}

impl RetainedSource {
    /// Bytes this source keeps alive that `prepared`'s slices do not alias.
    fn unshared_bytes(&self, prepared: &PreparedAppend) -> usize {
        let crate::scribe::preprocess::PreparedSliceSet::Materialized(slices) = &prepared.slices;
        let shared: Vec<&arrow::record_batch::RecordBatch> =
            slices.iter().map(|slice| &slice.rows).collect();
        match &self.frame.payload {
            IngressPayload::ArrowIpc(bytes) => {
                crate::scribe::memory::unshared_ipc_bytes(bytes, &shared)
            }
            IngressPayload::Canonical(canonical) => {
                crate::scribe::memory::unshared_arrow_bytes(&canonical.batches, &shared)
            }
        }
    }

    /// Releases the held charge and returns the retained frame.
    fn into_frame(self) -> ScribeIngressFrame {
        let Self { frame, memory } = self;
        drop(memory);
        frame
    }
}

/// Copies a frame that states no table version so it can be prepared again
/// under the version a durable fence names.
///
/// Arrow IPC bytes and canonical batches are shared buffers, so this copies
/// no payload; the retry is admitted and accounted like any frame.
fn unclaimed_retry(frame: &ScribeIngressFrame) -> ScribeIngressFrame {
    ScribeIngressFrame {
        principal: frame.principal.clone(),
        attribution: frame.attribution,
        workload: frame.workload.clone(),
        authenticated_tenant: frame.authenticated_tenant,
        attributed_cards: frame.attributed_cards.clone(),
        dimensions: frame.dimensions.clone(),
        table: frame.table.clone(),
        expected_schema_fingerprint: frame.expected_schema_fingerprint,
        table_version: None,
        request_id: frame.request_id.clone(),
        batch_id: frame.batch_id,
        measured_wire_bytes: frame.measured_wire_bytes,
        payload: match &frame.payload {
            IngressPayload::ArrowIpc(bytes) => IngressPayload::ArrowIpc(bytes.clone()),
            IngressPayload::Canonical(canonical) => {
                IngressPayload::Canonical(crate::contracts::CanonicalIngress {
                    batches: canonical.batches.clone(),
                    owner: None,
                })
            }
        },
    }
}

/// Answers a dispatched append from its durable completion: a batch another
/// table version already spent is answered as accepted under that version;
/// otherwise the admission is acknowledged and its latency since
/// `append_started` recorded.
fn answer_durable(
    completion: super::preprocess::DurableCompletion,
    batch_id: uuid::Uuid,
    receipt_micros: i64,
    append_started: Instant,
    profile: &WriteProfile,
) -> Dispatched {
    if let Some(accepted) = completion.accepted_under {
        return Dispatched::AcceptedUnder(accepted);
    }
    let elapsed = append_started.elapsed();
    // A benchmark keeps this acknowledgement as the write timing alone.
    if !wyrd_benchmark::enabled() {
        metrics::histogram!("bifrost_scribe_ack_seconds").record(elapsed.as_secs_f64());
    }
    profile.record_timing(elapsed, completion.sent.elapsed());
    Dispatched::Admitted(FrameAdmission {
        batch_id,
        rows_accepted: completion.rows,
        receipt_micros,
        first_commit: completion.first_commit,
    })
}

/// Answers an honest retry of a fenced, visible batch with its accepted rows,
/// recording the acknowledgement latency since `append_started`.
fn answer_retry(
    batch_id: uuid::Uuid,
    rows: u64,
    receipt_micros: i64,
    append_started: Instant,
) -> Dispatched {
    metrics::histogram!("bifrost_scribe_ack_seconds")
        .record(append_started.elapsed().as_secs_f64());
    Dispatched::Admitted(FrameAdmission {
        batch_id,
        rows_accepted: rows,
        receipt_micros,
        first_commit: false,
    })
}

/// Parses a frame's request identity as the UUID the append carries.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the identity is not a UUID.
fn request_uuid(request_id: &wyrd_spec::request_id::RequestId) -> Result<uuid::Uuid, ScribeError> {
    uuid::Uuid::parse_str(request_id.as_str()).map_err(|error| ScribeError::Internal {
        detail: format!("Scribe request identity is not a UUID: {error}"),
    })
}

/// The typed refusal for a frame whose table version is not the table's
/// current one, naming `current` so the writer can describe again.
fn table_version_conflict(table: &crate::catalog::TableRef, current: TableVersion) -> ScribeError {
    ScribeError::ContractViolation(BifrostError::TableVersionConflict {
        table: table.fqn(),
        table_version: current,
    })
}

/// Preserves caller-actionable catalog failures across Scribe's private boundary.
fn scribe_catalog_error(error: crate::catalog::BifrostCatalogError) -> ScribeError {
    match error {
        crate::catalog::BifrostCatalogError::TableNotFound(table) => {
            ScribeError::TableNotFound { table }
        }
        crate::catalog::BifrostCatalogError::FingerprintMismatch(table) => {
            ScribeError::FingerprintMismatch { table }
        }
        other => ScribeError::Internal {
            detail: other.to_string(),
        },
    }
}

/// How long one `PostgreSQL` clock anchor serves admission before it is
/// re-read, bounding how far the local monotonic clock can drift from it.
const ADMISSION_CLOCK_REANCHOR: std::time::Duration = std::time::Duration::from_secs(60);

/// The node's admission clock: `PostgreSQL` time, read once and carried
/// forward on the local monotonic clock.
///
/// `PostgreSQL` is the clock of record for `wyrd_ingested_at`, but reading
/// `statement_timestamp()` per batch costs a pool acquire and a round trip on
/// every request. The clock instead reads it once, pairs it with a local
/// [`Instant`], and answers each later admission with the anchor plus the
/// monotonic time elapsed since. The local instant is taken before the read
/// is sent, so it never trails the `PostgreSQL` instant it pairs with: a
/// stamp may run ahead of `PostgreSQL` time by one read's round trip, but is
/// never behind it, and a row admitted after `PostgreSQL` time `F` is stamped
/// at or after `F`. The node's wall clock is never consulted, so
/// replicas still agree to within one anchor's drift, and the anchor is
/// re-read after [`ADMISSION_CLOCK_REANCHOR`] so that drift stays bounded. An
/// engine without control `PostgreSQL` has no durable state to agree with and
/// reads the system clock.
pub(super) struct AdmissionClock {
    /// Control-plane `PostgreSQL`; `None` for an engine built without
    /// persistence.
    postgres: Option<Arc<ValaPostgres>>,
    /// The last `PostgreSQL` instant in epoch microseconds and the local
    /// monotonic instant it was observed at, or `None` before the first read.
    anchor: std::sync::Mutex<Option<(i64, Instant)>>,
}

impl AdmissionClock {
    /// Builds a clock over `postgres` with no anchor read yet.
    pub(super) fn new(postgres: Option<Arc<ValaPostgres>>) -> Self {
        Self {
            postgres,
            anchor: std::sync::Mutex::new(None),
        }
    }

    /// Returns the current admission instant in epoch microseconds.
    ///
    /// A fresh anchor answers from memory. A missing or expired one is
    /// re-read through `tenant`'s connection; `statement_timestamp()` is
    /// server-wide, so any tenant's read anchors every tenant. Concurrent
    /// callers that find the anchor expired may each re-read it; the last
    /// write wins and every value read is `PostgreSQL` time.
    ///
    /// # Errors
    ///
    /// Returns the `PostgreSQL` acquisition or read error, or an internal
    /// error when the system clock is unreadable or the instant leaves the
    /// microsecond range.
    ///
    /// # Panics
    ///
    /// Panics when the anchor lock is poisoned, which needs a panic while the
    /// lock is held; the critical sections only copy a pair.
    async fn now_micros(&self, tenant: DataTenantId) -> Result<i64, ScribeError> {
        let Some(postgres) = &self.postgres else {
            return crate::scribe::execution_lanes::current_receipt_micros();
        };
        let anchor = *self
            .anchor
            .lock()
            .expect("admission clock lock is not poisoned");
        let (micros, observed) = match anchor {
            Some(anchor) if anchor.1.elapsed() < ADMISSION_CLOCK_REANCHOR => anchor,
            _ => {
                let mut conn = postgres.tenant_conn(tenant).await?;
                let sent = Instant::now();
                let instant =
                    vala_sql::queries::scribe_batch_commits::ingest_instant(&mut conn).await?;
                conn.commit().await?;
                let anchor = (instant.timestamp_micros(), sent);
                *self
                    .anchor
                    .lock()
                    .expect("admission clock lock is not poisoned") = Some(anchor);
                anchor
            }
        };
        i64::try_from(observed.elapsed().as_micros())
            .ok()
            .and_then(|elapsed| micros.checked_add(elapsed))
            .ok_or_else(|| ScribeError::Internal {
                detail: "admission instant exceeds the microsecond range".to_owned(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ScribeImpl, take_transport_decode_owner, validate_decoded_request_size,
        validate_logical_transport_frame,
    };
    use crate::catalog::TableRef;
    use crate::contracts::{
        CanonicalIngress, IngressPayload, Scribe, ScribeError, ScribeIngressFrame,
        projected_source_schema_fingerprint,
    };
    use crate::namespaces::BifrostNamespace;
    use crate::resources::scribe_memory::MemoryCategory;
    use crate::scribe::profile::WRITE_TIMING;
    use arrow::array::{StringArray, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use arrow::record_batch::RecordBatch;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use wyrd_runtime::{PermissionSet, Principal, PrincipalKind};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PLATFORM_AUDIT_PRINCIPAL, PrincipalId};
    use wyrd_spec::request_id::RequestId;

    /// After its first `PostgreSQL` read the admission clock answers from its
    /// anchor: a later admission needs no database trip, never runs
    /// backwards, and is never behind `PostgreSQL` time read before it.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start, the first read fails, a stamp
    /// precedes an earlier `PostgreSQL` instant, or the clock reaches
    /// `PostgreSQL` again after its pool is closed.
    #[tokio::test]
    async fn admission_clock_answers_from_its_anchor() {
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        let postgres = Arc::new(database.vala_postgres().clone());
        let clock = super::AdmissionClock::new(Some(Arc::clone(&postgres)));
        let tenant = database.data_tenant_id();

        let first = clock
            .now_micros(tenant)
            .await
            .expect("anchors on PostgreSQL");
        let floor: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(postgres.pool())
            .await
            .expect("reads PostgreSQL time");
        postgres.pool().close().await;
        let second = clock
            .now_micros(tenant)
            .await
            .expect("answers from the anchor");

        assert!(second >= first, "{second} precedes {first}");
        assert!(
            second >= floor.timestamp_micros(),
            "{second} precedes PostgreSQL time {floor} read before it"
        );
    }

    /// The Scribe ingress boundary carries no OTLP signal payload (S4).
    ///
    /// Neither the native transport frame nor a Gate-validated canonical batch
    /// hands Scribe a transport decode owner, so Scribe cannot reacquire
    /// signal mapping authority. That `IngressPayload` names no OTLP variant
    /// is proven at its owner in `bifrost_storage::contracts`.
    #[test]
    fn scribe_boundary_contains_no_otlp_signal_payload() {
        let mut native = IngressPayload::ArrowIpc(bytes::Bytes::new());
        assert!(take_transport_decode_owner(&mut native).is_none());
        let mut canonical = IngressPayload::Canonical(CanonicalIngress::unreserved(Vec::new()));
        assert!(take_transport_decode_owner(&mut canonical).is_none());
    }

    /// A held barrier pauses every concurrent write into its table, not only
    /// the first; releasing it resumes them all and disarms it, so a later
    /// write passes. Writes into other tables always pass.
    ///
    /// # Panics
    ///
    /// Panics when a write into the held table passes before release, or any
    /// other write pauses.
    #[tokio::test]
    async fn held_ingest_stall_pauses_every_write_until_released() {
        let scribe = ScribeImpl::new();
        let barrier = scribe.stall_ingest_into_until_released_for_test("bifrost.test.held");
        let mut writes: Vec<_> = (0..4)
            .map(|_| Box::pin(scribe.pause_admitted_ingest_for_test("bifrost.test.held")))
            .collect();

        for write in &mut writes {
            assert!(futures_util::poll!(write).is_pending());
        }
        barrier.wait_entered().await;
        assert!(
            futures_util::poll!(std::pin::pin!(
                scribe.pause_admitted_ingest_for_test("bifrost.test.other")
            ))
            .is_ready(),
            "a write into another table passes"
        );

        barrier.release();
        for write in &mut writes {
            assert!(futures_util::poll!(write).is_ready());
        }
        assert!(
            futures_util::poll!(std::pin::pin!(
                scribe.pause_admitted_ingest_for_test("bifrost.test.held")
            ))
            .is_ready(),
            "a released barrier is disarmed"
        );
    }

    /// The admission memory path rejects with `IngestBusy` **only** when the
    /// coordinated pressure seal cannot free ingress capacity (the D83
    /// reject-only-when-backlogged contract), and admits as soon as capacity is
    /// available.
    ///
    /// A freshly constructed Scribe holds no writable buckets, so a pressure
    /// seal selects no victims and cannot drain a pinned ceiling: the single
    /// post-seal retry must still reject. Once the pin is released (capacity
    /// available, as it would be after an asynchronous seal completed), the
    /// same admission path admits instead of rejecting — proving the rejection
    /// is conditional on genuine backlog rather than unconditional.
    #[tokio::test]
    async fn live_ingress_pressure_seals_retries_once_then_returns_ingest_busy() {
        let scribe = ScribeImpl::new();
        let ceiling = scribe.memory.ingress_limit_bytes();

        // Pin ingress at its ceiling: no bucket exists to seal, so the retry
        // after the pressure-seal request cannot fit and must reject.
        let pinned = scribe
            .memory
            .try_reserve_ingress(MemoryCategory::Raw, ceiling)
            .expect("pin ingress at the ceiling");
        let mut lease = scribe
            .memory
            .try_reserve_ingress(MemoryCategory::Raw, 0)
            .expect("an empty lease never exceeds the cap");
        assert!(
            matches!(
                scribe.resize_after_pressure_seal(&mut lease, 1, "table"),
                Err(ScribeError::IngestBusy { .. })
            ),
            "a backlogged ceiling must reject after the seal request"
        );
        assert_eq!(
            lease.bytes(),
            0,
            "a refused resize leaves the lease unchanged"
        );

        // Release the pin so capacity is available; the same path now admits.
        drop(pinned);
        scribe
            .resize_after_pressure_seal(&mut lease, ceiling / 2, "table")
            .expect("admits once ingress capacity is available");
        drop(lease);

        scribe
            .shutdown(Instant::now() + Duration::from_secs(1))
            .await;
    }

    /// Writable keys holding the full memtable budget refuse new writes as
    /// retryable pressure, and the same admission admits once they hold less.
    ///
    /// # Panics
    ///
    /// Panics when a write is refused below the full budget, or admitted at
    /// it.
    #[tokio::test]
    async fn the_full_memtable_budget_refuses_writes_as_retryable_pressure() {
        use crate::namespaces::BifrostNamespace;
        use crate::tables::{DomainTable as _, UsageHourlyTable};

        let scribe = ScribeImpl::new();
        let table = crate::catalog::TableRef::new(BifrostNamespace::Datasets, "table");
        let usage = crate::catalog::TableRef::new(BifrostNamespace::Audit, UsageHourlyTable::NAME);
        let budget = usize::try_from(scribe.geometry.memtable_budget_bytes())
            .expect("the budget fits usize");
        let below = scribe
            .memory
            .try_reserve_ingress(MemoryCategory::Active, budget - 1)
            .expect("writable bytes just below the budget");
        scribe
            .refuse_at_memtable_budget(&table)
            .expect("past 7/8 but below the full budget, writes are admitted");
        drop(below);
        let full = scribe
            .memory
            .try_reserve_ingress(MemoryCategory::Active, budget)
            .expect("writable bytes at the budget");
        assert!(
            matches!(
                scribe.refuse_at_memtable_budget(&table),
                Err(ScribeError::IngestBusy { .. })
            ),
            "the full budget must refuse as retryable pressure"
        );
        assert!(
            matches!(
                scribe.refuse_at_memtable_budget(&usage),
                Err(ScribeError::IngestBusy { .. })
            ),
            "internal usage deliveries stay bounded by the full memtable ceiling"
        );
        drop(full);
        scribe
            .refuse_at_memtable_budget(&table)
            .expect("admits once writable keys hold less than the budget");
        scribe
            .shutdown(Instant::now() + Duration::from_secs(1))
            .await;
    }

    /// Builds one already-projected ingest frame whose single `value` cell is
    /// exactly `value`.
    ///
    /// The decoded-size gate measures the projected Arrow payload rather than
    /// the wire frame, so the caller controls the measured size purely through
    /// the string it passes; `measured_wire_bytes` stays zero to keep the wire
    /// bound out of the proof. The fingerprint is computed from the same schema
    /// the batch carries, so the frame clears schema validation and reaches the
    /// size gate.
    ///
    /// # Panics
    ///
    /// Panics when the two-column fixture batch fails to build against its own
    /// schema.
    fn decoded_size_frame(
        tenant: DataTenantId,
        principal: &Principal,
        value: String,
    ) -> ScribeIngressFrame {
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "event_time",
                DataType::Timestamp(
                    TimeUnit::Microsecond,
                    Some(iceberg::arrow::UTC_TIME_ZONE.into()),
                ),
                false,
            ),
            Field::new("value", DataType::Utf8, false),
        ]));
        let rows = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(vec![chrono::Utc::now().timestamp_micros()])
                        .with_timezone(iceberg::arrow::UTC_TIME_ZONE),
                ),
                Arc::new(StringArray::from(vec![value])),
            ],
        )
        .expect("decoded-size fixture batch");
        let request_id = RequestId::now_v7();
        ScribeIngressFrame {
            attributed_cards: None,
            dimensions: None,
            authenticated_tenant: tenant,
            workload: principal.workload_uid.clone(),
            attribution: Attribution::direct(principal.id).into(),
            principal: principal.clone(),
            table: TableRef::new(BifrostNamespace::Bifrost, "decoded_size_bound"),
            expected_schema_fingerprint: Some(projected_source_schema_fingerprint(schema.as_ref())),
            table_version: None,
            request_id: request_id.clone(),
            batch_id: uuid::Uuid::now_v7(),
            measured_wire_bytes: 0,
            payload: IngressPayload::Canonical(CanonicalIngress::unreserved(vec![rows])),
        }
    }

    /// An OTLP decode lease transfers into Scribe and is resized to the bytes
    /// Scribe holds, so decode, projection, and memtable are charged once.
    ///
    /// A decode owner much larger than the tiny projected batch is carried by
    /// the frame. After the durable ACK, no transport, decode, or prepared
    /// category charge remains, and the only Scribe bytes left are the
    /// memtable's own active ownership plus the ingress worker's retained
    /// encoder context — the decode charge was neither added to nor left
    /// behind the memtable charge.
    ///
    /// # Panics
    ///
    /// Panics when the owner cannot be reserved, the write is refused, or a
    /// category other than memtable ownership still holds bytes after ACK.
    #[tokio::test]
    async fn decode_to_memtable_transfers_one_charge() {
        let scribe = ScribeImpl::new();
        let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("random tenant is valid");
        let principal = Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalKind::User,
            tenant,
            PermissionSet::new(),
        );
        let baseline = scribe.memory_snapshot().scribe_total_bytes;
        let decode_bytes = 4 * 1024 * 1024;
        let mut frame = decoded_size_frame(tenant, &principal, "v".repeat(1024));
        let IngressPayload::Canonical(canonical) = &mut frame.payload else {
            unreachable!("the fixture frame is canonical");
        };
        canonical.owner = Some(crate::contracts::OtlpDecodeOwner {
            memory: scribe
                .memory
                .try_reserve_ingress(MemoryCategory::Decode, decode_bytes)
                .expect("decode owner fits the embedded root"),
        });
        assert_eq!(
            scribe.memory_snapshot().scribe_total_bytes,
            baseline + decode_bytes
        );

        let admission = Scribe::ingest_frame(&scribe, frame)
            .await
            .expect("the canonical write is admitted");
        assert_eq!(admission.rows_accepted, 1);

        let after = scribe.memory_snapshot();
        for category in [
            MemoryCategory::Raw,
            MemoryCategory::Decode,
            MemoryCategory::Prepared,
        ] {
            assert_eq!(
                after.categories[category as usize], 0,
                "{category:?} still holds a pre-ACK charge"
            );
        }
        let memtable = after.categories[MemoryCategory::Active as usize]
            + after.categories[MemoryCategory::Immutable as usize];
        assert!(memtable > 0, "the ACKed rows are charged to the memtable");
        assert!(
            memtable < decode_bytes,
            "the decode charge was transferred and resized, not retained"
        );
        let encoders = scribe.ingress_cpu.encoders().charged_bytes();
        assert_eq!(
            after.categories[MemoryCategory::Metadata as usize],
            encoders,
            "the only other charge is the worker's retained encoder context"
        );
        assert_eq!(after.scribe_total_bytes, baseline + memtable + encoders);
        scribe
            .shutdown(Instant::now() + Duration::from_secs(1))
            .await;
    }

    /// One acknowledged append records Scribe's write boundary and each of
    /// its phases once, through the real benchmark timing collector, and no
    /// acknowledgement histogram counts it again.
    ///
    /// # Panics
    ///
    /// Panics when the write is refused, a boundary's observation count is
    /// not exactly one, or the acknowledgement histogram repeats it.
    #[tokio::test]
    async fn acknowledged_append_records_each_write_phase_once() {
        use wyrd_benchmark as timing;

        timing::install().expect("the benchmark recorder installs");
        let before = timing::snapshot();
        let scribe = ScribeImpl::new();
        let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("random tenant is valid");
        let principal = Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalKind::User,
            tenant,
            PermissionSet::new(),
        );
        Scribe::ingest_frame(
            &scribe,
            decoded_size_frame(tenant, &principal, "v".to_owned()),
        )
        .await
        .expect("the canonical write is admitted");
        let interval = timing::snapshot().since(&before).expect("one process");
        for boundary in [
            WRITE_TIMING,
            "bifrost.scribe.write.admission",
            "bifrost.scribe.write.decode",
            "bifrost.scribe.write.preprocess",
            "bifrost.scribe.write.shard_wait",
            "bifrost.scribe.write.wal_append",
            "bifrost.scribe.write.wal_sync",
            "bifrost.scribe.write.visibility",
            "bifrost.scribe.write.ack",
        ] {
            let count: u64 = interval
                .series
                .iter()
                .filter(|series| series.boundary == boundary && series.outcome == "success")
                .map(|series| series.count)
                .sum();
            assert_eq!(count, 1, "{boundary}: {:?}", interval.series);
        }
        assert!(
            interval
                .histogram("bifrost_scribe_ack_seconds", &[])
                .is_err(),
            "the acknowledgement histogram would count the timed write twice"
        );
        scribe
            .shutdown(Instant::now() + Duration::from_secs(1))
            .await;
    }

    /// The system owner passes transport validation only as the platform audit
    /// principal writing the retained audit log; caller tables and any other
    /// principal stay refused.
    ///
    /// # Panics
    ///
    /// Panics when an admission decision differs from the audit-only exception.
    #[test]
    fn system_owner_frames_admit_only_internal_audit_publication() {
        let system = DataTenantId::SYSTEM_OWNER;
        let publisher = Principal::new(
            PLATFORM_AUDIT_PRINCIPAL,
            PrincipalKind::User,
            system,
            PermissionSet::new(),
        );
        let audit_log = TableRef::new(BifrostNamespace::Audit, "audit_log");

        let mut frame = decoded_size_frame(system, &publisher, "x".to_owned());
        assert!(matches!(
            validate_logical_transport_frame(&frame, usize::MAX),
            Err(ScribeError::InvalidFrame)
        ));
        frame.table = audit_log.clone();
        validate_logical_transport_frame(&frame, usize::MAX)
            .expect("internal audit publication admits the system owner");

        let mut caller = decoded_size_frame(
            system,
            &Principal::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                PrincipalKind::User,
                system,
                PermissionSet::new(),
            ),
            "x".to_owned(),
        );
        caller.table = audit_log;
        assert!(matches!(
            validate_logical_transport_frame(&caller, usize::MAX),
            Err(ScribeError::InvalidFrame)
        ));
    }

    /// An oversized decoded request is refused at the pre-WAL size gate while
    /// the exact ceiling remains available to a subsequent bounded request.
    ///
    /// # Panics
    ///
    /// Panics when the size gate admits a request one byte over or overflowing
    /// the limit, refuses one at the exact ceiling, lets an oversized frame
    /// through `ingest_frame` or change admission, memory, WAL bytes, or
    /// memtable stats, or refuses the following small frame or leaves the WAL
    /// unchanged after it.
    #[tokio::test]
    async fn oversized_decoded_request_is_rejected_before_wal_append() {
        let limit = 64 * 1024;
        assert!(matches!(
            validate_decoded_request_size(limit, 1, limit),
            Err(ScribeError::DecodedPayloadTooLarge {
                bytes,
                limit: actual_limit,
            }) if bytes == limit + 1 && actual_limit == limit
        ));
        assert_eq!(
            validate_decoded_request_size(48 * 1024, 16 * 1024, limit)
                .expect("request at the exact decoded ceiling is valid"),
            limit
        );
        assert!(matches!(
            validate_decoded_request_size(usize::MAX, 1, limit),
            Err(ScribeError::DecodedPayloadTooLarge {
                bytes: usize::MAX,
                limit: actual_limit,
            }) if actual_limit == limit
        ));
        let scribe = ScribeImpl::new();
        scribe.set_decoded_request_limit_for_test(limit);
        let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("random tenant is valid");
        let principal = Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalKind::User,
            tenant,
            PermissionSet::new(),
        );
        let make_frame = |value: String| decoded_size_frame(tenant, &principal, value);
        let admission_before = scribe.admission_snapshot();
        let memory_before = scribe.memory_snapshot();
        let wal_before = crate::scribe::wal::wal_file_bytes_for_test(scribe.wal.base_dir());
        let stats_before = scribe
            .memtable_stats()
            .expect("pre-rejection memtable stats");
        let error = Scribe::ingest_frame(&scribe, make_frame("x".repeat(limit)))
            .await
            .expect_err("decoded request above 64 KiB must fail");
        assert!(matches!(
            error,
            ScribeError::DecodedPayloadTooLarge {
                bytes,
                limit: actual_limit,
            } if bytes > limit && actual_limit == limit
        ));
        assert_eq!(scribe.admission_snapshot(), admission_before);
        assert_eq!(scribe.memory_snapshot(), memory_before);
        assert_eq!(
            crate::scribe::wal::wal_file_bytes_for_test(scribe.wal.base_dir()),
            wal_before
        );
        assert_eq!(
            scribe
                .memtable_stats()
                .expect("post-rejection memtable stats"),
            stats_before
        );
        let admission = Scribe::ingest_frame(&scribe, make_frame("small".to_owned()))
            .await
            .expect("sub-limit request remains durably admissible");
        assert_eq!(admission.rows_accepted, 1);
        assert!(crate::scribe::wal::wal_file_bytes_for_test(scribe.wal.base_dir()) > wal_before);
        scribe
            .shutdown(Instant::now() + Duration::from_secs(1))
            .await;
    }
}
