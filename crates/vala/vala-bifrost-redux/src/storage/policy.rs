//! The validated, immutable policy one Bifrost storage owner applies.

use std::time::Duration;

use crate::storage::error::BifrostStorageError;

/// One mebibyte, for the Oracle cache bounds below.
const MIB: u64 = 1024 * 1024;

/// Default upper bound for the decoded-metadata cache (`512 MiB`).
const METADATA_CACHE_DEFAULT_CAP: u64 = 512 * MIB;

/// Explicit upper bound for the decoded-metadata cache (`1 GiB`).
const METADATA_CACHE_EXPLICIT_CAP: u64 = 1024 * MIB;

/// Default and explicit upper bound for the byte-range data cache (`8 GiB`).
///
/// Scaling `data_cache_bytes` up to `8 GiB` on large pods (defaulting to
/// `managed_bytes / 8`, capped at `managed_bytes / 4`, and charged dynamically
/// to the Oracle memory root) lets full-table scans on 32+ GiB pods keep hot
/// compressed segments resident without displacing active query work.
const DATA_CACHE_CAP: u64 = 8192 * MIB;

/// Static sizing bounds for one Oracle cache ceiling.
struct CacheBounds {
    /// Human-readable cache name used in configuration errors.
    name: &'static str,
    /// Divisor of `managed_bytes` for the unconfigured default ceiling.
    default_divisor: u64,
    /// Divisor of `managed_bytes` for the hard maximum share.
    max_share_divisor: u64,
    /// Human-readable label for `max_share_divisor`.
    max_share_label: &'static str,
    /// Absolute ceiling for the derived default value.
    default_cap: u64,
    /// Absolute ceiling for an explicit operator-provided value.
    explicit_cap: u64,
    /// Human-readable label for `explicit_cap`.
    explicit_cap_label: &'static str,
}

/// Sizing bounds for the decoded-metadata cache.
const METADATA_CACHE_BOUNDS: CacheBounds = CacheBounds {
    name: "decoded-metadata cache",
    default_divisor: 20,
    max_share_divisor: 8,
    max_share_label: "an eighth",
    default_cap: METADATA_CACHE_DEFAULT_CAP,
    explicit_cap: METADATA_CACHE_EXPLICIT_CAP,
    explicit_cap_label: "1GiB",
};

/// Sizing bounds for the byte-range data cache.
const DATA_CACHE_BOUNDS: CacheBounds = CacheBounds {
    name: "byte-range cache",
    default_divisor: 8,
    max_share_divisor: 4,
    max_share_label: "a quarter",
    default_cap: DATA_CACHE_CAP,
    explicit_cap: DATA_CACHE_CAP,
    explicit_cap_label: "8GiB",
};

/// The configured, still-unvalidated storage-I/O scalars.
///
/// Every field is optional because every field has a defensible default, and a
/// deployment that has no opinion about object-store retry behaviour should not
/// be made to invent one. Validation and the Oracle cache resolution happen in
/// [`BifrostStoragePolicy::resolve`], once, at boot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BifrostStorageConfig {
    /// Per-attempt request timeout in milliseconds.
    pub request_timeout_ms: Option<u64>,
    /// Additional attempts a bounded read may make after its first.
    pub max_retries: Option<u32>,
    /// Wall-clock ceiling on a complete retry sequence, in milliseconds.
    pub max_retry_elapsed_ms: Option<u64>,
    /// Coarse ceiling on concurrent backend requests for the whole node.
    pub max_concurrent_requests: Option<usize>,
    /// Charged-byte ceiling for decoded metadata.
    ///
    /// `Some(0)` disables retention explicitly. `None` means "decide for me",
    /// which for an Oracle-serving node is a share of managed memory and for
    /// every other node is nothing at all.
    pub metadata_cache_bytes: Option<u64>,
    /// Charged-byte ceiling for cached object-store byte ranges and segments.
    ///
    /// Defaults to `managed_bytes / 8` within `32 MiB..=8 GiB` (explicit
    /// `1 MiB..=8 GiB`), and may not exceed `managed_bytes / 4` so large
    /// Oracle pods retain compressed column working sets while staying bounded
    /// by the shared Oracle memory root.
    pub data_cache_bytes: Option<u64>,
}

/// One storage policy, immutable for the owner's lifetime.
///
/// `Copy` rather than `Arc`-shared: it is seven scalars, it never changes after
/// boot, and every read path wants it without an indirection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BifrostStoragePolicy {
    /// Per-attempt request timeout applied by the operator's timeout layer.
    request_timeout: Duration,
    /// Additional attempts a bounded read may make after its first.
    max_retries: u32,
    /// Wall-clock ceiling on a complete retry sequence, not one attempt.
    max_retry_elapsed: Duration,
    /// Coarse ceiling on concurrent backend requests for the whole node.
    max_concurrent_requests: usize,
    /// Charged-byte ceiling for decoded metadata; zero disables retention.
    metadata_cache_bytes: u64,
    /// Charged-byte ceiling for cached Parquet byte ranges; zero disables it.
    data_cache_bytes: u64,
    /// Total process managed memory this policy was resolved against.
    managed_memory_bytes: u64,
}

impl BifrostStoragePolicy {
    /// Validates one configuration into the policy an owner may apply.
    ///
    /// Every bound is checked here, at boot, rather than at each use: a node
    /// that cannot form a coherent storage policy must fail before it is
    /// readable, not serve queries under a silently clamped one. `managed_bytes`
    /// is the process's managed-memory total, which the metadata cache is a
    /// share of and never a peer to.
    ///
    /// An absent cache value on an Oracle-serving node resolves to a modest
    /// share of managed memory — enough that repeated scans of one cut stop
    /// re-decoding, small enough that footers never crowd out the queries they
    /// exist to speed up. Every other node resolves to no cache at all,
    /// because it reads no hot footers.
    ///
    /// # Errors
    /// Returns [`BifrostStorageError::InvalidConfiguration`] when a scalar is
    /// outside its bound, when the retry ceiling is shorter than one attempt's
    /// timeout, or when the requested cache cannot fit the managed-memory
    /// share it must come from.
    pub fn resolve(
        config: BifrostStorageConfig,
        managed_bytes: u64,
        serves_oracle: bool,
    ) -> Result<Self, BifrostStorageError> {
        let invalid = |detail: &str| BifrostStorageError::InvalidConfiguration {
            detail: detail.to_owned(),
        };
        let request_timeout_ms = config.request_timeout_ms.unwrap_or(30_000);
        if !(100..=300_000).contains(&request_timeout_ms) {
            return Err(invalid(
                "storage request timeout must be between 100ms and 300s",
            ));
        }
        let max_retries = config.max_retries.unwrap_or(3);
        if max_retries > 10 {
            return Err(invalid("storage retries must not exceed 10"));
        }
        let max_retry_elapsed_ms = config.max_retry_elapsed_ms.unwrap_or(60_000);
        if !(100..=300_000).contains(&max_retry_elapsed_ms) {
            return Err(invalid(
                "storage retry elapsed ceiling must be between 100ms and 300s",
            ));
        }
        if max_retry_elapsed_ms < request_timeout_ms {
            return Err(invalid(
                "storage retry elapsed ceiling must cover one request timeout",
            ));
        }
        let max_concurrent_requests = config.max_concurrent_requests.unwrap_or(128);
        if !(1..=1024).contains(&max_concurrent_requests) {
            return Err(invalid(
                "storage request concurrency must be between 1 and 1024",
            ));
        }
        let metadata_cache_bytes = Self::resolve_cache_bytes(
            &METADATA_CACHE_BOUNDS,
            config.metadata_cache_bytes,
            managed_bytes,
            serves_oracle,
        )?;
        let data_cache_bytes = Self::resolve_cache_bytes(
            &DATA_CACHE_BOUNDS,
            config.data_cache_bytes,
            managed_bytes,
            serves_oracle,
        )?;
        Ok(Self {
            request_timeout: Duration::from_millis(request_timeout_ms),
            max_retries,
            max_retry_elapsed: Duration::from_millis(max_retry_elapsed_ms),
            max_concurrent_requests,
            metadata_cache_bytes,
            data_cache_bytes,
            managed_memory_bytes: managed_bytes,
        })
    }

    /// Resolves one Oracle cache's ceiling, governed by `bounds`, against
    /// managed memory.
    ///
    /// `managed_bytes / bounds.max_share_divisor` is the hard rule in both
    /// directions: it caps what an operator may ask for and what an absent
    /// value derives to, so no configuration produces a node whose cache can
    /// crowd out its queries.
    ///
    /// # Errors
    /// Returns [`BifrostStorageError::InvalidConfiguration`] when a requested
    /// ceiling is outside `1 MiB..=bounds.explicit_cap`, exceeds the
    /// managed-memory share, or when an Oracle node's managed memory cannot
    /// fund the minimum cache.
    fn resolve_cache_bytes(
        bounds: &CacheBounds,
        requested: Option<u64>,
        managed_bytes: u64,
        serves_oracle: bool,
    ) -> Result<u64, BifrostStorageError> {
        let invalid = |detail: String| BifrostStorageError::InvalidConfiguration { detail };
        let share = managed_bytes / bounds.max_share_divisor;
        match requested {
            Some(0) => Ok(0),
            Some(bytes) => {
                if !(MIB..=bounds.explicit_cap).contains(&bytes) {
                    return Err(invalid(format!(
                        "{} must be between 1MiB and {}, or zero",
                        bounds.name, bounds.explicit_cap_label
                    )));
                }
                if bytes > share {
                    return Err(invalid(format!(
                        "{} must not exceed {} of managed memory",
                        bounds.name, bounds.max_share_label
                    )));
                }
                Ok(bytes)
            }
            None if !serves_oracle => Ok(0),
            None => {
                let derived = (managed_bytes / bounds.default_divisor)
                    .clamp(32 * MIB, bounds.default_cap)
                    .min(share);
                if derived < MIB {
                    return Err(invalid(format!(
                        "managed memory cannot fund an Oracle {}",
                        bounds.name
                    )));
                }
                Ok(derived)
            }
        }
    }

    /// Returns the per-attempt request timeout.
    #[must_use]
    pub const fn request_timeout(self) -> Duration {
        self.request_timeout
    }

    /// Returns the additional attempts a bounded read may make.
    #[must_use]
    pub const fn max_retries(self) -> u32 {
        self.max_retries
    }

    /// Returns the wall-clock ceiling on one complete retry sequence.
    #[must_use]
    pub const fn max_retry_elapsed(self) -> Duration {
        self.max_retry_elapsed
    }

    /// Returns the coarse concurrent-request ceiling for the whole node.
    #[must_use]
    pub const fn max_concurrent_requests(self) -> usize {
        self.max_concurrent_requests
    }

    /// Returns the charged-byte ceiling for decoded metadata.
    ///
    /// Zero is the explicit disabled composition: the owner constructs no
    /// resident cache at all and every lookup bypasses retention.
    #[must_use]
    pub const fn metadata_cache_bytes(self) -> u64 {
        self.metadata_cache_bytes
    }

    /// Returns the charged-byte ceiling for cached Parquet byte ranges.
    ///
    /// Zero is the explicit disabled composition: the owner constructs no
    /// range cache and every scan reads the store.
    #[must_use]
    pub const fn data_cache_bytes(self) -> u64 {
        self.data_cache_bytes
    }

    /// Returns the process managed-memory total this policy was resolved
    /// against.
    #[must_use]
    pub const fn managed_memory_bytes(self) -> u64 {
        self.managed_memory_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a configuration with only the named cache value set.
    fn cache_config(metadata_cache_bytes: Option<u64>) -> BifrostStorageConfig {
        BifrostStorageConfig {
            metadata_cache_bytes,
            ..BifrostStorageConfig::default()
        }
    }

    /// Verifies derived cache ceilings for default, 32 GiB, and 512 GiB Oracle
    /// nodes plus explicit 7 GiB / 8 GiB data-cache bounds.
    fn assert_oracle_cache_scaling(managed: u64) {
        let pod_32gib = 31 * 1024 * MIB;
        let medium =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), pod_32gib, true)
                .expect("a 32GiB Oracle node resolves");
        assert_eq!(
            medium.metadata_cache_bytes(),
            512 * MIB,
            "metadata cache stays capped at 512MiB on 32GiB nodes"
        );
        assert_eq!(
            medium.data_cache_bytes(),
            pod_32gib / 8,
            "byte-range cache scales to an eighth (~3.875GiB) on 32GiB nodes"
        );

        let huge =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), 512 * 1024 * MIB, true)
                .expect("a large Oracle node resolves");
        assert_eq!(
            huge.metadata_cache_bytes(),
            512 * MIB,
            "the derived metadata cache share is capped rather than growing with the node"
        );
        assert_eq!(
            huge.data_cache_bytes(),
            8192 * MIB,
            "the derived byte-range cache share is capped at 8GiB on huge nodes"
        );

        let explicit_7gib_data = BifrostStoragePolicy::resolve(
            BifrostStorageConfig {
                data_cache_bytes: Some(7 * 1024 * MIB),
                ..BifrostStorageConfig::default()
            },
            pod_32gib,
            true,
        )
        .expect("explicit 7GiB byte-range cache resolves on a 32GiB node");
        assert_eq!(explicit_7gib_data.data_cache_bytes(), 7 * 1024 * MIB);

        let explicit_8gib_on_32gib = BifrostStoragePolicy::resolve(
            BifrostStorageConfig {
                data_cache_bytes: Some(8192 * MIB),
                ..BifrostStorageConfig::default()
            },
            pod_32gib,
            true,
        );
        assert!(
            matches!(
                explicit_8gib_on_32gib,
                Err(BifrostStorageError::InvalidConfiguration { .. })
            ),
            "8GiB exceeds a quarter of 31GiB managed memory and must be refused"
        );

        let explicit_8gib_on_64gib = BifrostStoragePolicy::resolve(
            BifrostStorageConfig {
                data_cache_bytes: Some(8192 * MIB),
                ..BifrostStorageConfig::default()
            },
            63 * 1024 * MIB,
            true,
        )
        .expect("explicit 8GiB byte-range cache resolves on a 64GiB node");
        assert_eq!(explicit_8gib_on_64gib.data_cache_bytes(), 8192 * MIB);

        let scribe_only =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed, false)
                .expect("an unconfigured non-Oracle node resolves");
        assert_eq!(
            scribe_only.metadata_cache_bytes(),
            0,
            "a node that reads no hot footer spends nothing on decoded metadata"
        );

        assert_eq!(
            BifrostStoragePolicy::resolve(cache_config(Some(0)), managed, true)
                .expect("an explicit zero resolves")
                .metadata_cache_bytes(),
            0,
            "zero is an explicit disabled composition, not an absent value"
        );
    }

    /// Verifies out-of-bound and incoherent storage configurations are refused
    /// with [`BifrostStorageError::InvalidConfiguration`].
    fn assert_incoherent_configs_refused(managed: u64) {
        for refused in [
            cache_config(Some(MIB - 1)),
            cache_config(Some(2048 * MIB)),
            // Inside the absolute band, but more than an eighth of a 4MiB node.
            BifrostStorageConfig {
                metadata_cache_bytes: Some(4 * MIB),
                ..BifrostStorageConfig::default()
            },
            BifrostStorageConfig {
                data_cache_bytes: Some(MIB - 1),
                ..BifrostStorageConfig::default()
            },
            BifrostStorageConfig {
                data_cache_bytes: Some(8192 * MIB + 1),
                ..BifrostStorageConfig::default()
            },
            BifrostStorageConfig {
                request_timeout_ms: Some(99),
                ..BifrostStorageConfig::default()
            },
            BifrostStorageConfig {
                max_retries: Some(11),
                ..BifrostStorageConfig::default()
            },
            BifrostStorageConfig {
                request_timeout_ms: Some(30_000),
                max_retry_elapsed_ms: Some(1_000),
                ..BifrostStorageConfig::default()
            },
            BifrostStorageConfig {
                max_concurrent_requests: Some(0),
                ..BifrostStorageConfig::default()
            },
        ] {
            let managed = if refused.metadata_cache_bytes == Some(4 * MIB) {
                16 * MIB
            } else {
                managed
            };
            let error = BifrostStoragePolicy::resolve(refused, managed, true)
                .expect_err("an incoherent configuration is refused");
            assert!(matches!(
                error,
                BifrostStorageError::InvalidConfiguration { .. }
            ));
        }
    }

    /// An unconfigured node resolves usable defaults, an Oracle node derives a
    /// bounded share of managed memory, a non-Oracle node derives none, and
    /// every out-of-bound or incoherent scalar is refused rather than clamped.
    ///
    /// Asserted as one scenario because these are one decision: what a node is
    /// allowed to spend on storage I/O. Splitting the defaults from the refusals
    /// would let an implementation that silently clamps an impossible value
    /// still look correct from the defaults' side.
    ///
    /// # Panics
    /// Panics when a resolution or refusal assertion fails.
    #[test]
    fn storage_policy_resolves_defaults_and_refuses_incoherent_configuration() {
        let managed = 8 * 1024 * MIB;
        let defaults =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed, true)
                .expect("an unconfigured Oracle node resolves");
        assert_eq!(defaults.request_timeout(), Duration::from_secs(30));
        assert_eq!(defaults.max_retries(), 3);
        assert_eq!(defaults.max_retry_elapsed(), Duration::from_mins(1));
        assert_eq!(defaults.max_concurrent_requests(), 128);
        // A twentieth of 8GiB is 409MiB (metadata) and an eighth is 1GiB (data).
        assert_eq!(defaults.metadata_cache_bytes(), managed / 20);
        assert_eq!(defaults.data_cache_bytes(), managed / 8);

        assert_oracle_cache_scaling(managed);
        assert_incoherent_configs_refused(managed);
    }
}
