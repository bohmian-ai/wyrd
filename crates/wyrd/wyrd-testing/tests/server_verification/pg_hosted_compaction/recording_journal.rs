//! In-memory Agent journal the compaction journeys assert on.

use std::sync::Mutex;

use async_trait::async_trait;
use skald_agent::{Journal, JournalError, JournalEvent};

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

    /// The one recorded result of `call_id`.
    ///
    /// # Errors
    /// Returns the stable code the tool call failed with.
    ///
    /// # Panics
    /// Panics when the call has no single result or its failure has no code.
    #[track_caller]
    pub(super) fn outcome(&self, call_id: &str) -> Result<(), String> {
        let results = self
            .snapshot()
            .into_iter()
            .filter_map(|event| match event {
                JournalEvent::ToolResult {
                    call_id: id,
                    ok,
                    output,
                    ..
                } if id == call_id => Some((ok, output)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [(ok, output)] = results.as_slice() else {
            panic!("{call_id} must have exactly one result: {results:?}");
        };
        if *ok {
            return Ok(());
        }
        Err(output["code"]
            .as_str()
            .unwrap_or_else(|| panic!("{call_id} failed without a code: {output}"))
            .to_owned())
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
