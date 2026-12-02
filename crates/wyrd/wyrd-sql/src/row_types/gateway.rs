//! Row mirrors for the tenant gateway administration and Batches tables.
//!
//! JSONB columns decode as [`serde_json::Value`]; `wyrd-server` converts them
//! into the typed `wyrd_spec::gateway` contracts at its boundary.
#![deny(missing_docs)]

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::FromRow;
use uuid::Uuid;

/// Redacted `wyrd.gateway_provider_credentials` row.
#[derive(Debug, Clone, FromRow)]
pub struct GatewayCredentialRow {
    /// Tenant-unique credential name.
    pub name: String,
    /// Provider the credential authenticates to.
    pub provider: String,
    /// Redacted source view JSON.
    pub source: Value,
    /// `active` or `revoked`.
    pub state: String,
    /// First creation time.
    pub created_at: DateTime<Utc>,
    /// Last mutation time.
    pub updated_at: DateTime<Utc>,
    /// Last active replacement time.
    pub rotated_at: Option<DateTime<Utc>>,
    /// Revocation time.
    pub revoked_at: Option<DateTime<Utc>>,
}

/// The tenant's `wyrd.gateway_policies` documents; `None` is the default.
#[derive(Debug, Clone, Default, FromRow)]
pub struct GatewayPolicyRow {
    /// Fallback policy JSON.
    pub fallback: Option<Value>,
    /// Governance policy JSON without pricing.
    pub governance: Option<Value>,
    /// Versioned capture policy JSON.
    pub capture: Option<Value>,
}

/// One retained `wyrd.gateway_model_pricing` entry.
#[derive(Debug, Clone, FromRow)]
pub struct GatewayPricingRow {
    /// Authoritative eligibility flag.
    pub active: bool,
    /// Complete pricing entry JSON.
    pub entry: Value,
}

/// One statement-consistent read of every gateway configuration table.
///
/// Arrays are JSON so the whole snapshot comes from a single SQL statement and
/// therefore from one MVCC snapshot even under `READ COMMITTED`.
#[derive(Debug, Clone, FromRow)]
pub struct GatewaySnapshotRow {
    /// Deployment JSON documents ordered by name.
    pub deployments: Value,
    /// Credential objects (name, provider, redacted source, state) ordered by
    /// name.
    pub credentials: Value,
    /// Pricing entries with authoritative `active`.
    pub pricing: Value,
    /// Fallback policy JSON.
    pub fallback: Option<Value>,
    /// Governance policy JSON without pricing.
    pub governance: Option<Value>,
    /// Versioned capture policy JSON.
    pub capture: Option<Value>,
}

/// One `wyrd.gateway_batch_files` row: an uploaded batch input file pinned to
/// the deployment that holds it.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct GatewayBatchFileRow {
    /// Tenant-unique file id.
    pub file_id: Uuid,
    /// Client file name.
    pub filename: String,
    /// Uploaded byte length.
    pub size_bytes: i64,
    /// Base64 SHA-256 of the uploaded bytes.
    pub sha256: String,
    /// Uploaded content type.
    pub content_type: String,
    /// Endpoint every request line targets.
    pub endpoint: String,
    /// `<deployment>/<model>` address that served the upload.
    pub model: String,
    /// Deployment holding the file.
    pub deployment: String,
    /// Provider file id.
    pub upstream_file_id: String,
    /// Upload time.
    pub created_at: DateTime<Utc>,
}

/// One `wyrd.gateway_batches` row: a claimed or created batch.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct GatewayBatchRow {
    /// Tenant-unique batch id.
    pub batch_id: Uuid,
    /// Input file id.
    pub file_id: Uuid,
    /// `<deployment>/<model>` address of the batch.
    pub model: String,
    /// Deployment holding the batch.
    pub deployment: String,
    /// Provider batch id; `None` while creation is pending.
    pub upstream_batch_id: Option<String>,
    /// Last observed provider batch object; `None` while creation is pending.
    pub batch: Option<Value>,
}

/// One redacted credential row with the deployments naming it.
#[derive(Debug, Clone, FromRow)]
pub struct GatewayCredentialUseRow {
    /// The redacted credential.
    #[sqlx(flatten)]
    pub credential: GatewayCredentialRow,
    /// Names of the deployments referencing it, ordered.
    pub deployments: Vec<String>,
}

/// One configured deployment with the state of the credential it names.
#[derive(Debug, Clone, FromRow)]
pub struct GatewayDeploymentStateRow {
    /// Deployment name.
    pub name: String,
    /// Stored deployment document.
    pub deployment: Value,
    /// `active` or `revoked`; `None` when the named credential is missing.
    pub credential_state: Option<String>,
}

/// One configured deployment's name and listed models.
#[derive(Debug, Clone, FromRow)]
pub struct GatewayDeploymentModelsRow {
    /// Deployment name.
    pub name: String,
    /// The deployment document's `models` list, if it has one.
    pub models: Option<Value>,
}

/// One `(deployment, model)` identity of the Pricing listing.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct GatewayModelKeyRow {
    /// Deployment name.
    pub deployment: String,
    /// Model id.
    pub model: String,
}

/// One requested model's stored deployment, tenant price in force and
/// override marker.
#[derive(Debug, Clone, FromRow)]
pub struct GatewayModelPriceRow {
    /// Deployment name.
    pub deployment: String,
    /// Model id.
    pub model: String,
    /// The deployment document, if the deployment exists.
    pub stored: Option<Value>,
    /// The active tenant version in force at the requested instant.
    pub in_force: Option<Value>,
    /// Whether any tenant version of the model is active, future ones included.
    pub overridden: bool,
}

/// One retained pricing version of a model's history.
#[derive(Debug, Clone, FromRow)]
pub struct GatewayPriceVersionRow {
    /// Complete pricing entry JSON with its authoritative `active` flag.
    pub entry: Value,
    /// When the version takes effect.
    pub effective_at: DateTime<Utc>,
}

/// The locked policy row with the facts a governance section write
/// validates against.
#[derive(Debug, Clone, FromRow)]
pub struct GatewayGovernanceLockRow {
    /// Fallback, governance and capture documents.
    #[sqlx(flatten)]
    pub policies: GatewayPolicyRow,
    /// Currency of any one active pricing version.
    pub currency: Option<String>,
    /// Versions of the named model equal to or suffixing the base label.
    pub taken: Vec<String>,
    /// Whether the named model already has a version at the effective time.
    pub clash: bool,
}
