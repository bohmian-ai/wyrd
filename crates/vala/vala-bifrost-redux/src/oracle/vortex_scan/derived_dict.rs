/// Single-column emptiness or nullability predicate compiled once per query so
/// it evaluates directly on dictionary entry bytes and keys governed derived
/// tables by its semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum InlineStrPredFast {
    /// `col IS NULL`.
    Null,
    /// `col IS NOT NULL`.
    NotNull,
    /// `col = ''`.
    Empty,
    /// `col <> ''`.
    NonEmpty,
}

impl InlineStrPredFast {
    /// Evaluates the compiled predicate directly on `entry` bytes (`None` is SQL
    /// `NULL`), collapsing unknown to `false` per `WHERE` semantics.
    #[inline]
    pub(crate) fn eval(self, entry: Option<&[u8]>) -> bool {
        match self {
            Self::Null => entry.is_none(),
            Self::NotNull => entry.is_some(),
            Self::Empty => entry.is_some_and(<[u8]>::is_empty),
            Self::NonEmpty => entry.is_some_and(|b| !b.is_empty()),
        }
    }
}

/// Per-code derived metadata (`32` bytes) prepared once per dictionary: predicate
/// outcome, derived fingerprint, original length, and derived-image class, so
/// repeated drains skip predicate evaluation, prefix extraction, and hashing.
///
/// Shared by worker-local prepared mappings and governed [`DerivedDictTable`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DerivedCodeCacheEntry {
    /// Fingerprint of the derived bytes of a [`Self::STATE_VALID`] code.
    pub(crate) fp: [u64; 2],
    /// Measured original length of a [`Self::STATE_VALID`] code.
    pub(crate) orig_len_u32: u32,
    /// Derived-image class: a code of this dictionary proven by exact derived-byte
    /// equality to share this code's image, so equal classes imply equal images.
    /// Equal fingerprints alone never share a class.
    pub(crate) rep_code: u32,
    /// [`Self::STATE_UNPREPARED`], [`Self::STATE_NULL`], [`Self::STATE_FILTERED`],
    /// or [`Self::STATE_VALID`].
    pub(crate) predicate_pass: u8,
}

impl DerivedCodeCacheEntry {
    /// An unprepared entry.
    pub(crate) const EMPTY: Self = Self { fp: [0, 0], orig_len_u32: 0, rep_code: 0, predicate_pass: Self::STATE_UNPREPARED };
    /// Not prepared: consumers resolve and evaluate the code's bytes. A governed
    /// table marks faulting codes (e.g. invalid UTF-8 under `char_length`) this
    /// way, so their original error surfaces only when a live row references them.
    pub(crate) const STATE_UNPREPARED: u8 = 0;
    /// A NULL entry the predicate admits; its rows count as source NULLs.
    pub(crate) const STATE_NULL: u8 = 1;
    /// An entry the predicate rejects.
    pub(crate) const STATE_FILTERED: u8 = 2;
    /// A valid admitted entry with prepared fingerprint, length, and class.
    pub(crate) const STATE_VALID: u8 = 3;
}

/// Expression semantics a [`DerivedDictTable`] is prepared for: derived key,
/// predicate (which also decides how NULL entries count), and length metric.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DerivedDictSpec {
    /// `Some(strip_www)` derives the native URL-host prefix key
    /// ([`crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern`]); `None`
    /// keys on the entry bytes themselves.
    pub(crate) prefix_strip_www: Option<bool>,
    /// Whether prefix extraction must honor `\n` inside entries.
    pub(crate) check_tail_newline: bool,
    /// Predicate admitting entries; `None` admits all, NULL entries as source NULLs.
    pub(crate) predicate: Option<InlineStrPredFast>,
    /// Length measured into [`DerivedCodeCacheEntry::orig_len_u32`].
    pub(crate) length: crate::oracle::engine::countwalk::DerivedLengthMetric,
}

impl DerivedDictSpec {
    /// Returns the derived key bytes of valid entry `orig`.
    fn derive(self, orig: &[u8]) -> &[u8] {
        use crate::oracle::vortex_engine::dict_eval::{PrefixDelimPattern, extract_prefix_delim_bytes};

        match self.prefix_strip_www {
            Some(strip_www) => extract_prefix_delim_bytes(orig, PrefixDelimPattern { strip_www }, self.check_tail_newline).0,
            None => orig,
        }
    }

    /// Returns `orig`'s length under [`Self::length`], or `None` when measuring
    /// faults (invalid UTF-8 under `char_length`) or exceeds `u32`.
    fn measure(self, orig: &[u8]) -> Option<u32> {
        use crate::oracle::engine::countwalk::DerivedLengthMetric;

        let len = match self.length {
            DerivedLengthMetric::None => 0,
            DerivedLengthMetric::ByteLength => orig.len(),
            DerivedLengthMetric::CharLength => {
                std::str::from_utf8(orig).ok()?;
                crate::oracle::vortex_engine::dict_eval::utf8_char_len(orig)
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
    fn evaluate(self, opt: Option<&[u8]>, classes: &mut DerivedClasses<'_>) -> DataFusionResult<(u8, u32)> {
        let pass = self.predicate.is_none_or(|p| p.eval(opt));
        let Some(orig) = opt.filter(|_| pass) else {
            let state = if pass { DerivedCodeCacheEntry::STATE_NULL } else { DerivedCodeCacheEntry::STATE_FILTERED };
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
        crate::oracle::engine::hashmap_backing_bytes::<[u64; 2], u32>(dict_len)
    }

    /// Prepares every code of `entry` in code order: state, derived fingerprint,
    /// length, and an exact class (byte-equal to a canonical code of its
    /// fingerprint, or its own code on a collision). Entries decode sequentially
    /// from a source staged once ([`StagedEntries`]), so no restart block is
    /// decompressed per code. The staged source, entry buffers, and
    /// variable-width key buffers charge `budget` before they allocate.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation and propagates
    /// allocation, staging, or key-buffer charge refusals and front-coded
    /// decode errors.
    fn prepare(self, entry: &CachedFrontCodedFingerprintsEntry, budget: KeyBudget<'_>, cancel: Option<&CancellationToken>) -> DataFusionResult<Box<[DerivedCodeCacheEntry]>> {
        let n = u32::try_from(entry.table.len()).map_err(|_| DataFusionError::Execution("dictionary exceeds u32 codes".to_owned()))?;
        let mut walk = StagedEntries::new(entry, budget, cancel)?;
        let mut out = Vec::new();
        out.try_reserve_exact(n as usize).map_err(derived_alloc_err)?;
        let mut classes = DerivedClasses::new(budget, n as usize)?;
        for code in 0..n {
            if code.trailing_zeros() >= 10 {
                cancel.map_or(Ok(()), worker_cursor::check_cancel)?;
            }
            let (state, len) = self.evaluate(walk.next(code)?, &mut classes)?;
            let mut slot = DerivedCodeCacheEntry { orig_len_u32: len, predicate_pass: state, ..DerivedCodeCacheEntry::EMPTY };
            if state == DerivedCodeCacheEntry::STATE_VALID {
                slot.fp = crate::oracle::engine::key::fp128_bytes(&classes.cur_bytes);
                slot.rep_code = classes.class_of(self, &mut walk, (code, slot.fp))?;
            }
            out.push(slot);
        }
        Ok(out.into_boxed_slice())
    }
}

/// One front-coded dictionary staged once for a derived-table build: a compressed
/// source decompresses in a single pass, then entries decode sequentially by
/// prefix and earlier codes re-decode within their restart block from the
/// staged bytes, never from the compressed source.
struct StagedEntries<'a> {
    /// Dictionary whose validity governs which codes carry bytes.
    entry: &'a CachedFrontCodedFingerprintsEntry,
    /// Borrowed or once-decompressed front-coded source.
    source: FrontCodedEncodedSource,
    /// Rolling bytes of the code last visited by [`Self::next`].
    cur: Vec<u8>,
    /// Bytes of the code last re-decoded by [`Self::resolve`].
    other: Vec<u8>,
    /// Store charge for the staged source and both entry buffers.
    _charge: CeilingCharge,
}

impl<'a> StagedEntries<'a> {
    /// Charges `budget` for both entry buffers at the dictionary's longest entry
    /// plus the source's staging: a borrowed source's decoded offsets
    /// ([`FrontCodedEncodedSource::borrow_offsets_bytes`]), else a bound on a
    /// compressed source's decoded views and bytes. Only then does it borrow or
    /// decompress the source once. The charge drops with the walk or on any
    /// error. `cancel` is checked before staging and every 1,024 codes of the
    /// length scan.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] when the store or the allocator
    /// refuses, or [`DataFusionError::External`] when decoding fails.
    fn new(entry: &'a CachedFrontCodedFingerprintsEntry, budget: KeyBudget<'_>, cancel: Option<&CancellationToken>) -> DataFusionResult<Self> {
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::VarBinViewArray;

        let n = entry.table.len();
        let (mut max_len, mut total_len) = (0, 0_usize);
        for code in 0..n {
            if code.trailing_zeros() >= 10 {
                cancel.map_or(Ok(()), worker_cursor::check_cancel)?;
            }
            let len = entry.byte_len(code).unwrap_or(0);
            (max_len, total_len) = (max_len.max(len), total_len.saturating_add(len));
        }
        cancel.map_or(Ok(()), worker_cursor::check_cancel)?;
        let borrow_bytes = FrontCodedEncodedSource::borrow_offsets_bytes(&entry.raw_encoded);
        // A decoded entry is one 16-byte view plus at most a 12-byte prefix header
        // (a marker, up to ten length digits, a terminator) and its suffix.
        let staged_bytes = borrow_bytes.unwrap_or_else(|| n.saturating_mul(16 + 12).saturating_add(total_len));
        let bytes = staged_bytes.saturating_add(max_len.saturating_mul(2));
        let (store, resources) = budget;
        let charge = reserve_unpinned_with_eviction(store, resources, bytes, bytes)
            .ok_or_else(|| DataFusionError::ResourcesExhausted(format!("derived dictionary staging: {bytes} bytes")))?;
        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let decode_err = |e| DataFusionError::External(Box::new(e));
        let source = match borrow_bytes {
            Some(_) => FrontCodedEncodedSource::try_borrow(&entry.raw_encoded, &mut exec_ctx)
                .ok_or_else(|| decode_err(vortex::error::vortex_err!("front-coded dictionary offsets failed to decode")))?,
            None => FrontCodedEncodedSource::VarBinView { vbv: entry.raw_encoded.clone().execute::<VarBinViewArray>(&mut exec_ctx).map_err(decode_err)? },
        };
        let (mut cur, mut other) = (Vec::new(), Vec::new());
        cur.try_reserve_exact(max_len).map_err(derived_alloc_err)?;
        other.try_reserve_exact(max_len).map_err(derived_alloc_err)?;
        Ok(Self { entry, source, cur, other, _charge: charge })
    }

    /// Decodes `code` into `buf`, whose bytes are the previous code's (empty after
    /// a NULL), returning whether `code` is valid.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] on a corrupt entry, including one
    /// longer than its recorded byte length.
    fn step(&self, buf: &mut Vec<u8>, code: u32) -> DataFusionResult<bool> {
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

        let idx = code as usize;
        let corrupt = || DataFusionError::External(Box::new(vortex::error::vortex_err!("corrupt front-coded dictionary entry at index {idx}")));
        if !self.entry.table.is_valid(code) {
            buf.clear();
            return Ok(false);
        }
        let encoded = self.source.encoded_slice(idx).ok_or_else(corrupt)?;
        let (shared, suffix) = if idx.is_multiple_of(FRONT_CODE_BLOCK_SIZE) {
            (0, encoded)
        } else {
            parse_front_coded_prefix(encoded, idx, buf.len()).map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        if shared.saturating_add(suffix.len()) > buf.capacity() {
            return Err(corrupt());
        }
        buf.truncate(shared);
        buf.extend_from_slice(suffix);
        Ok(true)
    }

    /// Returns the bytes of `code` (`None` is NULL); codes must arrive in order.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::step`] errors.
    fn next(&mut self, code: u32) -> DataFusionResult<Option<&[u8]>> {
        let mut cur = std::mem::take(&mut self.cur);
        let valid = self.step(&mut cur, code);
        self.cur = cur;
        Ok(valid?.then_some(self.cur.as_slice()))
    }

    /// Returns the bytes of any `code` (`None` is NULL) by decoding its restart
    /// block from the staged source.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::step`] errors.
    fn resolve(&mut self, code: u32) -> DataFusionResult<Option<&[u8]>> {
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let mut other = std::mem::take(&mut self.other);
        other.clear();
        let start = code - code % u32::try_from(FRONT_CODE_BLOCK_SIZE).unwrap_or(u32::MAX);
        let valid = (start..=code).try_fold(false, |_, c| self.step(&mut other, c));
        self.other = other;
        Ok(valid?.then_some(self.other.as_slice()))
    }
}

/// Maps an allocator refusal during a derived-table build.
fn derived_alloc_err(e: std::collections::TryReserveError) -> DataFusionError {
    DataFusionError::ResourcesExhausted(format!("derived dictionary table: {e}"))
}

/// Store and metadata ledger a derived-table build charges its transient key
/// buffers to.
type KeyBudget<'a> = (&'a FingerprintStoreShared, &'a OracleMetadataResources);

/// Exact derived-image class assignment while [`DerivedDictSpec::prepare`] walks
/// a dictionary in code order.
struct DerivedClasses<'a> {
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
    /// Where [`Self::key_charge`] is reserved.
    budget: KeyBudget<'a>,
}

impl<'a> DerivedClasses<'a> {
    /// Starts classing a `codes`-code walk whose key buffers charge `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the allocator refuses
    /// the fingerprint-to-class map.
    fn new(budget: KeyBudget<'a>, codes: usize) -> DataFusionResult<Self> {
        let mut canonical = HashMap::new();
        canonical.try_reserve(codes).map_err(derived_alloc_err)?;
        Ok(Self { canonical, prev: None, cur_bytes: Vec::new(), prev_bytes: Vec::new(), key_charge: None, budget })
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
            let bytes = cap.saturating_mul(2);
            let (store, resources) = self.budget;
            let charge = reserve_unpinned_with_eviction(store, resources, bytes, bytes)
                .ok_or_else(|| DataFusionError::ResourcesExhausted(format!("derived dictionary key buffers: {bytes} bytes")))?;
            self.cur_bytes.try_reserve_exact(cap).map_err(derived_alloc_err)?;
            self.prev_bytes.try_reserve_exact(cap.saturating_sub(self.prev_bytes.len())).map_err(derived_alloc_err)?;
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
    fn class_of(&mut self, spec: DerivedDictSpec, walk: &mut StagedEntries<'_>, (code, fp): (u32, [u64; 2])) -> DataFusionResult<u32> {
        let class = match self.prev {
            Some((prev_fp, prev_class)) if prev_fp == fp && self.prev_bytes == self.cur_bytes => prev_class,
            _ => match self.canonical.entry(fp) {
                std::collections::hash_map::Entry::Vacant(slot) => *slot.insert(code),
                std::collections::hash_map::Entry::Occupied(slot) => {
                    let canon = *slot.get();
                    let cur = self.cur_bytes.as_slice();
                    let equal = walk.resolve(canon)?.is_some_and(|b| spec.derive(b) == cur);
                    if equal { canon } else { code }
                }
            },
        };
        std::mem::swap(&mut self.prev_bytes, &mut self.cur_bytes);
        self.prev = Some((fp, class));
        Ok(class)
    }
}

/// Governed cross-query per-code table of one front-coded dictionary under one
/// [`DerivedDictSpec`], resident in its [`FrontCodedFingerprintsStore`] and
/// charged to [`OracleMetadataResources`] until its last holder drops.
#[derive(Debug)]
pub(crate) struct DerivedDictTable {
    /// Prepared entry of every code, indexed by code.
    entries: Box<[DerivedCodeCacheEntry]>,
    /// Ledger and store-ceiling charge for `entries` and this struct.
    _reservation: CeilingCharge,
}

impl DerivedDictTable {
    /// Returns the charged bytes of a `dict_len`-code table and its `Arc`.
    const fn charged_bytes_for(dict_len: usize) -> usize {
        dict_len
            .saturating_mul(std::mem::size_of::<DerivedCodeCacheEntry>())
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(2 * std::mem::size_of::<usize>())
    }

    /// Returns every code's prepared entry, indexed by code.
    #[must_use]
    pub(crate) fn entries(&self) -> &[DerivedCodeCacheEntry] {
        &self.entries
    }

    /// Returns the metadata-ledger bytes this table holds.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    fn retained_bytes(&self) -> usize {
        Self::charged_bytes_for(self.entries.len())
    }
}

/// [`ResidentFingerprintValue::Derived`] slot state.
enum DerivedSlot {
    /// Flight `id` is preparing the table; other workers skip rather than wait.
    Building(u64),
    /// The published table.
    Ready(Arc<DerivedDictTable>),
}

impl DerivedSlot {
    /// Returns whether evicting this slot would free nothing or abandon a build.
    fn is_pinned(&self) -> bool {
        match self {
            Self::Building(_) => true,
            Self::Ready(table) => Arc::strong_count(table) > 1,
        }
    }

    /// Returns the bytes this slot holds resident.
    #[cfg(any(test, feature = "test-support"))]
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Building(_) => 0,
            Self::Ready(table) => table.retained_bytes(),
        }
    }
}

/// Elected leader of one [`DerivedSlot::Building`] flight. Dropping it
/// unpublished removes its placeholder so a later drain can build again.
struct DerivedLeader {
    /// Store the placeholder lives in.
    store: Arc<FingerprintStoreShared>,
    /// Placeholder slot key.
    slot: (FlatDictKey, FingerprintSlotKind),
    /// Store generation the flight was elected under.
    generation: u64,
    /// Flight identity fencing a stale leader.
    id: u64,
}

impl DerivedLeader {
    /// Returns whether this leader's placeholder is still current in `state`.
    fn is_current(&self, state: &FrontCodedFingerprintsStoreState) -> bool {
        !state.retired
            && state.generation == self.generation
            && state.entries.get(&self.slot).is_some_and(|s| matches!(s.value, ResidentFingerprintValue::Derived(DerivedSlot::Building(id)) if id == self.id))
    }

    /// Replaces the current placeholder with `table`, returning whether it was installed.
    fn publish(&self, table: &Arc<DerivedDictTable>) -> bool {
        let mut state = lock_fingerprint_store(&self.store);
        if !self.is_current(&state) {
            return false;
        }
        let last_access = state.tick();
        state.entries.insert(self.slot, ResidentFingerprintSlot { value: ResidentFingerprintValue::Derived(DerivedSlot::Ready(Arc::clone(table))), last_access });
        true
    }
}

impl Drop for DerivedLeader {
    /// Removes this flight's placeholder if it is still current, so an
    /// abandoned or failed build never blocks a later election.
    fn drop(&mut self) {
        let mut state = lock_fingerprint_store(&self.store);
        if self.is_current(&state) {
            state.entries.remove(&self.slot);
            state.release_empty_map();
        }
    }
}

/// What one governed derived-table lookup does after election.
enum DerivedRole {
    /// The table is resident.
    Hit(Arc<DerivedDictTable>),
    /// This caller builds the table.
    Lead(DerivedLeader),
    /// Another worker is building, or the store refuses; fall back.
    Skip,
}

impl FrontCodedFingerprintsStoreState {
    /// Elects `entry`'s role for its `spec` table: a resident hit, a skip while
    /// another flight builds or the store refuses, or a leader whose placeholder
    /// (charged as map growth, never evicting) registers before any build.
    fn elect_derived(&mut self, entry: &ResidentFrontCodedFingerprints, spec: DerivedDictSpec, store: &Arc<FingerprintStoreShared>) -> DerivedRole {
        if !self.admits(entry) {
            return DerivedRole::Skip;
        }
        let slot = (entry.key, FingerprintSlotKind::Derived(spec));
        if let Some(resident) = self.touch(slot.0, slot.1) {
            return match &resident.value {
                ResidentFingerprintValue::Derived(DerivedSlot::Ready(table)) => DerivedRole::Hit(Arc::clone(table)),
                _ => DerivedRole::Skip,
            };
        }
        let Ok(growth) = self.reserve_map_growth(&entry.resources) else {
            return DerivedRole::Skip;
        };
        self.apply_map_growth(growth);
        let (id, last_access) = (self.next_flight, self.tick());
        self.next_flight = id.wrapping_add(1);
        self.entries.insert(slot, ResidentFingerprintSlot { value: ResidentFingerprintValue::Derived(DerivedSlot::Building(id)), last_access });
        DerivedRole::Lead(DerivedLeader { store: Arc::clone(store), slot, generation: self.generation, id })
    }
}

impl CachedFrontCodedFingerprintsEntry {
    /// Returns the governed [`DerivedDictTable`] of this entry's resident
    /// dictionary under `spec`, building it once across workers and queries.
    ///
    /// A resident table is a hit. On a miss one caller is elected under the
    /// store lock and builds outside it, reserving the table and its transient
    /// class map first and its transient key buffers before they grow
    /// (evicting unpinned slots under pressure); concurrent
    /// callers never wait and get `None` while it builds. Returns `None` for a
    /// query-scoped entry, a retired generation, object, or store, a refused
    /// reservation, or a failed build (cancellation surfaces at the caller's next
    /// check). A leader whose publication lost to a retirement still returns
    /// its table, which releases its charge when the caller drops it.
    #[must_use]
    pub(crate) fn governed_derived_table(&self, spec: DerivedDictSpec, cancel: Option<&CancellationToken>) -> Option<Arc<DerivedDictTable>> {
        let resident = self.resident.as_ref()?;
        let store = resident.store.upgrade()?;
        let role = lock_fingerprint_store(&store).elect_derived(resident, spec, &store);
        let leader = match role {
            DerivedRole::Hit(table) => {
                #[cfg(any(test, feature = "test-support"))]
                crate::oracle::vortex_engine::german_str::record_derived_table(true);
                return Some(table);
            }
            DerivedRole::Skip => return None,
            DerivedRole::Lead(leader) => leader,
        };
        let n = self.table.len();
        let bytes = DerivedDictTable::charged_bytes_for(n);
        let reservation = reserve_unpinned_with_eviction(&store, &resident.resources, bytes, bytes)?;
        let scratch_bytes = DerivedDictSpec::build_scratch_bytes(n);
        let scratch = reserve_unpinned_with_eviction(&store, &resident.resources, scratch_bytes, scratch_bytes)?;
        let entries = spec.prepare(self, (&store, &resident.resources), cancel).ok()?;
        drop(scratch);
        let table = Arc::new(DerivedDictTable { entries, _reservation: reservation });
        leader.publish(&table);
        #[cfg(any(test, feature = "test-support"))]
        crate::oracle::vortex_engine::german_str::record_derived_table(false);
        Some(table)
    }
}

/// Governed derived-table fixtures and tests, shared with worker tests that
/// drain resident front-coded dictionaries.
#[cfg(test)]
pub(crate) mod derived_dict_tests {
    use super::*;
    use crate::oracle::engine::countwalk::DerivedLengthMetric;

    /// Returns the error a refused or missing governed table maps to.
    pub(crate) fn refused() -> DataFusionError {
        DataFusionError::Internal("governed derived table refused".to_owned())
    }

    /// Front-codes `values` (`None` is NULL) in restart blocks: each entry after
    /// a block head stores the one-byte length (at most 126) of the prefix it
    /// shares with its predecessor (none after a NULL), then its suffix.
    fn front_code(values: &[Option<&[u8]>]) -> Vec<Vec<u8>> {
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let mut prev: &[u8] = &[];
        let mut out = Vec::with_capacity(values.len());
        for (i, v) in values.iter().enumerate() {
            let cur = v.unwrap_or_default();
            if i % FRONT_CODE_BLOCK_SIZE == 0 {
                out.push(cur.to_vec());
            } else {
                let shared = u8::try_from(prev.iter().zip(cur).take_while(|(a, b)| a == b).count().min(126)).unwrap_or(0);
                out.push([&[shared][..], &cur[usize::from(shared)..]].concat());
            }
            prev = cur;
        }
        out
    }

    /// Builds a resident front-coded entry over `values` (`None` is NULL) in
    /// `store`, borrowing a [`front_code`]d `VarBinView` source.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when the store refuses the fingerprint table.
    pub(crate) fn resident(values: &[Option<&[u8]>], store: &FrontCodedFingerprintsStore, resources: &OracleMetadataResources) -> DataFusionResult<Arc<CachedFrontCodedFingerprintsEntry>> {
        use vortex::array::IntoArray as _;

        resident_over(values, vortex::array::arrays::VarBinViewArray::from_iter_bin(front_code(values)).into_array(), store, resources)
    }

    /// Builds a resident entry over `values` (`None` is NULL) in `store` whose
    /// encoded source is `raw`.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when the store refuses the fingerprint table.
    fn resident_over(values: &[Option<&[u8]>], raw: vortex::array::ArrayRef, store: &FrontCodedFingerprintsStore, resources: &OracleMetadataResources) -> DataFusionResult<Arc<CachedFrontCodedFingerprintsEntry>> {
        let validity = values.iter().any(Option::is_none).then(|| vortex::buffer::BitBuffer::from_iter(values.iter().map(Option::is_some)));
        let table = DictFingerprintTable { fingerprints: vec![[0, 0]; values.len()].into_boxed_slice(), validity };
        let key = FlatDictKey { tenant_id: DataTenantId::new_v7(), object: ObjectIdentity::from_path("tenant/derived.vortex", None), col_id: 0, dict_slice_id: 0 };
        CachedFrontCodedFingerprintsEntry::new_for_test(table, raw).resident_for_test(key, store, resources).ok_or_else(refused)
    }

    /// Returns [`front_code`]d `values` as a `VarBin` whose `u32` offsets are
    /// dictionary-encoded, so borrowing it decodes them first.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] when Vortex rejects the arrays.
    fn encoded_offsets(values: &[Option<&[u8]>]) -> DataFusionResult<vortex::array::ArrayRef> {
        use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinArray};
        use vortex::array::{IntoArray as _, VortexSessionExecute as _};

        let encoded = front_code(values);
        let mut offsets = vec![0_u32];
        for e in &encoded {
            offsets.push(offsets.last().copied().unwrap_or(0) + u32::try_from(e.len()).map_err(|e| DataFusionError::External(Box::new(e)))?);
        }
        let codes = PrimitiveArray::from_iter(0..u32::try_from(offsets.len()).map_err(|e| DataFusionError::External(Box::new(e)))?);
        let offsets = DictArray::try_new(codes.into_array(), PrimitiveArray::from_iter(offsets).into_array()).map_err(|e| DataFusionError::External(Box::new(e)))?;
        let dtype = vortex::array::dtype::DType::Binary(vortex::array::dtype::Nullability::Nullable);
        let mut ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        Ok(VarBinArray::new(offsets.into_array(), encoded.concat().into(), dtype, vortex::array::validity::Validity::AllValid, &mut ctx).into_array())
    }

    /// Elects the caller leader of `entry`'s `spec` build without building,
    /// holding the placeholder until the returned flight drops, exactly as a
    /// build in progress on another worker does.
    pub(crate) fn hold_build(entry: &CachedFrontCodedFingerprintsEntry, spec: DerivedDictSpec) -> Option<impl Sized> {
        let resident = entry.resident.as_ref()?;
        let store = resident.store.upgrade()?;
        let role = lock_fingerprint_store(&store).elect_derived(resident, spec, &store);
        match role {
            DerivedRole::Lead(leader) => Some(leader),
            DerivedRole::Hit(_) | DerivedRole::Skip => None,
        }
    }

    /// Returns whether `entry`'s table under `spec` is published in its store,
    /// without touching, building, or charging anything.
    pub(crate) fn is_published(entry: &CachedFrontCodedFingerprintsEntry, spec: DerivedDictSpec) -> bool {
        let Some(resident) = entry.resident.as_ref() else {
            return false;
        };
        resident.store.upgrade().is_some_and(|store| {
            lock_fingerprint_store(&store)
                .entries
                .get(&(resident.key, FingerprintSlotKind::Derived(spec)))
                .is_some_and(|slot| matches!(slot.value, ResidentFingerprintValue::Derived(DerivedSlot::Ready(_))))
        })
    }

    /// Returns the store room one `dict_len`-code build over an uncompressed
    /// dictionary needs beside its resident fingerprints when no derived key
    /// exceeds `max_key` bytes and no entry exceeds `max_entry` bytes: its table,
    /// transient class map, transient key buffers, and transient entry buffers.
    pub(crate) const fn one_build_bytes(dict_len: usize, max_key: usize, max_entry: usize) -> usize {
        DerivedDictTable::charged_bytes_for(dict_len) + DerivedDictSpec::build_scratch_bytes(dict_len) + 2 * max_key.next_power_of_two() + 2 * max_entry
    }

    /// Returns the URL-host key spec with `predicate` and `length`.
    const fn host_spec(predicate: Option<InlineStrPredFast>, length: DerivedLengthMetric) -> DerivedDictSpec {
        DerivedDictSpec { prefix_strip_www: Some(true), check_tail_newline: true, predicate, length }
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
        let resources = crate::resources::OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let values: Vec<Option<&[u8]>> = (0..200).map(|i| Some(if i % 2 == 0 { &b"http://a.com/x"[..] } else { b"https://www.b.com/y" })).collect();
        let entry = resident(&values, &store, &resources)?;
        let spec = host_spec(None, DerivedLengthMetric::ByteLength);
        let building = hold_build(&entry, spec).ok_or_else(refused)?;
        assert!(entry.governed_derived_table(spec, None).is_none(), "an active build is skipped, never awaited");
        drop(building);
        let start = std::sync::Barrier::new(4);
        let seen: Vec<Option<Arc<DerivedDictTable>>> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..4).map(|_| s.spawn(|| { start.wait(); entry.governed_derived_table(spec, None) })).collect();
            workers.into_iter().map(|w| w.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
        });
        let warm = entry.governed_derived_table(spec, None).ok_or_else(refused)?;
        assert!(seen.iter().flatten().count() >= 1 && seen.iter().flatten().all(|t| Arc::ptr_eq(t, &warm)), "one build serves every worker");
        let e = warm.entries();
        assert_eq!((e[0].rep_code, e[2].rep_code, e[1].rep_code, e[3].rep_code), (0, 0, 1, 1), "non-adjacent equal hosts share a class");
        assert_eq!(entry.resolve_block_calls(), 0, "the build decodes sequentially, never per code");
        assert_eq!(e[1].orig_len_u32, 19);
        let other = entry.governed_derived_table(host_spec(Some(InlineStrPredFast::NonEmpty), DerivedLengthMetric::ByteLength), None).ok_or_else(refused)?;
        assert!(!Arc::ptr_eq(&other, &warm), "expression semantics key the table");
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
        let resources = crate::resources::OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let values: [Option<&[u8]>; 5] = [Some(b"http://a.com/\n"), None, Some(b""), Some(b"http://\xff.com/"), Some(b"http://a.com/z")];
        let entry = resident(&values, &store, &resources)?;
        let spec = host_spec(Some(InlineStrPredFast::NonEmpty), DerivedLengthMetric::CharLength);
        let e = entry.governed_derived_table(spec, None).ok_or_else(refused)?.entries().to_vec();
        let states: Vec<u8> = e.iter().map(|s| s.predicate_pass).collect();
        assert_eq!(states, [3, 2, 2, 0, 3], "valid, NULL filtered, empty filtered, faulting unprepared, valid");
        let fp = crate::oracle::engine::key::fp128_bytes;
        assert_eq!((e[0].fp, e[4].fp, e[0].orig_len_u32), (fp(b"http://a.com/\n"), fp(b"a.com"), 14), "a newline tail keeps the whole entry");
        let mut keep_all = host_spec(None, DerivedLengthMetric::None);
        keep_all.prefix_strip_www = None;
        let all = entry.governed_derived_table(keep_all, None).ok_or_else(refused)?;
        assert_eq!(all.entries()[1].predicate_pass, DerivedCodeCacheEntry::STATE_NULL);
        let budget = (&*store.state, &resources);
        let (mut classes, mut walk) = (DerivedClasses::new(budget, 1)?, StagedEntries::new(&entry, budget, None)?);
        classes.canonical.insert([7, 7], 0);
        classes.set_current(b"http://a.com/z")?;
        assert_eq!(classes.class_of(keep_all, &mut walk, (4, [7, 7]))?, 4, "collision keeps its own class");
        classes.set_current(b"http://a.com/z")?;
        assert_eq!(classes.class_of(keep_all, &mut walk, (9, [7, 7]))?, 4, "adjacent equal bytes share");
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
        let resources = crate::resources::OracleResources::for_test().metadata();
        let before = resources.process_memory_used_bytes();
        let values: Vec<Option<&[u8]>> = (0..64).map(|_| Some(&b"http://a.com/"[..])).collect();
        let probe = FrontCodedFingerprintsStore::new();
        let entry = resident(&values, &probe, &resources)?;
        let fp_only = probe.resident_bytes();
        let spec = host_spec(None, DerivedLengthMetric::None);
        let one = entry.governed_derived_table(spec, None).ok_or_else(refused)?;
        assert_eq!(probe.resident_bytes(), fp_only + one.retained_bytes());
        drop((one, entry));
        probe.retire();
        assert_eq!(probe.resident_bytes(), 0);
        assert_eq!(resources.process_memory_used_bytes(), before, "retire releases to 0 B");

        let one_build = fp_only + one_build_bytes(64, b"a.com".len(), b"http://a.com/".len());
        let store = FrontCodedFingerprintsStore::with_limit(one_build - 1);
        let entry = resident(&values, &store, &resources)?;
        assert!(entry.governed_derived_table(spec, None).is_none(), "table, class map, and key buffers exceed the ceiling");
        assert_eq!(store.resident_bytes(), fp_only, "refusal leaves nothing behind");
        drop(entry);
        store.clear();
        let roomy = FrontCodedFingerprintsStore::with_limit(one_build);
        let entry = resident(&values, &roomy, &resources)?;
        drop(entry.governed_derived_table(spec, None).ok_or_else(refused)?);
        let second = entry.governed_derived_table(host_spec(None, DerivedLengthMetric::ByteLength), None).ok_or_else(refused)?;
        assert_eq!(roomy.resident_bytes(), fp_only + second.retained_bytes(), "the unpinned table was evicted");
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
        let resources = crate::resources::OracleResources::for_test().metadata();
        let wide = vec![b'k'; 5_000];
        let values: Vec<Option<&[u8]>> = vec![Some(&wide[..]); 3];
        let probe = FrontCodedFingerprintsStore::new();
        let fp_only = resident(&values, &probe, &resources).map(|_| probe.resident_bytes())?;
        let spec = DerivedDictSpec { prefix_strip_www: None, check_tail_newline: false, predicate: None, length: DerivedLengthMetric::ByteLength };
        let build = fp_only + one_build_bytes(3, wide.len(), wide.len());
        for (limit, builds) in [(build - 1, false), (build, true)] {
            let store = FrontCodedFingerprintsStore::with_limit(limit);
            let entry = resident(&values, &store, &resources)?;
            let table = entry.governed_derived_table(spec, None);
            assert_eq!(table.is_some(), builds, "ceiling {limit}");
            assert_eq!(store.resident_bytes(), fp_only + table.as_ref().map_or(0, |t| t.retained_bytes()), "ceiling {limit}");
            assert!(table.is_none_or(|t| t.entries().iter().all(|e| e.orig_len_u32 == 5_000 && e.rep_code == 0)));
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
        let resources = crate::resources::OracleResources::for_test().metadata();
        let before = resources.process_memory_used_bytes();
        let values: Vec<Option<&[u8]>> = (0..40).map(|_| Some(&b"http://a.com/"[..])).collect();
        let probe = FrontCodedFingerprintsStore::new();
        let fp_only = resident_over(&values, encoded_offsets(&values)?, &probe, &resources).map(|_| probe.resident_bytes())?;
        probe.retire();
        let offsets = (values.len() + 1) * size_of::<u32>();
        let build = fp_only + one_build_bytes(values.len(), b"a.com".len(), b"http://a.com/".len()) + offsets;
        let spec = host_spec(None, DerivedLengthMetric::ByteLength);
        for (limit, builds) in [(build - 1, false), (build, true)] {
            let store = FrontCodedFingerprintsStore::with_limit(limit);
            let entry = resident_over(&values, encoded_offsets(&values)?, &store, &resources)?;
            let table = entry.governed_derived_table(spec, None);
            assert_eq!(table.is_some(), builds, "ceiling {limit}");
            assert_eq!(store.resident_bytes(), fp_only + table.as_ref().map_or(0, |t| t.retained_bytes()), "ceiling {limit}: staging released");
            drop((table, entry));
            store.retire();
            assert_eq!(resources.process_memory_used_bytes(), before, "ceiling {limit}: 0 B after retire");
        }
        Ok(())
    }

    /// A cancelled build fails before it scans lengths or stages the source.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when admission is refused.
    ///
    /// # Panics
    ///
    /// Panics if the cancelled build stages, returns a table, or leaves bytes.
    #[test]
    fn derived_dict_cancelled_before_staging() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let values: Vec<Option<&[u8]>> = vec![Some(&b"http://a.com/"[..]); 3];
        let entry = resident(&values, &store, &resources)?;
        let fp_only = store.resident_bytes();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let budget = (&*store.state, &resources);
        let staged = StagedEntries::new(&entry, budget, Some(&cancel));
        assert!(matches!(staged, Err(DataFusionError::Execution(ref m)) if m == "query cancelled"), "cancellation precedes staging");
        assert!(entry.governed_derived_table(host_spec(None, DerivedLengthMetric::None), Some(&cancel)).is_none());
        assert_eq!(store.resident_bytes(), fp_only, "nothing stays charged");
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

        let resources = crate::resources::OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let urls: Vec<String> = (0..100).map(|i| format!("https://www.host{}.example/path/{i:03}", i % 7)).collect();
        let values: Vec<Option<&[u8]>> = urls.iter().map(|u| Some(u.as_bytes())).collect();
        let plain = vortex::array::arrays::VarBinViewArray::from_iter_bin(front_code(&values)).into_array();
        let mut ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let raw = vortex_onpair::onpair_compress(&plain, vortex_onpair::Config::default(), &mut ctx).map_err(|e| DataFusionError::External(Box::new(e)))?;
        assert!(FrontCodedEncodedSource::borrow_offsets_bytes(&raw).is_none(), "the source is compressed");
        let entry = resident_over(&values, raw, &store, &resources)?;
        let table = entry.governed_derived_table(host_spec(None, DerivedLengthMetric::ByteLength), None).ok_or_else(refused)?;
        let got: Vec<(u32, u32)> = table.entries().iter().map(|e| (e.rep_code, e.orig_len_u32)).collect();
        let want: Vec<(u32, u32)> = (0_u32..100).zip(&urls).map(|(i, u)| (i % 7, u32::try_from(u.len()).unwrap_or(0))).collect();
        assert_eq!(got, want, "classes span restart blocks and lengths are exact");
        assert_eq!((entry.resolve_block_calls(), entry.decoded_compressed_views()), (0, 0), "no per-code restart-block resolution");
        Ok(())
    }
}
