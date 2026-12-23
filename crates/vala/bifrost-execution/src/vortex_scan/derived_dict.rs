//! Execution-owned preparation of governed derived dictionary tables.
//!
//! Storage owns the table, its single-flight claim, charging, publication,
//! eviction, and retirement. This module owns the SQL semantics: it evaluates
//! the compiled predicate on entry bytes and prepares each code's state,
//! derived fingerprint, length, and derived-image class, then publishes the
//! entries through the storage claim.

use std::collections::HashMap;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::CancellationToken;

use super::worker_cursor::check_cancel;
use crate::storage::dictionary::cache::{
    CachedFrontCodedFingerprintsEntry, CeilingCharge, DerivedCodeCacheEntry, DerivedDictClaim,
    DerivedDictSpec, DerivedDictTable, DerivedLookup, InlineStrPredFast, StagedEntries,
};
use crate::storage::dictionary::derive::{
    DerivedLengthMetric, PrefixDelimPattern, extract_prefix_delim_bytes, utf8_char_len,
};

/// Evaluates compiled `pred` directly on `entry` bytes (`None` is SQL `NULL`),
/// collapsing unknown to `false` per `WHERE` semantics.
#[inline]
pub(crate) fn inline_str_pred_admits(pred: InlineStrPredFast, entry: Option<&[u8]>) -> bool {
    match pred {
        InlineStrPredFast::Null => entry.is_none(),
        InlineStrPredFast::NotNull => entry.is_some(),
        InlineStrPredFast::Empty => entry.is_some_and(<[u8]>::is_empty),
        InlineStrPredFast::NonEmpty => entry.is_some_and(|b| !b.is_empty()),
    }
}

/// Checks `cancel` when present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is cancelled.
fn check_opt_cancel(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    cancel.map_or(Ok(()), check_cancel)
}

/// Maps an allocator refusal during a derived-table build.
fn derived_alloc_err(e: std::collections::TryReserveError) -> DataFusionError {
    DataFusionError::ResourcesExhausted(format!("derived dictionary table: {e}"))
}

/// Prepares governed [`DerivedDictTable`]s under one expression's
/// [`DerivedDictSpec`]: the per-query owner of predicate evaluation, derived
/// keys, lengths, and classes for every dictionary it drains.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DerivedTablePreparer {
    /// Expression semantics the tables are prepared and keyed under.
    spec: DerivedDictSpec,
}

impl DerivedTablePreparer {
    /// Creates a preparer for `spec`.
    pub(crate) const fn new(spec: DerivedDictSpec) -> Self {
        Self { spec }
    }

    /// Returns the governed table of `entry`'s resident dictionary under this
    /// preparer's semantics, preparing it once across workers and queries.
    ///
    /// A resident table is a hit. On a miss the elected caller reserves the
    /// table (through the claim) and its transient class map first and its
    /// transient key buffers before they grow, prepares outside the store
    /// lock, and publishes; concurrent callers never wait and get `None` while
    /// it builds. Returns `None` for a query-scoped entry, a retired store, a
    /// refused reservation, or a failed build (cancellation surfaces at the
    /// caller's next check); the claim then aborts.
    #[must_use]
    pub(crate) fn governed_table(
        self,
        entry: &CachedFrontCodedFingerprintsEntry,
        cancel: Option<&CancellationToken>,
    ) -> Option<Arc<DerivedDictTable>> {
        let claim = match entry.lookup_or_claim_derived(self.spec) {
            DerivedLookup::Hit(table) => return Some(table),
            DerivedLookup::Skip => return None,
            DerivedLookup::Claim(claim) => claim,
        };
        let scratch = claim.try_reserve(Self::build_scratch_bytes(claim.dict_len()))?;
        let entries = self.prepare(&claim, cancel).ok()?;
        drop(scratch);
        claim.publish(entries).ok()
    }

    /// Returns the derived key bytes of valid entry `orig`.
    fn derive(self, orig: &[u8]) -> &[u8] {
        match self.spec.prefix_strip_www {
            Some(strip_www) => {
                extract_prefix_delim_bytes(
                    orig,
                    PrefixDelimPattern { strip_www },
                    self.spec.check_tail_newline,
                )
                .0
            }
            None => orig,
        }
    }

    /// Returns `orig`'s length under the spec's metric, or `None` when
    /// measuring faults (invalid UTF-8 under `char_length`) or exceeds `u32`.
    fn measure(self, orig: &[u8]) -> Option<u32> {
        let len = match self.spec.length {
            DerivedLengthMetric::None => 0,
            DerivedLengthMetric::ByteLength => orig.len(),
            DerivedLengthMetric::CharLength => {
                std::str::from_utf8(orig).ok()?;
                utf8_char_len(orig)
            }
        };
        u32::try_from(len).ok()
    }

    /// Evaluates one entry (`None` is NULL), returning its state and length and
    /// leaving a valid entry's derived bytes in `classes`' current key.
    ///
    /// # Errors
    ///
    /// Propagates a refused key-buffer charge.
    fn evaluate(
        self,
        opt: Option<&[u8]>,
        classes: &mut DerivedClasses<'_, '_>,
    ) -> DataFusionResult<(u8, u32)> {
        let pass = self
            .spec
            .predicate
            .is_none_or(|p| inline_str_pred_admits(p, opt));
        let Some(orig) = opt.filter(|_| pass) else {
            let state = if pass {
                DerivedCodeCacheEntry::STATE_NULL
            } else {
                DerivedCodeCacheEntry::STATE_FILTERED
            };
            return Ok((state, 0));
        };
        let Some(len) = self.measure(orig) else {
            return Ok((DerivedCodeCacheEntry::STATE_UNPREPARED, 0));
        };
        classes.set_current(self.derive(orig))?;
        Ok((DerivedCodeCacheEntry::STATE_VALID, len))
    }

    /// Returns the transient bytes [`Self::prepare`] holds beside the table for
    /// a `dict_len`-entry dictionary: the fingerprint-to-class map at full size.
    const fn build_scratch_bytes(dict_len: usize) -> usize {
        crate::resources::hashmap_bytes::hashmap_backing_bytes::<[u64; 2], u32>(dict_len)
    }

    /// Prepares every code of `claim`'s dictionary in code order: state,
    /// derived fingerprint, length, and an exact class (byte-equal to a
    /// canonical code of its fingerprint, or its own code on a collision).
    /// Entries decode sequentially from a source staged once
    /// ([`StagedEntries`]), so no restart block is decompressed per code. The
    /// staged source, entry buffers, and variable-width key buffers charge the
    /// claim before they allocate.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation and propagates
    /// allocation, staging, or key-buffer charge refusals and front-coded
    /// decode errors.
    fn prepare(
        self,
        claim: &DerivedDictClaim<'_>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Box<[DerivedCodeCacheEntry]>> {
        let n = u32::try_from(claim.dict_len())
            .map_err(|_| DataFusionError::Execution("dictionary exceeds u32 codes".to_owned()))?;
        let mut walk = claim.stage(cancel)?;
        let mut out = Vec::new();
        out.try_reserve_exact(n as usize)
            .map_err(derived_alloc_err)?;
        let mut classes = DerivedClasses::new(claim, n as usize)?;
        for code in 0..n {
            if code.trailing_zeros() >= 10 {
                check_opt_cancel(cancel)?;
            }
            let (state, len) = self.evaluate(walk.next(code)?, &mut classes)?;
            let mut slot = DerivedCodeCacheEntry {
                orig_len_u32: len,
                predicate_pass: state,
                ..DerivedCodeCacheEntry::EMPTY
            };
            if state == DerivedCodeCacheEntry::STATE_VALID {
                slot.fp = crate::storage::dictionary::key::fp128_bytes(&classes.cur_bytes);
                slot.rep_code = classes.class_of(self, &mut walk, (code, slot.fp))?;
            }
            out.push(slot);
        }
        Ok(out.into_boxed_slice())
    }
}

/// Exact derived-image class assignment while [`DerivedTablePreparer::prepare`]
/// walks a dictionary in code order.
struct DerivedClasses<'c, 'a> {
    /// First code (canonical class) of each derived fingerprint.
    canonical: HashMap<[u64; 2], u32>,
    /// Fingerprint and class of the previous valid code, whose derived bytes sit
    /// in [`Self::prev_bytes`].
    prev: Option<([u64; 2], u32)>,
    /// Derived bytes of the code being prepared.
    cur_bytes: Vec<u8>,
    /// Derived bytes of the previous valid code; always as large as
    /// [`Self::cur_bytes`], since the two swap after every class.
    prev_bytes: Vec<u8>,
    /// Store charge for both key buffers' capacity, replaced before they grow.
    key_charge: Option<CeilingCharge>,
    /// Claim [`Self::key_charge`] is reserved through.
    claim: &'c DerivedDictClaim<'a>,
}

impl<'c, 'a> DerivedClasses<'c, 'a> {
    /// Starts classing a `codes`-code walk whose key buffers charge `claim`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the allocator refuses
    /// the fingerprint-to-class map.
    fn new(claim: &'c DerivedDictClaim<'a>, codes: usize) -> DataFusionResult<Self> {
        let mut canonical = HashMap::new();
        canonical.try_reserve(codes).map_err(derived_alloc_err)?;
        Ok(Self {
            canonical,
            prev: None,
            cur_bytes: Vec::new(),
            prev_bytes: Vec::new(),
            key_charge: None,
            claim,
        })
    }

    /// Copies `key` into [`Self::cur_bytes`]. A key wider than the buffers first
    /// charges both at the next power of two (evicting unpinned slots under
    /// pressure), then grows them, so no key byte is ever held uncharged.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the store or the
    /// allocator refuses the growth.
    fn set_current(&mut self, key: &[u8]) -> DataFusionResult<()> {
        self.cur_bytes.clear();
        if key.len() > self.cur_bytes.capacity() {
            let cap = key.len().next_power_of_two();
            let charge = self
                .claim
                .try_reserve(cap.saturating_mul(2))
                .ok_or_else(|| {
                    DataFusionError::ResourcesExhausted("derived dictionary key buffers".to_owned())
                })?;
            self.cur_bytes
                .try_reserve_exact(cap)
                .map_err(derived_alloc_err)?;
            self.prev_bytes
                .try_reserve_exact(cap.saturating_sub(self.prev_bytes.len()))
                .map_err(derived_alloc_err)?;
            self.key_charge = Some(charge);
        }
        self.cur_bytes.extend_from_slice(key);
        Ok(())
    }

    /// Returns the class of `code`, whose derived bytes are [`Self::cur_bytes`]:
    /// the previous code's class when adjacent bytes are equal, else its
    /// fingerprint's canonical code once that code's derived bytes are confirmed
    /// equal, else `code` itself. The current key then becomes the previous one.
    ///
    /// # Errors
    ///
    /// Propagates front-coded decode errors re-decoding a canonical code from `walk`.
    fn class_of(
        &mut self,
        prep: DerivedTablePreparer,
        walk: &mut StagedEntries<'_>,
        (code, fp): (u32, [u64; 2]),
    ) -> DataFusionResult<u32> {
        let class = match self.prev {
            Some((prev_fp, prev_class)) if prev_fp == fp && self.prev_bytes == self.cur_bytes => {
                prev_class
            }
            _ => match self.canonical.entry(fp) {
                std::collections::hash_map::Entry::Vacant(slot) => *slot.insert(code),
                std::collections::hash_map::Entry::Occupied(slot) => {
                    let canon = *slot.get();
                    let cur = self.cur_bytes.as_slice();
                    let equal = walk.resolve(canon)?.is_some_and(|b| prep.derive(b) == cur);
                    if equal { canon } else { code }
                }
            },
        };
        std::mem::swap(&mut self.prev_bytes, &mut self.cur_bytes);
        self.prev = Some((fp, class));
        Ok(class)
    }
}

/// Returns the store room one `dict_len`-code build over an uncompressed
/// dictionary needs beside its resident fingerprints when no derived key
/// exceeds `max_key` bytes and no entry exceeds `max_entry` bytes: its table,
/// transient class map, transient key buffers, and transient entry buffers.
#[cfg(test)]
pub(crate) const fn one_build_bytes(dict_len: usize, max_key: usize, max_entry: usize) -> usize {
    DerivedDictTable::charged_bytes_for(dict_len)
        + DerivedTablePreparer::build_scratch_bytes(dict_len)
        + 2 * max_key.next_power_of_two()
        + 2 * max_entry
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::error::{DataFusionError, Result as DataFusionResult};
    use tokio_util::sync::CancellationToken;

    use super::{DerivedClasses, DerivedTablePreparer, one_build_bytes};
    use crate::resources::OracleResources;
    use crate::storage::dictionary::cache::derived_dict_tests::{
        encoded_offsets, front_code, hold_build, refused, resident, resident_over,
    };
    use crate::storage::dictionary::cache::{
        CachedFrontCodedFingerprintsEntry, DerivedCodeCacheEntry, DerivedDictSpec,
        DerivedDictTable, DerivedLookup, FrontCodedEncodedSource, FrontCodedFingerprintsStore,
        InlineStrPredFast,
    };
    use crate::storage::dictionary::derive::DerivedLengthMetric;

    /// Returns the URL-host key spec with `predicate` and `length`.
    const fn host_spec(
        predicate: Option<InlineStrPredFast>,
        length: DerivedLengthMetric,
    ) -> DerivedDictSpec {
        DerivedDictSpec {
            prefix_strip_www: Some(true),
            check_tail_newline: true,
            predicate,
            length,
        }
    }

    /// Returns `entry`'s governed table under `spec` with no cancellation.
    fn table(
        entry: &CachedFrontCodedFingerprintsEntry,
        spec: DerivedDictSpec,
    ) -> Option<Arc<DerivedDictTable>> {
        DerivedTablePreparer::new(spec).governed_table(entry, None)
    }

    /// A lookup while another flight builds returns at once without a table;
    /// workers released together then build once from one sequential walk (no
    /// per-code restart-block resolution), every table they get is the one later
    /// queries reuse, and a worker panic fails the test.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when admission or a build is refused.
    ///
    /// # Panics
    ///
    /// Panics if an active build is awaited, workers get different tables, a
    /// class, length, or table key differs, a restart block resolves per code,
    /// or a worker panics.
    #[test]
    fn derived_dict_builds_once_and_reuses_across_workers() -> DataFusionResult<()> {
        let resources = OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let values: Vec<Option<&[u8]>> = (0..200)
            .map(|i| {
                Some(if i % 2 == 0 {
                    &b"http://a.com/x"[..]
                } else {
                    b"https://www.b.com/y"
                })
            })
            .collect();
        let entry = resident(&values, &store, &resources)?;
        let spec = host_spec(None, DerivedLengthMetric::ByteLength);
        let building = hold_build(&entry, spec).ok_or_else(refused)?;
        assert!(
            table(&entry, spec).is_none(),
            "an active build is skipped, never awaited"
        );
        drop(building);
        let start = std::sync::Barrier::new(4);
        let seen: Vec<Option<Arc<DerivedDictTable>>> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        table(&entry, spec)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| {
                    w.join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        });
        let warm = table(&entry, spec).ok_or_else(refused)?;
        assert!(
            seen.iter().flatten().count() >= 1
                && seen.iter().flatten().all(|t| Arc::ptr_eq(t, &warm)),
            "one build serves every worker"
        );
        let e = warm.entries();
        assert_eq!(
            (e[0].rep_code, e[2].rep_code, e[1].rep_code, e[3].rep_code),
            (0, 0, 1, 1),
            "non-adjacent equal hosts share a class"
        );
        assert_eq!(
            entry.resolve_block_calls(),
            0,
            "the build decodes sequentially, never per code"
        );
        assert_eq!(e[1].orig_len_u32, 19);
        let other = table(
            &entry,
            host_spec(
                Some(InlineStrPredFast::NonEmpty),
                DerivedLengthMetric::ByteLength,
            ),
        )
        .ok_or_else(refused)?;
        assert!(
            !Arc::ptr_eq(&other, &warm),
            "expression semantics key the table"
        );
        Ok(())
    }

    /// NULLs follow the predicate, filtered and newline entries prepare exactly,
    /// faulting codes stay unprepared, and equal fingerprints without equal bytes
    /// keep separate classes.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when admission or a build is refused.
    ///
    /// # Panics
    ///
    /// Panics if a state, fingerprint, length, or class differs.
    #[test]
    fn derived_dict_states_newlines_faults_and_collisions() -> DataFusionResult<()> {
        let resources = OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let values: [Option<&[u8]>; 5] = [
            Some(b"http://a.com/\n"),
            None,
            Some(b""),
            Some(b"http://\xff.com/"),
            Some(b"http://a.com/z"),
        ];
        let entry = resident(&values, &store, &resources)?;
        let spec = host_spec(
            Some(InlineStrPredFast::NonEmpty),
            DerivedLengthMetric::CharLength,
        );
        let e = table(&entry, spec).ok_or_else(refused)?.entries().to_vec();
        let states: Vec<u8> = e.iter().map(|s| s.predicate_pass).collect();
        assert_eq!(
            states,
            [3, 2, 2, 0, 3],
            "valid, NULL filtered, empty filtered, faulting unprepared, valid"
        );
        let fp = crate::storage::dictionary::key::fp128_bytes;
        assert_eq!(
            (e[0].fp, e[4].fp, e[0].orig_len_u32),
            (fp(b"http://a.com/\n"), fp(b"a.com"), 14),
            "a newline tail keeps the whole entry"
        );
        let mut keep_all = host_spec(None, DerivedLengthMetric::None);
        keep_all.prefix_strip_www = None;
        let all = table(&entry, keep_all).ok_or_else(refused)?;
        assert_eq!(
            all.entries()[1].predicate_pass,
            DerivedCodeCacheEntry::STATE_NULL
        );
        let DerivedLookup::Claim(claim) = entry.lookup_or_claim_derived(DerivedDictSpec {
            length: DerivedLengthMetric::ByteLength,
            ..keep_all
        }) else {
            return Err(refused());
        };
        let (mut classes, mut walk) = (DerivedClasses::new(&claim, 1)?, claim.stage(None)?);
        let prep = DerivedTablePreparer::new(keep_all);
        classes.canonical.insert([7, 7], 0);
        classes.set_current(b"http://a.com/z")?;
        assert_eq!(
            classes.class_of(prep, &mut walk, (4, [7, 7]))?,
            4,
            "collision keeps its own class"
        );
        classes.set_current(b"http://a.com/z")?;
        assert_eq!(
            classes.class_of(prep, &mut walk, (9, [7, 7]))?,
            4,
            "adjacent equal bytes share"
        );
        Ok(())
    }

    /// The store ceiling refuses an oversized build, an unpinned table is evicted
    /// for another, and retiring the store releases every byte.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when admission or a build is refused.
    ///
    /// # Panics
    ///
    /// Panics if the oversized build is admitted, a refusal or eviction leaves
    /// bytes behind, or retirement does not release to 0 B.
    #[test]
    fn derived_dict_refusal_eviction_and_retire_release() -> DataFusionResult<()> {
        let resources = OracleResources::for_test().metadata();
        let before = resources.process_memory_used_bytes();
        let values: Vec<Option<&[u8]>> = (0..64).map(|_| Some(&b"http://a.com/"[..])).collect();
        let probe = FrontCodedFingerprintsStore::new();
        let entry = resident(&values, &probe, &resources)?;
        let fp_only = probe.resident_bytes();
        let spec = host_spec(None, DerivedLengthMetric::None);
        let one = table(&entry, spec).ok_or_else(refused)?;
        assert_eq!(probe.resident_bytes(), fp_only + one.retained_bytes());
        drop((one, entry));
        probe.retire();
        assert_eq!(probe.resident_bytes(), 0);
        assert_eq!(
            resources.process_memory_used_bytes(),
            before,
            "retire releases to 0 B"
        );

        let one_build = fp_only + one_build_bytes(64, b"a.com".len(), b"http://a.com/".len());
        let store = FrontCodedFingerprintsStore::with_limit(one_build - 1);
        let entry = resident(&values, &store, &resources)?;
        assert!(
            table(&entry, spec).is_none(),
            "table, class map, and key buffers exceed the ceiling"
        );
        assert_eq!(
            store.resident_bytes(),
            fp_only,
            "refusal leaves nothing behind"
        );
        drop(entry);
        store.clear();
        let roomy = FrontCodedFingerprintsStore::with_limit(one_build);
        let entry = resident(&values, &roomy, &resources)?;
        drop(table(&entry, spec).ok_or_else(refused)?);
        let second =
            table(&entry, host_spec(None, DerivedLengthMetric::ByteLength)).ok_or_else(refused)?;
        assert_eq!(
            roomy.resident_bytes(),
            fp_only + second.retained_bytes(),
            "the unpinned table was evicted"
        );
        drop((second, entry));
        roomy.retire();
        assert_eq!(resources.process_memory_used_bytes(), before);
        Ok(())
    }

    /// Wide derived keys charge both key buffers to the store before they grow:
    /// a ceiling one byte short refuses the build without residue, an exact
    /// ceiling builds, and the key charge ends with the build.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when admission is refused.
    ///
    /// # Panics
    ///
    /// Panics if the short ceiling builds, the exact ceiling refuses, a build
    /// leaves key-buffer bytes behind, or a prepared entry differs.
    #[test]
    fn derived_dict_charges_wide_key_buffers_before_growth() -> DataFusionResult<()> {
        let resources = OracleResources::for_test().metadata();
        let wide = vec![b'k'; 5_000];
        let values: Vec<Option<&[u8]>> = vec![Some(&wide[..]); 3];
        let probe = FrontCodedFingerprintsStore::new();
        let fp_only = resident(&values, &probe, &resources).map(|_| probe.resident_bytes())?;
        let spec = DerivedDictSpec {
            prefix_strip_www: None,
            check_tail_newline: false,
            predicate: None,
            length: DerivedLengthMetric::ByteLength,
        };
        let build = fp_only + one_build_bytes(3, wide.len(), wide.len());
        for (limit, builds) in [(build - 1, false), (build, true)] {
            let store = FrontCodedFingerprintsStore::with_limit(limit);
            let entry = resident(&values, &store, &resources)?;
            let built = table(&entry, spec);
            assert_eq!(built.is_some(), builds, "ceiling {limit}");
            assert_eq!(
                store.resident_bytes(),
                fp_only + built.as_ref().map_or(0, |t| t.retained_bytes()),
                "ceiling {limit}"
            );
            assert!(built.is_none_or(|t| {
                t.entries()
                    .iter()
                    .all(|e| e.orig_len_u32 == 5_000 && e.rep_code == 0)
            }));
        }
        Ok(())
    }

    /// Encoded `VarBin` offsets are charged before they decode: a ceiling one
    /// byte short of the build plus the decoded offsets refuses it without
    /// residue, an exact ceiling builds, and both release to 0 B.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when admission is refused, or a fixture error.
    ///
    /// # Panics
    ///
    /// Panics if the short ceiling builds, the exact ceiling refuses, or bytes
    /// stay charged after the store retires.
    #[test]
    fn derived_dict_charges_encoded_offsets_before_decoding() -> DataFusionResult<()> {
        let resources = OracleResources::for_test().metadata();
        let before = resources.process_memory_used_bytes();
        let values: Vec<Option<&[u8]>> = (0..40).map(|_| Some(&b"http://a.com/"[..])).collect();
        let probe = FrontCodedFingerprintsStore::new();
        let fp_only = resident_over(&values, encoded_offsets(&values)?, &probe, &resources)
            .map(|_| probe.resident_bytes())?;
        probe.retire();
        let offsets = (values.len() + 1) * size_of::<u32>();
        let build = fp_only
            + one_build_bytes(values.len(), b"a.com".len(), b"http://a.com/".len())
            + offsets;
        let spec = host_spec(None, DerivedLengthMetric::ByteLength);
        for (limit, builds) in [(build - 1, false), (build, true)] {
            let store = FrontCodedFingerprintsStore::with_limit(limit);
            let entry = resident_over(&values, encoded_offsets(&values)?, &store, &resources)?;
            let built = table(&entry, spec);
            assert_eq!(built.is_some(), builds, "ceiling {limit}");
            assert_eq!(
                store.resident_bytes(),
                fp_only + built.as_ref().map_or(0, |t| t.retained_bytes()),
                "ceiling {limit}: staging released"
            );
            drop((built, entry));
            store.retire();
            assert_eq!(
                resources.process_memory_used_bytes(),
                before,
                "ceiling {limit}: 0 B after retire"
            );
        }
        Ok(())
    }

    /// A cancelled build returns no table, leaves nothing charged, and frees
    /// its claim for a later build.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when admission or the retry is refused.
    ///
    /// # Panics
    ///
    /// Panics if the cancelled build returns a table or leaves bytes.
    #[test]
    fn derived_dict_cancelled_build_aborts() -> DataFusionResult<()> {
        let resources = OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let values: Vec<Option<&[u8]>> = vec![Some(&b"http://a.com/"[..]); 3];
        let entry = resident(&values, &store, &resources)?;
        let fp_only = store.resident_bytes();
        let (cancel, spec) = (
            CancellationToken::new(),
            host_spec(None, DerivedLengthMetric::None),
        );
        cancel.cancel();
        assert!(
            DerivedTablePreparer::new(spec)
                .governed_table(&entry, Some(&cancel))
                .is_none()
        );
        assert_eq!(store.resident_bytes(), fp_only, "nothing stays charged");
        table(&entry, spec).ok_or_else(refused)?;
        Ok(())
    }

    /// A compressed dictionary spanning several restart blocks with real shared
    /// prefixes prepares from one staged decompression: every host shares its
    /// first code's class across blocks, every length is exact, and no code
    /// resolves or decompresses a restart block.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when admission or a build is refused, or a
    /// compression error.
    ///
    /// # Panics
    ///
    /// Panics if the source is borrowable, a class or length differs, or a
    /// restart block resolves per code.
    #[test]
    fn derived_dict_compressed_multi_block_prepares_sequentially() -> DataFusionResult<()> {
        use vortex::array::{IntoArray as _, VortexSessionExecute as _};

        let resources = OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let urls: Vec<String> = (0..100)
            .map(|i| format!("https://www.host{}.example/path/{i:03}", i % 7))
            .collect();
        let values: Vec<Option<&[u8]>> = urls.iter().map(|u| Some(u.as_bytes())).collect();
        let plain =
            vortex::array::arrays::VarBinViewArray::from_iter_bin(front_code(&values)).into_array();
        let mut ctx = super::super::ORACLE_VORTEX_SESSION.create_execution_ctx();
        let raw =
            vortex_onpair::onpair_compress(&plain, vortex_onpair::Config::default(), &mut ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
        assert!(
            FrontCodedEncodedSource::try_borrow(&raw, &mut ctx).is_none(),
            "the source is compressed"
        );
        let entry = resident_over(&values, raw, &store, &resources)?;
        let built =
            table(&entry, host_spec(None, DerivedLengthMetric::ByteLength)).ok_or_else(refused)?;
        let got: Vec<(u32, u32)> = built
            .entries()
            .iter()
            .map(|e| (e.rep_code, e.orig_len_u32))
            .collect();
        let want: Vec<(u32, u32)> = (0_u32..100)
            .zip(&urls)
            .map(|(i, u)| (i % 7, u32::try_from(u.len()).unwrap_or(0)))
            .collect();
        assert_eq!(
            got, want,
            "classes span restart blocks and lengths are exact"
        );
        assert_eq!(
            (
                entry.resolve_block_calls(),
                entry.decoded_compressed_views()
            ),
            (0, 0),
            "no per-code restart-block resolution"
        );
        Ok(())
    }
}
