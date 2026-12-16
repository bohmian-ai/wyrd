//! Browser RUM source-map tooling from the command line.
//!
//! `wyrd rum sourcemaps inject` gives every built bundle that has a sibling
//! `.map` a build debug id: the bundle gains a registration the browser SDK
//! reads and a `//# debugId=` comment, and the map gains the matching
//! `debugId`. `wyrd rum sourcemaps upload` sends every map under a directory
//! through `wyrd_client::Rum` as a private artifact of one application and
//! release, keyed by its served path and, when injected, its debug id.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use wyrd_client::rum::{RumApplicationName, RumSourceArtifact, RumSourceArtifactIdentity};

use crate::card::print_json;
use crate::error::WyrdCliError;
use crate::principal::credential::TenantEndpoint;

/// The comment that names a bundle's build debug id.
const DEBUG_ID_COMMENT: &str = "//# debugId=";

/// Browser RUM verbs.
#[derive(Debug, Subcommand)]
pub enum RumCommand {
    /// Prepare and upload private browser source maps.
    #[command(subcommand)]
    Sourcemaps(SourcemapsCommand),
}

/// Source-map verbs.
#[derive(Debug, Subcommand)]
pub enum SourcemapsCommand {
    /// Give every `.js` or `.mjs` bundle under DIR that has a sibling `.map`
    /// a build debug id derived from its content; rerunning changes nothing.
    Inject(InjectArgs),
    /// Upload every `.map` under DIR as a private artifact of one
    /// application release.
    Upload(UploadArgs),
}

/// Arguments of `wyrd rum sourcemaps inject`.
#[derive(Debug, Args)]
pub struct InjectArgs {
    /// Build output directory, searched recursively.
    pub dir: PathBuf,
}

/// Arguments of `wyrd rum sourcemaps upload`.
#[derive(Debug, Args)]
pub struct UploadArgs {
    /// Build output directory, searched recursively for `.map` files.
    pub dir: PathBuf,
    /// RUM application the maps belong to.
    #[arg(long, value_name = "NAME")]
    pub application: String,
    /// Exact release the bundles were built for, as the browser SDK reports it.
    #[arg(long, value_name = "RELEASE")]
    pub release: String,
    /// URL path DIR is served under, such as `/assets`; each map's minified
    /// path is this prefix joined with the bundle's path under DIR.
    #[arg(long, value_name = "PATH", default_value = "/")]
    pub url_prefix: String,
    /// Server and ambient credential.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// One injected bundle.
#[derive(Debug, Serialize)]
struct Injected {
    /// The bundle's path.
    file: PathBuf,
    /// Its build debug id.
    debug_id: Uuid,
}

/// Refusal of an unusable path or file.
fn invalid(field: &str, value: &Path, expected: &str) -> WyrdCliError {
    WyrdCliError::InvalidArgument {
        field: field.to_owned(),
        value: value.display().to_string(),
        expected: expected.to_owned(),
    }
}

/// Every file under `dir` whose name ends with one of `suffixes`, sorted.
///
/// # Errors
/// Returns IO errors reading the tree.
fn files(dir: &Path, suffixes: &[&str]) -> Result<Vec<PathBuf>, WyrdCliError> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).map_err(|source| WyrdCliError::Io { source })? {
            let path = entry.map_err(|source| WyrdCliError::Io { source })?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| suffixes.iter().any(|suffix| name.ends_with(suffix)))
            {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Reads `path` as a JSON object.
///
/// # Errors
/// Returns IO errors or a refusal of a file that is not a JSON object.
fn json_object(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>, WyrdCliError> {
    let bytes = std::fs::read(path).map_err(|source| WyrdCliError::Io { source })?;
    match serde_json::from_slice(&bytes) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        _ => Err(invalid("source map", path, "a JSON source map")),
    }
}

/// The debug id already injected into `bundle`, if any.
fn injected_id(bundle: &str) -> Option<Uuid> {
    bundle
        .rfind(DEBUG_ID_COMMENT)
        .and_then(|at| {
            bundle[at + DEBUG_ID_COMMENT.len()..]
                .split_whitespace()
                .next()
        })
        .and_then(|id| Uuid::parse_str(id).ok())
}

/// Injects one bundle and its map, returning the bundle's debug id.
///
/// The id is derived from the bundle's bytes, so a rebuild of the same
/// output keeps it. The registration is appended after the bundle's code, so
/// existing mappings stay valid.
///
/// # Errors
/// Returns IO errors or a refusal of an unreadable map.
fn inject(bundle: &Path, map: &Path) -> Result<Uuid, WyrdCliError> {
    let mut source =
        std::fs::read_to_string(bundle).map_err(|source| WyrdCliError::Io { source })?;
    let id = if let Some(id) = injected_id(&source) {
        id
    } else {
        let digest = Sha256::digest(source.as_bytes());
        let mut bytes = [0_u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        let id = uuid::Builder::from_random_bytes(bytes).into_uuid();
        if !source.ends_with('\n') {
            source.push('\n');
        }
        source.push_str(";!function(){try{var e=new Error().stack;if(e){var g=globalThis;");
        source.push_str("(g.__wyrdDebugIds=g.__wyrdDebugIds||{})[e]=\"");
        source.push_str(&id.to_string());
        source.push_str("\"}}catch(_){}}();\n");
        source.push_str(DEBUG_ID_COMMENT);
        source.push_str(&id.to_string());
        source.push('\n');
        std::fs::write(bundle, &source).map_err(|source| WyrdCliError::Io { source })?;
        id
    };
    let mut document = json_object(map)?;
    document.insert(
        "debugId".to_owned(),
        serde_json::Value::from(id.to_string()),
    );
    let encoded = serde_json::to_vec(&document).map_err(|error| WyrdCliError::Output {
        detail: error.to_string(),
    })?;
    std::fs::write(map, encoded).map_err(|source| WyrdCliError::Io { source })?;
    Ok(id)
}

/// The served minified path of the bundle `map` describes.
///
/// # Errors
/// Returns a refusal of a map outside `dir` or a non-UTF-8 path.
fn minified_path(dir: &Path, map: &Path, prefix: &str) -> Result<String, WyrdCliError> {
    let relative = map
        .strip_prefix(dir)
        .ok()
        .and_then(Path::to_str)
        .and_then(|path| path.strip_suffix(".map"))
        .ok_or_else(|| invalid("source map", map, "a UTF-8 path under DIR"))?;
    let relative = relative.replace('\\', "/");
    let prefix = prefix.trim_end_matches('/');
    let prefix = if prefix.starts_with('/') {
        prefix.to_owned()
    } else {
        format!("/{prefix}")
    };
    Ok(format!("{}/{relative}", prefix.trim_end_matches('/')))
}

/// Dispatch one RUM verb.
///
/// # Errors
/// Returns IO errors, refusals of unusable files or arguments, client
/// construction errors, and the server's stable error for a refused upload.
pub async fn dispatch(command: RumCommand) -> Result<ExitCode, WyrdCliError> {
    let RumCommand::Sourcemaps(command) = command;
    match command {
        SourcemapsCommand::Inject(args) => {
            let mut injected = Vec::new();
            for bundle in files(&args.dir, &[".js", ".mjs"])? {
                let mut map = bundle.clone().into_os_string();
                map.push(".map");
                let map = PathBuf::from(map);
                if map.is_file() {
                    let debug_id = inject(&bundle, &map)?;
                    injected.push(Injected {
                        file: bundle,
                        debug_id,
                    });
                }
            }
            print_json(&injected)?;
        }
        SourcemapsCommand::Upload(args) => {
            let application = RumApplicationName::new(args.application.clone()).map_err(|_| {
                WyrdCliError::InvalidArgument {
                    field: "--application".to_owned(),
                    value: args.application.clone(),
                    expected: "a RUM application name".to_owned(),
                }
            })?;
            let rum = crate::client::rum(args.endpoint.server.as_str()).await?;
            let mut uploaded: Vec<RumSourceArtifact> = Vec::new();
            for map in files(&args.dir, &[".js.map", ".mjs.map"])? {
                let debug_id = json_object(&map)?
                    .get("debugId")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok());
                let identity = RumSourceArtifactIdentity {
                    release: args.release.clone(),
                    minified_path: Some(minified_path(&args.dir, &map, &args.url_prefix)?),
                    debug_id,
                };
                let bytes = std::fs::read(&map).map_err(|source| WyrdCliError::Io { source })?;
                uploaded.push(rum.upload_source(&application, &identity, bytes).await?);
            }
            print_json(&uploaded)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves injection appends a registration and comment once, gives the
    /// map the same debug id, keeps the id across reruns, and names served
    /// paths under the URL prefix.
    ///
    /// # Panics
    /// Panics when a file differs from the injected shape.
    #[test]
    fn inject_is_content_derived_and_idempotent() {
        let dir = tempfile::tempdir().expect("temp dir");
        let assets = dir.path().join("assets");
        std::fs::create_dir(&assets).expect("assets dir");
        let bundle = assets.join("app.js");
        let map = assets.join("app.js.map");
        std::fs::write(
            &bundle,
            "function add(a,b){return a+b}\n//# sourceMappingURL=app.js.map",
        )
        .expect("bundle");
        std::fs::write(
            &map,
            r#"{"version":3,"sources":["a.ts"],"names":[],"mappings":"AAAA"}"#,
        )
        .expect("map");

        let id = inject(&bundle, &map).expect("injects");
        let once = std::fs::read_to_string(&bundle).expect("bundle reads");
        assert!(
            once.starts_with("function add(a,b){return a+b}\n//# sourceMappingURL=app.js.map\n")
        );
        assert!(once.contains(&format!("[e]=\"{id}\"")));
        assert!(once.ends_with(&format!("{DEBUG_ID_COMMENT}{id}\n")));
        assert_eq!(
            json_object(&map).expect("map reads")["debugId"],
            serde_json::json!(id.to_string())
        );
        assert_eq!(inject(&bundle, &map).expect("reinjects"), id);
        assert_eq!(
            std::fs::read_to_string(&bundle).expect("bundle reads"),
            once
        );
        assert_eq!(
            minified_path(dir.path(), &map, "/static/").expect("path"),
            "/static/assets/app.js"
        );
        assert_eq!(
            minified_path(dir.path(), &map, "/").expect("path"),
            "/assets/app.js"
        );
    }
}
