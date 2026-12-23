/// Single-column emptiness or nullability predicate an execution kernel
/// compiled once per query. Storage keys governed derived tables by it and
/// never evaluates it; execution owns its SQL semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InlineStrPredFast {
    /// `col IS NULL`.
    Null,
    /// `col IS NOT NULL`.
    NotNull,
    /// `col = ''`.
    Empty,
    /// `col <> ''`.
    NonEmpty,
}

/// Per-code derived metadata (`32` bytes) prepared once per dictionary: predicate
/// outcome, derived fingerprint, original length, and derived-image class, so
/// repeated drains skip predicate evaluation, prefix extraction, and hashing.
///
/// Shared by worker-local prepared mappings and governed [`DerivedDictTable`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DerivedCodeCacheEntry {
    /// Fingerprint of the derived bytes of a [`Self::STATE_VALID`] code.
    pub fp: [u64; 2],
    /// Measured original length of a [`Self::STATE_VALID`] code.
    pub orig_len_u32: u32,
    /// Derived-image class: a code of this dictionary proven by exact derived-byte
    /// equality to share this code's image, so equal classes imply equal images.
    /// Equal fingerprints alone never share a class.
    pub rep_code: u32,
    /// [`Self::STATE_UNPREPARED`], [`Self::STATE_NULL`], [`Self::STATE_FILTERED`],
    /// or [`Self::STATE_VALID`].
    pub predicate_pass: u8,
}

impl DerivedCodeCacheEntry {
    /// An unprepared entry.
    pub const EMPTY: Self = Self { fp: [0, 0], orig_len_u32: 0, rep_code: 0, predicate_pass: Self::STATE_UNPREPARED };
    /// Not prepared: consumers resolve and evaluate the code's bytes. A governed
    /// table marks faulting codes (e.g. invalid UTF-8 under `char_length`) this
    /// way, so their original error surfaces only when a live row references them.
    pub const STATE_UNPREPARED: u8 = 0;
    /// A NULL entry the predicate admits; its rows count as source NULLs.
    pub const STATE_NULL: u8 = 1;
    /// An entry the predicate rejects.
    pub const STATE_FILTERED: u8 = 2;
    /// A valid admitted entry with prepared fingerprint, length, and class.
    pub const STATE_VALID: u8 = 3;
}

/// Expression semantics a [`DerivedDictTable`] is prepared for, as its cache
/// key: derived key, predicate (which also decides how NULL entries count), and
/// length metric. Execution prepares tables under these semantics; storage only
/// compares them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DerivedDictSpec {
    /// `Some(strip_www)` derives the native URL-host prefix key
    /// ([`crate::storage::dictionary::derive::PrefixDelimPattern`]); `None`
    /// keys on the entry bytes themselves.
    pub prefix_strip_www: Option<bool>,
    /// Whether prefix extraction must honor `\n` inside entries.
    pub check_tail_newline: bool,
    /// Predicate admitting entries; `None` admits all, NULL entries as source NULLs.
    pub predicate: Option<InlineStrPredFast>,
    /// Length measured into [`DerivedCodeCacheEntry::orig_len_u32`].
    pub length: crate::storage::dictionary::derive::DerivedLengthMetric,
}

/// One front-coded dictionary staged once for a [`DerivedDictClaim`] build: a
/// compressed source decompresses in a single pass, then entries decode
/// sequentially by prefix and earlier codes re-decode within their restart
/// block from the staged bytes, never from the compressed source.
pub struct StagedEntries<'a> {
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
                cancel.map_or(Ok(()), check_runs_cancel)?;
            }
            let len = entry.byte_len(code).unwrap_or(0);
            (max_len, total_len) = (max_len.max(len), total_len.saturating_add(len));
        }
        cancel.map_or(Ok(()), check_runs_cancel)?;
        let borrow_bytes = FrontCodedEncodedSource::borrow_offsets_bytes(&entry.raw_encoded);
        // A decoded entry is one 16-byte view plus at most a 12-byte prefix header
        // (a marker, up to ten length digits, a terminator) and its suffix.
        let staged_bytes = borrow_bytes.unwrap_or_else(|| n.saturating_mul(16 + 12).saturating_add(total_len));
        let bytes = staged_bytes.saturating_add(max_len.saturating_mul(2));
        let (store, resources) = budget;
        let charge = reserve_unpinned_with_eviction(store, resources, bytes, bytes)
            .ok_or_else(|| DataFusionError::ResourcesExhausted(format!("derived dictionary staging: {bytes} bytes")))?;
        let mut exec_ctx = DICTIONARY_VORTEX_SESSION.create_execution_ctx();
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
    /// Returns [`DataFusionError::External`] on a corrupt entry.
    pub fn next(&mut self, code: u32) -> DataFusionResult<Option<&[u8]>> {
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
    /// Returns [`DataFusionError::External`] on a corrupt entry.
    pub fn resolve(&mut self, code: u32) -> DataFusionResult<Option<&[u8]>> {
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

/// Store and metadata ledger a derived-table build charges its transient
/// buffers to.
type KeyBudget<'a> = (&'a FingerprintStoreShared, &'a OracleMetadataResources);

/// Governed cross-query per-code table of one front-coded dictionary under one
/// [`DerivedDictSpec`], resident in its [`FrontCodedFingerprintsStore`] and
/// charged to [`OracleMetadataResources`] until its last holder drops.
#[derive(Debug)]
pub struct DerivedDictTable {
    /// Prepared entry of every code, indexed by code.
    entries: Box<[DerivedCodeCacheEntry]>,
    /// Ledger and store-ceiling charge for `entries` and this struct.
    _reservation: CeilingCharge,
}

impl DerivedDictTable {
    /// Returns the charged bytes of a `dict_len`-code table and its `Arc`.
    #[must_use]
    pub const fn charged_bytes_for(dict_len: usize) -> usize {
        dict_len
            .saturating_mul(std::mem::size_of::<DerivedCodeCacheEntry>())
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(2 * std::mem::size_of::<usize>())
    }

    /// Returns every code's prepared entry, indexed by code.
    #[must_use]
    pub fn entries(&self) -> &[DerivedCodeCacheEntry] {
        &self.entries
    }

    /// Returns the metadata-ledger bytes this table holds.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        Self::charged_bytes_for(self.entries.len())
    }
}

/// [`ResidentFingerprintValue::Derived`] slot state.
pub enum DerivedSlot {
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
pub struct DerivedLeader {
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
pub enum DerivedRole {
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

/// Result of one governed derived-table lookup.
pub enum DerivedLookup<'a> {
    /// The table is resident.
    Hit(Arc<DerivedDictTable>),
    /// This caller prepares the table and publishes it through the claim.
    Claim(DerivedDictClaim<'a>),
    /// Another worker is building, the entry is query-scoped, or the store
    /// refuses; fall back.
    Skip,
}

/// Single-flight claim on one governed derived table, holding its election
/// placeholder and the table's store charge. Execution prepares the entries,
/// charging transient buffers through [`Self::try_reserve`] and walking
/// [`Self::stage`], then calls [`Self::publish`]. Dropping the claim
/// unpublished aborts the flight: both charges release and the placeholder is
/// removed so a later drain can build again.
pub struct DerivedDictClaim<'a> {
    /// Dictionary the table is prepared for.
    entry: &'a CachedFrontCodedFingerprintsEntry,
    /// Ledger every charge of this build lands in.
    resources: &'a OracleMetadataResources,
    /// Ledger and store-ceiling charge for the table itself; released before
    /// the placeholder when the claim aborts.
    reservation: CeilingCharge,
    /// Elected flight whose placeholder fences other builders.
    leader: DerivedLeader,
}

impl<'a> DerivedDictClaim<'a> {
    /// Returns the number of codes the published table must hold.
    #[must_use]
    pub fn dict_len(&self) -> usize {
        self.entry.table.len()
    }

    /// Charges `bytes` of this build's transient memory to the store ceiling
    /// and ledger, evicting unpinned slots under pressure. The charge releases
    /// when the returned handle drops.
    ///
    /// Returns `None` without allocating when the store is retired or refuses
    /// the bytes.
    #[must_use]
    pub fn try_reserve(&self, bytes: usize) -> Option<CeilingCharge> {
        reserve_unpinned_with_eviction(&self.leader.store, self.resources, bytes, bytes)
    }

    /// Stages the dictionary's entries once for a sequential walk, charging
    /// the staging before it allocates (see [`StagedEntries`]).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] when the store or the allocator
    /// refuses, or [`DataFusionError::External`] when decoding fails.
    pub fn stage(&self, cancel: Option<&CancellationToken>) -> DataFusionResult<StagedEntries<'a>> {
        StagedEntries::new(self.entry, (&self.leader.store, self.resources), cancel)
    }

    /// Publishes `entries` as the governed table, keeping the table charge
    /// for its lifetime. A claim whose publication lost to a retirement still
    /// returns its table, which releases its charge when the caller drops it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when `entries` does not hold one
    /// entry per dictionary code; the claim aborts.
    pub fn publish(self, entries: Box<[DerivedCodeCacheEntry]>) -> DataFusionResult<Arc<DerivedDictTable>> {
        if entries.len() != self.dict_len() {
            return Err(DataFusionError::Internal(format!("derived dictionary table holds {} entries for {} codes", entries.len(), self.dict_len())));
        }
        let table = Arc::new(DerivedDictTable { entries, _reservation: self.reservation });
        self.leader.publish(&table);
        #[cfg(any(test, feature = "test-support"))]
        crate::storage::dictionary::diagnostics::record_derived_table(false);
        Ok(table)
    }
}

impl CachedFrontCodedFingerprintsEntry {
    /// Looks up this entry's governed [`DerivedDictTable`] under `spec`, or
    /// claims its single-flight build.
    ///
    /// A resident table is a hit. On a miss one caller is elected under the
    /// store lock and receives a [`DerivedDictClaim`] once the table's charge
    /// is reserved (evicting unpinned slots under pressure); concurrent
    /// callers never wait and skip while it builds. A query-scoped entry, a
    /// retired generation, object, or store, or a refused table charge skips.
    #[must_use]
    pub fn lookup_or_claim_derived(&self, spec: DerivedDictSpec) -> DerivedLookup<'_> {
        let Some(resident) = self.resident.as_ref() else {
            return DerivedLookup::Skip;
        };
        let Some(store) = resident.store.upgrade() else {
            return DerivedLookup::Skip;
        };
        let role = lock_fingerprint_store(&store).elect_derived(resident, spec, &store);
        let leader = match role {
            DerivedRole::Hit(table) => {
                #[cfg(any(test, feature = "test-support"))]
                crate::storage::dictionary::diagnostics::record_derived_table(true);
                return DerivedLookup::Hit(table);
            }
            DerivedRole::Skip => return DerivedLookup::Skip,
            DerivedRole::Lead(leader) => leader,
        };
        let bytes = DerivedDictTable::charged_bytes_for(self.table.len());
        match reserve_unpinned_with_eviction(&store, &resident.resources, bytes, bytes) {
            Some(reservation) => DerivedLookup::Claim(DerivedDictClaim { entry: self, resources: &resident.resources, reservation, leader }),
            None => DerivedLookup::Skip,
        }
    }
}

/// Governed derived-table fixtures and tests, shared with worker tests that
/// drain resident front-coded dictionaries.
#[cfg(any(test, feature = "test-support"))]
pub mod derived_dict_tests {
    use super::{Arc, CachedFrontCodedFingerprintsEntry, DICTIONARY_VORTEX_SESSION, DataFusionError, DataFusionResult, DataTenantId, DerivedDictSpec, DerivedRole, DerivedSlot, DictFingerprintTable, FingerprintSlotKind, FlatDictKey, FrontCodedFingerprintsStore, ObjectIdentity, OracleMetadataResources, ResidentFingerprintValue, lock_fingerprint_store};
    #[cfg(test)]
    use super::{CancellationToken, DerivedCodeCacheEntry, DerivedLookup};
    #[cfg(test)]
    use crate::storage::dictionary::derive::DerivedLengthMetric;

    /// Returns the error a refused or missing governed table maps to.
    pub fn refused() -> DataFusionError {
        DataFusionError::Internal("governed derived table refused".to_owned())
    }

    /// Front-codes `values` (`None` is NULL) in restart blocks: each entry after
    /// a block head stores the one-byte length (at most 126) of the prefix it
    /// shares with its predecessor (none after a NULL), then its suffix.
    #[must_use]
    pub fn front_code(values: &[Option<&[u8]>]) -> Vec<Vec<u8>> {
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
    pub fn resident(values: &[Option<&[u8]>], store: &FrontCodedFingerprintsStore, resources: &OracleMetadataResources) -> DataFusionResult<Arc<CachedFrontCodedFingerprintsEntry>> {
        use vortex::array::IntoArray as _;

        resident_over(values, vortex::array::arrays::VarBinViewArray::from_iter_bin(front_code(values)).into_array(), store, resources)
    }

    /// Builds a resident entry over `values` (`None` is NULL) in `store` whose
    /// encoded source is `raw`.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when the store refuses the fingerprint table.
    pub fn resident_over(values: &[Option<&[u8]>], raw: vortex::array::ArrayRef, store: &FrontCodedFingerprintsStore, resources: &OracleMetadataResources) -> DataFusionResult<Arc<CachedFrontCodedFingerprintsEntry>> {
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
    pub fn encoded_offsets(values: &[Option<&[u8]>]) -> DataFusionResult<vortex::array::ArrayRef> {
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
        let mut ctx = DICTIONARY_VORTEX_SESSION.create_execution_ctx();
        Ok(VarBinArray::new(offsets.into_array(), encoded.concat().into(), dtype, vortex::array::validity::Validity::AllValid, &mut ctx).into_array())
    }

    /// Elects the caller leader of `entry`'s `spec` build without building,
    /// holding the placeholder until the returned flight drops, exactly as a
    /// build in progress on another worker does.
    pub fn hold_build(entry: &CachedFrontCodedFingerprintsEntry, spec: DerivedDictSpec) -> Option<impl Sized> {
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
    pub fn is_published(entry: &CachedFrontCodedFingerprintsEntry, spec: DerivedDictSpec) -> bool {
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

    /// Returns the byte-length key spec over whole entries with no predicate.
    #[cfg(test)]
    const fn whole_entry_spec() -> DerivedDictSpec {
        DerivedDictSpec { prefix_strip_www: None, check_tail_newline: false, predicate: None, length: DerivedLengthMetric::ByteLength }
    }

    /// Claims `entry`'s `spec` build, or returns [`refused`].
    ///
    /// # Errors
    ///
    /// Returns [`refused`] on a hit or a skip.
    #[cfg(test)]
    fn claim(entry: &CachedFrontCodedFingerprintsEntry, spec: DerivedDictSpec) -> DataFusionResult<super::DerivedDictClaim<'_>> {
        match entry.lookup_or_claim_derived(spec) {
            DerivedLookup::Claim(claim) => Ok(claim),
            DerivedLookup::Hit(_) | DerivedLookup::Skip => Err(refused()),
        }
    }

    /// A claim is single-flight: a lookup while it is held skips at once, an
    /// aborted or mismatched claim releases its charge and its placeholder, a
    /// published table is the next lookup's hit, and retiring the store
    /// releases every byte.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when a claim or a hit is refused.
    ///
    /// # Panics
    ///
    /// Panics if a held claim is awaited or claimed twice, an abort leaves
    /// bytes or a placeholder, a mismatched table publishes, a hit differs from
    /// the published table, or retirement does not release to 0 B.
    #[test]
    fn derived_dict_claim_is_single_flight_and_aborts_on_drop() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let before = resources.process_memory_used_bytes();
        let store = FrontCodedFingerprintsStore::new();
        let values: [Option<&[u8]>; 3] = [Some(b"a"), None, Some(b"b")];
        let entry = resident(&values, &store, &resources)?;
        let (fp_only, spec) = (store.resident_bytes(), whole_entry_spec());
        let held = claim(&entry, spec)?;
        assert!(matches!(entry.lookup_or_claim_derived(spec), DerivedLookup::Skip), "a held claim is skipped, never awaited");
        drop(held);
        assert_eq!(store.resident_bytes(), fp_only, "an aborted claim releases its charge");
        let short = claim(&entry, spec)?.publish(vec![DerivedCodeCacheEntry::EMPTY; 2].into_boxed_slice());
        assert!(matches!(short, Err(DataFusionError::Internal(_))), "a table must cover every code");
        assert!(!is_published(&entry, spec) && store.resident_bytes() == fp_only, "a mismatched table aborts");
        let table = claim(&entry, spec)?.publish(vec![DerivedCodeCacheEntry::EMPTY; 3].into_boxed_slice())?;
        assert_eq!(store.resident_bytes(), fp_only + table.retained_bytes());
        let DerivedLookup::Hit(hit) = entry.lookup_or_claim_derived(spec) else {
            return Err(refused());
        };
        assert!(Arc::ptr_eq(&hit, &table), "the published table is the next hit");
        drop((hit, table, entry));
        store.retire();
        assert_eq!(resources.process_memory_used_bytes(), before, "retire releases to 0 B");
        Ok(())
    }

    /// A claim whose publication loses to a store retirement still returns its
    /// table, which holds its charge until the caller drops it.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when the claim is refused.
    ///
    /// # Panics
    ///
    /// Panics if the table publishes into a retired store or its charge
    /// outlives it.
    #[test]
    fn derived_dict_publication_lost_to_retirement_releases_with_its_table() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let before = resources.process_memory_used_bytes();
        let store = FrontCodedFingerprintsStore::new();
        let values: [Option<&[u8]>; 2] = [Some(b"a"), Some(b"b")];
        let entry = resident(&values, &store, &resources)?;
        let held = claim(&entry, whole_entry_spec())?;
        store.retire();
        let table = held.publish(vec![DerivedCodeCacheEntry::EMPTY; 2].into_boxed_slice())?;
        assert!(!is_published(&entry, whole_entry_spec()), "a retired store publishes nothing");
        assert!(resources.process_memory_used_bytes() > before, "the returned table holds its charge");
        drop((table, entry));
        assert_eq!(resources.process_memory_used_bytes(), before, "0 B once the table drops");
        Ok(())
    }

    /// A cancelled claim fails before it scans lengths or stages the source,
    /// and aborting it leaves nothing charged.
    ///
    /// # Errors
    ///
    /// Returns [`refused`] when the claim is refused.
    ///
    /// # Panics
    ///
    /// Panics if the cancelled claim stages or leaves bytes.
    #[test]
    fn derived_dict_cancelled_before_staging() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let values: Vec<Option<&[u8]>> = vec![Some(&b"http://a.com/"[..]); 3];
        let entry = resident(&values, &store, &resources)?;
        let fp_only = store.resident_bytes();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let held = claim(&entry, whole_entry_spec())?;
        let staged = held.stage(Some(&cancel));
        assert!(matches!(staged, Err(DataFusionError::Execution(ref m)) if m == "query cancelled"), "cancellation precedes staging");
        drop((staged, held));
        assert_eq!(store.resident_bytes(), fp_only, "nothing stays charged");
        Ok(())
    }
}
