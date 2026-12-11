//! Bounded search, paging, and argument validation over a tool catalog.
//!
//! Public MCP and hosted Agent sessions both keep a large catalog out of the
//! model's initial context and let it search concise records, describe one
//! entry, and invoke one entry by ID. [`Catalog`] is the shared mechanism:
//! deterministic lexical search with opaque continuation cursors, exact
//! lookup, and validation of an invocation's arguments against the selected
//! entry's own schema. It owns no execution and grants nothing; each
//! boundary keeps its own catalog, visibility, and dispatch.

use std::sync::OnceLock;

use jsonschema::Validator;
use serde_json::Value;
use wyrd_spec::discovery::{DEFAULT_SEARCH_LIMIT, Effect, MAX_QUERY_CHARS, MAX_SEARCH_LIMIT};

/// Most schema violations one refusal lists.
const MAX_VIOLATIONS: usize = 5;

/// What search and describe know about one entry.
#[derive(Debug, Clone)]
pub struct Entry {
    /// The stable ID an invocation names.
    pub id: String,
    /// One-line summary search returns.
    pub summary: String,
    /// Exact-match filter group: an MCP namespace or a tool source.
    pub group: String,
    /// Read or write.
    pub effect: Effect,
    /// The argument schema invocations are validated against.
    pub input_schema: Value,
}

/// One catalog entry with its search text and lazily compiled validator.
struct Item<T> {
    /// The searchable description.
    entry: Entry,
    /// What the owning boundary dispatches with.
    value: T,
    /// Lowercased ID.
    id: String,
    /// Lowercased summary.
    summary: String,
    /// Lowercased word tokens of the ID and summary.
    tokens: Vec<String>,
    /// The compiled argument validator, or why the schema does not compile;
    /// compiled once on first use and kept for the catalog's lifetime.
    validator: OnceLock<Result<Validator, String>>,
}

/// An immutable catalog sorted by ID.
///
/// Build it once per binding lifetime: per process for public MCP, per
/// attempt for a hosted session. Validators compile at most once per entry.
pub struct Catalog<T> {
    /// Entries in ID order.
    items: Vec<Item<T>>,
}

/// One search or browse request.
#[derive(Debug, Clone, Copy, Default)]
pub struct Search<'a> {
    /// Words or an exact ID; `None` or blank browses by ID.
    pub query: Option<&'a str>,
    /// Keep only this exact group.
    pub group: Option<&'a str>,
    /// Keep only this effect.
    pub effect: Option<Effect>,
    /// Page size; `None` is the default.
    pub limit: Option<u32>,
    /// A previous page's continuation.
    pub cursor: Option<&'a str>,
}

/// One page of matches.
pub struct Page<'a, T> {
    /// Matches in rank order.
    pub items: Vec<(&'a Entry, &'a T)>,
    /// Continuation when more matches remain.
    pub next_cursor: Option<String>,
}

/// Why a search request was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SearchError {
    /// The query is longer than [`MAX_QUERY_CHARS`].
    #[error("query is longer than {MAX_QUERY_CHARS} characters")]
    QueryTooLong,
    /// The limit is zero or above [`MAX_SEARCH_LIMIT`].
    #[error("limit must be between 1 and {MAX_SEARCH_LIMIT}")]
    Limit,
    /// The cursor was not issued for this query, filters, and catalog.
    #[error("cursor does not continue this search; repeat the search without a cursor to restart")]
    Cursor,
}

impl<T> Catalog<T> {
    /// A catalog of `entries`, sorted by ID.
    ///
    /// # Errors
    /// Returns the repeated ID when two entries share one.
    pub fn new(entries: impl IntoIterator<Item = (Entry, T)>) -> Result<Self, String> {
        let mut items: Vec<Item<T>> = entries
            .into_iter()
            .map(|(entry, value)| {
                let id = entry.id.to_lowercase();
                let summary = entry.summary.to_lowercase();
                let tokens = words(&id)
                    .chain(words(&summary))
                    .map(str::to_owned)
                    .collect();
                Item {
                    entry,
                    value,
                    id,
                    summary,
                    tokens,
                    validator: OnceLock::new(),
                }
            })
            .collect();
        items.sort_by(|a, b| a.entry.id.cmp(&b.entry.id));
        if let Some(pair) = items
            .windows(2)
            .find(|pair| pair[0].entry.id == pair[1].entry.id)
        {
            return Err(pair[0].entry.id.clone());
        }
        Ok(Self { items })
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the catalog has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Every entry in ID order.
    pub fn iter(&self) -> impl Iterator<Item = (&Entry, &T)> {
        self.items.iter().map(|item| (&item.entry, &item.value))
    }

    /// The entry with exactly this ID.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<(&Entry, &T)> {
        self.position(id)
            .map(|at| (&self.items[at].entry, &self.items[at].value))
    }

    /// Where exactly `id` sits.
    fn position(&self, id: &str) -> Option<usize> {
        self.items
            .binary_search_by(|item| item.entry.id.as_str().cmp(id))
            .ok()
    }

    /// Check `arguments` against entry `id`'s input schema.
    ///
    /// The schema compiles on first use and never fetches a remote
    /// reference. A refusal lists at most five violations by argument path
    /// and schema keyword, never the supplied values.
    ///
    /// # Errors
    /// Returns the violations, that `id` is not catalogued, or that its
    /// schema does not compile.
    pub fn validate(&self, id: &str, arguments: &Value) -> Result<(), String> {
        let item = self
            .position(id)
            .map(|at| &self.items[at])
            .ok_or_else(|| format!("{id} is not in this catalog"))?;
        let validator = item
            .validator
            .get_or_init(|| {
                jsonschema::validator_for(&item.entry.input_schema).map_err(|error| {
                    format!("the argument schema of {id} does not compile: {error}")
                })
            })
            .as_ref()?;
        let violations: Vec<String> = validator
            .iter_errors(arguments)
            .take(MAX_VIOLATIONS + 1)
            .map(|error| {
                let at = error.instance_path().to_string();
                let path = if at.is_empty() { "/" } else { &at };
                let detail = match error.kind() {
                    jsonschema::error::ValidationErrorKind::Type { kind } => match kind {
                        jsonschema::error::TypeKind::Single(single) => {
                            format!("expected `{single}` (violates `type`)")
                        }
                        jsonschema::error::TypeKind::Multiple(types) => {
                            let names: Vec<String> =
                                types.into_iter().map(|t| t.to_string()).collect();
                            format!("expected one of [{}] (violates `type`)", names.join(", "))
                        }
                    },
                    jsonschema::error::ValidationErrorKind::Required { property } => {
                        format!("missing required property {property} (violates `required`)")
                    }
                    jsonschema::error::ValidationErrorKind::AdditionalProperties { .. } => {
                        let schema_ptr = error.schema_path().as_str();
                        let parent_ptr = schema_ptr
                            .strip_suffix("/additionalProperties")
                            .unwrap_or("");
                        let allowed = item
                            .entry
                            .input_schema
                            .pointer(parent_ptr)
                            .and_then(|node| node.get("properties"))
                            .and_then(Value::as_object)
                            .map(|props| {
                                let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
                                keys.sort_unstable();
                                keys.join(", ")
                            });
                        match allowed {
                            Some(keys) if !keys.is_empty() => format!(
                                "unexpected property; allowed properties: [{keys}] (violates `additionalProperties`)"
                            ),
                            _ => "violates `additionalProperties`".to_owned(),
                        }
                    }
                    _ => format!("violates `{}`", error.kind().keyword()),
                };
                format!("at `{path}`: {detail} (schema `{}`)", error.schema_path())
            })
            .collect();
        if violations.is_empty() {
            return Ok(());
        }
        let more = if violations.len() > MAX_VIOLATIONS {
            "; and more"
        } else {
            ""
        };
        Err(format!(
            "arguments for {id} do not match its input schema: {}{more}",
            violations[..violations.len().min(MAX_VIOLATIONS)].join("; ")
        ))
    }

    /// One page of entries `visible` admits matching `search`.
    ///
    /// A blank query lists by ID. Otherwise an exact ID ranks first, then an
    /// ID or summary containing the whole query, then entries matching more
    /// query words (a word matches an ID or summary word it prefixes), each
    /// rank ordered by ID; entries matching no word are left out. The
    /// cursor binds the query, filters, and the matched IDs, so a different
    /// search or a changed catalog refuses it instead of mixing listings.
    ///
    /// # Errors
    /// Returns [`SearchError`] for an over-long query, an out-of-range
    /// limit, or a cursor that does not continue this search.
    pub fn search(
        &self,
        search: &Search<'_>,
        visible: impl Fn(&T) -> bool,
    ) -> Result<Page<'_, T>, SearchError> {
        let query = search.query.unwrap_or_default().trim();
        if query.chars().count() > MAX_QUERY_CHARS {
            return Err(SearchError::QueryTooLong);
        }
        let limit = search.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
        if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
            return Err(SearchError::Limit);
        }
        let query = query.to_lowercase();
        let wanted: Vec<&str> = words(&query).collect();
        let mut matches: Vec<(u8, usize, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                search.group.is_none_or(|group| item.entry.group == group)
                    && search
                        .effect
                        .is_none_or(|effect| item.entry.effect == effect)
                    && visible(&item.value)
            })
            .filter_map(|(at, item)| {
                if query.is_empty() {
                    return Some((0, 0, at));
                }
                if item.id == query {
                    return Some((0, 0, at));
                }
                if item.id.contains(&query) || item.summary.contains(&query) {
                    return Some((1, 0, at));
                }
                let matched = wanted
                    .iter()
                    .filter(|word| item.tokens.iter().any(|token| token.starts_with(*word)))
                    .count();
                (matched > 0).then_some((2, usize::MAX - matched, at))
            })
            .collect();
        matches.sort_unstable();
        let fingerprint = fingerprint(
            [
                query.as_str(),
                search.group.unwrap_or_default(),
                search.effect.map_or("", Effect::as_str),
            ]
            .into_iter()
            .chain(
                matches
                    .iter()
                    .map(|&(.., at)| self.items[at].entry.id.as_str()),
            ),
        );
        let start = match search.cursor {
            None => 0,
            Some(cursor) => cursor
                .split_once('-')
                .and_then(|(offset, mark)| {
                    let offset: usize = offset.parse().ok()?;
                    let mark = u64::from_str_radix(mark, 16).ok()?;
                    (mark == fingerprint && offset < matches.len()).then_some(offset)
                })
                .ok_or(SearchError::Cursor)?,
        };
        let end = matches.len().min(start + limit as usize);
        Ok(Page {
            items: matches[start..end]
                .iter()
                .map(|&(.., at)| (&self.items[at].entry, &self.items[at].value))
                .collect(),
            next_cursor: (end < matches.len()).then(|| format!("{end}-{fingerprint:016x}")),
        })
    }
}

/// The non-empty alphanumeric words of `text`.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// A stable 64-bit FNV-1a digest of `parts`, each terminated by a zero byte.
fn fingerprint<'a>(parts: impl Iterator<Item = &'a str>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.bytes().chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wyrd_spec::discovery::Effect;

    use super::{Catalog, Entry, Search, SearchError};

    /// A catalog entry for `id`, grouped by the segment before its first
    /// dot, with a fixed object input schema and no binding payload.
    fn entry(id: &str, summary: &str, effect: Effect) -> (Entry, ()) {
        let group = id.split_once('.').map_or(id, |(group, _)| group).to_owned();
        (
            Entry {
                id: id.to_owned(),
                summary: summary.to_owned(),
                group,
                effect,
                input_schema: json!({
                    "type": "object",
                    "properties": {"name": {"type": "string"}, "count": {"type": "integer"}},
                    "required": ["name"],
                    "additionalProperties": false
                }),
            },
            (),
        )
    }

    /// A fixed five-entry catalog with reads and a write across three
    /// groups, listed out of ID order so tests observe the catalog's sort.
    ///
    /// # Panics
    /// Panics if the fixed entries repeat an ID, which they never do.
    fn catalog() -> Catalog<()> {
        Catalog::new([
            entry(
                "gateway.put_fallback_policy",
                "Replace the fallback policy",
                Effect::Write,
            ),
            entry(
                "gateway.get_fallback_policy",
                "Read the fallback policy",
                Effect::Read,
            ),
            entry(
                "verification.list_publications",
                "Page publications",
                Effect::Read,
            ),
            entry("cards.get", "Read a Card", Effect::Read),
            entry("cards.list", "List Cards", Effect::Read),
        ])
        .expect("unique IDs")
    }

    /// The entry IDs of `page`, in page order.
    fn ids(page: &super::Page<'_, ()>) -> Vec<String> {
        page.items
            .iter()
            .map(|(entry, ())| entry.id.clone())
            .collect()
    }

    /// Browsing pages every visible entry in ID order exactly once, and a
    /// search ranks an exact ID, then a phrase, then word matches.
    #[test]
    fn search_ranks_deterministically_and_pages_everything() {
        let catalog = catalog();
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = catalog
                .search(
                    &Search {
                        limit: Some(2),
                        cursor: cursor.as_deref(),
                        ..Search::default()
                    },
                    |()| true,
                )
                .expect("page");
            seen.extend(ids(&page));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let mut sorted: Vec<String> = catalog.iter().map(|(e, ())| e.id.clone()).collect();
        sorted.sort();
        assert_eq!(seen, sorted);

        let exact = catalog
            .search(
                &Search {
                    query: Some("cards.get"),
                    ..Search::default()
                },
                |()| true,
            )
            .expect("search");
        assert_eq!(ids(&exact)[0], "cards.get");
        let words = catalog
            .search(
                &Search {
                    query: Some("fallback polic"),
                    ..Search::default()
                },
                |()| true,
            )
            .expect("search");
        assert_eq!(
            ids(&words),
            ["gateway.get_fallback_policy", "gateway.put_fallback_policy"]
        );
        let publication = catalog
            .search(
                &Search {
                    query: Some("publication"),
                    ..Search::default()
                },
                |()| true,
            )
            .expect("search");
        assert_eq!(ids(&publication), ["verification.list_publications"]);
        let writes = catalog
            .search(
                &Search {
                    effect: Some(Effect::Write),
                    group: Some("gateway"),
                    ..Search::default()
                },
                |()| true,
            )
            .expect("search");
        assert_eq!(ids(&writes), ["gateway.put_fallback_policy"]);
        let none = catalog
            .search(
                &Search {
                    query: Some("zzz"),
                    ..Search::default()
                },
                |()| true,
            )
            .expect("search");
        assert!(none.items.is_empty() && none.next_cursor.is_none());
    }

    /// A cursor continues only the search that issued it; bad limits and
    /// long queries are refused.
    #[test]
    fn search_refuses_foreign_cursors_and_bounds() {
        let catalog = catalog();
        let first = catalog
            .search(
                &Search {
                    limit: Some(1),
                    ..Search::default()
                },
                |()| true,
            )
            .expect("page");
        let cursor = first.next_cursor.expect("more");
        for search in [
            Search {
                query: Some("cards"),
                limit: Some(1),
                cursor: Some(&cursor),
                ..Search::default()
            },
            Search {
                cursor: Some("garbage"),
                ..Search::default()
            },
            Search {
                cursor: Some("99-0"),
                ..Search::default()
            },
        ] {
            assert_eq!(
                catalog.search(&search, |()| true).err(),
                Some(SearchError::Cursor)
            );
        }
        let narrowed = catalog.search(
            &Search {
                limit: Some(1),
                cursor: Some(&cursor),
                ..Search::default()
            },
            |()| false,
        );
        assert_eq!(
            narrowed.err(),
            Some(SearchError::Cursor),
            "visibility changed"
        );
        for limit in [0, 21] {
            let search = Search {
                limit: Some(limit),
                ..Search::default()
            };
            assert_eq!(
                catalog.search(&search, |()| true).err(),
                Some(SearchError::Limit)
            );
        }
        let long = "a".repeat(257);
        let search = Search {
            query: Some(&long),
            ..Search::default()
        };
        assert_eq!(
            catalog.search(&search, |()| true).err(),
            Some(SearchError::QueryTooLong)
        );
    }

    /// Validation refuses by path and keyword without echoing values, and
    /// duplicate IDs are refused at construction.
    #[test]
    fn validation_names_paths_not_values() {
        let catalog = catalog();
        assert!(catalog.validate("cards.get", &json!({"name": "x"})).is_ok());
        let refused = catalog
            .validate(
                "cards.get",
                &json!({"name": "s3cr3t-value", "count": "s3cr3t-count", "extra": 1}),
            )
            .expect_err("invalid");
        assert!(
            refused.contains("/count") && refused.contains("`type`"),
            "{refused}"
        );
        assert!(!refused.contains("s3cr3t"), "{refused}");
        assert!(catalog.validate("missing", &json!({})).is_err());
        let duplicate = Catalog::new([
            entry("cards.get", "a", Effect::Read),
            entry("cards.get", "b", Effect::Read),
        ]);
        assert_eq!(duplicate.err().as_deref(), Some("cards.get"));
    }
}
