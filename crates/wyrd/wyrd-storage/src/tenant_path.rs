//! Tenant-scoped object path validation.

use crate::error::StorageError;
use std::sync::LazyLock;
use url::Url;
use wyrd_spec::DataTenantId;

/// Full tenant path regex.
static FULL_PATH_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"^(?P<tenant>[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})",
        r"/cards/(?P<card>[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})",
        r"/(?P<rel>[A-Za-z0-9._\-]+(?:/[A-Za-z0-9._\-]+)*)$",
    ))
    .unwrap_or_else(|error| panic!("invariant: tenant path regex compiles: {error}"))
});

/// Tenant path validation errors.
#[derive(Debug, thiserror::Error)]
pub enum TenantPathError {
    /// Path was empty.
    #[error("path is empty")]
    Empty,
    /// Path contained an empty, current-dir, or parent-dir segment.
    #[error("path contains forbidden segment: {0}")]
    ForbiddenSegment(String),
    /// Path did not match the required shape.
    #[error("path does not match required shape: {0}")]
    ShapeMismatch(String),
    /// Tenant prefix did not match the verified caller tenant.
    #[error("tenant prefix {prefix} does not match caller tenant {caller}")]
    TenantMismatch {
        /// Tenant encoded in the path.
        prefix: DataTenantId,
        /// Verified caller tenant.
        caller: DataTenantId,
    },
}

/// Validated tenant-scoped path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPath {
    /// Full tenant-scoped object path.
    pub full: String,
    /// Data tenant id prefix.
    pub data_tenant_id: DataTenantId,
    /// Card uid segment.
    pub card_uid: String,
    /// Relative object path.
    pub relative_path: String,
}

impl ValidatedPath {
    /// Return the `object_store` location of this path.
    ///
    /// Validation admits only ASCII letters, digits, `.`, `_`, and `-` in
    /// non-empty segments, so every segment maps to the location unchanged.
    #[must_use]
    pub fn location(&self) -> object_store::path::Path {
        object_store::path::Path::from(self.full.as_str())
    }
}

/// Parse a tenant prefix segment.
///
/// # Errors
/// Returns [`TenantPathError::ShapeMismatch`] when the segment is not a `UUIDv7`
/// tenant id.
pub fn parse_prefix(first_segment: &str) -> Result<DataTenantId, TenantPathError> {
    first_segment
        .parse::<DataTenantId>()
        .map_err(|_| TenantPathError::ShapeMismatch(first_segment.to_owned()))
}

/// Return the post-bucket path portion of a substrate URI.
///
/// For `s3://`, `gs://`, and `file://`, the URL authority is the bucket or
/// host and the path is already post-bucket. For `az://`, the first path
/// segment is the container, so it is stripped before tenant-prefix checks.
///
/// # Errors
/// Returns [`StorageError::InvalidUri`] for unsupported schemes or malformed
/// Azure URIs that do not contain a tenant segment after the container.
pub fn strip_bucket<'a>(scheme: &str, uri: &'a Url) -> Result<&'a str, StorageError> {
    let path = uri.path().trim_start_matches('/');
    match scheme {
        "s3" | "gs" | "file" => Ok(path),
        "az" => {
            let (_container, rest) = path.split_once('/').ok_or_else(|| {
                StorageError::InvalidUri(format!(
                    "az:// uri missing tenant segment after container: {uri}"
                ))
            })?;
            if rest.is_empty() {
                return Err(StorageError::InvalidUri(format!(
                    "az:// uri missing tenant segment after container: {uri}"
                )));
            }
            Ok(rest)
        }
        other => Err(StorageError::InvalidUri(format!(
            "unsupported scheme: {other}"
        ))),
    }
}

/// Build a full tenant-scoped storage path.
#[must_use]
pub fn build(data_tenant_id: DataTenantId, card_uid: &str, relative_path: &str) -> String {
    format!("{data_tenant_id}/cards/{card_uid}/{relative_path}")
}

/// The tenant-qualified object of upload session `upload_id` of pinned
/// verification evidence `sha256`.
///
/// Evidence lives at `<tenant>/evidence/sha256/<digest>/<upload_id>`, outside
/// any Card, so the path carries an empty `card_uid`. Each session owns its
/// final location, so independent uploads of one digest never share an
/// object. The canonical lowercase digest and the server-generated upload id
/// are the only variable segments, so the path is valid by construction.
#[must_use]
pub fn evidence(
    data_tenant_id: DataTenantId,
    sha256: &wyrd_spec::auth::Sha256Hex,
    upload_id: &wyrd_spec::storage::UploadId,
) -> ValidatedPath {
    let relative_path = format!("evidence/sha256/{sha256}/{upload_id}");
    ValidatedPath {
        full: format!("{data_tenant_id}/{relative_path}"),
        data_tenant_id,
        card_uid: String::new(),
        relative_path,
    }
}

/// The tenant-qualified private object of RUM source artifact `artifact_id`
/// of application `application_id`.
///
/// Source maps live at `<tenant>/rum/<application_id>/<artifact_id>`,
/// outside any Card, so the path carries an empty `card_uid` like
/// [`evidence`]. Both segments are server-minted UUIDs, so the path is valid
/// by construction.
#[must_use]
pub fn rum_source(
    data_tenant_id: DataTenantId,
    application_id: uuid::Uuid,
    artifact_id: uuid::Uuid,
) -> ValidatedPath {
    let relative_path = format!("rum/{application_id}/{artifact_id}");
    ValidatedPath {
        full: format!("{data_tenant_id}/{relative_path}"),
        data_tenant_id,
        card_uid: String::new(),
        relative_path,
    }
}

/// The tenant-qualified object `<tenant>/code-review/<relative_path>` of the
/// code-review pipeline's snapshot and context cache.
///
/// The pipeline scopes its own keys by installation and repository; this
/// places them under the owning tenant's prefix, outside any Card, so the
/// path carries an empty `card_uid` like [`evidence`].
///
/// # Errors
/// Returns [`TenantPathError::Empty`] for an empty `relative_path`,
/// [`TenantPathError::ForbiddenSegment`] for an empty, `.` or `..` segment,
/// and [`TenantPathError::ShapeMismatch`] for any character outside ASCII
/// letters, digits, `.`, `_`, `-` and `/`.
pub fn code_review(
    data_tenant_id: DataTenantId,
    relative_path: &str,
) -> Result<ValidatedPath, TenantPathError> {
    if relative_path.is_empty() {
        return Err(TenantPathError::Empty);
    }
    for segment in relative_path.split('/') {
        if matches!(segment, "" | "." | "..") {
            return Err(TenantPathError::ForbiddenSegment(segment.to_owned()));
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(TenantPathError::ShapeMismatch(relative_path.to_owned()));
        }
    }
    let relative_path = format!("code-review/{relative_path}");
    Ok(ValidatedPath {
        full: format!("{data_tenant_id}/{relative_path}"),
        data_tenant_id,
        card_uid: String::new(),
        relative_path,
    })
}

/// The tenant-qualified internal object holding the server Citation Index
/// of document bytes `sha256` under extractor `version`.
///
/// Indexes live at `<tenant>/citation-index/<version>/<sha256>.json`,
/// outside any Card and the object inventory, like [`code_review`]: they
/// are a parse cache, never an uploaded Artifact file. `sha256` is the digest
/// the server computed over the bytes it read, and `version` is a
/// server-owned extractor identity, so equal bytes of two tenants or two
/// extractor versions never share an object.
///
/// # Errors
/// Returns [`TenantPathError::ForbiddenSegment`] or
/// [`TenantPathError::ShapeMismatch`] for a `version` that is not a valid
/// relative path of ASCII letters, digits, `.`, `_`, `-` and `/`.
pub fn citation_index(
    data_tenant_id: DataTenantId,
    sha256: &wyrd_spec::auth::Sha256Hex,
    version: &str,
) -> Result<ValidatedPath, TenantPathError> {
    for segment in version.split('/') {
        if matches!(segment, "" | "." | "..") {
            return Err(TenantPathError::ForbiddenSegment(segment.to_owned()));
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(TenantPathError::ShapeMismatch(version.to_owned()));
        }
    }
    let relative_path = format!("citation-index/{version}/{sha256}.json");
    Ok(ValidatedPath {
        full: format!("{data_tenant_id}/{relative_path}"),
        data_tenant_id,
        card_uid: String::new(),
        relative_path,
    })
}

/// Validate a stored verification File object path.
///
/// Accepts exactly `<tenant>/evidence/sha256/<digest>/<upload_id>` for
/// `caller_data_tenant_id`, the path [`evidence`] builds. Card paths are
/// refused, so a File upload never names a Card object.
///
/// # Errors
/// Returns [`TenantPathError::TenantMismatch`] for another tenant's path and
/// [`TenantPathError::ShapeMismatch`] for any other shape.
pub fn validate_evidence(
    path: &str,
    caller_data_tenant_id: DataTenantId,
) -> Result<ValidatedPath, TenantPathError> {
    let shape = || TenantPathError::ShapeMismatch(path.to_owned());
    let (tenant, session) = path.split_once("/evidence/sha256/").ok_or_else(shape)?;
    let (digest, upload_id) = session.split_once('/').ok_or_else(shape)?;
    let tenant = parse_prefix(tenant)?;
    if tenant != caller_data_tenant_id {
        return Err(TenantPathError::TenantMismatch {
            prefix: tenant,
            caller: caller_data_tenant_id,
        });
    }
    let sha256 = wyrd_spec::auth::Sha256Hex::new(digest).map_err(|_| shape())?;
    let upload_id = upload_id
        .parse::<wyrd_spec::storage::UploadId>()
        .and_then(|upload_id| upload_id.as_uuid())
        .map(wyrd_spec::storage::UploadId::from_uuid)
        .map_err(|_| shape())?;
    let validated = evidence(tenant, &sha256, &upload_id);
    if validated.full != path {
        return Err(shape());
    }
    Ok(validated)
}

/// Validate a full tenant-scoped object path.
///
/// `caller_data_tenant_id` must come from a verified identity claim.
///
/// # Errors
/// Returns a [`TenantPathError`] when the path is malformed or belongs to a
/// different tenant.
///
pub fn validate(
    path: &str,
    caller_data_tenant_id: DataTenantId,
) -> Result<ValidatedPath, TenantPathError> {
    if path.is_empty() {
        return Err(TenantPathError::Empty);
    }
    if path.contains('\\') {
        return Err(TenantPathError::ShapeMismatch(path.to_owned()));
    }
    for segment in path.split('/') {
        if matches!(segment, "" | "." | "..") {
            return Err(TenantPathError::ForbiddenSegment(segment.to_owned()));
        }
    }
    let captures = FULL_PATH_RE
        .captures(path)
        .ok_or_else(|| TenantPathError::ShapeMismatch(path.to_owned()))?;
    let Some(tenant_match) = captures.name("tenant") else {
        return Err(TenantPathError::ShapeMismatch(path.to_owned()));
    };
    let tenant = tenant_match
        .as_str()
        .parse::<DataTenantId>()
        .map_err(|_| TenantPathError::ShapeMismatch(path.to_owned()))?;
    if tenant != caller_data_tenant_id {
        return Err(TenantPathError::TenantMismatch {
            prefix: tenant,
            caller: caller_data_tenant_id,
        });
    }
    let Some(card_match) = captures.name("card") else {
        return Err(TenantPathError::ShapeMismatch(path.to_owned()));
    };
    let Some(relative_path_match) = captures.name("rel") else {
        return Err(TenantPathError::ShapeMismatch(path.to_owned()));
    };

    Ok(ValidatedPath {
        full: path.to_owned(),
        data_tenant_id: tenant,
        card_uid: card_match.as_str().to_owned(),
        relative_path: relative_path_match.as_str().to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::{build, strip_bucket, validate};
    use wyrd_spec::DataTenantId;

    #[test]
    fn validate_accepts_current_uuid7_card_uid_shape() {
        let tenant = DataTenantId::new_v7();
        let card_uid = uuid::Uuid::now_v7().to_string();
        let path = build(tenant, &card_uid, "models/model.bin");

        let validated = validate(&path, tenant).expect("valid path");

        assert_eq!(validated.full, path);
        assert_eq!(validated.data_tenant_id, tenant);
        assert_eq!(validated.card_uid, card_uid);
        assert_eq!(validated.relative_path, "models/model.bin");
    }

    /// A code-review cache path sits under its tenant's prefix outside any
    /// Card; empty, traversal and out-of-charset segments are refused.
    ///
    /// # Panics
    /// Panics when a refused key builds or a valid key builds elsewhere.
    #[test]
    fn code_review_paths_stay_under_the_tenant_prefix() {
        let tenant = DataTenantId::new_v7();
        let path = super::code_review(tenant, "installations/1/repositories/7/contexts/c-1")
            .expect("valid key");
        assert_eq!(
            path.full,
            format!("{tenant}/code-review/installations/1/repositories/7/contexts/c-1")
        );
        assert_eq!(path.data_tenant_id, tenant);
        assert!(path.card_uid.is_empty());
        for refused in ["", "a//b", "a/../b", "./a", "a/b c", "a\\b", "a/%2e"] {
            assert!(super::code_review(tenant, refused).is_err(), "{refused:?}");
        }
    }

    /// A Citation Index path is keyed by tenant, digest and extractor
    /// version, so none of them can be shared, and an invalid version is
    /// refused.
    ///
    /// # Panics
    /// Panics when two keys share a path or a refused version builds.
    #[test]
    fn citation_index_paths_separate_tenant_digest_and_version() {
        let tenant = DataTenantId::new_v7();
        let digest = wyrd_spec::auth::Sha256Hex::digest(b"policy");
        let path = super::citation_index(tenant, &digest, "wyrd-extract/1").expect("valid");
        assert_eq!(
            path.full,
            format!("{tenant}/citation-index/wyrd-extract/1/{digest}.json")
        );
        assert!(path.card_uid.is_empty());
        let other = [
            super::citation_index(DataTenantId::new_v7(), &digest, "wyrd-extract/1"),
            super::citation_index(
                tenant,
                &wyrd_spec::auth::Sha256Hex::digest(b"x"),
                "wyrd-extract/1",
            ),
            super::citation_index(tenant, &digest, "wyrd-extract/2"),
        ];
        for other in other {
            assert_ne!(other.expect("valid").full, path.full);
        }
        for refused in ["", "a//b", "../a", "a b"] {
            assert!(
                super::citation_index(tenant, &digest, refused).is_err(),
                "{refused:?}"
            );
        }
    }

    /// Only the exact session-qualified evidence shape of the caller's
    /// tenant validates as a File object path: another tenant, a
    /// non-canonical digest or upload id, a missing or extra session
    /// segment, and a Card path are refused.
    ///
    /// # Panics
    /// Panics when a refused shape validates or the built path does not.
    #[test]
    fn validate_evidence_accepts_only_own_tenant_digest_paths() {
        let tenant = DataTenantId::new_v7();
        let sha256 = wyrd_spec::auth::Sha256Hex::digest(b"evidence");
        let upload_id = wyrd_spec::storage::UploadId::new();
        let path = super::evidence(tenant, &sha256, &upload_id);

        assert_eq!(
            super::validate_evidence(&path.full, tenant).ok(),
            Some(path.clone())
        );
        assert!(super::validate_evidence(&path.full, DataTenantId::new_v7()).is_err());
        assert!(super::validate_evidence(&path.full.to_uppercase(), tenant).is_err());
        let card = build(
            tenant,
            &uuid::Uuid::now_v7().to_string(),
            "evidence/sha256/x",
        );
        assert!(super::validate_evidence(&card, tenant).is_err());
        assert!(super::validate_evidence(&format!("{}/x", path.full), tenant).is_err());
        let digest_only = format!("{tenant}/evidence/sha256/{sha256}");
        assert!(super::validate_evidence(&digest_only, tenant).is_err());
        assert!(super::validate_evidence(&format!("{digest_only}/x"), tenant).is_err());
        let uuid = upload_id.as_uuid().expect("a generated upload id parses");
        let upper_session = format!("{digest_only}/wyu_{}", uuid.to_string().to_uppercase());
        assert!(super::validate_evidence(&upper_session, tenant).is_err());
    }

    #[test]
    fn validate_rejects_foreign_tenant() {
        let tenant = DataTenantId::new_v7();
        let other = DataTenantId::new_v7();
        let card_uid = uuid::Uuid::now_v7().to_string();
        let path = build(other, &card_uid, "artifact.bin");

        let err = validate(&path, tenant).expect_err("foreign tenant should fail");

        assert!(err.to_string().contains("does not match"));
    }

    #[test]
    fn validate_rejects_parent_segments() {
        let tenant = DataTenantId::new_v7();
        let card_uid = uuid::Uuid::now_v7().to_string();
        let path = build(tenant, &card_uid, "models/../model.bin");

        let err = validate(&path, tenant).expect_err("parent segment should fail");

        assert!(err.to_string().contains("forbidden segment"));
    }

    #[test]
    fn validate_rejects_backslashes() {
        let tenant = DataTenantId::new_v7();
        let card_uid = uuid::Uuid::now_v7().to_string();
        let path = build(tenant, &card_uid, "models\\model.bin");

        let err = validate(&path, tenant).expect_err("backslash should fail");

        assert!(err.to_string().contains("required shape"));
    }

    #[test]
    fn strip_bucket_returns_tenant_prefixed_path_for_supported_schemes() {
        let tenant = DataTenantId::new_v7();
        let s3 =
            url::Url::parse(&format!("s3://bucket/{tenant}/cards/x/y.parquet")).expect("s3 uri");
        let gs =
            url::Url::parse(&format!("gs://bucket/{tenant}/cards/x/y.parquet")).expect("gs uri");
        let file = url::Url::parse(&format!("file://localhost/{tenant}/cards/x/y.parquet"))
            .expect("file uri");
        let az = url::Url::parse(&format!(
            "az://account/container/{tenant}/cards/x/y.parquet"
        ))
        .expect("az uri");

        assert_eq!(
            strip_bucket("s3", &s3).expect("s3 path"),
            format!("{tenant}/cards/x/y.parquet")
        );
        assert_eq!(
            strip_bucket("gs", &gs).expect("gs path"),
            format!("{tenant}/cards/x/y.parquet")
        );
        assert_eq!(
            strip_bucket("file", &file).expect("file path"),
            format!("{tenant}/cards/x/y.parquet")
        );
        assert_eq!(
            strip_bucket("az", &az).expect("az path"),
            format!("{tenant}/cards/x/y.parquet")
        );
    }

    #[test]
    fn strip_bucket_rejects_unknown_uri_scheme() {
        let uri =
            url::Url::parse("http://example.test/tenant/cards/x/y.parquet").expect("http uri");

        let error = strip_bucket("http", &uri).expect_err("unsupported scheme should fail");

        assert!(matches!(error, crate::StorageError::InvalidUri(_)));
    }

    #[test]
    fn strip_bucket_rejects_azure_uri_without_tenant_segment() {
        for value in ["az://account/container", "az://account/container/"] {
            let uri = url::Url::parse(value).expect("az uri");

            let error = strip_bucket("az", &uri).expect_err("missing tenant segment should fail");

            assert!(matches!(error, crate::StorageError::InvalidUri(_)));
        }
    }
}
