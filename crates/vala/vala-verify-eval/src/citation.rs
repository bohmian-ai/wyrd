//! Original evidence and the rules that accept or reject its citations.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use serde_json::{Map, Value};
use wyrd_spec::card::verifier::InputSlot;
use wyrd_spec::card::verifier::pull_request::PULL_REQUEST_SOURCE;
use wyrd_spec::ids::SlotName;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::execution::{
    Citation, InputDeclaration, Locator, Producer, RejectedCitation,
};

use crate::error::{BlockError, EngineError};

/// Reads, admits and locates the original evidence one execution pinned.
///
/// The host owns storage and tenancy. The graph, code checks and Agent
/// checks share one reader, so all of them judge the same originals.
#[async_trait]
pub trait EvidenceReader: Send + Sync {
    /// Classify each of `citations`, whose slots the engine has already
    /// found reachable, against its slot's pinned original evidence: the
    /// rejection reason of each, in order, `None` for one that names a
    /// pinned slot and, when it has a locator, a location in it, and, when
    /// it has a quote, text occurring exactly once there
    /// ([`Citation::quote_rejection`]). A whole-source citation without a
    /// quote is never located.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] or [`BlockError::Busy`] when cited
    /// evidence cannot be read now; a known-invalid citation is a rejection
    /// reason, never an error.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError>;

    /// The inventory paths of exact Artifact `card` that `path` selects:
    /// that file, every file beneath that directory on `/` boundaries, or
    /// with `None` every file, in path order.
    ///
    /// The graph calls it for each fixed workspace attachment before
    /// admission. The default mounts no Artifact files.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an unreadable Card or a selection
    /// matching no file and [`BlockError::Retryable`] when the registry is
    /// unavailable.
    async fn select(
        &self,
        _card: &CardRef,
        _path: Option<&str>,
    ) -> Result<Vec<String>, BlockError> {
        Err(BlockError::Terminal {
            reason: "this host mounts no Artifact files".to_owned(),
        })
    }

    /// Admit an execution's whole pinned `evidence` against its declared
    /// `slots` before any block runs.
    ///
    /// `evidence` holds the caller's slots plus one undeclared slot per
    /// fixed Artifact attachment file; every admitted slot is citable. It is
    /// the run's one evidence backing: a reader that keeps it for later
    /// citations keeps an [`Arc::downgrade`] view, so the engine moves the
    /// evidence uncopied into its outcome once every block has settled.
    ///
    /// The graph calls it once, after its own slot validation, for checks
    /// only the host can make, such as a registered Artifact file's format
    /// and size or a combined input-file bound. The default admits
    /// everything.
    ///
    /// # Errors
    /// Returns [`EngineError::InputInvalid`] or [`EngineError::InputTooLarge`]
    /// for evidence the host refuses and [`EngineError::EvidenceUnavailable`]
    /// when it cannot decide now.
    async fn admit(
        &self,
        _slots: &BTreeMap<SlotName, InputSlot>,
        _evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
    ) -> Result<(), EngineError> {
        Ok(())
    }

    /// The exact sources this execution's tools read beyond its pinned
    /// evidence, each under the slot their issued references name.
    ///
    /// The graph adds them to the outcome's evidence once every block has
    /// settled, so a recorded citation of one keeps naming the exact
    /// original. The default reads none.
    fn consumed(&self) -> BTreeMap<SlotName, InputDeclaration> {
        BTreeMap::new()
    }

    /// The part of [`Self::consumed`] the tools of the attempt `producer`
    /// read, each source only for the first attempt that read it.
    ///
    /// The graph charges it against what that attempt was admitted with, so
    /// a source read by nobody the reader can name belongs to every attempt.
    /// The default names none and returns everything: it may refuse an
    /// attempt for what another read, and never lets one exceed its maximum.
    fn consumed_by(&self, _producer: &Producer) -> BTreeMap<SlotName, InputDeclaration> {
        self.consumed()
    }
}

/// The evidence references one Agent attempt's tools issued, each naming
/// the canonical original-source citation of a passage a tool returned.
///
/// A check whose Verdict cites by reference names these IDs; the Agent
/// executor resolves them before the session drops. IDs carry a random
/// per-attempt scope, so another attempt's, check's, or tenant's ID never
/// resolves here, and a retried attempt starts with none. Clones share one
/// collection.
#[derive(Clone)]
pub struct EvidenceReferences {
    /// The random prefix of every ID this attempt issues.
    scope: Arc<str>,
    /// Issued citations; an ID's suffix is its index.
    // ponytail: unbounded beyond the tool call and result limits that bound
    // how many passages an attempt can be shown; cap it if those grow.
    issued: Arc<Mutex<Vec<Citation>>>,
}

impl Default for EvidenceReferences {
    /// An empty collection with a fresh random scope.
    fn default() -> Self {
        Self::new()
    }
}

impl EvidenceReferences {
    /// An empty collection with a fresh random scope.
    #[must_use]
    pub fn new() -> Self {
        // A UUIDv7 leads with its timestamp; the scope takes its random tail.
        let scope = uuid::Uuid::now_v7().simple().to_string();
        Self {
            scope: Arc::from(&scope[20..]),
            issued: Arc::default(),
        }
    }

    /// Offer the next ID for `citation` to `emit`, which returns whether it
    /// showed the passage; only a shown passage's ID is issued, so every
    /// issued ID was returned to the model.
    pub fn issue_with(&self, citation: &Citation, emit: impl FnOnce(&str) -> bool) -> bool {
        let mut issued = self.issued.lock().unwrap_or_else(PoisonError::into_inner);
        let id = format!("ref-{}-{}", self.scope, issued.len() + 1);
        let shown = emit(&id);
        if shown {
            issued.push(citation.clone());
        }
        shown
    }

    /// The citation `reference` names, when this attempt issued it.
    #[must_use]
    pub fn resolve(&self, reference: &str) -> Option<Citation> {
        let index: usize = reference
            .strip_prefix("ref-")?
            .strip_prefix(&*self.scope)?
            .strip_prefix('-')?
            .parse()
            .ok()?;
        let issued = self.issued.lock().unwrap_or_else(PoisonError::into_inner);
        issued.get(index.checked_sub(1)?).cloned()
    }
}

/// Replace each `{reference}` citation of a reference-citing check's
/// `answer` with the canonical citation `references` issued under it, in
/// the declared form, a whole-source citation spelling its `null` locator,
/// and return the slots those citations name.
///
/// Anything that is not a reference object is left for the declared schema
/// to refuse. An issued reference names a passage this attempt's own tools
/// showed it, so its slot is evidence the check reached, even one its
/// bindings did not supply, such as an Artifact original it discovered and
/// opened.
///
/// # Errors
/// Returns [`BlockError::Terminal`], which makes the requirement
/// inconclusive, for a reference this attempt's tools did not issue, such
/// as an invented, another attempt's, or an expired one. The reason never
/// echoes it, since it is model output.
pub fn resolve_references(
    answer: Option<&mut Map<String, Value>>,
    references: Option<&EvidenceReferences>,
) -> Result<BTreeSet<SlotName>, BlockError> {
    let mut consumed = BTreeSet::new();
    let Some(citations) = answer
        .and_then(|answer| answer.get_mut("citations"))
        .and_then(Value::as_array_mut)
    else {
        return Ok(consumed);
    };
    for citation in citations {
        let Some(reference) = citation.get("reference").and_then(Value::as_str) else {
            continue;
        };
        let resolved = references
            .and_then(|references| references.resolve(reference))
            .ok_or_else(|| BlockError::Terminal {
                reason: "the check response cites a reference its evidence tools did not return"
                    .to_owned(),
            })?;
        let locator = resolved
            .locator
            .as_ref()
            .map_or(Value::Null, |locator| serde_json::json!(locator));
        let quote = citation.get("quote").cloned().unwrap_or(Value::Null);
        *citation = serde_json::json!({"slot": resolved.slot, "locator": locator, "quote": quote});
        consumed.insert(resolved.slot);
    }
    Ok(consumed)
}

/// The rejection reason of each of `citations`, in order, `None` for an
/// accepted one: its slot must be one of `sources`, the original evidence
/// the check reaches, and its locator and quote must name a location and
/// text there. A [`PULL_REQUEST_SOURCE`] citation is located only by a JSON
/// pointer into `pull_request`, the execution's retained extraction, and
/// any other through `evidence` when a reader is installed. A whole-source
/// citation without a quote is never located, and each citation is
/// classified on its own.
///
/// # Errors
/// Returns the reader's [`BlockError::Retryable`] or [`BlockError::Busy`]
/// when cited evidence cannot be read now, never a rejection.
pub async fn citation_reasons(
    evidence: Option<&dyn EvidenceReader>,
    citations: &[Citation],
    sources: &BTreeSet<SlotName>,
    pull_request: Option<&Value>,
) -> Result<Vec<Option<String>>, BlockError> {
    let mut reasons = Vec::with_capacity(citations.len());
    let mut pinned = Vec::new();
    for (at, citation) in citations.iter().enumerate() {
        let reason = if !sources.contains(&citation.slot) {
            Some(format!(
                "slot {} is not evidence this check reaches",
                citation.slot
            ))
        } else if let Some(extraction) =
            pull_request.filter(|_| citation.slot.as_str() == PULL_REQUEST_SOURCE)
        {
            let cited = match &citation.locator {
                None => Ok(None),
                Some(Locator::JsonPointer(pointer)) => extraction
                    .pointer(pointer)
                    .map(Some)
                    .ok_or_else(|| format!("slot {PULL_REQUEST_SOURCE} has no location {pointer}")),
                Some(_) => Err(format!(
                    "slot {PULL_REQUEST_SOURCE} is located only by json_pointer"
                )),
            };
            match (cited, citation.quote.as_deref()) {
                (Err(reason), _) => Some(reason),
                (Ok(_), None) => None,
                // A quote is matched in the string its pointer names.
                (Ok(cited), Some(quote)) => citation.quote_rejection(
                    cited
                        .and_then(Value::as_str)
                        .map_or(0, |text| Citation::occurrences(text, quote)),
                ),
            }
        } else {
            pinned.push(at);
            None
        };
        reasons.push(reason);
    }
    if let Some(reader) = evidence.filter(|_| !pinned.is_empty()) {
        let asked: Vec<&Citation> = pinned.iter().map(|&at| &citations[at]).collect();
        for (at, reason) in pinned.iter().zip(reader.validate(&asked).await?) {
            reasons[*at] = reason;
        }
    }
    Ok(reasons)
}

/// Classify every citation an Agent or code check supplied, returning
/// the accepted ones in order and each rejected one with its reason.
///
/// A citation is accepted when its slot is an original source the check
/// reaches and its locator, when it has one, names a location there: a
/// citation of the [`PULL_REQUEST_SOURCE`] slot is located only by a JSON
/// pointer into this execution's retained `pull_request` extraction, and
/// any other through `evidence` when a reader is installed. A
/// whole-source citation is never located. Each citation is classified
/// on its own, so one rejection never hides another accepted reference,
/// and the verdict is never changed.
///
/// # Errors
/// Returns the reader's [`BlockError::Retryable`] or
/// [`BlockError::Busy`] when cited evidence cannot be read now, never a
/// rejection.
pub async fn classify_citations(
    evidence: Option<&dyn EvidenceReader>,
    citations: Vec<Citation>,
    sources: &BTreeSet<SlotName>,
    pull_request: Option<&Value>,
) -> Result<(Vec<Citation>, Vec<RejectedCitation>), BlockError> {
    let reasons = citation_reasons(evidence, &citations, sources, pull_request).await?;
    let mut accepted = Vec::with_capacity(citations.len());
    let mut rejected = Vec::new();
    for (citation, reason) in citations.into_iter().zip(reasons) {
        match reason {
            None => accepted.push(citation),
            Some(reason) => rejected.push(RejectedCitation { citation, reason }),
        }
    }
    Ok((accepted, rejected))
}

#[cfg(test)]
mod tests {
    //! Issued references and citation classification.

    use serde_json::json;

    use super::*;

    /// Each attempt's references are its own: IDs issued concurrently from
    /// many threads are unique and resolve to their own citation, a clone
    /// shares them, and no other attempt's collection, whether concurrent,
    /// another check's or tenant's, or a retry's fresh one, resolves them.
    /// A passage `emit` does not show issues nothing.
    ///
    /// # Panics
    /// Panics when an ID repeats, resolves to another citation, or resolves
    /// outside its own attempt.
    #[test]
    fn references_resolve_only_in_the_attempt_that_issued_them() {
        let line = |n: u32| Citation {
            slot: SlotName::new("evidence").expect("slot"),
            locator: Some(Locator::Lines { start: n, end: n }),
            quote: None,
        };
        let [mine, other] = [EvidenceReferences::new(), EvidenceReferences::new()];
        let attempts = [&mine, &other];
        // Each ID with its citation and the index of the attempt that issued it.
        let issued: Vec<(String, Citation, usize)> = std::thread::scope(|scope| {
            let workers: Vec<_> = (1..=8)
                .map(|n| {
                    let (mine, other) = (mine.clone(), other.clone());
                    scope.spawn(move || {
                        let mut ids = Vec::new();
                        for (attempt, references) in [&mine, &other].into_iter().enumerate() {
                            references.issue_with(&line(n), |id| {
                                ids.push((id.to_owned(), line(n), attempt));
                                true
                            });
                        }
                        ids
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().expect("issues"))
                .collect()
        });
        let ids: std::collections::BTreeSet<&str> =
            issued.iter().map(|(id, ..)| id.as_str()).collect();
        assert_eq!(ids.len(), 16, "every issued ID is unique");
        for (id, citation, attempt) in &issued {
            let (owner, outsider) = (attempts[*attempt], attempts[1 - attempt]);
            assert_eq!(owner.resolve(id).as_ref(), Some(citation), "{id}");
            assert_eq!(
                outsider.resolve(id),
                None,
                "{id} resolves only where it was issued"
            );
            assert_eq!(
                EvidenceReferences::new().resolve(id),
                None,
                "a retry starts with none"
            );
        }
        let mut offered = String::new();
        assert!(!mine.issue_with(&line(9), |id| {
            offered = id.to_owned();
            false
        }));
        assert_eq!(
            mine.resolve(&offered),
            None,
            "an unshown passage issues nothing"
        );
        assert_eq!(mine.resolve("ref-0000000000000000-1"), None);
    }

    /// A quote in a retained pull-request string is counted as in any other
    /// evidence: text starting twice there, overlapping itself, is repeated.
    ///
    /// # Panics
    /// Panics when the overlapping quote is accepted or the unique one
    /// refused.
    #[tokio::test]
    async fn pull_request_quotes_count_overlapping_occurrences() {
        let slot = SlotName::new(PULL_REQUEST_SOURCE).expect("slot");
        let quoting = |quote: &str| Citation {
            slot: slot.clone(),
            locator: Some(Locator::JsonPointer("/title".to_owned())),
            quote: Some(quote.to_owned()),
        };

        let reasons = citation_reasons(
            None,
            &[quoting("ana"), quoting("ban")],
            &BTreeSet::from([slot.clone()]),
            Some(&json!({"title": "banana"})),
        )
        .await
        .expect("retained values are always readable");

        assert!(
            matches!(&reasons[..], [Some(reason), None] if reason.contains("more than once")),
            "{reasons:?}"
        );
    }

    /// A reader that rejects every location, or cannot read now.
    struct Located(Option<BlockError>);

    #[async_trait]
    impl EvidenceReader for Located {
        /// Reject every asked citation.
        ///
        /// # Errors
        /// Returns the configured read failure.
        async fn validate(
            &self,
            citations: &[&Citation],
        ) -> Result<Vec<Option<String>>, BlockError> {
            match &self.0 {
                Some(error) => Err(error.clone()),
                None => Ok(vec![Some("no such location".to_owned()); citations.len()]),
            }
        }
    }

    /// An exact quote is accepted while a missing location, an unreachable
    /// slot and a location the reader refuses are each rejected with their
    /// own reason. A source that cannot be read now is an error, never a
    /// rejection.
    ///
    /// # Panics
    /// Panics when a citation is classified otherwise or its reason differs.
    #[tokio::test]
    async fn citations_are_accepted_rejected_or_unreadable() {
        let cite = |slot: &str, pointer: &str, quote: Option<&str>| Citation {
            slot: SlotName::new(slot).expect("slot"),
            locator: Some(Locator::JsonPointer(pointer.to_owned())),
            quote: quote.map(str::to_owned),
        };
        let quoted = cite(PULL_REQUEST_SOURCE, "/title", Some("Fix"));
        let citations = vec![
            cite(PULL_REQUEST_SOURCE, "/absent", None),
            quoted.clone(),
            cite("elsewhere", "", None),
            cite("notes", "/x", None),
        ];
        let sources = [PULL_REQUEST_SOURCE, "notes"]
            .map(|slot| SlotName::new(slot).expect("slot"))
            .into();
        let extraction = json!({"title": "Fix the parser"});

        let (accepted, rejected) = classify_citations(
            Some(&Located(None)),
            citations.clone(),
            &sources,
            Some(&extraction),
        )
        .await
        .expect("every source is readable");
        assert_eq!(accepted, [quoted]);
        let reasons: Vec<&str> = rejected.iter().map(|one| one.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "slot pull_request has no location /absent",
                "slot elsewhere is not evidence this check reaches",
                "no such location",
            ]
        );

        let outage = BlockError::Retryable {
            reason: "storage unavailable".to_owned(),
        };
        let unreadable = classify_citations(
            Some(&Located(Some(outage.clone()))),
            citations,
            &sources,
            Some(&extraction),
        )
        .await;
        assert_eq!(unreadable.expect_err("the read failed"), outage);
    }
}
