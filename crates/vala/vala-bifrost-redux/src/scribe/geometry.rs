//! Independent Scribe geometry controls.
//!
//! Scribe has six geometries that used to be conflated behind two numbers, so
//! moving one silently moved another. Each is now a separate named field with
//! one meaning:
//!
//! 1. **WAL segment** — encoded bytes in one volume WAL segment before it
//!    rolls. The server derives it as a [`WAL_RETAINED_SEGMENTS`] share of the
//!    retained WAL cap; it is not an operator setting.
//! 2. **Retained WAL cap** — total WAL bytes one volume keeps on disk before
//!    the keys pinning its oldest segment flush (`WYRD_MAX_FILE_SIZE_ON_DISK`,
//!    default [`WAL_RETAINED_MEMTABLE_MULTIPLE`] times the memtable budget).
//! 3. **Memtable budget** — Arrow bytes every key of the pod may hold
//!    together, writable or frozen and waiting for staging or upload
//!    (`WYRD_MAX_FILE_SIZE_IN_MEMORY`, default
//!    [`ScribeGeometry::derived_memtable_budget_bytes`] of the shared Bifrost
//!    cap). Above 7/8 of it the largest keys flush, and at the full budget
//!    writes receive retryable pressure. It must hold
//!    [`MEMTABLE_BUDGET_HOT_TARGETS`] hot objects. It is never a reservation.
//! 4. **Per-`SealKey` early seal** — an optional size or age that freezes one
//!    key *earlier* than its own hot target or dwell would. It may never seal
//!    later.
//! 5. **Parquet row group** — a soft 128 MiB estimated encoded-size target
//!    over parquet-rs row-count defaults, owned by
//!    [`crate::parquet::writer_properties`] and not restated here.
//! 6. **Scribe hot object** — the staging assembly target, the smaller of
//!    [`DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES`] and Forge's rewrite target;
//!    independent of the retained WAL cap.
//!
//! The shard count (`WYRD_SCRIBE_SHARD_COUNT`) is carried here too; it
//! supplies CPU and changes none of the limits above.
//!
//! Forge's Iceberg rewrite target is a seventh geometry owned by `forge`, kept
//! deliberately separate from all of the above.

use std::time::Duration;

/// Default number of Scribe shards when no CPU count is supplied.
pub const DEFAULT_SHARD_COUNT: usize = 1;
/// Upper bound on the CPU-derived default Scribe shard count.
pub const DEFAULT_MAX_SHARD_COUNT: usize = 8;
/// Largest shard count the WAL segment header's one-byte shard id can name.
pub const MAX_SHARD_COUNT: usize = 1 << u8::BITS;
/// Minimum per-shard uncompressed memtable rotation target (128 MiB) when
/// multiple shards are active and the staging target is at least this size.
pub const MULTI_SHARD_KEY_TARGET_FLOOR_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum per-shard uncompressed memtable rotation target (256 MiB) when
/// multiple shards are active.
pub const MULTI_SHARD_KEY_TARGET_CEILING_BYTES: u64 = 256 * 1024 * 1024;
/// Encoded bytes in one volume WAL segment before it rolls.
pub const DEFAULT_WAL_SEGMENT_BYTES: u64 = 512 * 1024 * 1024;
/// Least default memtable budget: the budget a pod whose Bifrost cap is at
/// most twice this value resolves to.
pub const DEFAULT_MEMTABLE_BUDGET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Hot objects the memtable budget must hold, so the largest-first flush
/// above 7/8 of it always has keys below their own target to choose from.
pub const MEMTABLE_BUDGET_HOT_TARGETS: u64 = 4;
/// Default dwell: how long one key stays writable before it flushes.
pub const DEFAULT_GENERATION_MAX_AGE: Duration = Duration::from_mins(10);
/// Multiple of the memtable budget that the retained WAL cap defaults to.
///
/// A key's encoded WAL bytes do not exceed its memtable bytes, so one full
/// memtable's WAL fits under the cap: WAL-cap flushes fall on quiet keys
/// pinning old segments, not on every key of a uniform workload, and replay
/// stays one memtable of work.
pub const WAL_RETAINED_MEMTABLE_MULTIPLE: u64 = 1;
/// Segments one retained WAL cap holds; the server sizes a segment as this
/// share of the cap, so flushing the keys pinning the oldest one frees a
/// fixed, small fraction of it rather than a quarter.
pub const WAL_RETAINED_SEGMENTS: u64 = 16;
/// Default encoded Parquet target for one assembled Scribe hot object.
///
/// The server derives the real target as the smaller of this value and
/// Forge's rewrite target; with both defaults that is this value.
pub const DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES: u64 = 512 * 1024 * 1024;

/// Startup refusal describing exactly which geometry value failed.
///
/// Every variant names the value an operator must change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScribeGeometryError {
    /// A geometry field that must be positive was configured as zero.
    #[error("Scribe geometry `{field}` must be greater than zero")]
    Zero {
        /// Configuration field name as an operator would write it.
        field: &'static str,
    },
    /// A derived geometry value overflowed or divided to zero.
    #[error("Scribe geometry `{field}` is incoherent: {detail}")]
    Incoherent {
        /// Configuration field name as an operator would write it.
        field: &'static str,
        /// What the arithmetic could not produce.
        detail: String,
    },
}

/// Independent, validated Scribe geometry.
///
/// Construct through [`ScribeGeometry::new`], which is the only place the fields
/// are checked; a caller cannot assemble an unvalidated geometry and reach the
/// derived flush limits with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScribeGeometry {
    /// Number of shards, each appending to the volume WAL with its own memtable.
    shard_count: usize,
    /// Encoded bytes in one WAL segment before it rolls.
    wal_segment_bytes: u64,
    /// Explicit retained WAL cap; `None` derives it from the memtable
    /// budget.
    wal_retained_bytes: Option<u64>,
    /// Writable Arrow bytes every key of the pod may hold together.
    memtable_budget_bytes: u64,
    /// How long one key stays writable before it flushes.
    generation_max_age: Duration,
    /// Optional per-`SealKey` size that freezes one key before its hot target.
    seal_key_early_seal_bytes: Option<usize>,
    /// Optional per-`SealKey` age that freezes one key before its dwell.
    seal_key_max_age: Option<Duration>,
    /// Encoded Parquet target for one assembled hot object.
    staging_target_file_size_bytes: u64,
}

impl ScribeGeometry {
    /// Validates and constructs one complete geometry.
    ///
    /// The retained WAL cap is derived, see [`Self::wal_retained_bytes`],
    /// until [`Self::with_wal_retained_bytes`] sets it explicitly.
    ///
    /// Validation is total: every positive-valued field is checked, the shard
    /// count must fit the WAL header, the memtable budget must hold
    /// [`MEMTABLE_BUDGET_HOT_TARGETS`] hot objects, and an early-seal control
    /// may not fire after the key's own target or dwell.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeGeometryError::Zero`] for a zero-valued required field,
    /// and [`ScribeGeometryError::Incoherent`] when the shard count exceeds
    /// [`MAX_SHARD_COUNT`], the budget is below four hot targets, or an
    /// early-seal control cannot fire before the key's own trigger.
    pub fn new(
        shard_count: usize,
        wal_segment_bytes: u64,
        memtable_budget_bytes: u64,
        generation_max_age: Duration,
        seal_key_early_seal_bytes: Option<usize>,
        seal_key_max_age: Option<Duration>,
        staging_target_file_size_bytes: u64,
    ) -> Result<Self, ScribeGeometryError> {
        let geometry = Self {
            shard_count,
            wal_segment_bytes,
            wal_retained_bytes: None,
            memtable_budget_bytes,
            generation_max_age,
            seal_key_early_seal_bytes,
            seal_key_max_age,
            staging_target_file_size_bytes,
        };
        geometry.check_positive()?;
        geometry.check_derived()?;
        Ok(geometry)
    }

    /// Refuses any geometry field that must be positive but was left at zero.
    ///
    /// A zero here is never a "disabled" control: it would make a flush
    /// trigger vanish, so each is rejected by name rather than defaulted.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeGeometryError::Zero`] naming the first zero-valued
    /// field.
    fn check_positive(&self) -> Result<(), ScribeGeometryError> {
        let byte_fields = [
            ("wal_segment_bytes", self.wal_segment_bytes),
            // A derived cap is positive whenever its inputs are.
            ("wal_retained_bytes", self.wal_retained_bytes.unwrap_or(1)),
            ("memtable_budget_bytes", self.memtable_budget_bytes),
            (
                "staging_target_file_size_bytes",
                self.staging_target_file_size_bytes,
            ),
        ];
        if let Some((field, _)) = byte_fields.into_iter().find(|(_, value)| *value == 0) {
            return Err(ScribeGeometryError::Zero { field });
        }
        if self.shard_count == 0 {
            return Err(ScribeGeometryError::Zero {
                field: "shard_count",
            });
        }
        if self.generation_max_age.is_zero() {
            return Err(ScribeGeometryError::Zero {
                field: "generation_max_age",
            });
        }
        Ok(())
    }

    /// Refuses a geometry whose shard count, budget, or per-key controls cannot
    /// be served.
    ///
    /// Runs after [`Self::check_positive`] so it can rely on every input being
    /// positive.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeGeometryError::Incoherent`] when the shard count exceeds
    /// what a WAL segment header can name, when the memtable budget holds fewer
    /// than [`MEMTABLE_BUDGET_HOT_TARGETS`] hot objects, or when a per-`SealKey`
    /// control would fire after the key's own target or dwell, and
    /// [`ScribeGeometryError::Zero`] for a zero early-seal size.
    fn check_derived(&self) -> Result<(), ScribeGeometryError> {
        if self.shard_count > MAX_SHARD_COUNT {
            return Err(ScribeGeometryError::Incoherent {
                field: "shard_count",
                detail: format!(
                    "{} exceeds the {MAX_SHARD_COUNT} shards a WAL segment header can name",
                    self.shard_count
                ),
            });
        }
        let floor = self
            .staging_target_file_size_bytes
            .checked_mul(MEMTABLE_BUDGET_HOT_TARGETS);
        if floor.is_none_or(|floor| self.memtable_budget_bytes < floor) {
            return Err(ScribeGeometryError::Incoherent {
                field: "memtable_budget_bytes",
                detail: format!(
                    "{} is below {MEMTABLE_BUDGET_HOT_TARGETS} hot object targets of {} bytes",
                    self.memtable_budget_bytes, self.staging_target_file_size_bytes
                ),
            });
        }
        let key_target = self.staging_target_file_size_bytes;
        if let Some(early) = self.seal_key_early_seal_bytes {
            if early == 0 {
                return Err(ScribeGeometryError::Zero {
                    field: "seal_key_early_seal_bytes",
                });
            }
            if u64::try_from(early).unwrap_or(u64::MAX) > key_target {
                return Err(ScribeGeometryError::Incoherent {
                    field: "seal_key_early_seal_bytes",
                    detail: format!(
                        "a key may only seal earlier than its own target, but {early} is above \
                         the hot object target of {key_target}"
                    ),
                });
            }
        }
        if self
            .seal_key_max_age
            .is_some_and(|age| age.is_zero() || age > self.generation_max_age)
        {
            return Err(ScribeGeometryError::Incoherent {
                field: "seal_key_max_age",
                detail: "a key may only seal earlier than its own dwell, never later".to_owned(),
            });
        }
        Ok(())
    }

    /// Builds a default-shard-count geometry from a WAL segment, a pod
    /// memtable budget, a dwell, and a hot object target.
    ///
    /// Embedded and test callers name these four directly, together, because
    /// the budget is only valid against the target it must hold four of.
    /// Every other field takes its production default; [`Self::with_shard_count`]
    /// widens the shard topology.
    ///
    /// # Errors
    ///
    /// Returns the [`ScribeGeometryError`] naming the field that is zero, or
    /// `memtable_budget_bytes` when it holds fewer than four hot targets.
    pub fn for_memtable_budget(
        wal_segment_bytes: u64,
        memtable_budget_bytes: u64,
        generation_max_age: Duration,
        staging_target_file_size_bytes: u64,
    ) -> Result<Self, ScribeGeometryError> {
        Self::new(
            DEFAULT_SHARD_COUNT,
            wal_segment_bytes,
            memtable_budget_bytes,
            generation_max_age,
            None,
            None,
            staging_target_file_size_bytes,
        )
    }

    /// Returns this geometry with a different assembled-object target.
    ///
    /// The target is the one geometry control a scaled production test needs to
    /// move: proving target roll plus residue at 512 MiB would mean writing
    /// half a gigabyte per case, while every other control must stay exactly
    /// what production uses for the proof to mean anything. Revalidating keeps
    /// a scaled target from producing a geometry `new` would have refused.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeGeometryError::Zero`] when the target is zero.
    pub fn with_staging_target_file_size_bytes(
        self,
        staging_target_file_size_bytes: u64,
    ) -> Result<Self, ScribeGeometryError> {
        Self {
            staging_target_file_size_bytes,
            ..self
        }
        .validated()
    }

    /// Returns this geometry with an explicit retained WAL cap.
    ///
    /// An operator's `WYRD_MAX_FILE_SIZE_ON_DISK` overrides the derived
    /// default here; nothing else about the geometry moves.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeGeometryError::Zero`] when the cap is zero.
    pub fn with_wal_retained_bytes(
        self,
        wal_retained_bytes: u64,
    ) -> Result<Self, ScribeGeometryError> {
        Self {
            wal_retained_bytes: Some(wal_retained_bytes),
            ..self
        }
        .validated()
    }

    /// Returns this geometry with a different shard count.
    ///
    /// Multi-lane tests need several shards while every limit stays exactly
    /// what they configured; revalidating keeps the count inside what a WAL
    /// segment header can name.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeGeometryError::Zero`] for zero shards and
    /// [`ScribeGeometryError::Incoherent`] above [`MAX_SHARD_COUNT`].
    pub fn with_shard_count(self, shard_count: usize) -> Result<Self, ScribeGeometryError> {
        Self {
            shard_count,
            ..self
        }
        .validated()
    }

    /// Runs the constructor's complete validation over an adjusted copy.
    ///
    /// # Errors
    ///
    /// Returns whatever [`Self::new`] would refuse for the same fields.
    fn validated(self) -> Result<Self, ScribeGeometryError> {
        self.check_positive()?;
        self.check_derived()?;
        Ok(self)
    }

    /// Returns the bytes the largest keys must release once the pod's
    /// `held_bytes` (writable plus frozen awaiting staging or upload) pass 7/8
    /// of the memtable budget, or `None` at or below it.
    ///
    /// Releasing exactly the excess brings the pod back to 7/8, so pressure
    /// freezes as few keys as it can and leaves the rest writable.
    #[must_use]
    pub fn memtable_pressure_release_bytes(&self, held_bytes: usize) -> Option<usize> {
        let high = usize::try_from(self.memtable_budget_bytes / 8 * 7).unwrap_or(usize::MAX);
        held_bytes.checked_sub(high).filter(|bytes| *bytes > 0)
    }

    /// Reports whether the pod's `held_bytes` (writable plus frozen awaiting
    /// staging or upload) have reached the full memtable budget, where writes
    /// receive retryable pressure.
    #[must_use]
    pub fn memtable_budget_full(&self, held_bytes: usize) -> bool {
        u64::try_from(held_bytes).unwrap_or(u64::MAX) >= self.memtable_budget_bytes
    }

    /// Returns the Arrow bytes every key of the pod may hold together,
    /// writable or frozen and waiting for staging or upload.
    ///
    /// It is a *limit*, not a reservation.
    #[must_use]
    pub const fn memtable_budget_bytes(&self) -> u64 {
        self.memtable_budget_bytes
    }

    /// Returns the number of shards, each appending to the volume WAL with its
    /// own memtable.
    #[must_use]
    pub const fn shard_count(&self) -> usize {
        self.shard_count
    }

    /// Derives the default Scribe shard count from `effective_cpu`:
    /// `(effective_cpu / 4).clamp(1, 8)`.
    ///
    /// Small pods (`<= 4` vCPU) stay on a single shard; a 16-vCPU pod runs 4
    /// shards so multi-tenant and bulk ingest scale across cores without
    /// over-sharding small deployments.
    #[must_use]
    pub const fn derived_shard_count(effective_cpu: usize) -> usize {
        let raw = effective_cpu / 4;
        if raw < 1 {
            1
        } else if raw > DEFAULT_MAX_SHARD_COUNT {
            DEFAULT_MAX_SHARD_COUNT
        } else {
            raw
        }
    }

    /// Returns the per-shard uncompressed memtable key rotation target in bytes.
    ///
    /// A single-shard pod uses [`Self::staging_target_file_size_bytes`] directly.
    /// When multiple shards are active and the staging target is above
    /// [`MULTI_SHARD_KEY_TARGET_FLOOR_BYTES`], dividing the staging target
    /// across shards and clamping to
    /// `[MULTI_SHARD_KEY_TARGET_FLOOR_BYTES, MULTI_SHARD_KEY_TARGET_CEILING_BYTES]`
    /// keeps per-shard memtables bounded (`128–256 MiB`) so multi-shard pods do
    /// not multiply live memtable memory by `shard_count`. Smaller targets
    /// (such as scaled tests) are preserved verbatim.
    #[must_use]
    pub fn per_shard_key_target_bytes(&self) -> usize {
        let target = if self.shard_count <= 1
            || self.staging_target_file_size_bytes <= MULTI_SHARD_KEY_TARGET_FLOOR_BYTES
        {
            self.staging_target_file_size_bytes
        } else {
            let shards = u64::try_from(self.shard_count).unwrap_or(u64::MAX);
            (self.staging_target_file_size_bytes / shards).clamp(
                MULTI_SHARD_KEY_TARGET_FLOOR_BYTES,
                MULTI_SHARD_KEY_TARGET_CEILING_BYTES,
            )
        };
        usize::try_from(target).unwrap_or(usize::MAX)
    }

    /// Returns the encoded WAL segment roll target.
    #[must_use]
    pub const fn wal_segment_bytes(&self) -> u64 {
        self.wal_segment_bytes
    }

    /// Returns the total WAL bytes one volume retains before the keys pinning
    /// its oldest segment flush.
    ///
    /// Unless set explicitly, it is [`Self::derived_wal_retained_bytes`] of
    /// this geometry's memtable budget.
    #[must_use]
    pub fn wal_retained_bytes(&self) -> u64 {
        self.wal_retained_bytes
            .unwrap_or_else(|| Self::derived_wal_retained_bytes(self.memtable_budget_bytes))
    }

    /// The default memtable budget for a pod whose shared Bifrost cap is
    /// `bifrost_cap_bytes`: half the cap, and never less than
    /// [`DEFAULT_MEMTABLE_BUDGET_BYTES`].
    ///
    /// It is a ceiling charged to the shared root as bytes are held, so the
    /// other half stays for queries, Forge and transport while Scribe holds
    /// its own share, and either may use what the other leaves free.
    #[must_use]
    pub const fn derived_memtable_budget_bytes(bifrost_cap_bytes: u64) -> u64 {
        let half = bifrost_cap_bytes / 2;
        if half > DEFAULT_MEMTABLE_BUDGET_BYTES {
            half
        } else {
            DEFAULT_MEMTABLE_BUDGET_BYTES
        }
    }

    /// The default retained WAL cap: [`WAL_RETAINED_MEMTABLE_MULTIPLE`] times
    /// the memtable budget, saturating.
    #[must_use]
    pub const fn derived_wal_retained_bytes(memtable_budget_bytes: u64) -> u64 {
        memtable_budget_bytes.saturating_mul(WAL_RETAINED_MEMTABLE_MULTIPLE)
    }

    /// Returns how long one key stays writable before it flushes.
    #[must_use]
    pub const fn generation_max_age(&self) -> Duration {
        self.generation_max_age
    }

    /// Returns the optional per-`SealKey` early-seal size.
    #[must_use]
    pub const fn seal_key_early_seal_bytes(&self) -> Option<usize> {
        self.seal_key_early_seal_bytes
    }

    /// Returns the optional per-`SealKey` early-seal age.
    #[must_use]
    pub const fn seal_key_max_age(&self) -> Option<Duration> {
        self.seal_key_max_age
    }

    /// Returns the encoded Parquet target for one assembled hot object.
    #[must_use]
    pub const fn staging_target_file_size_bytes(&self) -> u64 {
        self.staging_target_file_size_bytes
    }
}

impl Default for ScribeGeometry {
    /// Returns the production default geometry.
    ///
    /// The defaults are one shard, a 512 MiB WAL segment, a 2 GiB memtable
    /// budget, ten minutes of dwell, and a 512 MiB hot-object target.
    ///
    /// # Panics
    ///
    /// Panics only if the defaults in this module contradict
    /// [`ScribeGeometry::new`]'s own validation, which is a bug in this file
    /// rather than an operator input.
    fn default() -> Self {
        Self::new(
            DEFAULT_SHARD_COUNT,
            DEFAULT_WAL_SEGMENT_BYTES,
            DEFAULT_MEMTABLE_BUDGET_BYTES,
            DEFAULT_GENERATION_MAX_AGE,
            None,
            None,
            DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
        )
        .expect("the module's own default geometry satisfies its own validation")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shard count is bounded by what a WAL segment header can name.
    ///
    /// # Panics
    ///
    /// Panics when the default is not one shard, when the header bound is
    /// refused, or when one shard past it is accepted.
    #[test]
    fn shard_count_is_bounded_by_the_wal_header() {
        assert_eq!(ScribeGeometry::default().shard_count(), DEFAULT_SHARD_COUNT);
        let widest = ScribeGeometry::default()
            .with_shard_count(MAX_SHARD_COUNT)
            .expect("every shard id a WAL header can name is valid");
        assert_eq!(widest.shard_count(), MAX_SHARD_COUNT);
        assert!(matches!(
            ScribeGeometry::default()
                .with_shard_count(MAX_SHARD_COUNT + 1)
                .expect_err("a shard id the WAL header cannot name must refuse"),
            ScribeGeometryError::Incoherent {
                field: "shard_count",
                ..
            }
        ));
    }

    /// Every geometry field with the production default in every other slot.
    ///
    /// Independence and zero-refusal are both properties of *one* field moving
    /// while the rest hold their defaults, so both halves of the owner build
    /// their inputs here rather than restating seven arguments per case.
    #[derive(Debug, Clone, Copy)]
    struct GeometryOverride {
        /// Number of shards, each appending to the volume WAL with its own
        /// memtable.
        shard_count: usize,
        /// Encoded bytes in one WAL segment before it rolls.
        wal_segment_bytes: u64,
        /// Writable Arrow bytes every key of the pod may hold together.
        memtable_budget_bytes: u64,
        /// How long one key stays writable before it flushes.
        generation_max_age: Duration,
        /// Optional per-`SealKey` early-seal size.
        seal_key_early_seal_bytes: Option<usize>,
        /// Optional per-`SealKey` early-seal age.
        seal_key_max_age: Option<Duration>,
        /// Encoded Parquet target for one assembled hot object.
        staging_target_file_size_bytes: u64,
    }

    impl GeometryOverride {
        /// Returns every field at its production default.
        fn defaults() -> Self {
            Self {
                shard_count: DEFAULT_SHARD_COUNT,
                wal_segment_bytes: DEFAULT_WAL_SEGMENT_BYTES,
                memtable_budget_bytes: DEFAULT_MEMTABLE_BUDGET_BYTES,
                generation_max_age: DEFAULT_GENERATION_MAX_AGE,
                seal_key_early_seal_bytes: None,
                seal_key_max_age: None,
                staging_target_file_size_bytes: DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
            }
        }

        /// Runs this override through the production constructor.
        ///
        /// # Errors
        ///
        /// Returns whatever [`ScribeGeometry::new`] refuses, which is the
        /// outcome every negative case asserts on.
        fn build(self) -> Result<ScribeGeometry, ScribeGeometryError> {
            ScribeGeometry::new(
                self.shard_count,
                self.wal_segment_bytes,
                self.memtable_budget_bytes,
                self.generation_max_age,
                self.seal_key_early_seal_bytes,
                self.seal_key_max_age,
                self.staging_target_file_size_bytes,
            )
        }
    }

    /// The five geometries move independently and each is bounded on its own.
    ///
    /// Independence means one knob moving leaves every other derived value
    /// exactly where it was: a WAL segment is not a memtable budget, a budget
    /// is not an object-size promise, and an object target is neither.
    /// Bounded means *every* required field is refused at zero by its own name,
    /// not only the two the derivation happens to divide, and that both
    /// per-`SealKey` controls may only fire earlier than the key's own trigger.
    /// The zero half walks the complete field inventory so a validator that
    /// stopped checking one field fails here rather than booting a pod whose
    /// flush trigger silently vanished.
    ///
    /// # Panics
    ///
    /// Panics when changing one geometry moves another, when any required field
    /// is accepted at zero or is refused under another field's name, or when a
    /// per-key control is allowed to fire after the key's own trigger.
    #[test]
    fn scribe_geometry_controls_are_independent_and_bounded() {
        let base = ScribeGeometry::default();

        // Moving the WAL segment leaves the generation and object targets alone.
        let mut moved = GeometryOverride::defaults();
        moved.wal_segment_bytes = 64 * 1024 * 1024;
        let wal_moved = moved.build().expect("a smaller WAL segment is valid alone");
        assert_eq!(wal_moved.wal_segment_bytes(), 64 * 1024 * 1024);
        assert_eq!(
            wal_moved.memtable_budget_bytes(),
            base.memtable_budget_bytes()
        );
        assert_eq!(
            wal_moved.staging_target_file_size_bytes(),
            base.staging_target_file_size_bytes()
        );

        // Moving the memtable budget leaves the object target alone: a budget
        // is not an object-size promise.
        let mut moved = GeometryOverride::defaults();
        moved.memtable_budget_bytes = 4 * 1024 * 1024 * 1024;
        let generation_moved = moved
            .build()
            .expect("a larger memtable budget is valid alone");
        assert_ne!(
            generation_moved.memtable_budget_bytes(),
            base.memtable_budget_bytes()
        );
        assert_eq!(
            generation_moved.staging_target_file_size_bytes(),
            DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES
        );
        assert_eq!(
            generation_moved.wal_segment_bytes(),
            base.wal_segment_bytes()
        );

        // Moving the object target moves neither the WAL segment nor the
        // memtable budget: the assembled object is a separate geometry.
        let target_moved = base
            .with_staging_target_file_size_bytes(64 * 1024 * 1024)
            .expect("a smaller object target is valid alone");
        assert_eq!(
            target_moved.staging_target_file_size_bytes(),
            64 * 1024 * 1024
        );
        assert_eq!(target_moved.wal_segment_bytes(), base.wal_segment_bytes());
        assert_eq!(
            target_moved.memtable_budget_bytes(),
            base.memtable_budget_bytes()
        );
        assert_eq!(target_moved.generation_max_age(), base.generation_max_age());

        // An explicit cap stays put, and an explicit zero is refused by name.
        let capped = base
            .with_wal_retained_bytes(64 * 1024 * 1024)
            .expect("a small WAL cap is valid alone");
        assert_eq!(
            capped
                .with_shard_count(4)
                .expect("four shards are valid")
                .wal_retained_bytes(),
            64 * 1024 * 1024
        );
        assert_eq!(capped.wal_segment_bytes(), base.wal_segment_bytes());
        assert_eq!(
            base.with_wal_retained_bytes(0)
                .expect_err("a zero WAL cap must refuse"),
            ScribeGeometryError::Zero {
                field: "wal_retained_bytes"
            }
        );

        assert_every_required_field_is_refused_at_zero();
        assert_per_key_controls_may_only_fire_earlier();
    }

    /// Above 7/8 of the budget the pressure releases exactly the excess, and
    /// writes are refused only from the full budget on.
    ///
    /// # Panics
    ///
    /// Panics when pressure starts at or below 7/8, releases anything but the
    /// excess, or when the full budget is reported before it is reached.
    #[test]
    fn memtable_pressure_starts_past_seven_eighths_and_refusal_at_the_full_budget() {
        let geometry = ScribeGeometry::default();
        let budget = usize::try_from(geometry.memtable_budget_bytes()).expect("fits usize");
        let high = budget / 8 * 7;
        assert_eq!(geometry.memtable_pressure_release_bytes(0), None);
        assert_eq!(geometry.memtable_pressure_release_bytes(high), None);
        assert_eq!(geometry.memtable_pressure_release_bytes(high + 1), Some(1));
        assert_eq!(
            geometry.memtable_pressure_release_bytes(budget),
            Some(budget - high)
        );
        assert!(!geometry.memtable_budget_full(budget - 1));
        assert!(geometry.memtable_budget_full(budget));
    }

    /// The memtable budget is pod-wide: it defaults to half the Bifrost cap
    /// with a 2 GiB floor, sizes the default WAL cap at one budget whatever
    /// the shard count, and must hold four hot objects.
    ///
    /// # Panics
    ///
    /// Panics when the derived budget or cap is wrong, when the cap follows
    /// the shard count, or when a budget below four hot targets is accepted
    /// or one exactly at it is refused.
    #[test]
    fn the_pod_memtable_budget_holds_four_hot_targets_and_sizes_the_wal_cap() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let base = ScribeGeometry::default();
        assert_eq!(base.memtable_budget_bytes(), 2 * GIB);
        assert_eq!(ScribeGeometry::derived_memtable_budget_bytes(0), 2 * GIB);
        assert_eq!(
            ScribeGeometry::derived_memtable_budget_bytes(4 * GIB),
            2 * GIB
        );
        assert_eq!(
            ScribeGeometry::derived_memtable_budget_bytes(90 * GIB),
            45 * GIB
        );
        assert_eq!(base.wal_retained_bytes(), 2 * GIB);
        assert_eq!(
            base.with_shard_count(16)
                .expect("sixteen shards are valid")
                .wal_retained_bytes(),
            2 * GIB,
            "the budget is pod-wide, so more shards do not widen the WAL cap"
        );

        let mut at_floor = GeometryOverride::defaults();
        at_floor.memtable_budget_bytes = 4 * DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES;
        at_floor
            .build()
            .expect("a budget of exactly four hot targets is coherent");
        let mut below = at_floor;
        below.memtable_budget_bytes -= 1;
        assert!(matches!(
            below
                .build()
                .expect_err("a budget below four hot targets must refuse"),
            ScribeGeometryError::Incoherent {
                field: "memtable_budget_bytes",
                ..
            }
        ));
        assert!(
            ScribeGeometry::default()
                .with_staging_target_file_size_bytes(GIB)
                .is_err(),
            "raising the hot target above a quarter of the budget must refuse too"
        );
        assert!(
            matches!(
                ScribeGeometry::new(
                    DEFAULT_SHARD_COUNT,
                    DEFAULT_WAL_SEGMENT_BYTES,
                    u64::MAX,
                    DEFAULT_GENERATION_MAX_AGE,
                    None,
                    None,
                    u64::MAX / 4 + 1,
                ),
                Err(ScribeGeometryError::Incoherent {
                    field: "memtable_budget_bytes",
                    ..
                })
            ),
            "four hot targets past u64::MAX can never fit even the largest budget"
        );
    }

    /// One zeroed field and its expected refusal name.
    ///
    /// Named because the inventory is an array of function pointers: spelling
    /// the pair out once keeps the walk readable and satisfies the workspace
    /// bar on inline type complexity.
    type ZeroCase = (&'static str, fn(&mut GeometryOverride));

    /// Asserts every required geometry field is refused at zero, by its own name.
    ///
    /// Walking the complete inventory is what makes the bound a property of the
    /// validator rather than of the two fields a derivation happens to divide:
    /// a validator that stopped checking one field fails here instead of
    /// booting a pod whose flush trigger silently vanished.
    ///
    /// # Panics
    ///
    /// Panics when any required field is accepted at zero or is refused under
    /// another field's name.
    fn assert_every_required_field_is_refused_at_zero() {
        // Bounded: every required field is refused at zero, under its own name.
        // Each case zeroes exactly one field and leaves the rest at production
        // defaults, so a refusal proves that field is checked rather than that
        // some other field happened to fail first.
        let zero_cases: [ZeroCase; 4] = [
            ("shard_count", |over| over.shard_count = 0),
            ("wal_segment_bytes", |over| over.wal_segment_bytes = 0),
            ("memtable_budget_bytes", |over| {
                over.memtable_budget_bytes = 0;
            }),
            ("staging_target_file_size_bytes", |over| {
                over.staging_target_file_size_bytes = 0;
            }),
        ];
        for (field, zero) in zero_cases {
            let mut over = GeometryOverride::defaults();
            zero(&mut over);
            assert_eq!(
                over.build()
                    .expect_err("a zero required field must refuse by name"),
                ScribeGeometryError::Zero { field },
                "zeroing {field} must be refused under its own name"
            );
        }

        // A zero dwell is a vanished flush control, not a disabled
        // one, so it is refused by name alongside the byte-valued fields.
        let mut ageless = GeometryOverride::defaults();
        ageless.generation_max_age = Duration::ZERO;
        assert_eq!(
            ageless
                .build()
                .expect_err("a zero generation age must refuse"),
            ScribeGeometryError::Zero {
                field: "generation_max_age"
            }
        );
    }

    /// Asserts each per-`SealKey` control may only fire earlier than the key's
    /// own target or dwell.
    ///
    /// A control permitted to fire *after* the key's own trigger is not an
    /// early seal at all, and one permitted at zero would freeze every key on
    /// its first row, so both directions are refused and the coherent interior
    /// is proven to be accepted.
    ///
    /// # Panics
    ///
    /// Panics when a late or zero per-key control is admitted, or when a
    /// control strictly inside the key's own trigger is refused.
    fn assert_per_key_controls_may_only_fire_earlier() {
        // A key may seal earlier than its own target, never later — on size.
        let ceiling =
            usize::try_from(DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES).expect("ceiling fits");
        let mut late_size = GeometryOverride::defaults();
        late_size.seal_key_early_seal_bytes = Some(ceiling + 1);
        assert!(matches!(
            late_size.build().expect_err("a late size seal must refuse"),
            ScribeGeometryError::Incoherent {
                field: "seal_key_early_seal_bytes",
                ..
            }
        ));
        // Exactly at the target is the boundary that still fires with it.
        let mut at_limit = GeometryOverride::defaults();
        at_limit.seal_key_early_seal_bytes = Some(ceiling);
        assert_eq!(
            at_limit
                .build()
                .expect("a seal exactly at the key's target is coherent")
                .seal_key_early_seal_bytes(),
            Some(ceiling)
        );
        // A zero early seal would freeze every key on its first row.
        let mut zero_size = GeometryOverride::defaults();
        zero_size.seal_key_early_seal_bytes = Some(0);
        assert_eq!(
            zero_size
                .build()
                .expect_err("a zero early seal must refuse"),
            ScribeGeometryError::Zero {
                field: "seal_key_early_seal_bytes"
            }
        );

        // And never later on age either, in both incoherent directions.
        for late_age in [
            Duration::ZERO,
            DEFAULT_GENERATION_MAX_AGE + Duration::from_secs(1),
        ] {
            let mut over = GeometryOverride::defaults();
            over.seal_key_max_age = Some(late_age);
            assert!(
                matches!(
                    over.build()
                        .expect_err("a key may only seal earlier than its dwell"),
                    ScribeGeometryError::Incoherent {
                        field: "seal_key_max_age",
                        ..
                    }
                ),
                "a per-key age of {late_age:?} must be refused"
            );
        }
        // An age strictly inside the dwell is the control's whole point.
        let mut early_age = GeometryOverride::defaults();
        early_age.seal_key_max_age = Some(DEFAULT_GENERATION_MAX_AGE / 2);
        assert_eq!(
            early_age
                .build()
                .expect("a key sealing earlier than its dwell is coherent")
                .seal_key_max_age(),
            Some(DEFAULT_GENERATION_MAX_AGE / 2)
        );
    }

    /// CPU-derived shard count scales linearly with `effective_cpu / 4` clamped
    /// to `[1, 8]`, and multi-shard per-shard memtable key targets stay bounded
    /// in `[128 MiB, 256 MiB]` while preserving single-shard and small test
    /// targets.
    ///
    /// # Panics
    ///
    /// Panics if derived shard counts, geometry construction, or per-shard key
    /// target assertions fail.
    #[test]
    fn multi_shard_default_sizing_and_bounded_per_shard_memtable() {
        const MIB: usize = 1024 * 1024;
        assert_eq!(ScribeGeometry::derived_shard_count(1), 1);
        assert_eq!(ScribeGeometry::derived_shard_count(4), 1);
        assert_eq!(ScribeGeometry::derived_shard_count(8), 2);
        assert_eq!(ScribeGeometry::derived_shard_count(16), 4);
        assert_eq!(ScribeGeometry::derived_shard_count(32), 8);
        assert_eq!(ScribeGeometry::derived_shard_count(64), 8);

        let base = ScribeGeometry::default();
        assert_eq!(base.per_shard_key_target_bytes(), 512 * MIB);
        assert_eq!(
            base.with_shard_count(2)
                .expect("2 shards")
                .per_shard_key_target_bytes(),
            256 * MIB
        );
        assert_eq!(
            base.with_shard_count(4)
                .expect("4 shards")
                .per_shard_key_target_bytes(),
            128 * MIB
        );
        assert_eq!(
            base.with_shard_count(8)
                .expect("8 shards")
                .per_shard_key_target_bytes(),
            128 * MIB
        );

        let small_test = ScribeGeometry::for_memtable_budget(
            4 * 1024 * 1024,
            4 * 64 * 1024,
            DEFAULT_GENERATION_MAX_AGE,
            64 * 1024,
        )
        .expect("small target")
        .with_shard_count(4)
        .expect("4 shards on small target");
        assert_eq!(small_test.per_shard_key_target_bytes(), 64 * 1024);
    }
}
