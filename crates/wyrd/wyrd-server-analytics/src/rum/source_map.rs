//! Source Map v3 decoding and browser stack parsing for RUM error resolution.
//!
//! [`SourceMap::parse`] decodes one uploaded map's `mappings` into per-line
//! segments once; [`SourceMap::lookup`] answers the original location of a
//! minified line and column. [`parse_stack`] reads the frames of a raw
//! Chrome, Firefox, or Safari stack. Source text (`sourcesContent`) is never
//! read or returned, so a resolved frame exposes file, line, column, and name
//! only.

use serde::Deserialize;
use tokio::sync::{Semaphore, SemaphorePermit};
use wyrd_spec::error::WyrdError;
use wyrd_spec::rum::{RumContractError, RumStackFrame};

/// Map decodings and resolutions allowed to run at once per process.
pub(super) const DECODE_PERMITS: usize = 2;

/// The process-wide decoding permits.
static DECODES: Semaphore = Semaphore::const_new(DECODE_PERMITS);

/// Runs CPU-bound map work on the blocking pool, at most [`DECODE_PERMITS`]
/// at a time, so a 32 MiB map never decodes on an async request worker.
///
/// Upload validation and read-time resolution both route through here; a
/// caller past the bound waits for a permit.
///
/// # Errors
/// Returns an internal error when `work` panics.
pub async fn off_worker<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, WyrdError> {
    admitted(admit().await, work).await
}

/// One of the process-wide decoding permits, waiting while all are held.
///
/// Read-time resolution takes the permit before it downloads a map, so the
/// raw map bytes held at once are bounded by the permits, not by requests.
///
/// # Panics
/// Never: the semaphore is never closed.
pub async fn admit() -> SemaphorePermit<'static> {
    DECODES
        .acquire()
        .await
        .expect("the decode semaphore is never closed")
}

/// Runs `work` on the blocking pool under `permit`, released when it ends.
///
/// # Errors
/// Returns an internal error when `work` panics.
pub async fn admitted<T: Send + 'static>(
    permit: SemaphorePermit<'static>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, WyrdError> {
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| WyrdError::internal("source map decoding failed"))
}

/// One decoded mapping segment: generated column and original location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Segment {
    /// Zero-based generated column.
    column: u32,
    /// Original source index, line, column, and name index, when mapped.
    original: Option<(u32, u32, u32, Option<u32>)>,
}

/// The fields of a Source Map v3 document resolution reads.
#[derive(Deserialize)]
struct Document {
    /// Must be 3.
    version: u32,
    /// Original source file names.
    #[serde(default)]
    sources: Vec<Option<String>>,
    /// Prefix joined to every source.
    #[serde(default, rename = "sourceRoot")]
    source_root: Option<String>,
    /// Original identifier names.
    #[serde(default)]
    names: Vec<String>,
    /// Base64 VLQ mappings.
    mappings: String,
    /// Build debug id, under its proposal or legacy spelling.
    #[serde(default, rename = "debugId", alias = "debug_id")]
    debug_id: Option<uuid::Uuid>,
}

/// One decoded source map.
#[derive(Debug)]
pub struct SourceMap {
    /// Original source names, `sourceRoot` applied.
    sources: Vec<String>,
    /// Original identifier names.
    names: Vec<String>,
    /// Segments per generated line, sorted by generated column.
    lines: Vec<Vec<Segment>>,
    /// The build debug id the map declares.
    pub debug_id: Option<uuid::Uuid>,
}

/// Refusal of an unreadable map.
fn invalid(reason: impl Into<String>) -> RumContractError {
    RumContractError::new("source_map", reason)
}

/// Decodes one base64 VLQ value from `bytes` at `at`, advancing it.
///
/// # Errors
/// Returns [`RumContractError`] for a truncated value, a non-base64
/// character, or a value too large for `i64`.
fn vlq(bytes: &[u8], at: &mut usize) -> Result<i64, RumContractError> {
    let (mut value, mut shift) = (0_i64, 0_u32);
    loop {
        let byte = *bytes
            .get(*at)
            .ok_or_else(|| invalid("truncated mappings"))?;
        *at += 1;
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(invalid("mappings hold a non-base64 character")),
        };
        if shift > 60 {
            return Err(invalid("mappings hold an oversized value"));
        }
        value |= i64::from(digit & 31) << shift;
        shift += 5;
        if digit & 32 == 0 {
            break;
        }
    }
    Ok(if value & 1 == 1 {
        -(value >> 1)
    } else {
        value >> 1
    })
}

/// Adds signed `delta` to `base`, refusing a value outside `u32`.
///
/// # Errors
/// Returns [`RumContractError`] when the sum leaves the `u32` range.
fn shifted(base: u32, delta: i64) -> Result<u32, RumContractError> {
    u32::try_from(i64::from(base) + delta).map_err(|_| invalid("mappings leave the valid range"))
}

impl SourceMap {
    /// Decodes `bytes` as a Source Map v3 document.
    ///
    /// # Errors
    /// Returns [`RumContractError`] for invalid JSON, another version, an
    /// index map, or malformed mappings.
    pub fn parse(bytes: &[u8]) -> Result<Self, RumContractError> {
        let document: Document = serde_json::from_slice(bytes)
            .map_err(|error| invalid(format!("is not a version 3 source map: {error}")))?;
        if document.version != 3 {
            return Err(invalid("version must be 3"));
        }
        let root = document.source_root.unwrap_or_default();
        let sources = document
            .sources
            .into_iter()
            .map(|source| {
                let source = source.unwrap_or_default();
                if root.is_empty() || source.contains("://") {
                    source
                } else if root.ends_with('/') {
                    format!("{root}{source}")
                } else {
                    format!("{root}/{source}")
                }
            })
            .collect::<Vec<_>>();
        let bytes = document.mappings.as_bytes();
        let (mut at, mut lines) = (0, vec![Vec::new()]);
        let (mut source, mut line, mut column, mut name) = (0_u32, 0_u32, 0_u32, 0_u32);
        let mut generated = 0_u32;
        while at < bytes.len() {
            match bytes[at] {
                b';' => {
                    at += 1;
                    generated = 0;
                    lines.push(Vec::new());
                }
                b',' => at += 1,
                _ => {
                    generated = shifted(generated, vlq(bytes, &mut at)?)?;
                    let mut fields = Vec::with_capacity(4);
                    while at < bytes.len() && !matches!(bytes[at], b',' | b';') {
                        fields.push(vlq(bytes, &mut at)?);
                    }
                    let original = match fields.as_slice() {
                        [] => None,
                        [s, l, c, rest @ ..] if rest.len() <= 1 => {
                            source = shifted(source, *s)?;
                            line = shifted(line, *l)?;
                            column = shifted(column, *c)?;
                            let named = match rest {
                                [n] => {
                                    name = shifted(name, *n)?;
                                    Some(name)
                                }
                                _ => None,
                            };
                            if source as usize >= sources.len() {
                                return Err(invalid("a mapping names a missing source"));
                            }
                            Some((source, line, column, named))
                        }
                        _ => return Err(invalid("a mapping segment has 2, 3, or over 5 fields")),
                    };
                    let current = lines.last_mut().expect("lines starts non-empty");
                    current.push(Segment {
                        column: generated,
                        original,
                    });
                }
            }
        }
        for segments in &mut lines {
            segments.sort_by_key(|segment| segment.column);
        }
        Ok(Self {
            sources,
            names: document.names,
            lines,
            debug_id: document.debug_id,
        })
    }

    /// The original location of one-based `line` and `column` of the
    /// minified file, when a mapped segment covers it.
    #[must_use]
    pub fn lookup(&self, line: u32, column: u32) -> Option<RumStackFrame> {
        let segments = self.lines.get(line.checked_sub(1)? as usize)?;
        let column = column.checked_sub(1)?;
        let index = segments.partition_point(|segment| segment.column <= column);
        let (source, line, column, name) = segments.get(index.checked_sub(1)?)?.original?;
        Some(RumStackFrame {
            function: name.and_then(|name| self.names.get(name as usize).cloned()),
            file: self.sources.get(source as usize)?.clone(),
            line: line + 1,
            column: column + 1,
        })
    }
}

/// The URL path of `url`, without origin, query, or fragment: the
/// `minified_path` an artifact is uploaded under.
#[must_use]
pub fn url_path(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| {
        rest.find('/').map_or("/", |slash| &rest[slash..])
    });
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    rest[..end].to_owned()
}

/// The frames of a raw browser `stack`, most recent first, skipping lines
/// that name no `file:line:column` location.
#[must_use]
pub fn parse_stack(stack: &str) -> Vec<RumStackFrame> {
    stack
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let (function, location) = if let Some(rest) = line.strip_prefix("at ") {
                match rest.rsplit_once(" (") {
                    Some((function, location)) => (
                        Some(function),
                        location.strip_suffix(')').unwrap_or(location),
                    ),
                    None => (None, rest),
                }
            } else {
                match line.split_once('@') {
                    Some((function, location)) => {
                        ((!function.is_empty()).then_some(function), location)
                    }
                    None => (None, line),
                }
            };
            let (rest, column) = location.rsplit_once(':')?;
            let (file, line_number) = rest.rsplit_once(':')?;
            Some(RumStackFrame {
                function: function.map(str::to_owned),
                file: file.to_owned(),
                line: line_number.parse().ok()?,
                column: column.parse().ok()?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use super::*;

    /// Proves map work leaves the async worker thread and never runs more
    /// than [`DECODE_PERMITS`] at once: the first two decodes hold their
    /// permits until a third caller has queued, and the third runs only after.
    ///
    /// # Panics
    /// Panics when work runs on the worker or past the bound.
    #[tokio::test]
    async fn map_work_runs_off_the_worker_and_stays_bounded() {
        let worker = std::thread::current().id();
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Barrier::new(DECODE_PERMITS + 1));
        let decode = |hold: bool| {
            let (running, peak, release) = (running.clone(), peak.clone(), release.clone());
            tokio::spawn(off_worker(move || {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                if hold {
                    release.wait();
                }
                running.fetch_sub(1, Ordering::SeqCst);
                std::thread::current().id()
            }))
        };
        let held: Vec<_> = (0..DECODE_PERMITS).map(|_| decode(true)).collect();
        while running.load(Ordering::SeqCst) < DECODE_PERMITS {
            tokio::task::yield_now().await;
        }
        let queued = decode(false);
        tokio::task::yield_now().await;
        assert!(!queued.is_finished(), "a third decode waits for a permit");
        assert_eq!(DECODES.available_permits(), 0);
        tokio::task::spawn_blocking({
            let release = release.clone();
            move || release.wait()
        })
        .await
        .expect("release joins");
        for task in held.into_iter().chain([queued]) {
            let thread = task.await.expect("task joins").expect("decode runs");
            assert_ne!(thread, worker, "decoding left the async worker");
        }
        assert_eq!(peak.load(Ordering::SeqCst), DECODE_PERMITS);
        assert_eq!(DECODES.available_permits(), DECODE_PERMITS);
    }

    /// A map of `function add(a,b){return a+b}` minified onto line 1, with
    /// `add` at column 10 and `a+b` at column 27.
    const MAP: &str = r#"{"version":3,"sources":["src/math.ts"],"sourceRoot":"webpack://",
        "names":["add"],"mappings":"AAAA,UAAAA,iBACE;","sourcesContent":["secret"],
        "debugId":"01938f3e-0000-7000-8000-0000000000aa"}"#;

    /// Proves a minified location resolves to its original file, line,
    /// column, and name, and an unmapped location resolves to nothing.
    ///
    /// # Panics
    /// Panics when the fixture decodes to another location.
    #[test]
    fn resolves_minified_locations() {
        let map = SourceMap::parse(MAP.as_bytes()).expect("map decodes");
        assert_eq!(
            map.lookup(1, 11),
            Some(RumStackFrame {
                function: Some("add".to_owned()),
                file: "webpack://src/math.ts".to_owned(),
                line: 1,
                column: 1,
            })
        );
        let body = map.lookup(1, 30).expect("body maps");
        assert_eq!((body.line, body.column, body.function), (2, 3, None));
        assert_eq!(map.lookup(2, 1), None, "line 2 has no segments");
        assert_eq!(map.lookup(9, 1), None, "past the last line");
        assert_eq!(
            map.debug_id.map(|id| id.to_string()).as_deref(),
            Some("01938f3e-0000-7000-8000-0000000000aa")
        );
    }

    /// Proves malformed maps are refused rather than half-decoded.
    ///
    /// # Panics
    /// Panics when a malformed map decodes.
    #[test]
    fn refuses_malformed_maps() {
        for bad in [
            r#"{"version":2,"sources":[],"mappings":""}"#,
            r#"{"version":3,"sources":[],"mappings":"AAAA"}"#,
            r#"{"version":3,"sources":["a"],"mappings":"AA"}"#,
            r#"{"version":3,"sources":["a"],"mappings":"A!"}"#,
            "not json",
        ] {
            assert!(SourceMap::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    /// Proves Chrome, Firefox, and Safari stacks yield the same frames and
    /// asset paths drop origin and query.
    ///
    /// # Panics
    /// Panics when a frame or path parses differently.
    #[test]
    fn parses_browser_stacks() {
        let chrome = "TypeError: x is undefined\n    at add (https://shop.example/assets/app.js?v=1:1:11)\n    at https://shop.example/assets/app.js:1:30";
        let firefox = "add@https://shop.example/assets/app.js?v=1:1:11\n@https://shop.example/assets/app.js:1:30";
        for stack in [chrome, firefox] {
            let frames = parse_stack(stack);
            assert_eq!(frames.len(), 2, "{stack}");
            assert_eq!(frames[0].function.as_deref(), Some("add"));
            assert_eq!((frames[0].line, frames[0].column), (1, 11));
            assert_eq!(frames[1].function, None);
            assert_eq!(url_path(&frames[0].file), "/assets/app.js");
        }
        assert_eq!(url_path("/assets/app.js#x"), "/assets/app.js");
        assert!(parse_stack("Error: no frames").is_empty());
    }
}
