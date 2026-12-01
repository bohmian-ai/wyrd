//! Ingest error taxonomy → `WYRD_VALA_*` codes → `tonic::Status`.
//!
//! Each variant carries a stable Wyrd error code and a gRPC status code. The
//! stable code is attached to the `tonic::Status` details via
//! `google.rpc.ErrorInfo` (`tonic-types`), and the full `problem+json` rides
//! in the `wyrd-error-bin` header, so the Wyrd client maps a gRPC `Status`
//! and an HTTP `problem+json` to the same taxonomy and details.

use wyrd_runtime::PermissionDenyReason;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::error::BifrostError;
use wyrd_tonic::error::wyrd_error_to_status;
use wyrd_tonic::tonic::metadata::MetadataValue;
use wyrd_tonic::tonic::{Code, Status};
use wyrd_tonic::tonic_types::{ErrorDetails, StatusExt};

/// Error domain used in the attached `google.rpc.ErrorInfo`.
const WYRD_ERROR_DOMAIN: &str = "wyrd.dev";

/// Failures returned by the server's catalog adapter.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("bifrost table not found: {0}")]
    TableNotFound(String),
    #[error("schema fingerprint mismatch: {0}")]
    FingerprintMismatch(String),
    #[error("catalog failure: {0}")]
    Internal(String),
}

/// Failures raised while serving a Bifrost ingest request.
#[derive(Clone, Debug, thiserror::Error)]
pub enum IngestError {
    /// Bearer token missing, malformed, or rejected by the verifier.
    #[error("ingest authentication failed: {0}")]
    Unauthenticated(String),
    /// A request field violated the native ingest contract.
    #[error("ingest request validation failed: {0}")]
    RequestValidation(String),
    /// A write to a server-managed built-in table.
    #[error("write to reserved built-in table denied: {table}")]
    ReservedBuiltinWriteDenied {
        /// Fully-qualified table name the caller attempted to write.
        table: String,
    },
    /// A per-row `card_uid` outside the principal's card scope.
    #[error("Card outside principal card scope")]
    CardScopeDenied,
    /// A family-restricted account attributed rows to Cards without having
    /// selected a root.
    #[error("Card attribution requires a selected workload root")]
    WorkloadContextRequired,
    /// The request's context headers were refused: an `x-wyrd-workload-uid`
    /// selector was malformed, contradicted the bearer's signed root, or named
    /// a root native ingest cannot resolve, or an
    /// `x-wyrd-deployment-environment` was repeated, empty, or not UTF-8;
    /// carries the shared refusal unchanged.
    #[error("request context refused: {0}")]
    RequestContext(WyrdError),
    /// A per-row `card_ref` was present but could not be resolved to a `card_uid`
    /// by the server (unknown card, cross-tenant, or uid not available). Fail-closed
    /// (M-11): an authenticated write with an unresolvable `card_ref` is always rejected.
    #[error("card_ref {card_ref} cannot be resolved to card_uid (WYRD_VALA_403_CARD_UNRESOLVED)")]
    CardUnresolved {
        /// Canonical string form of the unresolvable card reference.
        card_ref: String,
    },
    /// An authenticated write had no verified subject/actor pair to stamp.
    #[error("sub_principal_id and act_principal_id cannot be stamped for authenticated write")]
    PrincipalUnresolved,
    /// The principal lacks `bifrost_record:write`.
    #[error("principal lacks bifrost_record:write: {detail}")]
    RbacDenied {
        /// Human-readable denial detail.
        detail: String,
    },
    /// The target table does not exist.
    #[error("bifrost table not found: {table}")]
    TableNotFound {
        /// Fully-qualified table name that was not found.
        table: String,
    },
    /// The batch schema does not match the registered table schema.
    #[error("schema fingerprint mismatch: {table}")]
    SchemaMismatch {
        /// Fully-qualified table name whose schema does not match.
        table: String,
    },
    /// The request's wire bytes or expanded canonical output exceeded the
    /// configured ingest limit.
    #[error("ingest payload too large ({bytes} > {limit} bytes)")]
    PayloadTooLarge {
        /// Measured wire or expanded-output bytes.
        bytes: u64,
        /// Configured wire or derived expanded-data limit.
        limit: u64,
    },
    /// The ingest coordinator stopped before the commit completed.
    #[error("ingest coordinator closed")]
    IngressClosed,
    /// The bounded ingest coordinator's local buffer is full.
    ///
    /// Local backpressure only (Q5) — no rows from this request were written.
    /// Callers must back off and retry the full request. The table is retained
    /// when Scribe supplied it so every transport can report the same target.
    #[error("ingest coordinator busy for table {table} — local buffer full")]
    IngestBusy {
        /// Fully-qualified table whose coordinator buffer is saturated.
        table: String,
    },
    /// The pod-wide WAL disk breaker is open.
    #[error("ingest WAL storage is unavailable")]
    WalDiskFull,
    /// Arrow IPC decode failed.
    #[error("ingest arrow decode failed: {0}")]
    Decode(String),
    /// A schema-valid batch broke a catalogued rule of the table's declared
    /// contract; the catalogued error is the public identity.
    #[error("ingest contract violation: {0}")]
    ContractViolation(BifrostError),
    /// The batch id is already durable with different rows; nothing of this
    /// batch was accepted.
    #[error("batch identity already committed with different rows")]
    BatchConflict,
    /// The tenant's resource policy refused new Bifrost data, or could not
    /// be read; carries the shared refusal unchanged.
    #[error("tenant resource policy refused the write: {0}")]
    PolicyRefused(WyrdError),
    /// An internal failure with no stable client remediation.
    #[error("internal ingest error: {0}")]
    Internal(String),
}

/// Closed set of Gate rejection reasons projected from [`IngestError`].
///
/// This is the single source of the `reason` label space carried by
/// `bifrost_gate_rejections_total`. The transport owner seeds every
/// `operation` x `reason` pair to zero when it installs the recorder, so an
/// absent series and a zero series are never distinguishable, and it emits
/// through [`IngestError::rejection_reason`] so the taxonomy is never restated
/// at a call site.
pub const GATE_REJECTION_REASONS: [&str; 9] = [
    "auth",
    "permission",
    "validation",
    "payload_limit",
    "catalog",
    "role_unavailable",
    "scribe_admission",
    "oracle_admission",
    "policy",
];

impl IngestError {
    /// Reports an unclassified internal failure once, at the edge answering the caller.
    ///
    /// Classified variants are caller-attributed refusals already counted by
    /// the rejection metrics, so only [`IngestError::Internal`] emits an event,
    /// carrying the underlying detail the public projection also names. The
    /// mapping into this type stays side-effect free; each transport edge that
    /// projects an ingest error calls this exactly once, except the native
    /// write edge, whose own request-failure event already carries the reason.
    pub fn report_internal_at_edge(&self) {
        if let Self::Internal(detail) = self {
            tracing::error!(error = %detail, "Bifrost ingest failed internally");
        }
    }

    /// Projects this refusal into its closed Gate rejection reason.
    ///
    /// Gate owns the taxonomy because it owns [`IngestError`]; the transport
    /// owner turns the returned label into one `bifrost_gate_rejections_total`
    /// increment without restating the mapping. Every returned value is a
    /// member of [`GATE_REJECTION_REASONS`].
    ///
    /// Returns `None` for [`IngestError::Internal`], which is a server failure
    /// rather than a rejection: counting it as a rejection would attribute a
    /// Wyrd defect to caller behavior and inflate the rejection rate that
    /// admission alerting reads.
    #[must_use]
    pub const fn rejection_reason(&self) -> Option<&'static str> {
        Some(match self {
            Self::RbacDenied { .. }
            | Self::ReservedBuiltinWriteDenied { .. }
            | Self::CardScopeDenied
            | Self::WorkloadContextRequired
            | Self::CardUnresolved { .. } => "permission",
            Self::PayloadTooLarge { .. } => "payload_limit",
            Self::RequestValidation(_)
            | Self::Decode(_)
            | Self::ContractViolation(_)
            | Self::BatchConflict => "validation",
            Self::TableNotFound { .. } | Self::SchemaMismatch { .. } => "catalog",
            Self::IngressClosed => "role_unavailable",
            Self::IngestBusy { .. } | Self::WalDiskFull => "scribe_admission",
            Self::PolicyRefused(_) => "policy",
            Self::Unauthenticated(_) | Self::PrincipalUnresolved | Self::RequestContext(_) => {
                "auth"
            }
            Self::Internal(_) => return None,
        })
    }
    /// Project the Gate taxonomy into the derive-backed public Wyrd catalog.
    ///
    /// This is the sole ingest identity projection. HTTP supplies the endpoint
    /// table as `table_hint`; gRPC uses `"unknown"` only where the Gate has no
    /// table-bearing variant. Scribe-supplied table names win over the hint so
    /// both transports retain the same physical target without a second match
    /// table in a serving adapter.
    #[must_use]
    pub fn to_wyrd_error(&self, table_hint: &str) -> WyrdError {
        let fallback_table = || table_hint.to_owned();
        let table = |value: &str| {
            if value.is_empty() {
                fallback_table()
            } else {
                value.to_owned()
            }
        };
        match self {
            Self::Unauthenticated(message) => BifrostError::IngestAuthentication {
                message: message.clone(),
            }
            .into(),
            Self::PrincipalUnresolved => BifrostError::PrincipalUnresolved.into(),
            Self::RequestContext(error) | Self::PolicyRefused(error) => error.clone(),
            Self::ContractViolation(error) => error.clone().into(),
            Self::RequestValidation(detail) | Self::Decode(detail) => {
                BifrostError::OtlpRequestMalformed {
                    table: fallback_table(),
                    detail: detail.clone(),
                }
                .into()
            }
            Self::RbacDenied { detail } => WyrdError::PermissionDeniedRbac {
                message: detail.clone(),
                details: serde_json::Value::Null,
            },
            Self::ReservedBuiltinWriteDenied { table } => {
                BifrostError::ReservedBuiltinWriteDenied {
                    table: table.clone(),
                }
                .into()
            }
            Self::CardScopeDenied => BifrostError::CardScopeDenied.into(),
            Self::WorkloadContextRequired => WyrdError::workload_context_required(
                "this account is restricted to one workload family; select its release root to attribute evidence to Cards",
            ),
            Self::CardUnresolved { card_ref } => BifrostError::CardUnresolved {
                card_ref: card_ref.clone(),
            }
            .into(),
            Self::TableNotFound { table } => BifrostError::TableNotFound {
                table: table.clone(),
            }
            .into(),
            Self::SchemaMismatch { table } => BifrostError::FingerprintMismatch {
                table: table.clone(),
            }
            .into(),
            Self::PayloadTooLarge { bytes, limit } => BifrostError::PayloadTooLarge {
                bytes: usize::try_from(*bytes).unwrap_or(usize::MAX),
                limit: usize::try_from(*limit).unwrap_or(usize::MAX),
            }
            .into(),
            Self::IngressClosed => BifrostError::WriterUnavailable {
                table: fallback_table(),
            }
            .into(),
            Self::IngestBusy { table: value } => BifrostError::IngestBusy {
                table: table(value),
            }
            .into(),
            Self::WalDiskFull => BifrostError::WalDiskFull.into(),
            Self::BatchConflict => BifrostError::BatchConflict {
                table: fallback_table(),
            }
            .into(),
            Self::Internal(detail) => BifrostError::Internal {
                detail: detail.clone(),
            }
            .into(),
        }
    }

    /// Map a queued Redux Scribe result onto the Gate-owned ingest taxonomy.
    ///
    /// This conversion retains domain context but does not choose an HTTP or
    /// gRPC identity; [`Self::to_wyrd_error`] performs that projection once at
    /// the serving boundary.
    #[must_use]
    pub fn from_scribe(error: crate::contracts::ScribeError) -> Self {
        match error {
            crate::contracts::ScribeError::IngestBusy { table } => Self::IngestBusy { table },
            // Both bounds project onto one Gate identity: a caller cannot act
            // differently on "the frame was too large" than on "the frame
            // decoded to something too large", and the byte/limit pair already
            // says which bound was exceeded.
            crate::contracts::ScribeError::PayloadTooLarge { bytes, limit }
            | crate::contracts::ScribeError::DecodedPayloadTooLarge { bytes, limit } => {
                Self::PayloadTooLarge {
                    bytes: u64::try_from(bytes).unwrap_or(u64::MAX),
                    limit: u64::try_from(limit).unwrap_or(u64::MAX),
                }
            }
            crate::contracts::ScribeError::FingerprintMismatch { table } => {
                Self::SchemaMismatch { table }
            }
            crate::contracts::ScribeError::TableNotFound { table } => Self::TableNotFound { table },
            crate::contracts::ScribeError::InvalidFrame => {
                Self::Decode("ingest frame validation failed".to_owned())
            }
            crate::contracts::ScribeError::ContractViolation(error) => {
                Self::ContractViolation(error)
            }
            crate::contracts::ScribeError::CardScopeDenied => Self::CardScopeDenied,
            crate::contracts::ScribeError::IngressClosed => Self::IngressClosed,
            crate::contracts::ScribeError::WalDiskFull => Self::WalDiskFull,
            crate::contracts::ScribeError::BatchConflict => Self::BatchConflict,
            other => {
                // The mapped variants above are the ones a caller can act on;
                // everything else lands here, and a bare "Scribe ingest failed"
                // leaves the operator with nothing to act on either. Naming the
                // underlying Scribe error costs nothing at the wire (this is
                // already the internal class) and is the difference between a
                // reportable failure and a shrug.
                Self::Internal(format!("Scribe ingest failed: {other}"))
            }
        }
    }

    /// Return the gRPC status class derived from the canonical Wyrd status.
    #[must_use]
    pub fn grpc_code(&self) -> Code {
        grpc_code_for_wyrd(&self.to_wyrd_error("unknown"))
    }

    /// Render as a `tonic::Status` with the canonical code in `ErrorInfo`.
    ///
    /// The public error's `problem+json` header comes from the shared
    /// `wyrd_error_to_status` producer every Wyrd gRPC surface uses, so a typed
    /// refusal such as a Variant violation reaches the client with its exact
    /// details rather than only its code.
    ///
    /// The Gate's native gRPC adapter has no endpoint table argument, so only
    /// errors carrying their own table retain one here; OTLP/HTTP supplies its
    /// endpoint table to [`Self::to_wyrd_error`] before response rendering.
    ///
    /// Ingest saturation also carries `google.rpc.RetryInfo`: the OTLP
    /// specification retries `RESOURCE_EXHAUSTED` only when the server sends
    /// it, so without it a standard exporter would drop the refused batch.
    #[must_use]
    pub fn into_status(self) -> Status {
        let public = self.to_wyrd_error("unknown");
        let retryable_busy = public.code() == "WYRD_VALA_429_INGEST_BUSY";
        let mut details = ErrorDetails::with_error_info(
            public.code(),
            WYRD_ERROR_DOMAIN,
            [] as [(String, String); 0],
        );
        if retryable_busy {
            details.set_retry_info(Some(std::time::Duration::from_secs(1)));
        }
        let code = grpc_code_for_wyrd(&public);
        let message = public.to_string();
        let metadata = wyrd_error_to_status(public, None).metadata().clone();
        let mut status = Status::with_error_details_and_metadata(code, message, details, metadata);
        if retryable_busy {
            status
                .metadata_mut()
                .insert("retry-after-ms", MetadataValue::from_static("1000"));
        }
        status
    }

    /// Map an RBAC verdict denial into the reused RBAC code.
    #[must_use]
    pub fn from_rbac(reason: PermissionDenyReason) -> Self {
        let PermissionDenyReason::Rbac {
            required,
            principal,
        } = reason;
        Self::RbacDenied {
            detail: format!("principal {principal} lacks {required}"),
        }
    }

    /// Map a server catalog lookup failure into an ingest error.
    #[must_use]
    pub fn from_catalog(error: CatalogError) -> Self {
        match error {
            CatalogError::TableNotFound(table) => Self::TableNotFound { table },
            CatalogError::FingerprintMismatch(table) => Self::SchemaMismatch { table },
            CatalogError::Internal(detail) => Self::Internal(detail),
        }
    }
}

/// Convert a canonical Wyrd HTTP status into the ingest gRPC class.
///
/// Ingest treats a schema conflict (`409`) as a failed precondition rather than
/// `AlreadyExists`; all other statuses use the standard Wyrd transport class.
#[must_use]
fn grpc_code_for_wyrd(error: &WyrdError) -> Code {
    match error.status() {
        400 => Code::InvalidArgument,
        401 => Code::Unauthenticated,
        403 => Code::PermissionDenied,
        404 => Code::NotFound,
        409 => Code::FailedPrecondition,
        413 | 429 | 507 => Code::ResourceExhausted,
        500 => Code::Internal,
        503 => Code::Unavailable,
        _ => Code::Unknown,
    }
}

impl From<IngestError> for Status {
    fn from(error: IngestError) -> Self {
        error.into_status()
    }
}

#[cfg(test)]
mod tests {
    use super::IngestError;
    use crate::contracts::ScribeError;
    use wyrd_spec::vala::error::BifrostError;
    use wyrd_tonic::error::wyrd_error_to_status;
    use wyrd_tonic::tonic::Code;
    use wyrd_tonic::tonic_types::StatusExt;

    /// Every refusal projects into the closed reason set, and only Internal opts out.
    ///
    /// # Panics
    ///
    /// Panics when a variant yields a reason outside
    /// [`super::GATE_REJECTION_REASONS`], or when a caller-attributed refusal
    /// declines to classify — either would silently drop a refusal out of
    /// `bifrost_gate_rejections_total`.
    #[test]
    fn every_ingest_refusal_projects_into_the_closed_reason_set() {
        for (error, _, _, _) in ingest_cases() {
            let internal = matches!(error, IngestError::Internal(_));
            match error.rejection_reason() {
                Some(reason) => {
                    assert!(!internal, "an internal failure must not be a rejection");
                    assert!(
                        super::GATE_REJECTION_REASONS.contains(&reason),
                        "reason {reason} escapes the closed rejection label set"
                    );
                }
                None => assert!(
                    internal,
                    "only an internal failure may decline a rejection reason"
                ),
            }
        }
    }

    /// Build the complete Gate error matrix used by both transport tests.
    fn ingest_cases() -> Vec<(IngestError, &'static str, u16, Code)> {
        let mut cases = access_cases();
        cases.extend(catalog_cases());
        cases.extend(capacity_cases());
        cases.extend(lifecycle_cases());
        cases
    }

    /// Build authentication and authorization cases for the ingest matrix.
    fn access_cases() -> Vec<(IngestError, &'static str, u16, Code)> {
        vec![
            (
                IngestError::Unauthenticated("bad token".to_owned()),
                "WYRD_VALA_401_INGEST_AUTH",
                401,
                Code::Unauthenticated,
            ),
            (
                IngestError::RequestValidation("bad request".to_owned()),
                "WYRD_VALA_400_OTLP_REQUEST_MALFORMED",
                400,
                Code::InvalidArgument,
            ),
            (
                IngestError::ReservedBuiltinWriteDenied {
                    table: "t".to_owned(),
                },
                "WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE",
                403,
                Code::PermissionDenied,
            ),
            (
                IngestError::CardScopeDenied,
                "WYRD_VALA_403_BIFROST_CARD_SCOPE",
                403,
                Code::PermissionDenied,
            ),
            (
                IngestError::RequestContext(wyrd_spec::error::WyrdError::WorkloadUidRefused {
                    message: "refused".to_owned(),
                    details: serde_json::json!({}),
                }),
                "WYRD_AUTH_401_WORKLOAD_UID_REFUSED",
                401,
                Code::Unauthenticated,
            ),
            (
                IngestError::WorkloadContextRequired,
                "WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED",
                403,
                Code::PermissionDenied,
            ),
            (
                IngestError::CardUnresolved {
                    card_ref: "c".to_owned(),
                },
                "WYRD_VALA_403_CARD_UNRESOLVED",
                403,
                Code::PermissionDenied,
            ),
            (
                IngestError::PrincipalUnresolved,
                "WYRD_VALA_401_PRINCIPAL_UNRESOLVED",
                401,
                Code::Unauthenticated,
            ),
            (
                IngestError::RbacDenied {
                    detail: "denied".to_owned(),
                },
                "WYRD_PERMISSION_403_DENIED_RBAC",
                403,
                Code::PermissionDenied,
            ),
        ]
    }

    /// Build catalog lookup and schema-conflict cases for the ingest matrix.
    fn catalog_cases() -> Vec<(IngestError, &'static str, u16, Code)> {
        vec![
            (
                IngestError::TableNotFound {
                    table: "t".to_owned(),
                },
                "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND",
                404,
                Code::NotFound,
            ),
            (
                IngestError::SchemaMismatch {
                    table: "t".to_owned(),
                },
                "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH",
                409,
                Code::FailedPrecondition,
            ),
            (
                IngestError::ContractViolation(BifrostError::VariantInvalidJson {
                    field: "messages".to_owned(),
                    row: 0,
                    path: String::new(),
                }),
                "WYRD_VALA_400_VARIANT_INVALID_JSON",
                400,
                Code::InvalidArgument,
            ),
        ]
    }

    /// Build request-size and WAL-capacity cases for the ingest matrix.
    fn capacity_cases() -> Vec<(IngestError, &'static str, u16, Code)> {
        vec![
            (
                IngestError::PayloadTooLarge { bytes: 2, limit: 1 },
                "WYRD_VALA_413_PAYLOAD_TOO_LARGE",
                413,
                Code::ResourceExhausted,
            ),
            (
                IngestError::WalDiskFull,
                "WYRD_VALA_507_WAL_DISK_FULL",
                507,
                Code::ResourceExhausted,
            ),
            (
                IngestError::PolicyRefused(wyrd_spec::error::WyrdError::ResourceBudgetExceeded {
                    message: "exhausted".to_owned(),
                    details: serde_json::json!({ "violations": [] }),
                }),
                "WYRD_USAGE_429_BUDGET_EXCEEDED",
                429,
                Code::ResourceExhausted,
            ),
        ]
    }

    /// Build writer-lifecycle and internal-failure cases for the ingest matrix.
    fn lifecycle_cases() -> Vec<(IngestError, &'static str, u16, Code)> {
        vec![
            (
                IngestError::IngressClosed,
                "WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE",
                503,
                Code::Unavailable,
            ),
            (
                IngestError::IngestBusy {
                    table: "t".to_owned(),
                },
                "WYRD_VALA_429_INGEST_BUSY",
                429,
                Code::ResourceExhausted,
            ),
            (
                IngestError::Decode("bad".to_owned()),
                "WYRD_VALA_400_OTLP_REQUEST_MALFORMED",
                400,
                Code::InvalidArgument,
            ),
            (
                IngestError::Internal("broken".to_owned()),
                "WYRD_VALA_500_BIFROST_INTERNAL",
                500,
                Code::Internal,
            ),
        ]
    }

    /// Assert that every ingest condition has one Wyrd identity and matching
    /// gRPC status, `ErrorInfo`, and shared `problem+json` header projection.
    ///
    /// # Panics
    ///
    /// Panics when a code, status, `ErrorInfo` reason, or header body drifts
    /// from the public error.
    #[test]
    fn every_ingest_error_has_one_transport_projection() {
        for (error, expected_code, expected_status, expected_grpc) in ingest_cases() {
            let public = error.to_wyrd_error("unknown");
            assert_eq!(public.code(), expected_code, "identity drift for {error}");
            assert_eq!(public.status(), expected_status, "status drift for {error}");

            let grpc = error.into_status();
            assert_eq!(grpc.code(), expected_grpc, "gRPC drift for {public}");
            let info = grpc
                .get_details_error_info()
                .expect("canonical ingest status carries ErrorInfo");
            assert_eq!(info.reason, expected_code, "ErrorInfo drift for {public}");
            let headers = grpc.metadata().clone().into_headers();
            let shared = wyrd_error_to_status(public.clone(), None)
                .metadata()
                .clone()
                .into_headers();
            assert!(!shared.is_empty(), "shared producer attaches the problem");
            for (name, value) in &shared {
                assert_eq!(headers.get(name), Some(value), "problem drift for {public}");
            }
        }
    }

    /// Stable ingest saturation alone carries the exact gRPC retry marker.
    ///
    /// # Panics
    ///
    /// Panics when `IngestBusy` is not `ResourceExhausted` with a `retry-after-ms`
    /// of `1000` and a one-second `RetryInfo`, or a permanent capacity refusal
    /// carries either marker.
    #[test]
    fn ingest_busy_grpc_retry_metadata() {
        let busy = IngestError::IngestBusy {
            table: "bifrost.traces.spans".to_owned(),
        }
        .into_status();
        assert_eq!(busy.code(), Code::ResourceExhausted);
        assert_eq!(
            busy.metadata()
                .get("retry-after-ms")
                .and_then(|value| value.to_str().ok()),
            Some("1000")
        );
        assert_eq!(
            busy.get_details_retry_info()
                .and_then(|retry| retry.retry_delay),
            Some(std::time::Duration::from_secs(1))
        );
        for (permanent, _, _, _) in capacity_cases() {
            let status = permanent.into_status();
            assert!(status.metadata().get("retry-after-ms").is_none());
            assert!(status.get_details_retry_info().is_none());
        }
    }

    /// Assert that Scribe remains domain-only while Gate supplies stable
    /// transport identity and preserves the Scribe-provided table where present.
    ///
    /// # Panics
    ///
    /// Panics when a Scribe error projects to a public code other than its
    /// catalogued one, or the busy refusal loses the Scribe-provided table name.
    #[test]
    fn scribe_errors_project_through_gate_without_fallback_identity() {
        let cases = [
            (
                ScribeError::IngestBusy {
                    table: "bifrost.metrics.points".to_owned(),
                },
                "WYRD_VALA_429_INGEST_BUSY",
                "bifrost.metrics.points",
            ),
            (
                ScribeError::PayloadTooLarge { bytes: 2, limit: 1 },
                "WYRD_VALA_413_PAYLOAD_TOO_LARGE",
                "bifrost.traces.spans",
            ),
            (
                ScribeError::FingerprintMismatch {
                    table: "bifrost.logs.records".to_owned(),
                },
                "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH",
                "bifrost.logs.records",
            ),
            (
                ScribeError::TableNotFound {
                    table: "bifrost.bifrost.missing".to_owned(),
                },
                "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND",
                "bifrost.bifrost.missing",
            ),
            (
                ScribeError::InvalidFrame,
                "WYRD_VALA_400_OTLP_REQUEST_MALFORMED",
                "bifrost.traces.spans",
            ),
            (
                ScribeError::CardScopeDenied,
                "WYRD_VALA_403_BIFROST_CARD_SCOPE",
                "bifrost.traces.spans",
            ),
            (
                ScribeError::IngressClosed,
                "WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE",
                "bifrost.traces.spans",
            ),
            (
                ScribeError::WalDiskFull,
                "WYRD_VALA_507_WAL_DISK_FULL",
                "bifrost.traces.spans",
            ),
            (
                ScribeError::UnsupportedWalVersion { version: 2 },
                "WYRD_VALA_500_BIFROST_INTERNAL",
                "bifrost.traces.spans",
            ),
            (
                ScribeError::Internal {
                    detail: "broken".to_owned(),
                },
                "WYRD_VALA_500_BIFROST_INTERNAL",
                "bifrost.traces.spans",
            ),
        ];

        for (scribe_error, expected_code, table) in cases {
            let ingest_error = IngestError::from_scribe(scribe_error);
            let public = ingest_error.to_wyrd_error(table);
            assert_eq!(public.code(), expected_code);
            if expected_code == "WYRD_VALA_429_INGEST_BUSY" {
                assert_eq!(
                    public.to_string(),
                    "ingest writer busy: bifrost.metrics.points"
                );
            }
        }
    }

    /// Proves the enforced payload ceiling survives both hops of the Scribe →
    /// Gate → public projection. A caller that only sees the problem document
    /// must still be able to tell how far over the *configured* limit it went,
    /// so dropping `limit` anywhere along the chain is a public-contract defect.
    ///
    /// # Panics
    ///
    /// Panics when either the measured bytes or the enforced limit is lost or
    /// altered by a projection hop.
    #[test]
    fn payload_limit_survives_the_scribe_to_public_projection() {
        for scribe_error in [
            ScribeError::PayloadTooLarge { bytes: 2, limit: 1 },
            ScribeError::DecodedPayloadTooLarge { bytes: 2, limit: 1 },
        ] {
            let ingest_error = IngestError::from_scribe(scribe_error);
            assert!(
                matches!(
                    ingest_error,
                    IngestError::PayloadTooLarge { bytes: 2, limit: 1 }
                ),
                "gate taxonomy must retain both bounds: {ingest_error:?}"
            );

            let public = ingest_error.to_wyrd_error("bifrost.traces.spans");
            assert_eq!(public.code(), "WYRD_VALA_413_PAYLOAD_TOO_LARGE");
            assert_eq!(public.status(), 413);

            let problem = public.as_problem_json();
            assert_eq!(
                problem["details"]["data"]["bytes"], 2,
                "measured bytes must survive the public projection: {problem}"
            );
            assert_eq!(
                problem["details"]["data"]["limit"], 1,
                "the enforced limit must survive the public projection: {problem}"
            );
        }
    }
}
