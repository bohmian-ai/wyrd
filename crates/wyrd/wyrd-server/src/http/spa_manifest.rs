// Single-owner, dependency-free embedded SPA HTML script and asset
// validation shared by `build.rs`, `wyrd_server::http::spa`, and integration
// harnesses (`wyrd-server` and `wyrd-cli`).

/// Return whether `asset_bytes` looks like an HTML document fallback rather
/// than a compiled JavaScript bundle (catching HTML written into a `.js` file
/// whose filename-derived MIME header is still `text/javascript`).
#[must_use]
pub fn looks_like_html_fallback(asset_bytes: &[u8], root_bytes: &[u8]) -> bool {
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

/// Return whether `path` is a hashed Vite JavaScript bundle under `/assets/`.
#[must_use]
pub fn is_hashed_js_asset(path: &str) -> bool {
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

/// Extract the first hashed local `/assets/*-*.js` or `/assets/*-*.mjs` `src`
/// attribute value from an HTML document's `<script ...>` start tags.
///
/// Enforces tag-name boundaries (`<script` followed by whitespace or `>`) and
/// exact attribute-name matching (`src` only, never `data-src` or other
/// suffixed attributes).
#[must_use]
pub fn extract_spa_script(html: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let lower = html.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(rel_start) = lower[offset..].find("<script") {
        let tag_start = offset + rel_start;
        let after_keyword = tag_start + "<script".len();
        let boundary_ok = bytes
            .get(after_keyword)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>');
        let Some(tag_end) = find_html_tag_end(bytes, after_keyword) else {
            break;
        };
        offset = tag_end + 1;
        if !boundary_ok {
            continue;
        }
        let attrs = &html[after_keyword..tag_end];
        if let Some(src) = find_exact_attr(attrs, "src") {
            let clean = src.split(['?', '#']).next().unwrap_or(src);
            if is_hashed_js_asset(clean) {
                return Some(clean.to_owned());
            }
        }
    }
    None
}

/// Locate the closing `>` of an HTML start tag while ignoring `>` inside quoted
/// attribute values.
fn find_html_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            Some(_) | None => {}
        }
        i += 1;
    }
    None
}

/// Parse HTML start-tag attributes and return the value of the first exact
/// ASCII-case-insensitive match for `target_name`.
fn find_exact_attr<'a>(attrs: &'a str, target_name: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1; // consume '='
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let value = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != q {
                i += 1;
            }
            let val = &attrs[val_start..i];
            if i < len {
                i += 1; // consume closing quote
            }
            val
        } else {
            let val_start = i;
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            &attrs[val_start..i]
        };
        if name.eq_ignore_ascii_case(target_name) {
            return Some(value);
        }
    }
    None
}
