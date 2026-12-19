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
    /// Optional generated `problems.json` path paired with its canonical
    /// `wyrd-spec/schemas/ui_problem_examples.json` source so identical
    /// rewrites from legacy package builds do not falsely trigger staleness.
    pub generated_problems: Option<(PathBuf, PathBuf)>,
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
const REBUILD_COMMAND: &str = "pnpm --dir crates/wyrd/wyrd-server/wyrd-ui run build:spa";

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
        verify_freshness(
            &index_path,
            &config.source_paths,
            config.generated_problems.as_ref(),
        )?;
    }

    let index_bytes = fs::read(&index_path)
        .map_err(|err| format!("failed to read {}: {err}", index_path.display()))?;
    let index_html = std::str::from_utf8(&index_bytes)
        .map_err(|err| format!("{} is not valid UTF-8: {err}", index_path.display()))?;
    let index_etag = strong_etag(&index_bytes);

    let mut assets: BTreeMap<String, (PathBuf, &'static str, String)> = BTreeMap::new();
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
        assets.insert(url_path, (file.clone(), mime, etag));
    }

    validate_index_references(&index_path, index_html, &assets)?;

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
    for (url_path, (file_path, mime, etag)) in &assets {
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

/// Fail if any required source input is missing, if any tracked file or
/// directory is strictly newer than `index_path`, or if the generated
/// `problems.json` diverges from its canonical `wyrd-spec` source.
///
/// Checking directory timestamps alongside file timestamps ensures deleting a
/// source file inside a watched directory also invalidates the cached bundle.
/// Legacy `pnpm package` rewrites `packages/ui/src/lib/catalog.json` (unused
/// by the SPA) and `packages/ui/src/lib/problems.json` verbatim; matching bytes
/// against `ui_problem_examples.json` prevents false staleness after an
/// unchanged rewrite while still rejecting any real edit or drift.
///
/// # Errors
/// Returns a diagnostic naming the missing or stale source path and rebuild
/// command, or when filesystem metadata/contents cannot be read.
fn verify_freshness(
    index_path: &Path,
    source_paths: &[PathBuf],
    generated_problems: Option<&(PathBuf, PathBuf)>,
) -> Result<(), String> {
    let index_mtime = file_mtime(index_path)?;
    let dist_label = index_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .display();

    let problems_pair = generated_problems.map(|(generated, canonical)| {
        (
            canonical_or_pathbuf(generated),
            canonical_or_pathbuf(canonical),
        )
    });
    if let Some((generated, canonical)) = &problems_pair {
        if !generated.is_file() {
            return Err(format!(
                "missing required SPA source input {}; run `{REBUILD_COMMAND}`",
                generated.display()
            ));
        }
        if !canonical.is_file() {
            return Err(format!(
                "missing required canonical problem catalog {}; run `{REBUILD_COMMAND}`",
                canonical.display()
            ));
        }
        let gen_bytes = fs::read(generated)
            .map_err(|err| format!("failed to read {}: {err}", generated.display()))?;
        let canon_bytes = fs::read(canonical)
            .map_err(|err| format!("failed to read {}: {err}", canonical.display()))?;
        if gen_bytes != canon_bytes {
            return Err(format!(
                "stale local SPA build in {dist_label} ({} differs from {}); run `{REBUILD_COMMAND}`",
                generated.display(),
                canonical.display()
            ));
        }
        if file_mtime(canonical)? > index_mtime {
            return Err(format!(
                "stale local SPA build in {dist_label} ({} is newer than {}); run `{REBUILD_COMMAND}`",
                canonical.display(),
                index_path.display()
            ));
        }
    }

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
            if is_ignored_freshness_file(&path, problems_pair.as_ref().map(|(g, _)| g.as_path())) {
                continue;
            }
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

/// Return whether a file under a watched source directory should be skipped
/// during mtime freshness checks.
///
/// Skips legacy-only `packages/ui/src/lib/catalog.json` (unused by the SPA) and
/// the byte-verified `problems.json` file checked against its canonical
/// `wyrd-spec` source. All other files scanned by Tailwind `@source` are
/// checked, including test files.
fn is_ignored_freshness_file(path: &Path, verified_problems: Option<&Path>) -> bool {
    if !path.is_file() {
        return false;
    }
    if let Some(problems_path) = verified_problems
        && canonical_or_pathbuf(path) == problems_path
    {
        return true;
    }
    let normalized = path.to_string_lossy().replace('\\', "/");
    normalized.ends_with("/packages/ui/src/lib/catalog.json")
}

/// Canonicalize `path` when possible, falling back to `path` itself.
fn canonical_or_pathbuf(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Verify that `index_html` references at least one `/assets/*.js` script and
/// that every local `/assets/...` `src` or `href` reference exists in `assets`.
///
/// # Errors
/// Returns a diagnostic naming the missing asset or the missing module script.
fn validate_index_references(
    index_path: &Path,
    index_html: &str,
    assets: &BTreeMap<String, (PathBuf, &'static str, String)>,
) -> Result<(), String> {
    let refs = extract_local_asset_refs(index_html);
    let mut saw_script = false;
    for (attr, raw_path) in refs {
        let clean = raw_path
            .split(['?', '#'])
            .next()
            .unwrap_or(raw_path.as_str());
        if !assets.contains_key(clean) {
            return Err(format!(
                "SPA shell {} references missing asset {clean} ({attr}); run `{REBUILD_COMMAND}`",
                index_path.display()
            ));
        }
        if attr == "src"
            && Path::new(clean).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs")
            })
        {
            saw_script = true;
        }
    }
    if !saw_script {
        return Err(format!(
            "SPA shell {} does not reference any local /assets/*.js script; run `{REBUILD_COMMAND}`",
            index_path.display()
        ));
    }
    Ok(())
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
    let generated_problems = ui_dir
        .join("packages")
        .join("ui")
        .join("src")
        .join("lib")
        .join("problems.json");
    let canonical_problems = manifest_dir
        .join("..")
        .join("..")
        .join("wyrd-spec")
        .join("schemas")
        .join("ui_problem_examples.json");
    let source_paths = vec![
        ui_dir.join("spa"),
        ui_dir.join("vite.spa.config.ts"),
        ui_dir.join("tsconfig.spa.json"),
        ui_dir.join("package.json"),
        ui_dir.join("pnpm-lock.yaml"),
        ui_dir.join("brand"),
        ui_dir.join("app").join("app.css"),
        ui_dir.join("app").join("components"),
        ui_dir.join("app").join("lib"),
        ui_dir.join("packages").join("ui").join("src"),
        generated_problems.clone(),
        canonical_problems.clone(),
    ];
    let config = SpaBuildConfig {
        dist_dir,
        source_paths,
        generated_problems: Some((generated_problems, canonical_problems)),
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
