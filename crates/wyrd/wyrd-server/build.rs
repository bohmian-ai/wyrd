//! Build script that embeds the compiled Vite SPA bundle into `wyrd-server`.
//!
//! Reads `wyrd-ui/dist-spa` (or `WYRD_SPA_DIST_DIR` when overridden) and
//! generates `$OUT_DIR/spa_assets.rs` containing compile-time `include_bytes!`
//! slices and deterministic strong ETags for `index.html` and every built asset
//! outside `.vite/`.
//!
//! When `dist-spa/index.html` exists, every tracked SPA source file is checked
//! for staleness unless `WYRD_SKIP_SPA_FRESHNESS_CHECK=1` is set: a source file
//! strictly newer than `dist-spa/index.html` fails the build so stale local
//! assets are never embedded silently.
//!
//! When `dist-spa/index.html` is absent:
//! - If `WYRD_REQUIRE_SPA=1`, the build fails so shipped binaries cannot omit
//!   the SPA.
//! - Otherwise, an empty placeholder module (`SPA_EMBEDDED = false`) is emitted
//!   so clean server-only development and test builds continue to compile.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Input configuration for generating `$OUT_DIR/spa_assets.rs`.
#[cfg_attr(test, derive(Debug))]
pub struct SpaBuildConfig {
    /// Directory containing the built Vite SPA (`index.html`, `assets/*`).
    pub dist_dir: PathBuf,
    /// Source files or directories that must exist and whose modification times
    /// must not exceed `dist_dir/index.html`.
    pub source_paths: Vec<PathBuf>,
    /// Output Rust source file path (normally `$OUT_DIR/spa_assets.rs`).
    pub out_file: PathBuf,
    /// Fail when `dist_dir/index.html` is absent (`WYRD_REQUIRE_SPA=1`).
    pub require_spa: bool,
    /// Skip source-vs-output mtime checking (`WYRD_SKIP_SPA_FRESHNESS_CHECK=1`).
    pub skip_freshness_check: bool,
}

/// Summary returned by [`generate_spa_assets`].
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct SpaBuildSummary {
    /// Whether compiled SPA assets were embedded into the generated file.
    pub embedded: bool,
    /// Sorted list of asset URL paths (excluding `index.html` and `.vite/*`).
    pub asset_paths: Vec<String>,
    /// All filesystem paths that Cargo should watch via `rerun-if-changed`.
    pub watch_paths: Vec<PathBuf>,
}

/// Command used in diagnostics when the SPA bundle is missing or stale.
const REBUILD_COMMAND: &str = "pnpm --dir crates/wyrd/wyrd-server/wyrd-ui run build";

/// Build the generated `spa_assets.rs` module and return its summary.
///
/// # Errors
/// Returns a human-readable diagnostic when the bundle is required but missing,
/// when any tracked SPA source file or directory is strictly newer than
/// `dist_dir/index.html`, when `dist_dir/index.html` references missing local
/// `/assets/...` files or omits a `/assets/*.js` script, or when reading inputs
/// / writing the generated file fails.
pub fn generate_spa_assets(config: &SpaBuildConfig) -> Result<SpaBuildSummary, String> {
    let mut watch_paths = Vec::new();
    watch_paths.push(config.dist_dir.clone());
    for source in &config.source_paths {
        watch_paths.push(source.clone());
        if source.is_dir() {
            let mut files = Vec::new();
            let mut dirs = Vec::new();
            collect_entries_sorted(source, &mut files, &mut dirs)?;
            watch_paths.extend(dirs);
            watch_paths.extend(files);
        }
    }

    let index_path = config.dist_dir.join("index.html");
    if !index_path.is_file() {
        if config.require_spa {
            return Err(format!(
                "missing SPA build at {}; run `{REBUILD_COMMAND}` before compiling wyrd-server with WYRD_REQUIRE_SPA=1",
                index_path.display()
            ));
        }
        write_empty_module(&config.out_file)?;
        return Ok(SpaBuildSummary {
            embedded: false,
            asset_paths: Vec::new(),
            watch_paths,
        });
    }

    let mut dist_files = Vec::new();
    let mut dist_dirs = Vec::new();
    collect_entries_sorted(&config.dist_dir, &mut dist_files, &mut dist_dirs)?;
    watch_paths.extend(dist_dirs);
    watch_paths.extend(dist_files.iter().cloned());

    if !config.skip_freshness_check {
        verify_freshness(&index_path, &config.source_paths)?;
    }

    let index_bytes = fs::read(&index_path)
        .map_err(|err| format!("failed to read {}: {err}", index_path.display()))?;
    let index_html = std::str::from_utf8(&index_bytes)
        .map_err(|err| format!("{} is not valid UTF-8: {err}", index_path.display()))?;
    let index_etag = strong_etag(&index_bytes);

    let mut assets: BTreeMap<String, (PathBuf, &'static str, String, Vec<u8>)> = BTreeMap::new();
    for file in &dist_files {
        let relative = file.strip_prefix(&config.dist_dir).map_err(|err| {
            format!(
                "failed to make {} relative to {}: {err}",
                file.display(),
                config.dist_dir.display()
            )
        })?;
        if should_skip_dist_entry(relative) {
            continue;
        }
        let url_path = format_url_path(relative)?;
        let bytes = fs::read(file)
            .map_err(|err| format!("failed to read asset {}: {err}", file.display()))?;
        let etag = strong_etag(&bytes);
        let mime = mime_type_for(file);
        assets.insert(url_path, (file.clone(), mime, etag, bytes));
    }

    validate_index_references(&index_path, index_html, &index_bytes, &assets)?;

    let asset_paths: Vec<String> = assets.keys().cloned().collect();
    let canonical_index = canonical_or_self(&index_path);
    let mut generated = String::new();
    generated.push_str("// @generated by crates/wyrd/wyrd-server/build.rs; do not edit.\n");
    generated.push_str("/// Whether a compiled Vite SPA bundle is embedded in this binary.\n");
    generated.push_str("pub const SPA_EMBEDDED: bool = true;\n");
    generated.push_str("/// Anonymous SPA shell HTML (`index.html`).\n");
    let _ = writeln!(
        generated,
        "pub const SPA_INDEX_HTML: &[u8] = include_bytes!({});",
        rust_string_literal(&canonical_index)
    );
    generated.push_str("/// Strong ETag for [`SPA_INDEX_HTML`].\n");
    let _ = writeln!(
        generated,
        "pub const SPA_INDEX_ETAG: &str = {};",
        rust_string_literal(&index_etag)
    );
    generated.push_str("/// Embedded SPA assets as `(url_path, content_type, etag, bytes)`.\n");
    generated.push_str("pub const SPA_ASSETS: &[(&str, &str, &str, &[u8])] = &[\n");
    for (url_path, (file_path, mime, etag, _)) in &assets {
        let canonical_file = canonical_or_self(file_path);
        let _ = writeln!(
            generated,
            "    ({}, {}, {}, include_bytes!({})),",
            rust_string_literal(url_path),
            rust_string_literal(mime),
            rust_string_literal(etag),
            rust_string_literal(&canonical_file),
        );
    }
    generated.push_str("];\n");

    write_file(&config.out_file, generated.as_bytes())?;
    Ok(SpaBuildSummary {
        embedded: true,
        asset_paths,
        watch_paths,
    })
}

/// Fail if any required source input is missing or if any tracked file or
/// directory is strictly newer than `index_path`.
///
/// Checking directory timestamps alongside file timestamps ensures deleting a
/// source file inside a watched directory also invalidates the cached bundle.
///
/// # Errors
/// Returns a diagnostic naming the missing or stale source path and rebuild
/// command, or when filesystem metadata cannot be read.
fn verify_freshness(index_path: &Path, source_paths: &[PathBuf]) -> Result<(), String> {
    let index_mtime = file_mtime(index_path)?;
    let dist_label = index_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .display();

    for source in source_paths {
        if !source.exists() {
            return Err(format!(
                "missing required SPA source input {}; run `{REBUILD_COMMAND}`",
                source.display()
            ));
        }
        let mut entries = vec![source.clone()];
        if source.is_dir() {
            let mut files = Vec::new();
            let mut dirs = Vec::new();
            collect_entries_sorted(source, &mut files, &mut dirs)?;
            entries.extend(dirs);
            entries.extend(files);
        }
        for path in entries {
            let source_mtime = file_mtime(&path)?;
            if source_mtime > index_mtime {
                return Err(format!(
                    "stale local SPA build in {dist_label} ({} is newer than {}); run `{REBUILD_COMMAND}`",
                    path.display(),
                    index_path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Verify that `index_html` references at least one hashed `/assets/*-*.js`
/// `<script>` whose bytes are non-empty JavaScript (never an HTML fallback),
/// and that every local `/assets/...` `src` or `href` reference exists in `assets`.
///
/// # Errors
/// Returns a diagnostic naming the missing, unhashed, empty, or HTML-corrupted asset.
fn validate_index_references(
    index_path: &Path,
    index_html: &str,
    index_bytes: &[u8],
    assets: &BTreeMap<String, (PathBuf, &'static str, String, Vec<u8>)>,
) -> Result<(), String> {
    let refs = extract_local_asset_refs(index_html);
    for (attr, raw_path) in &refs {
        let clean = raw_path
            .split(['?', '#'])
            .next()
            .unwrap_or(raw_path.as_str());
        let Some((_, _, _, bytes)) = assets.get(clean) else {
            return Err(format!(
                "SPA shell {} references missing asset {clean} ({attr}); run `{REBUILD_COMMAND}`",
                index_path.display()
            ));
        };
        if Path::new(clean)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs"))
        {
            if bytes.is_empty() {
                return Err(format!(
                    "SPA asset {clean} referenced by {} is empty; run `{REBUILD_COMMAND}`",
                    index_path.display()
                ));
            }
            if looks_like_html_fallback(bytes, index_bytes) {
                return Err(format!(
                    "SPA asset {clean} referenced by {} contains HTML fallback content instead of JavaScript; run `{REBUILD_COMMAND}`",
                    index_path.display()
                ));
            }
        }
    }
    let Some(script_path) = extract_hashed_script_src(index_html) else {
        return Err(format!(
            "SPA shell {} does not reference any hashed local /assets/*-*.js <script>; run `{REBUILD_COMMAND}`",
            index_path.display()
        ));
    };
    if !assets.contains_key(&script_path) {
        return Err(format!(
            "SPA shell {} references missing hashed script {script_path}; run `{REBUILD_COMMAND}`",
            index_path.display()
        ));
    }
    Ok(())
}

/// Return whether `asset_bytes` looks like an HTML document rather than JS.
fn looks_like_html_fallback(asset_bytes: &[u8], root_bytes: &[u8]) -> bool {
    if asset_bytes == root_bytes {
        return true;
    }
    let trimmed = asset_bytes
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .take(32)
        .map(|b| b.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let prefix = std::str::from_utf8(&trimmed).unwrap_or("");
    prefix.starts_with("<!doctype")
        || prefix.starts_with("<html")
        || prefix.starts_with("<head")
        || prefix.starts_with("<body")
        || prefix.starts_with("<script")
}

/// Extract the first hashed local `/assets/*-*.js` or `.mjs` `src` from `<script ...>` tags.
fn extract_hashed_script_src(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(rel) = lower[offset..].find("<script") {
        let tag_start = offset + rel;
        let Some(tag_end_rel) = html[tag_start..].find('>') else {
            break;
        };
        let tag = &html[tag_start..tag_start + tag_end_rel];
        for quote in ['"', '\''] {
            let needle = format!("src={quote}");
            let mut rest = tag;
            while let Some(pos) = rest.find(&needle) {
                let after = &rest[pos + needle.len()..];
                let Some(end) = after.find(quote) else {
                    break;
                };
                let candidate = after[..end].split(['?', '#']).next().unwrap_or("");
                if is_hashed_js_asset(candidate) {
                    return Some(candidate.to_owned());
                }
                rest = &after[end + 1..];
            }
        }
        offset = tag_start + tag_end_rel + 1;
    }
    None
}

/// Return whether `path` is a hashed Vite JS/MJS bundle under `/assets/`.
fn is_hashed_js_asset(path: &str) -> bool {
    let Some(file) = path.strip_prefix("/assets/") else {
        return false;
    };
    if file.is_empty() || file.contains('/') {
        return false;
    }
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    if !(ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs")) {
        return false;
    }
    stem.rsplit_once('-')
        .is_some_and(|(base, hash)| !base.is_empty() && !hash.is_empty())
}

/// Extract `(attribute, url_path)` pairs for local `/assets/...` `src` and
/// `href` attributes in `html`.
fn extract_local_asset_refs(html: &str) -> Vec<(&'static str, String)> {
    let mut refs = Vec::new();
    for attr in ["src", "href"] {
        for quote in ['"', '\''] {
            let needle = format!("{attr}={quote}");
            let mut rest = html;
            while let Some(pos) = rest.find(&needle) {
                let after = &rest[pos + needle.len()..];
                let Some(end) = after.find(quote) else {
                    break;
                };
                let value = &after[..end];
                if value.starts_with("/assets/") {
                    refs.push((attr, value.to_owned()));
                }
                rest = &after[end + 1..];
            }
        }
    }
    refs
}

/// Write an empty generated module when clean server-only builds omit the SPA.
///
/// # Errors
/// Returns a diagnostic if parent directory creation or writing `out_file` fails.
fn write_empty_module(out_file: &Path) -> Result<(), String> {
    let contents = concat!(
        "// @generated by crates/wyrd/wyrd-server/build.rs; do not edit.\n",
        "/// Whether a compiled Vite SPA bundle is embedded in this binary.\n",
        "pub const SPA_EMBEDDED: bool = false;\n",
        "/// Anonymous SPA shell HTML (`index.html`), empty when not embedded.\n",
        "pub const SPA_INDEX_HTML: &[u8] = &[];\n",
        "/// Strong ETag for [`SPA_INDEX_HTML`], empty when not embedded.\n",
        "pub const SPA_INDEX_ETAG: &str = \"\";\n",
        "/// Embedded SPA assets as `(url_path, content_type, etag, bytes)`.\n",
        "pub const SPA_ASSETS: &[(&str, &str, &str, &[u8])] = &[];\n",
    );
    write_file(out_file, contents.as_bytes())
}

/// Write `bytes` to `path`, creating parent directories when needed.
///
/// # Errors
/// Returns a diagnostic if directory creation or writing `path` fails.
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    }
    fs::write(path, bytes).map_err(|err| format!("failed to write {}: {err}", path.display()))
}

/// Read a file or directory's modification timestamp.
///
/// # Errors
/// Returns a diagnostic if `stat` fails or the platform cannot report mtime.
fn file_mtime(path: &Path) -> Result<SystemTime, String> {
    let metadata =
        fs::metadata(path).map_err(|err| format!("failed to stat {}: {err}", path.display()))?;
    metadata
        .modified()
        .map_err(|err| format!("failed to read mtime for {}: {err}", path.display()))
}

/// Recursively collect all regular files and subdirectories under `dir` in
/// deterministic sorted order.
///
/// # Errors
/// Returns a diagnostic if listing `dir` or reading any directory entry fails.
fn collect_entries_sorted(
    dir: &Path,
    files: &mut Vec<PathBuf>,
    dirs: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|err| format!("failed to list {}: {err}", dir.display()))?;
    let mut children = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("failed to read entry in {}: {err}", dir.display()))?;
        children.push(entry.path());
    }
    children.sort();
    for child in children {
        if child.is_dir() {
            dirs.push(child.clone());
            collect_entries_sorted(&child, files, dirs)?;
        } else if child.is_file() {
            files.push(child);
        }
    }
    Ok(())
}

/// Return whether a path relative to `dist-spa` should not be exposed as an asset.
fn should_skip_dist_entry(relative: &Path) -> bool {
    if relative == Path::new("index.html") {
        return true;
    }
    relative.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| name.starts_with('.'))
    })
}

/// Convert a relative filesystem path to a leading-slash URL path.
///
/// # Errors
/// Returns a diagnostic if any path component is not valid UTF-8.
fn format_url_path(relative: &Path) -> Result<String, String> {
    let mut segments = Vec::new();
    for component in relative.components() {
        let segment = component
            .as_os_str()
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 asset path: {}", relative.display()))?;
        segments.push(segment);
    }
    Ok(format!("/{}", segments.join("/")))
}

/// Return a quoted 128-bit FNV-1a strong ETag for `bytes`.
fn strong_etag(bytes: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("\"{hash:032x}\"")
}

/// Map an asset file extension to its HTTP `Content-Type`.
fn mime_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("html") => "text/html; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Canonicalize `path` when possible so `include_bytes!` resolves cleanly.
fn canonical_or_self(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Format `value` as a safely escaped Rust string literal.
fn rust_string_literal(value: &str) -> String {
    format!("{value:?}")
}

/// Return whether an environment variable is set to `"1"`.
#[cfg(not(test))]
fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| value.trim() == "1")
}

/// Run the Cargo build script and emit `rerun-if-*` directives.
#[cfg(not(test))]
fn main() {
    println!("cargo:rerun-if-env-changed=WYRD_REQUIRE_SPA");
    println!("cargo:rerun-if-env-changed=WYRD_SPA_DIST_DIR");
    println!("cargo:rerun-if-env-changed=WYRD_SKIP_SPA_FRESHNESS_CHECK");

    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from) else {
        eprintln!("error: CARGO_MANIFEST_DIR is not set");
        std::process::exit(1);
    };
    let Some(out_dir) = std::env::var_os("OUT_DIR").map(PathBuf::from) else {
        eprintln!("error: OUT_DIR is not set");
        std::process::exit(1);
    };

    let ui_dir = manifest_dir.join("wyrd-ui");
    let dist_dir = std::env::var_os("WYRD_SPA_DIST_DIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| ui_dir.join("dist-spa"), PathBuf::from);
    let source_paths = vec![
        ui_dir.join("spa"),
        ui_dir.join("brand"),
        ui_dir.join("package.json"),
        ui_dir.join("pnpm-lock.yaml"),
        ui_dir.join("vite.config.ts"),
        ui_dir.join("tsconfig.json"),
    ];
    let config = SpaBuildConfig {
        dist_dir,
        source_paths,
        out_file: out_dir.join("spa_assets.rs"),
        require_spa: env_flag("WYRD_REQUIRE_SPA"),
        skip_freshness_check: env_flag("WYRD_SKIP_SPA_FRESHNESS_CHECK"),
    };

    match generate_spa_assets(&config) {
        Ok(summary) => {
            for path in summary.watch_paths {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    }
}
