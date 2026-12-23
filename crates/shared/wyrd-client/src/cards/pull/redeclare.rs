//! Convert a pulled root into a declaration while retaining its exact child pins.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use wyrd_loader::DeclarationInput;
use wyrd_spec::envelope::Card;
use wyrd_spec::error::WyrdError;
use wyrd_spec::registry::{
    ArtifactManifestEntry, BundleManifest, CardSubmission, RelativeArtifactPath,
};

/// Read a published bundle root, or leave ordinary authored paths to the loader.
///
/// Child pins remain external to the declaration. The registry must authorize
/// and verify them again against the current tenant before accepting the root.
///
/// # Errors
/// Returns an error for an incomplete, malformed or unconfined bundle.
pub fn pulled_input(path: &Path) -> Result<Option<DeclarationInput>, WyrdError> {
    if !path.is_dir() || !path.join("metadata.yaml").is_file() {
        return Ok(None);
    }
    let root = path.canonicalize().map_err(|_| invalid())?;
    let metadata = confined(&root, "metadata.yaml")?;
    let bytes = std::fs::read(metadata).map_err(|_| invalid())?;
    let value: serde_yaml::Value = serde_yaml::from_slice(&bytes).map_err(|_| invalid())?;
    if value.get("apiVersion").and_then(serde_yaml::Value::as_str) != Some("wyrd/bundle/v1") {
        return Ok(None);
    }
    let manifest: BundleManifest = serde_yaml::from_value(value).map_err(|_| invalid())?;
    let mut roots = manifest
        .cards
        .iter()
        .filter(|card| card.card_ref == manifest.root);
    let entry = roots.next().ok_or_else(invalid)?;
    if roots.next().is_some() || manifest.root.uid.is_none() {
        return Err(invalid());
    }
    let card: Card = serde_yaml::from_slice(
        &std::fs::read(confined(&root, &entry.card_path)?).map_err(|_| invalid())?,
    )
    .map_err(|_| invalid())?;
    if card.kind != manifest.root.kind
        || card.metadata.name != manifest.root.name
        || card.metadata.resolved_pin() != Some(&manifest.root.version)
        || card.metadata.uid != manifest.root.uid
    {
        return Err(invalid());
    }
    let mut artifacts = Vec::with_capacity(entry.artifacts.len());
    let mut sources = BTreeMap::new();
    for artifact in &entry.artifacts {
        let relative_path =
            RelativeArtifactPath::new(&artifact.relative_path).map_err(|_| invalid())?;
        let source = confined(&root, artifact.local_path.as_deref().ok_or_else(invalid)?)?;
        if sources.insert(relative_path.clone(), source).is_some() {
            return Err(invalid());
        }
        artifacts.push(ArtifactManifestEntry {
            relative_path,
            sha256: Some(artifact.sha256.clone()),
            size_bytes: Some(u64::try_from(artifact.size_bytes).map_err(|_| invalid())?),
            content_type: artifact.content_type.clone(),
        });
    }
    let mut metadata = card.metadata;
    metadata.uid = None;
    metadata.spec_hash = None;
    let submission = CardSubmission {
        api_version: card.api_version,
        kind: card.kind,
        metadata,
        spec: serde_json::to_value(card.spec).map_err(|_| invalid())?,
        artifacts,
    };
    Ok(Some(DeclarationInput {
        submissions: vec![submission],
        artifact_sources: sources,
        repository: None,
    }))
}

/// Resolve only regular files within the bundle, including through symlinks.
fn confined(root: &Path, relative: &str) -> Result<PathBuf, WyrdError> {
    let relative = Path::new(relative);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(invalid());
    }
    let path = root.join(relative).canonicalize().map_err(|_| invalid())?;
    if !path.starts_with(root) || !path.is_file() {
        return Err(invalid());
    }
    Ok(path)
}

/// Refuse malformed or incomplete bundles before making a registry request.
fn invalid() -> WyrdError {
    WyrdError::Validation {
        message: "invalid or incomplete Card bundle".to_owned(),
        details: serde_json::json!({"rule": "card_bundle"}),
    }
}
