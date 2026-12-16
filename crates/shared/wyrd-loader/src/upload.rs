//! One file or directory published as an Artifact Card, exactly as supplied.

use std::fs;
use std::path::Path;

use wyrd_spec::card::artifact::ArtifactSpec;
use wyrd_spec::envelope::{CardKind, Metadata};
use wyrd_spec::error::WyrdError;
use wyrd_spec::registry::CardSubmission;

use crate::manifest::{NONREGULAR, collect_files, manifest_of, nonregular};
use crate::{DeclarationInput, Diagnostic, LoadError};

/// A [`WyrdError::Validation`] of the upload `source` under `rule`, whose
/// `details` add `context`'s fields to the rule and field.
fn invalid(rule: &str, message: String, context: serde_json::Value) -> WyrdError {
    let mut details = serde_json::json!({ "rule": rule, "field": "source" });
    if let (Some(details), serde_json::Value::Object(context)) = (details.as_object_mut(), context)
    {
        details.extend(context);
    }
    WyrdError::Validation {
        message: format!("source: {message}"),
        details,
    }
}

/// A prepared Artifact upload: one Artifact submission whose manifest holds
/// exactly the supplied files, ready for the ordinary declaration lifecycle.
///
/// A file keeps its basename; a directory keeps every regular file at its
/// relative path, envelope-like names included. The client never parses
/// the files: the server indexes supported documents itself when a
/// verification first reads them.
#[derive(Debug)]
pub struct ArtifactUpload {
    /// The declaration input: the one submission and its local sources.
    pub input: DeclarationInput,
}

impl ArtifactUpload {
    /// Prepare `source` as Artifact `metadata` with `spec`.
    ///
    /// The declaration lifecycle re-hashes every source before submission,
    /// so a file that changes after preparation fails the upload.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a blank `artifact_kind`, and,
    /// with `field` `source`, a source that is not a regular file or a
    /// directory of regular files (`artifact_source_regular`) or an empty
    /// directory (`artifact_source_empty`); `details` name the offending
    /// path and what was expected. Returns
    /// [`WyrdError::LoaderInvalidEnvelope`] carrying an IO diagnostic for an
    /// unreadable file.
    pub fn prepare(
        source: &Path,
        metadata: Metadata,
        spec: ArtifactSpec,
    ) -> Result<Self, WyrdError> {
        spec.validate()?;
        let refused = |message: &str| {
            WyrdError::from(LoadError::single(Diagnostic::invalid_envelope(
                source.to_path_buf(),
                message.to_owned(),
            )))
        };
        let kind = fs::symlink_metadata(source)
            .map_err(|error| LoadError::single(Diagnostic::io(source.to_path_buf(), &error)))?;
        let (root, files) = if kind.is_file() {
            (
                source.parent().unwrap_or_else(|| Path::new("")),
                vec![source.to_path_buf()],
            )
        } else if kind.is_dir() {
            let mut files = Vec::new();
            collect_files(source, &mut files).map_err(|error| {
                match error.diagnostics.as_slice() {
                    [entry]
                        if entry
                            .context
                            .as_ref()
                            .is_some_and(|context| context["rule"] == NONREGULAR) =>
                    {
                        nonregular(&entry.path)
                    }
                    _ => WyrdError::from(error),
                }
            })?;
            (source, files)
        } else {
            return Err(nonregular(source));
        };
        if files.is_empty() {
            return Err(invalid(
                "artifact_source_empty",
                format!("{} holds no regular files to upload", source.display()),
                serde_json::json!({
                    "source": source.display().to_string(),
                    "expected": "at least one regular file",
                }),
            ));
        }
        let manifest = manifest_of(root, files)?;
        let spec = serde_json::to_value(&spec)
            .map_err(|error| refused(&format!("the Artifact spec does not serialize: {error}")))?;
        Ok(Self {
            input: DeclarationInput {
                submissions: vec![CardSubmission {
                    api_version: wyrd_spec::api_version::ApiVersion::v1(),
                    kind: CardKind::Artifact,
                    metadata,
                    spec,
                    artifacts: manifest.entries,
                }],
                artifact_sources: manifest.sources,
                repository: None,
            },
        })
    }
}

#[cfg(test)]
mod tests;
