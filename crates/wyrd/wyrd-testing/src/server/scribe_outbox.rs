//! Scribe outbox bounds of the test server.

use wyrd_server_bifrost::config::ScribeRuntimeConfig;

use super::WyrdTestServerBuilder;

/// What a journey asked of one server's Scribe outbox; an unset bound keeps
/// its production default.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ScribeOutboxSetup {
    /// `scribe.outbox_capacity`: the most writes admitted at once.
    capacity: Option<usize>,
    /// `scribe.outbox_bytes`: the most accounted bytes admitted at once.
    bytes: Option<usize>,
}

impl ScribeOutboxSetup {
    /// Applies every bound that was asked for to `config`.
    pub(super) fn apply(self, config: &mut ScribeRuntimeConfig) {
        if let Some(capacity) = self.capacity {
            config.outbox_capacity = capacity;
        }
        if let Some(bytes) = self.bytes {
            config.outbox_bytes = bytes;
        }
    }
}

impl WyrdTestServerBuilder {
    /// Minimum `scribe.outbox_capacity` a server boots with, forwarded from
    /// [`ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY`].
    pub const MIN_SCRIBE_OUTBOX_CAPACITY: usize = ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY;

    /// Lowers `scribe.outbox_capacity` so a journey can fill the production
    /// Scribe outbox bound with a handful of calls.
    ///
    /// # Panics
    ///
    /// Panics when `capacity` is below
    /// [`ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY`], which configuration
    /// validation refuses because boot could not finish.
    #[must_use]
    pub const fn with_scribe_outbox_capacity_for_test(mut self, capacity: usize) -> Self {
        assert!(
            capacity >= ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY,
            "scribe.outbox_capacity is below the minimum a server boots with"
        );
        self.scribe_outbox.capacity = Some(capacity);
        self
    }

    /// Lowers `scribe.outbox_bytes` so a journey can fill the production
    /// Scribe outbox bound with one large write.
    #[must_use]
    pub const fn with_scribe_outbox_bytes_for_test(mut self, bytes: usize) -> Self {
        self.scribe_outbox.bytes = Some(bytes);
        self
    }
}
