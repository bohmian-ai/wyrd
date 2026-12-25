//! Axum adapters for the Bifrost catalog service functions.

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Extension, Path, Query, State};
use axum::http::HeaderMap;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::vala::api::{
    AlterTableRequest, BifrostTableDescription, BifrostTableEntry, BulkLoadQuery, BulkLoadReceipt,
    ListTablesQuery, RegisterTableRequest, RegisterTableResponse,
};
use wyrd_spec::vala::error::BifrostError;

use crate::bifrost::service;
use crate::state::AnalyticsState;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_http::TenantKey;
use wyrd_server_http::error::WyrdErrorResponse;
use wyrd_server_http::middleware::edge_timeout::EdgeTimer;

/// Required Arrow IPC streaming media type for Bifrost bulk load.
const ARROW_STREAM_MEDIA_TYPE: &str = "application/vnd.apache.arrow.stream";

/// Required idempotency header name for Bifrost bulk load.
const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

/// Standalone Bifrost catalog router for the `/v1` group.
pub fn router(state: AnalyticsState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(register, list))
        .routes(routes!(describe, alter))
        .routes(routes!(bulk_load))
        .merge(crate::bifrost::expiration::router())
        .with_state(state)
}

#[utoipa::path(
    post,
    path = "/bifrost/tables",
    request_body = RegisterTableRequest,
    responses(
        (status = 200, description = "Table created or matched", body = RegisterTableResponse),
        (status = 400, description = "The body does not decode as the request contract (for \
          example a field names a type the wire does not define), the declaration is not a \
          caller-owned dataset, its fields are not a valid Bifrost schema, or a field's type \
          cannot be stored (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_SCHEMA_PARSE, \
          WYRD_VALA_400_BIFROST_RESERVED_COLUMN, WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not register Bifrost tables \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "An existing table of this name has a different schema \
          or physical layout (WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH, \
          WYRD_VALA_409_BIFROST_COMMIT_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "This server carries no catalog, the catalog or its \
          object store is unreachable, or no verifier is configured for the access \
          token (WYRD_VALA_503_SCRIBE_ROLE_UNAVAILABLE, \
          WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, WYRD_VALA_503_BIFROST_STORAGE_UNREACHABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Any other catalog-backed refusal, each carrying \
          its own stable code from the Bifrost catalog (WYRD_VALA_500_BIFROST_INTERNAL, \
          WYRD_VALA_500_BIFROST_METADATA_MISMATCH)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Registers one Bifrost table for the authenticated tenant, or matches an
/// existing table with the same schema fingerprint.
///
/// # Errors
///
/// Returns `WYRD_SPEC_400_VALIDATION` naming the decode failure when the body
/// is not JSON or does not match `RegisterTableRequest`, such as a field type
/// the wire does not define; otherwise the structured validation,
/// authorization, fingerprint-conflict, or catalog-availability errors from
/// the catalog service.
pub async fn register(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<RegisterTableRequest>, JsonRejection>,
) -> Result<Json<RegisterTableResponse>, WyrdErrorResponse> {
    let Json(body) = body.map_err(|rejection| WyrdError::Validation {
        message: "the body does not decode as a RegisterTableRequest".to_owned(),
        details: serde_json::json!({ "field": "body", "reason": rejection.body_text() }),
    })?;
    service::register_table(&state, caller, body)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

#[utoipa::path(
    get,
    path = "/bifrost/tables",
    params(ListTablesQuery),
    responses(
        (status = 200, description = "Visible table entries, or one page of them in byte order of their fully qualified name", body = Vec<BifrostTableEntry>),
        (status = 400, description = "A malformed query string or a page limit outside 1..=500 \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not read the Bifrost catalog \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "This server carries no catalog, the catalog or its \
          object store is unreachable, or no verifier is configured for the access \
          token (WYRD_VALA_503_SCRIBE_ROLE_UNAVAILABLE, \
          WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, WYRD_VALA_503_BIFROST_STORAGE_UNREACHABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Any other catalog-backed refusal, each carrying \
          its own stable code from the Bifrost catalog (WYRD_VALA_500_BIFROST_INTERNAL, \
          WYRD_VALA_500_BIFROST_METADATA_MISMATCH)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Lists the schema-free table entries the authenticated tenant may name:
/// all of them, or the one bounded page the query string selects.
///
/// # Errors
///
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed query string or page
/// limit, and structured authorization or catalog-availability errors from
/// the catalog service.
///
/// The `bifrost.table.list` span records the page selection; state and the
/// caller's credentials are skipped.
#[tracing::instrument(name = "bifrost.table.list", level = "debug", skip(state, caller))]
pub async fn list(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<ListTablesQuery>, QueryRejection>,
) -> Result<Json<Vec<BifrostTableEntry>>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| WyrdError::Validation {
        message: "the query string does not decode as a ListTablesQuery".to_owned(),
        details: serde_json::json!({ "field": "query", "reason": rejection.body_text() }),
    })?;
    service::list_tables(&state, caller, &query)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

#[utoipa::path(
    get,
    path = "/bifrost/tables/{namespace}/{name}",
    params(
        ("namespace" = String, Path, description = "Table namespace"),
        ("name" = String, Path, description = "Table name")
    ),
    responses(
        (status = 200, description = "Table description", body = BifrostTableDescription),
        (status = 400, description = "The namespace is not one Bifrost serves \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not read the Bifrost catalog \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No table of that name is visible to this tenant \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "This server carries no catalog, the catalog or its \
          object store is unreachable, or no verifier is configured for the access \
          token (WYRD_VALA_503_SCRIBE_ROLE_UNAVAILABLE, \
          WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, WYRD_VALA_503_BIFROST_STORAGE_UNREACHABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Any other catalog-backed refusal, each carrying \
          its own stable code from the Bifrost catalog (WYRD_VALA_500_BIFROST_INTERNAL, \
          WYRD_VALA_500_BIFROST_METADATA_MISMATCH)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Describes one visible table with its stored user and managed columns.
///
/// # Errors
///
/// Returns structured validation, authorization, not-found, or
/// catalog-availability errors from the catalog service.
pub async fn describe(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, namespace, name)): Path<(TenantKey, String, String)>,
) -> Result<Json<BifrostTableDescription>, WyrdErrorResponse> {
    service::describe_table(&state, caller, namespace, name)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

#[utoipa::path(
    patch,
    path = "/bifrost/tables/{namespace}/{name}",
    params(
        ("namespace" = String, Path, description = "Table namespace"),
        ("name" = String, Path, description = "Table name")
    ),
    request_body = AlterTableRequest,
    responses(
        (status = 200, description = "The committed table description at its next table_version",
         body = BifrostTableDescription),
        (status = 400, description = "The body does not decode as the request contract (an \
          unknown field such as time_column, an explicit null, or a non-canonical \
          expected_table_version), the namespace is not one Bifrost serves, or the edit is \
          outside the safe-edit contract or changes nothing (WYRD_SPEC_400_VALIDATION, \
          WYRD_VALA_400_BIFROST_INVALID_TABLE_EDIT, \
          WYRD_VALA_400_BIFROST_INVALID_PHYSICAL_LAYOUT, WYRD_VALA_400_BIFROST_RESERVED_COLUMN, \
          WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE, WYRD_VALA_400_SCHEMA_PARSE)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not administer Bifrost tables \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No table of that name is visible to this tenant \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "The table is no longer at expected_table_version, or is at \
          the maximum version (WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT, \
          WYRD_VALA_409_BIFROST_TABLE_VERSION_EXHAUSTED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "This server carries no catalog, the catalog or its \
          object store is unreachable, or no verifier is configured for the access \
          token (WYRD_VALA_503_SCRIBE_ROLE_UNAVAILABLE, \
          WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, WYRD_VALA_503_BIFROST_STORAGE_UNREACHABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Any other catalog-backed refusal, each carrying \
          its own stable code from the Bifrost catalog (WYRD_VALA_500_BIFROST_INTERNAL, \
          WYRD_VALA_500_BIFROST_METADATA_MISMATCH)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Explicitly alters one visible table's partition, sort, or Bloom lists, or
/// adds and renames its custom columns, against the version it was
/// described at.
///
/// # Errors
///
/// Returns `WYRD_SPEC_400_VALIDATION` naming the decode failure when the body
/// is not JSON or does not match `AlterTableRequest`; otherwise the
/// authorization, validation, not-found, version-conflict, or
/// catalog-availability errors from the catalog service.
///
/// The `bifrost.table.alter` span records only the addressed namespace and
/// table; state, the caller's credentials, and the body are skipped.
#[tracing::instrument(
    name = "bifrost.table.alter",
    level = "debug",
    skip_all,
    fields(namespace = %namespace, table = %name)
)]
pub async fn alter(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, namespace, name)): Path<(TenantKey, String, String)>,
    body: Result<Json<AlterTableRequest>, JsonRejection>,
) -> Result<Json<BifrostTableDescription>, WyrdErrorResponse> {
    let Json(body) = body.map_err(|rejection| WyrdError::Validation {
        message: "the body does not decode as an AlterTableRequest".to_owned(),
        details: serde_json::json!({ "field": "body", "reason": rejection.body_text() }),
    })?;
    service::alter_table(&state, caller, namespace, name, body)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// Validates that `headers` declares the `application/vnd.apache.arrow.stream`
/// media type (allowing optional parameters such as `; ...`, case-insensitive).
///
/// # Errors
///
/// Returns [`BifrostError::BulkLoadInvalidStream`] when `Content-Type` is
/// missing, non-ASCII, or specifies another media type.
fn validate_bulk_load_content_type(headers: &HeaderMap) -> Result<(), WyrdError> {
    let raw = headers
        .get(axum::http::header::CONTENT_TYPE)
        .ok_or_else(|| BifrostError::BulkLoadInvalidStream {
            detail: format!("missing Content-Type header; expected {ARROW_STREAM_MEDIA_TYPE}"),
        })?
        .to_str()
        .map_err(|_| BifrostError::BulkLoadInvalidStream {
            detail: format!(
                "Content-Type header is not valid ASCII; expected {ARROW_STREAM_MEDIA_TYPE}"
            ),
        })?;
    let media_type = raw.split(';').next().unwrap_or("").trim();
    if !media_type.eq_ignore_ascii_case(ARROW_STREAM_MEDIA_TYPE) {
        return Err(BifrostError::BulkLoadInvalidStream {
            detail: format!(
                "unsupported Content-Type '{media_type}'; expected {ARROW_STREAM_MEDIA_TYPE}"
            ),
        }
        .into());
    }
    Ok(())
}

/// Extracts and parses the required `Idempotency-Key` UUID header.
///
/// # Errors
///
/// Returns [`BifrostError::BulkLoadInvalidStream`] when `Idempotency-Key` is
/// absent, non-ASCII, or not a valid UUID.
fn parse_idempotency_key(headers: &HeaderMap) -> Result<uuid::Uuid, WyrdError> {
    let raw = headers
        .get(IDEMPOTENCY_KEY_HEADER)
        .ok_or_else(|| BifrostError::BulkLoadInvalidStream {
            detail: "missing required Idempotency-Key header (must be a UUID)".to_owned(),
        })?
        .to_str()
        .map_err(|_| BifrostError::BulkLoadInvalidStream {
            detail: "Idempotency-Key header is not valid ASCII".to_owned(),
        })?
        .trim();
    uuid::Uuid::parse_str(raw).map_err(|error| {
        BifrostError::BulkLoadInvalidStream {
            detail: format!("invalid Idempotency-Key UUID: {error}"),
        }
        .into()
    })
}

#[utoipa::path(
    post,
    path = "/bifrost/tables/{namespace}/{name}/bulk-load",
    params(
        ("namespace" = String, Path, description = "Table namespace"),
        ("name" = String, Path, description = "Table name"),
        BulkLoadQuery
    ),
    request_body(
        content = Vec<u8>,
        content_type = "application/vnd.apache.arrow.stream",
        description = "Arrow IPC streaming format payload"
    ),
    responses(
        (status = 200, description = "Bulk load atomically committed", body = BulkLoadReceipt),
        (status = 400, description = "Missing or invalid Content-Type / Idempotency-Key header, \
          malformed query parameter or Arrow IPC stream, or reserved column \
          (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM, \
          WYRD_VALA_400_BIFROST_RESERVED_COLUMN)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not write records to this table or the \
          table is a reserved built-in (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No table of that name is visible to this tenant \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 408, description = "Idle-read timeout expired waiting for the next Arrow IPC \
          chunk (WYRD_VALA_408_BIFROST_BULK_LOAD_TIMEOUT)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "Table version conflict or batch schema mismatch \
          (WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT, WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 413, description = "An Arrow IPC wire message or decoded frame exceeded its \
          configured byte limit (WYRD_VALA_413_PAYLOAD_TOO_LARGE)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 422, description = "The table declares a physical policy bulk load does not \
          support (WYRD_VALA_422_BIFROST_BULK_LOAD_UNSUPPORTED_POLICY)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 429, description = "Bulk load concurrency, partition, memory, or commit retry \
          capacity was exceeded (WYRD_VALA_429_BIFROST_BULK_LOAD_CAPACITY)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Bulk load capability is unavailable, the server is \
          shutting down, or the Iceberg commit outcome is indeterminate \
          (WYRD_VALA_503_SCRIBE_ROLE_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, \
          WYRD_VALA_503_BIFROST_BULK_LOAD_COMMIT_INDETERMINATE)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Internal failure (WYRD_VALA_500_BIFROST_INTERNAL)",
         body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Atomically bulk-loads an Arrow IPC stream into one Bifrost table.
///
/// Validates `Content-Type: application/vnd.apache.arrow.stream` and the
/// required `Idempotency-Key` UUID header before handing off the staged
/// [`EdgeTimer`] and streaming the body into [`bifrost_oracle::bulk::BulkIngest`].
///
/// # Errors
///
/// Returns `WYRD_SPEC_400_VALIDATION` for malformed query parameters or an
/// unknown namespace, `WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM` for
/// missing/invalid `Content-Type` or `Idempotency-Key` headers, or any
/// structured error raised by [`service::bulk_load_table`].
///
/// The `bifrost.table.bulk_load` span records only the addressed namespace and
/// table; state, caller credentials, headers, and the request body are skipped.
#[tracing::instrument(
    name = "bifrost.table.bulk_load",
    level = "debug",
    skip_all,
    fields(namespace = %namespace, table = %name)
)]
pub async fn bulk_load(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_tenant, namespace, name)): Path<(TenantKey, String, String)>,
    query: Result<Query<BulkLoadQuery>, QueryRejection>,
    headers: HeaderMap,
    edge_timer: Option<Extension<EdgeTimer>>,
    body: Body,
) -> Result<Json<BulkLoadReceipt>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| WyrdError::Validation {
        message: "the query parameters do not decode as a BulkLoadQuery".to_owned(),
        details: serde_json::json!({ "field": "query", "reason": rejection.body_text() }),
    })?;
    validate_bulk_load_content_type(&headers)?;
    let bulk_op_id = parse_idempotency_key(&headers)?;
    let edge_timer = edge_timer.map(|Extension(timer)| timer);
    service::bulk_load_table(
        &state,
        caller,
        service::BulkLoadCall {
            namespace,
            name,
            query,
            bulk_op_id,
        },
        edge_timer.as_ref(),
        body,
    )
    .await
    .map(Json)
    .map_err(WyrdErrorResponse::from)
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};

    use super::{parse_idempotency_key, validate_bulk_load_content_type};

    #[test]
    fn bulk_load_content_type_accepts_arrow_stream_with_params_and_case() {
        for valid in [
            "application/vnd.apache.arrow.stream",
            "APPLICATION/VND.APACHE.ARROW.STREAM",
            "application/vnd.apache.arrow.stream; charset=binary",
            " application/vnd.apache.arrow.stream ; foo=bar ",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str(valid).expect("valid header"),
            );
            assert!(
                validate_bulk_load_content_type(&headers).is_ok(),
                "expected valid content-type: {valid}"
            );
        }

        let empty = HeaderMap::new();
        let missing_err =
            validate_bulk_load_content_type(&empty).expect_err("missing content-type fails");
        assert_eq!(
            missing_err.code(),
            "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
        );

        let mut wrong = HeaderMap::new();
        wrong.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let wrong_err =
            validate_bulk_load_content_type(&wrong).expect_err("wrong content-type fails");
        assert_eq!(
            wrong_err.code(),
            "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
        );
    }

    #[test]
    fn bulk_load_idempotency_key_requires_valid_uuid() {
        let expected = uuid::Uuid::now_v7();
        let mut headers = HeaderMap::new();
        headers.insert(
            "Idempotency-Key",
            HeaderValue::from_str(&expected.to_string()).expect("uuid header"),
        );
        assert_eq!(
            parse_idempotency_key(&headers).expect("valid uuid"),
            expected
        );

        let empty = HeaderMap::new();
        assert_eq!(
            parse_idempotency_key(&empty)
                .expect_err("missing key fails")
                .code(),
            "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
        );

        let mut invalid = HeaderMap::new();
        invalid.insert("Idempotency-Key", HeaderValue::from_static("not-a-uuid"));
        assert_eq!(
            parse_idempotency_key(&invalid)
                .expect_err("invalid uuid fails")
                .code(),
            "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
        );
    }
}
