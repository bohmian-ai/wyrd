//! What the compaction journeys observe and what makes them compact: the run
//! journal, stable refusal codes, and a budget only bulk filler crosses.

use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::Value;
use skald_agent::{CompactionMethod, Journal, JournalError, JournalEvent};
use wyrd_spec::card::agent::{AgentRunConfigSpec, ContextOverflow};

/// Stable code of a permission refusal.
pub(super) const DENIED: &str = "WYRD_PERMISSION_403_DENIED_RBAC";

/// Stable code of a query over a table the caller holds no grant on.
pub(super) const QUERY_FORBIDDEN: &str = "WYRD_VALA_403_QUERY_FORBIDDEN";

/// Stable code of a Card that is no longer registered.
pub(super) const CARD_NOT_FOUND: &str = "WYRD_REGISTRY_404_CARD_NOT_FOUND";

/// Bytes of filler that carry a conversation over [`bulk_context`]'s trigger
/// at any plausible token count, while staying under the tool result limit.
const BULK_BYTES: usize = 40_000;

/// An Agent budget only [`BULK_BYTES`] of conversation makes compact: the
/// trigger, 5,000 tokens, is over twice the fixed prompt and tool catalog and
/// under half of the filler, and the limit is several times the filler, so
/// compaction never depends on an exact token count.
pub(super) fn bulk_context() -> AgentRunConfigSpec {
    AgentRunConfigSpec {
        max_iterations: Some(6),
        max_context_tokens: Some(100_000),
        context_overflow: Some(ContextOverflow::Compact),
        compact_at_percent: Some(5),
        ..AgentRunConfigSpec::default()
    }
}

/// [`BULK_BYTES`] of prose filler.
pub(super) fn bulk() -> String {
    "meta ".repeat(BULK_BYTES / 5)
}

/// In-memory [`Journal`] capturing shared Skald Agent events.
#[derive(Default)]
pub(super) struct RecordingJournal {
    /// Captured journal events in append order.
    events: Mutex<Vec<JournalEvent>>,
}

impl RecordingJournal {
    /// Return a cloned snapshot of all recorded journal events.
    ///
    /// # Panics
    /// Panics if the mutex is poisoned.
    pub(super) fn snapshot(&self) -> Vec<JournalEvent> {
        self.events.lock().expect("unpoisoned").clone()
    }

    /// Whether tool call `call_id` succeeded, and its output, exactly as the
    /// run executed it. Compaction may drop the raw output from the next
    /// model request; it never changes this record.
    ///
    /// # Panics
    /// Panics if the mutex is poisoned or the call did not finish exactly
    /// once.
    pub(super) fn tool_result(&self, call_id: &str) -> (bool, Value) {
        let mut results: Vec<_> = self
            .snapshot()
            .into_iter()
            .filter_map(|event| match event {
                JournalEvent::ToolResult {
                    call_id: finished,
                    ok,
                    output,
                    ..
                } if finished == call_id => Some((ok, output)),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1, "{call_id} finishes once: {results:?}");
        results.remove(0)
    }

    /// Assert tool call `call_id` was refused with the stable error `code`.
    ///
    /// # Panics
    /// Panics if the call succeeded, failed for another reason, or did not
    /// finish exactly once.
    pub(super) fn assert_refused(&self, call_id: &str, code: &str) {
        let (ok, output) = self.tool_result(call_id);
        assert!(!ok, "{call_id} must be refused: {output}");
        assert_eq!(output["code"], code, "{call_id}: {output}");
    }

    /// The method of every compaction the run committed, in order.
    ///
    /// # Panics
    /// Panics if the mutex is poisoned.
    pub(super) fn compactions(&self) -> Vec<CompactionMethod> {
        self.snapshot()
            .into_iter()
            .filter_map(|event| match event {
                JournalEvent::ContextCompacted { method, .. } => Some(method),
                _ => None,
            })
            .collect()
    }
}

#[async_trait]
impl Journal for RecordingJournal {
    /// Append `event` to the in-memory log.
    ///
    /// # Errors
    /// Never fails.
    async fn append(&self, event: JournalEvent) -> Result<(), JournalError> {
        self.events.lock().expect("unpoisoned").push(event);
        Ok(())
    }
}
