//! Bound native media stays charged exactly as long as it is used.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use skald_prompt::{OpenAiChatOptions, openai_chat};
use skald_providers::{ProviderError, ProviderStream};
use skald_runtime::{MockProvider, Provider, ProviderRegistry};
use skald_spec::{MediaRef, ProviderName, ProviderRequest, ProviderResponse};
use vala_verify_agent::{AgentExecutor, EvidenceMedia};
use vala_verify_eval::{BlockError, CallInput, CallValue, EvidenceReader};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::verification::execution::{Citation, InputDeclaration};

use crate::support::{NativeMedia, NoRegistry, agent, openai_text_response, step};

/// Evidence whose media is one PNG image, guarded by a clone of `held` so
/// a test can see whether the guard is still alive.
struct HeldMedia {
    /// Cloned into every guard the reader returns.
    held: Arc<()>,
}

#[async_trait]
impl EvidenceMedia for HeldMedia {
    /// One PNG image, guarded by a clone of `held`.
    ///
    /// # Errors
    /// Never fails.
    async fn media(&self, _evidence: &InputDeclaration) -> NativeMedia {
        Ok((
            MediaRef::image_base64("image/png", "iVBORw0KGgo="),
            Box::new(Arc::clone(&self.held)),
        ))
    }
}

#[async_trait]
impl EvidenceReader for HeldMedia {
    /// Accept every citation.
    ///
    /// # Errors
    /// Never fails.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        Ok(vec![None; citations.len()])
    }
}

/// A provider that records how many holders `held` has when a request
/// arrives, then answers from its queue or, when `pend` is set, never.
#[derive(Clone)]
struct WatchingMedia {
    /// The scripted answers.
    mock: MockProvider,
    /// The reader's guard target.
    held: Arc<()>,
    /// Holders of `held` seen at each request.
    seen: Arc<std::sync::Mutex<Vec<usize>>>,
    /// Never answer.
    pend: bool,
}

#[async_trait]
impl Provider for WatchingMedia {
    /// Record the holders of `held`, then answer or pend.
    ///
    /// # Errors
    /// Returns the mock's error for an empty queue.
    ///
    /// # Panics
    /// Panics when the log's lock is poisoned.
    async fn send(&self, request: &ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        self.seen
            .lock()
            .expect("unpoisoned")
            .push(Arc::strong_count(&self.held));
        if self.pend {
            std::future::pending::<()>().await;
        }
        self.mock.send(request).await
    }

    /// Streams are not used.
    ///
    /// # Errors
    /// Always the mock's empty-stream error.
    async fn stream(&self, request: &ProviderRequest) -> Result<ProviderStream, ProviderError> {
        self.mock.stream(request).await
    }

    /// The mocked provider name.
    fn name(&self) -> ProviderName {
        self.mock.name()
    }
}

/// The media an Agent binds stays held by its evidence reader's guard
/// while the provider request carries it, and the guard is released once
/// the call completes or is cancelled mid-request.
///
/// # Panics
/// Panics when the provider sees the guard released, or the guard outlives
/// the finished or cancelled call.
#[tokio::test]
async fn bound_media_stays_held_until_the_agent_call_ends() {
    for pend in [false, true] {
        let held = Arc::new(());
        let provider = WatchingMedia {
            mock: MockProvider::new(ProviderName::OpenAi),
            held: Arc::clone(&held),
            seen: Arc::default(),
            pend,
        };
        provider.mock.push_response(openai_text_response("a cat"));
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(provider.clone()));
        let executor = AgentExecutor::new(
            Arc::new(providers),
            Arc::new(NoRegistry),
            Arc::new(NoRegistry),
        )
        .with_evidence(Arc::new(HeldMedia {
            held: Arc::clone(&held),
        }));
        let prompt = openai_chat(
            "gpt-4o",
            OpenAiChatOptions {
                messages: vec!["Describe ${media:shot}".to_owned()],
                ..OpenAiChatOptions::default()
            },
        )
        .expect("static prompt is valid");
        let inputs = BTreeMap::from([(
            "shot".to_owned(),
            CallInput {
                value: CallValue::Evidence(InputDeclaration::File {
                    sha256: Sha256Hex::digest(b"png"),
                    size_bytes: 3,
                    format: skald_spec::MediaFormat::Png,
                    filename: None,
                }),
                sources: BTreeSet::new(),
            },
        )]);

        let call = agent(prompt, &[]);
        let idle = Arc::strong_count(&held);
        let run = step(&executor, &call, inputs);
        if pend {
            let cancelled = tokio::time::timeout(Duration::from_millis(200), run).await;
            assert!(cancelled.is_err(), "the pending provider never answers");
        } else {
            run.await.expect("the media step runs");
        }

        assert_eq!(
            *provider.seen.lock().expect("unpoisoned"),
            [idle + 1],
            "the provider request sees the guard held (pend: {pend})"
        );
        assert_eq!(
            Arc::strong_count(&held),
            idle,
            "the guard is released once the call ends (pend: {pend})"
        );
    }
}

/// A byte budget shared by a media reader and its sibling promises.
#[derive(Default)]
struct Memory {
    /// Most bytes it promises at once.
    capacity: u64,
    /// Bytes promised now.
    used: std::sync::atomic::AtomicU64,
}

impl Memory {
    /// Promise `bytes`, or `None` when they would pass the capacity.
    fn charge(self: &Arc<Self>, bytes: u64) -> Option<Promise> {
        self.used
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |used| {
                    used.checked_add(bytes)
                        .filter(|total| *total <= self.capacity)
                },
            )
            .ok()?;
        Some(Promise(Arc::clone(self), bytes))
    }

    /// Bytes promised now.
    fn used(&self) -> u64 {
        self.used.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Bytes promised from a [`Memory`] until dropped.
struct Promise(
    /// The budget the bytes were promised from.
    Arc<Memory>,
    /// The promised bytes.
    u64,
);

impl Drop for Promise {
    /// Returns the promised bytes.
    fn drop(&mut self) {
        self.0
            .used
            .fetch_sub(self.1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Evidence whose media is one `raw`-byte PNG, charged like the host's
/// reader: the returned guard holds the encoding, charged from `memory`
/// before the encoding exists.
struct ChargedMedia {
    /// The budget the media is charged to.
    memory: Arc<Memory>,
    /// Raw media bytes.
    raw: usize,
    /// How many times the media was read.
    reads: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl EvidenceMedia for ChargedMedia {
    /// The PNG with its charge, or `Busy` when `memory` cannot hold it.
    ///
    /// # Errors
    /// Returns [`BlockError::Busy`] when the budget refuses the encoding.
    async fn media(&self, _evidence: &InputDeclaration) -> NativeMedia {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let promise = self
            .memory
            .charge((self.raw.div_ceil(3) * 4) as u64)
            .ok_or_else(|| BlockError::Busy {
                reason: "no memory for the media".to_owned(),
            })?;
        let data = "A".repeat(self.raw.div_ceil(3) * 4);
        Ok((
            MediaRef::image_base64("image/png", &data),
            Box::new(promise),
        ))
    }
}

#[async_trait]
impl EvidenceReader for ChargedMedia {
    /// Accept every citation.
    ///
    /// # Errors
    /// Never fails.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        Ok(vec![None; citations.len()])
    }
}

/// A provider that, while a request is pending, records the bytes
/// promised from `memory` and whether a sibling could still be promised
/// `sibling` bytes, then answers from its queue or, with `pend`, never.
#[derive(Clone)]
struct MeteredMedia {
    /// The scripted answers.
    mock: MockProvider,
    /// The shared budget.
    memory: Arc<Memory>,
    /// The sibling promise tried during the request.
    sibling: u64,
    /// `(promised, sibling admitted)` at each request.
    seen: Arc<std::sync::Mutex<Vec<(u64, bool)>>>,
    /// Never answer.
    pend: bool,
}

#[async_trait]
impl Provider for MeteredMedia {
    /// Record the promised bytes and the sibling's admission, then answer
    /// or pend.
    ///
    /// # Errors
    /// Returns the mock's error for an empty queue.
    ///
    /// # Panics
    /// Panics when the log's lock is poisoned.
    async fn send(&self, request: &ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let sibling = self.memory.charge(self.sibling).is_some();
        self.seen
            .lock()
            .expect("unpoisoned")
            .push((self.memory.used(), sibling));
        if self.pend {
            std::future::pending::<()>().await;
        }
        self.mock.send(request).await
    }

    /// Streams are not used.
    ///
    /// # Errors
    /// Always the mock's empty-stream error.
    async fn stream(&self, request: &ProviderRequest) -> Result<ProviderStream, ProviderError> {
        self.mock.stream(request).await
    }

    /// The mocked provider name.
    fn name(&self) -> ProviderName {
        self.mock.name()
    }
}

/// Bound media is read once per input and charged only the guard its reader
/// returns, however often its placeholder occurs: no provider copies are
/// promised. Memory short of that guard refuses before the provider sees
/// anything and holds nothing, and with enough memory the held call keeps
/// the guard, refusing a sibling the read and encoding, until it completes
/// or is cancelled.
///
/// # Panics
/// Panics when a refusal reaches the provider or keeps a charge, binding
/// reads the media other than once, the held call is charged other than the
/// guard, a sibling reuses its bytes, or the charge outlives the call.
#[tokio::test]
async fn bound_media_holds_only_its_guard_through_the_call() {
    let raw = 48 * 1024;
    let encoded = (raw / 3 * 4) as u64;
    for (messages, occurrences) in [
        (vec!["Describe ${media:shot}".to_owned()], 1_u64),
        (
            vec![
                "Describe ${media:shot}".to_owned(),
                "Then compare ${media:shot}".to_owned(),
            ],
            2,
        ),
    ] {
        let prompt = || {
            openai_chat(
                "gpt-4o",
                OpenAiChatOptions {
                    messages: messages.clone(),
                    ..OpenAiChatOptions::default()
                },
            )
            .expect("static prompt is valid")
        };
        let inputs = BTreeMap::from([(
            "shot".to_owned(),
            CallInput {
                value: CallValue::Evidence(InputDeclaration::File {
                    sha256: Sha256Hex::digest(b"png"),
                    size_bytes: raw as u64,
                    format: skald_spec::MediaFormat::Png,
                    filename: None,
                }),
                sources: BTreeSet::new(),
            },
        )]);
        let peak = encoded;

        for (capacity, pend) in [
            (peak - 1, false),
            (peak + raw as u64, false),
            (peak + raw as u64, true),
        ] {
            let memory = Arc::new(Memory {
                capacity,
                ..Memory::default()
            });
            let provider = MeteredMedia {
                mock: MockProvider::new(ProviderName::OpenAi),
                memory: Arc::clone(&memory),
                sibling: raw as u64 + encoded,
                seen: Arc::default(),
                pend,
            };
            provider.mock.push_response(openai_text_response("a cat"));
            let mut providers = ProviderRegistry::new();
            providers.register(Arc::new(provider.clone()));
            let reader = Arc::new(ChargedMedia {
                memory: Arc::clone(&memory),
                raw,
                reads: std::sync::atomic::AtomicUsize::new(0),
            });
            let executor = AgentExecutor::new(
                Arc::new(providers),
                Arc::new(NoRegistry),
                Arc::new(NoRegistry),
            )
            .with_evidence(Arc::clone(&reader) as Arc<dyn EvidenceMedia>);
            let call = agent(prompt(), &[]);
            let run = step(&executor, &call, inputs.clone());
            let result = if pend {
                let cancelled = tokio::time::timeout(Duration::from_millis(200), run).await;
                assert!(cancelled.is_err(), "the pending provider never answers");
                None
            } else {
                Some(run.await)
            };

            assert_eq!(
                reader.reads.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "binding reads the media once for {occurrences} occurrence(s)"
            );
            let seen = provider.seen.lock().expect("unpoisoned").clone();
            if capacity < peak {
                assert!(
                    matches!(result, Some(Err(BlockError::Busy { .. }))),
                    "{result:?}"
                );
                assert!(seen.is_empty(), "a refusal precedes the provider call");
            } else {
                if let Some(result) = result {
                    result.expect("the media step runs");
                }
                assert_eq!(
                    seen,
                    [(peak, false)],
                    "the held call keeps its peak and refuses the sibling (pend: {pend})"
                );
            }
            assert_eq!(memory.used(), 0, "the call's end returns the charge");
        }
    }
}
