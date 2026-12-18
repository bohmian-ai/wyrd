//! Detached history text posting + reverse-map encoder (`WYHX`).
//!
//! [`EncodedHistoryText::encode`] and [`EncodedHistoryText::encode_optional`]
//! traverse each sealed region's distinct prefix nodes and distinct parts once
//! without walking shared ancestors per row or retry, intern each distinct
//! eligible decoded UTF-8 text once per analyzer per region (verified by hash
//! plus exact byte equality), encode each region's unique text slots once via
//! [`EncodedTextIndex::encode_strs`], and emit DFS Euler endpoint intervals
//! `[ep_lo, ep_hi)` with lazy per-page CRC32C protection.
//!
//! Every scratch buffer and the final output reservation are admitted against
//! [`TextWork`] before growth. On refusal, cancellation, or deadline expiry, all
//! reservations are released cleanly and [`EncodedHistoryText::encode_optional`]
//! returns `Ok(None)` without emitting partial bytes.

use super::archive::ReopenedHistory;
use super::binding::{LogicalField, SensitiveField};
use super::format::{ENDPOINT_RECORD_BYTES, NODE_RECORD_BYTES, RegionSection, ReopenedRegion};
use super::plan::Kind;
use super::postings::{
    CANONICAL_OCC_BYTES, CANONICAL_SCOPE_ID, EncodedHistoryText, FIXED_HEADER_BYTES,
    HISTORY_INDEX_EDITION, HISTORY_INDEX_MAGIC, HistoryTextOptIn, HistoryTextSection,
    MAX_ANALYZER_REVISION_BYTES, MAX_COVERAGE_BYTES, NO_ROLE, NODE_INTERVAL_BYTES,
    ORDERED_ENDPOINT_BYTES, PAGE_CRC_BYTES, REGION_DIR_BYTES, ROLE_DIR_BYTES, SECTION_COUNT,
    SENSITIVE_OCC_BYTES, SENSITIVE_SHARED_SPAN_BYTES, SENSITIVE_SHARED_SPAN_TAG,
    SENSITIVE_SPAN_TAG, SLOT_OCC_BYTES, SLOT_OCC_SPAN_BYTES, binding_tag, paged_bytes_len,
    paged_table_len, write_paged_bytes, write_paged_records,
};
use super::region::NONE;
use super::search::{
    CandidateError, DistinctTexts, Field, PartKind, SlotTable, bytes_hash, invalid_search,
};
use super::sensitive::{SensitiveScratch, extract_field_occurrences};
use super::{HistoryError, HistoryWork};
use crate::vortex::text::{
    ANALYZER_PROFILE, ChargeKind, Charged, EncodedTextIndex, SearchError, TextWork,
};

/// Converts `val` into `u32`, returning [`SearchError::Invalid`] if it overflows `u32`.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] when `val > u32::MAX`.
fn to_u32(val: usize, label: &str) -> Result<u32, SearchError> {
    u32::try_from(val).map_err(|_| invalid_search(format!("{label} exceeds u32")))
}

/// Converts internal `Kind` to searchable [`PartKind`], gating nested `ToolResponse` behind opt-in.
const fn searchable_kind_for(kind: Kind, nested_tool_response: bool) -> Option<PartKind> {
    match kind {
        Kind::Text => Some(PartKind::Text),
        Kind::ToolResponse if nested_tool_response => Some(PartKind::ToolResponse),
        Kind::ToolResponse | Kind::Other => None,
    }
}

/// Role string interner writing UTF-8 role bytes and `RoleDirEntry` records in [`Charged`] scratch.
struct RoleWriter {
    /// Serialized `RoleDirEntry` records (`off: u32, len: u32`).
    dir_raw: Charged<u8>,
    /// Raw concatenated UTF-8 role strings.
    bytes_raw: Charged<u8>,
    /// Total distinct roles interned so far across all regions.
    total_roles: usize,
}

impl RoleWriter {
    /// Creates an empty writer with zero allocations.
    fn new(work: &TextWork) -> Self {
        Self {
            dir_raw: Charged::new(work, ChargeKind::Scratch),
            bytes_raw: Charged::new(work, ChargeKind::Scratch),
            total_roles: 0,
        }
    }

    /// Starts a region-local role table returning the global `role_start` index.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] if total role count exceeds `u32::MAX`.
    fn begin_region(&self, work: &TextWork) -> Result<(u32, RegionRoles), SearchError> {
        let role_start = to_u32(self.total_roles, "role start")?;
        Ok((role_start, RegionRoles::new(work)))
    }

    /// Interns `role` inside `local`, emitting a `RoleDirEntry` only on first occurrence in `local`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] on scratch refusal or [`SearchError::Invalid`] if counts
    /// overflow `u32`.
    fn intern(
        &mut self,
        local: &mut RegionRoles,
        role: Option<&str>,
        work: &mut TextWork,
    ) -> Result<u32, SearchError> {
        let Some(role) = role else {
            return Ok(NO_ROLE);
        };
        let hash = bytes_hash(role.as_bytes());
        if let Some(id) = local.table.find(hash, |id| {
            let entry = &local.spans[id as usize];
            &self.bytes_raw[entry.0..entry.0 + entry.1] == role.as_bytes()
        }) {
            return Ok(id);
        }
        let id = to_u32(local.spans.len(), "region role count")?;
        let off = to_u32(self.bytes_raw.len(), "role byte offset")?;
        let len = to_u32(role.len(), "role byte length")?;
        local.table.ensure(local.spans.len(), work)?;
        self.bytes_raw.extend_from_slice(role.as_bytes(), work)?;
        self.dir_raw.extend_from_slice(&off.to_le_bytes(), work)?;
        self.dir_raw.extend_from_slice(&len.to_le_bytes(), work)?;
        local.spans.push((off as usize, len as usize), work)?;
        local.table.insert(hash, id);
        self.total_roles += 1;
        Ok(id)
    }
}

/// Per-region exact-byte role lookup state in [`Charged`] scratch.
struct RegionRoles {
    /// Byte `(off, len)` in `RoleWriter::bytes_raw` indexed by region-local role id.
    spans: Charged<(usize, usize)>,
    /// Open-addressing lookup table over `0..spans.len()`.
    table: SlotTable,
}

impl RegionRoles {
    /// Creates an empty per-region role table.
    fn new(work: &TextWork) -> Self {
        Self {
            spans: Charged::new(work, ChargeKind::Scratch),
            table: SlotTable::new(work),
        }
    }
}

/// Deduplicated map from ordinary distinct texts (`Region` and `Canonical`) to their owning
/// `(scope_id, local_slot)` so identical opted-in standalone texts avoid re-analysis.
struct OrdinarySlotCatalog {
    /// Active only when standalone sensitive opt-in is enabled.
    enabled: bool,
    /// Concatenated UTF-8 distinct text bytes registered across ordinary scopes.
    bytes: Charged<u8>,
    /// `(byte_start, byte_end, scope_id, local_slot)` indexed by entry id.
    entries: Charged<(usize, usize, u32, u32)>,
    /// Hash index over `0..entries.len()`.
    table: SlotTable,
}

impl OrdinarySlotCatalog {
    /// Creates an empty catalog (stays zero-cost when `enabled` is false).
    fn new(work: &TextWork, enabled: bool) -> Self {
        Self {
            enabled,
            bytes: Charged::new(work, ChargeKind::Scratch),
            entries: Charged::new(work, ChargeKind::Scratch),
            table: SlotTable::new(work),
        }
    }

    /// Registers `txt -> (scope_id, local_slot)` if enabled and not yet seen.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] on scratch growth refusal or [`SearchError::Invalid`] if
    /// entries exceed `u32::MAX`.
    fn register(
        &mut self,
        txt: &str,
        scope_id: u32,
        local_slot: u32,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        if !self.enabled {
            return Ok(());
        }
        let raw = txt.as_bytes();
        let hash = bytes_hash(raw);
        if self
            .table
            .find(hash, |id| {
                let entry = self.entries[id as usize];
                &self.bytes[entry.0..entry.1] == raw
            })
            .is_some()
        {
            return Ok(());
        }
        let id = to_u32(self.entries.len(), "ordinary catalog count")?;
        self.table.ensure(self.entries.len(), work)?;
        let start = self.bytes.len();
        self.bytes.extend_from_slice(raw, work)?;
        let end = self.bytes.len();
        self.entries
            .push((start, end, scope_id, local_slot), work)?;
        self.table.insert(hash, id);
        Ok(())
    }

    /// Looks up `(scope_id, local_slot, text_hash)` matching exact UTF-8 `txt` using precomputed
    /// `hash`.
    fn lookup(&self, txt: &str, hash: u64) -> Option<(u32, u32, u64)> {
        if !self.enabled || self.entries.is_empty() {
            return None;
        }
        let raw = txt.as_bytes();
        self.table
            .find(hash, |id| {
                let entry = self.entries[id as usize];
                &self.bytes[entry.0..entry.1] == raw
            })
            .map(|id| {
                let entry = self.entries[id as usize];
                (entry.2, entry.3, hash)
            })
    }
}

/// Staging buffers holding raw uncompressed `WYHX` section records across all regions.
struct Staging {
    /// Raw 64-byte `RegionDirEntry` records.
    dir_raw: Charged<u8>,
    /// Raw 13-byte `NodeInterval` records.
    nodes_raw: Charged<u8>,
    /// Raw 9-byte `OrderedEndpoint` records.
    endpoints_raw: Charged<u8>,
    /// Raw 8-byte `SlotOccSpan` records (region slots followed by canonical slots).
    slot_spans_raw: Charged<u8>,
    /// Raw 21-byte `SlotOccurrence` records.
    occs_raw: Charged<u8>,
    /// Concatenated per-region `EncodedTextIndex` archives.
    text_blobs_raw: Charged<u8>,
    /// Distinct role writer (`RoleDir` + `RoleBytes`).
    roles: RoleWriter,
    /// Optional canonical `EncodedTextIndex` archive bytes.
    canon_text_blob: Charged<u8>,
    /// Raw 26-byte `CanonicalOccurrence` records.
    canon_occs_raw: Charged<u8>,
    /// Optional standalone sensitive `EncodedTextIndex` archive bytes.
    sens_text_blob: Charged<u8>,
    /// Raw 8-byte `SlotOccSpan` records for standalone sensitive-only slots.
    sens_spans_raw: Charged<u8>,
    /// Raw 16-byte `SharedSensSpan` records referencing ordinary slots.
    sens_shared_raw: Charged<u8>,
    /// Raw 35-byte `SensitiveOccRecord` records.
    sens_occs_raw: Charged<u8>,
    /// Catalog of distinct ordinary texts when standalone sensitive opt-in is enabled.
    ord_texts: OrdinarySlotCatalog,
    /// Serialized path descriptors for opted-in sensitive fields stored in header.
    coverage_bytes: Charged<u8>,
    /// Number of opted-in sensitive paths recorded in `coverage_bytes`.
    coverage_path_count: u8,
    /// Sealed region count recorded in `dir_raw`.
    region_count: usize,
    /// Total prefix nodes across all sealed regions.
    node_count: usize,
    /// Total ordered endpoints across all sealed regions.
    endpoint_count: usize,
    /// Total unique text slots across all sealed regions.
    slot_count: usize,
    /// Total structural occurrences across all sealed regions.
    occ_count: usize,
    /// Total unique canonical text slots.
    canonical_slot_count: usize,
    /// Total canonical structural occurrences.
    canonical_occ_count: usize,
    /// Total unique standalone sensitive-only text slots.
    sensitive_slot_count: usize,
    /// Total shared standalone sensitive span mappings.
    sensitive_shared_count: usize,
    /// Total standalone sensitive structural occurrences.
    sensitive_occ_count: usize,
    /// Opt-in configuration applied during encoding.
    opt_in: HistoryTextOptIn,
}

impl Staging {
    /// Initializes empty staging buffers charged to `work`.
    fn new(work: &TextWork, opt_in: HistoryTextOptIn) -> Self {
        Self {
            dir_raw: Charged::new(work, ChargeKind::Scratch),
            nodes_raw: Charged::new(work, ChargeKind::Scratch),
            endpoints_raw: Charged::new(work, ChargeKind::Scratch),
            slot_spans_raw: Charged::new(work, ChargeKind::Scratch),
            occs_raw: Charged::new(work, ChargeKind::Scratch),
            text_blobs_raw: Charged::new(work, ChargeKind::Scratch),
            roles: RoleWriter::new(work),
            canon_text_blob: Charged::new(work, ChargeKind::Scratch),
            canon_occs_raw: Charged::new(work, ChargeKind::Scratch),
            sens_text_blob: Charged::new(work, ChargeKind::Scratch),
            sens_spans_raw: Charged::new(work, ChargeKind::Scratch),
            sens_shared_raw: Charged::new(work, ChargeKind::Scratch),
            sens_occs_raw: Charged::new(work, ChargeKind::Scratch),
            ord_texts: OrdinarySlotCatalog::new(work, opt_in.has_standalone()),
            coverage_bytes: Charged::new(work, ChargeKind::Scratch),
            coverage_path_count: 0,
            region_count: 0,
            node_count: 0,
            endpoint_count: 0,
            slot_count: 0,
            occ_count: 0,
            canonical_slot_count: 0,
            canonical_occ_count: 0,
            sensitive_slot_count: 0,
            sensitive_shared_count: 0,
            sensitive_occ_count: 0,
            opt_in,
        }
    }
}

/// Unordered structural occurrence queued per unique text slot prior to counting-sort grouping.
#[derive(Clone, Copy)]
struct PendingOcc {
    /// Target unique text slot id within the region.
    slot_id: u32,
    /// Node index inside the region.
    node_id: u32,
    /// Part ordinal inside the node.
    part_ordinal: u32,
    /// Text ordinal inside the part.
    text_ordinal: u32,
    /// Region part index.
    part_id: u32,
    /// Region-local role id or [`NO_ROLE`].
    role_id: u32,
    /// Searchable part kind.
    kind: PartKind,
}

/// Explicit DFS frame avoiding recursion depth limits on deep conversations.
#[derive(Clone, Copy)]
struct DfsFrame {
    /// Node id being visited.
    node_id: u32,
    /// Next unvisited child node id (`NONE` once all children are processed).
    next_child: u32,
    /// Inclusive lower bound recorded on entering `node_id`.
    ep_lo: u32,
}

impl EncodedHistoryText {
    /// Encodes all distinct default message texts (`PartKind::Text` only, excluding nested
    /// `tool_call_response` and standalone sensitive attributes) and reverse mappings into a
    /// self-contained `WYHX` archive.
    ///
    /// # Errors
    ///
    /// Returns [`CandidateError::History`] if `history` contains corrupt records or `history_work`
    /// cancels, and [`CandidateError::Search`] on invalid `field_id`, analyzer profile mismatch,
    /// `text_work` memory refusal, or cancellation/deadline interruption.
    pub fn encode(
        history: &ReopenedHistory<'_>,
        history_work: &mut HistoryWork,
        text_work: &mut TextWork,
    ) -> Result<Self, CandidateError> {
        Self::encode_with(
            history,
            HistoryTextOptIn::default(),
            history_work,
            text_work,
        )
    }

    /// Encodes ordinary message texts plus any caller-selected [`HistoryTextOptIn`] nested tool
    /// responses and standalone sensitive attributes (`system_instructions`, `tool_call_arguments`,
    /// `tool_call_result`, `retrieval_documents`), recording coverage in the `WYHX` header.
    ///
    /// # Errors
    ///
    /// Returns [`CandidateError::History`] if `history` contains corrupt records or `history_work`
    /// cancels, and [`CandidateError::Search`] on invalid `field_id`, analyzer profile mismatch,
    /// oversized coverage paths, `text_work` memory refusal, or cancellation/deadline interruption.
    pub fn encode_with(
        history: &ReopenedHistory<'_>,
        opt_in: HistoryTextOptIn,
        history_work: &mut HistoryWork,
        text_work: &mut TextWork,
    ) -> Result<Self, CandidateError> {
        history_work.check_cancelled(0)?;
        text_work.check()?;
        let inner_field_id = match history.containing_field_id() {
            Some(fid) if fid <= 0 => {
                return Err(invalid_search("history field id must be positive").into());
            }
            Some(fid) => fid,
            None => 1,
        };
        if ANALYZER_PROFILE.is_empty() || ANALYZER_PROFILE.len() > MAX_ANALYZER_REVISION_BYTES {
            return Err(invalid_search("analyzer revision length is invalid").into());
        }

        let mut staging = Staging::new(text_work, opt_in);
        for reg_idx in 0..history.region_count() {
            let Some(region) = history.region(reg_idx) else {
                break;
            };
            encode_sealed_region(
                region,
                inner_field_id,
                opt_in.nested_tool_response(),
                &mut staging,
                history_work,
                text_work,
            )?;
        }
        if history.canonical_count() > 0 {
            encode_canonical_rows(
                history,
                inner_field_id,
                opt_in.nested_tool_response(),
                &mut staging,
                history_work,
                text_work,
            )?;
        }
        if opt_in.has_standalone() {
            encode_sensitive_rows(
                history,
                inner_field_id,
                opt_in,
                &mut staging,
                history_work,
                text_work,
            )?;
        }

        assemble_wyhx(history, staging, text_work).map_err(CandidateError::from)
    }

    /// Attempts [`Self::encode`] as optional index output: returns `Ok(None)` with all temporary
    /// and output reservations released when either memory budget refuses admission.
    ///
    /// # Errors
    ///
    /// Propagates non-resource errors from [`Self::encode`].
    pub fn encode_optional(
        history: &ReopenedHistory<'_>,
        history_work: &mut HistoryWork,
        text_work: &mut TextWork,
    ) -> Result<Option<Self>, CandidateError> {
        Self::encode_optional_with(
            history,
            HistoryTextOptIn::default(),
            history_work,
            text_work,
        )
    }

    /// Attempts [`Self::encode_with`] as optional index output: returns `Ok(None)` with all
    /// temporary and output reservations released when either memory budget refuses admission.
    ///
    /// # Errors
    ///
    /// Propagates non-resource errors from [`Self::encode_with`].
    pub fn encode_optional_with(
        history: &ReopenedHistory<'_>,
        opt_in: HistoryTextOptIn,
        history_work: &mut HistoryWork,
        text_work: &mut TextWork,
    ) -> Result<Option<Self>, CandidateError> {
        match Self::encode_with(history, opt_in, history_work, text_work) {
            Ok(encoded) => Ok(Some(encoded)),
            Err(
                CandidateError::Search(SearchError::Resource { .. })
                | CandidateError::History(HistoryError::Resource { .. }),
            ) => Ok(None),
            Err(other) => Err(other),
        }
    }
}

/// Encodes one sealed `region` in O(nodes + endpoints + distinct parts) work without walking
/// shared ancestors per row or retry.
///
/// # Errors
///
/// Returns [`CandidateError::History`] on corrupt region records or cancellation, and
/// [`CandidateError::Search`] on resource refusal or interruption.
fn encode_sealed_region(
    region: &ReopenedRegion<'_>,
    inner_field_id: i32,
    nested_tool_response: bool,
    staging: &mut Staging,
    history_work: &mut HistoryWork,
    text_work: &mut TextWork,
) -> Result<(), CandidateError> {
    let n_nodes = region.section_range(RegionSection::NodesTable).len() / NODE_RECORD_BYTES;
    let n_parts = region.distinct_parts();
    let n_rows = region.row_count();
    let n_eps = region.section_range(RegionSection::EndpointsTable).len() / ENDPOINT_RECORD_BYTES;

    // 1. Endpoint attachment + reachability bitmask propagation (visits each node <= 2x total).
    let mut reachable_mask: Charged<u8> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    reachable_mask.extend_filled(n_nodes, 0, text_work)?;
    let mut ep_head: Charged<u32> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    ep_head.extend_filled(n_nodes, NONE, text_work)?;
    let mut ep_tail: Charged<u32> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    ep_tail.extend_filled(n_nodes, NONE, text_work)?;
    let mut ep_next: Charged<u32> = Charged::with_capacity(n_eps, text_work, ChargeKind::Scratch)?;
    let mut ep_rows: Charged<u64> = Charged::with_capacity(n_eps, text_work, ChargeKind::Scratch)?;
    let mut ep_fields: Charged<u8> = Charged::with_capacity(n_eps, text_work, ChargeKind::Scratch)?;

    for row_pos in 0..n_rows {
        history_work.check_cancelled(row_pos)?;
        text_work.check()?;
        let row_rec = region.row_record(row_pos)?;
        let (row_idx, ep_start, ep_len) = (
            row_rec.index,
            row_rec.endpoints_start,
            row_rec.endpoints_len,
        );
        for ep_idx in ep_start..ep_start + ep_len {
            let ep = region.endpoint_record(ep_idx)?;
            let (field, node_id) = (ep.field, ep.node);
            if (node_id as usize) >= n_nodes {
                return Err(HistoryError::Corrupt {
                    region: region.region_number(),
                    detail: "endpoint node out of bounds",
                }
                .into());
            }
            let ep_id = to_u32(ep_rows.len(), "region endpoints")?;
            ep_rows.push(row_idx as u64, text_work)?;
            ep_fields.push(field.tag(), text_work)?;
            ep_next.push(NONE, text_work)?;
            let tail = ep_tail[node_id as usize];
            if tail == NONE {
                ep_head[node_id as usize] = ep_id;
            } else {
                ep_next[tail as usize] = ep_id;
            }
            ep_tail[node_id as usize] = ep_id;

            let field_bit = 1_u8 << field.tag();
            let mut cur = node_id;
            while (reachable_mask[cur as usize] & field_bit) == 0 {
                reachable_mask[cur as usize] |= field_bit;
                let Some(parent) = region.validated_parent_index(cur)? else {
                    break;
                };
                cur = parent;
            }
        }
    }

    // 2. Single pass over distinct nodes and distinct parts to collect adjacency + distinct texts.
    let mut child_head: Charged<u32> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    child_head.extend_filled(n_nodes, NONE, text_work)?;
    let mut child_tail: Charged<u32> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    child_tail.extend_filled(n_nodes, NONE, text_work)?;
    let mut next_sibling: Charged<u32> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    next_sibling.extend_filled(n_nodes, NONE, text_work)?;
    let mut node_msg: Charged<u32> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    let mut root_head = NONE;
    let mut root_tail = NONE;

    let mut part_interned: Charged<bool> =
        Charged::with_capacity(n_parts, text_work, ChargeKind::Scratch)?;
    part_interned.extend_filled(n_parts, false, text_work)?;
    let mut part_kind_cache: Charged<u8> =
        Charged::with_capacity(n_parts, text_work, ChargeKind::Scratch)?;
    part_kind_cache.extend_filled(n_parts, u8::MAX, text_work)?;
    let mut part_slot_off: Charged<u32> =
        Charged::with_capacity(n_parts, text_work, ChargeKind::Scratch)?;
    part_slot_off.extend_filled(n_parts, 0, text_work)?;
    let mut part_slot_len: Charged<u32> =
        Charged::with_capacity(n_parts, text_work, ChargeKind::Scratch)?;
    part_slot_len.extend_filled(n_parts, 0, text_work)?;
    let mut part_slot_ids: Charged<u32> = Charged::new(text_work, ChargeKind::Scratch);

    let (role_start, mut region_roles) = staging.roles.begin_region(text_work)?;
    let mut distinct = DistinctTexts::new(text_work);
    let mut pending_occs: Charged<PendingOcc> = Charged::new(text_work, ChargeKind::Scratch);

    for node_idx in 0..n_nodes {
        text_work.check()?;
        let node_id = to_u32(node_idx, "region node count")?;
        let node_rec = region.node_record(node_id)?;
        let parent = region.validated_parent_index(node_id)?;
        let message = node_rec.depth.checked_sub(1).ok_or(HistoryError::Corrupt {
            region: region.region_number(),
            detail: "node depth",
        })?;
        let msg_u32 = to_u32(message, "message ordinal")?;
        node_msg.push(msg_u32, text_work)?;

        if let Some(parent) = parent {
            let tail = child_tail[parent as usize];
            if tail == NONE {
                child_head[parent as usize] = node_id;
            } else {
                next_sibling[tail as usize] = node_id;
            }
            child_tail[parent as usize] = node_id;
        } else {
            if root_tail == NONE {
                root_head = node_id;
            } else {
                next_sibling[root_tail as usize] = node_id;
            }
            root_tail = node_id;
        }

        if reachable_mask[node_idx] == 0 {
            continue;
        }
        let role = region.role_str(&node_rec)?;
        let role_id = staging.roles.intern(&mut region_roles, role, text_work)?;
        for slot_ord in 0..node_rec.slots_len {
            let part_id = region.slot_record(node_rec.slots_start + slot_ord)?.part;
            if (part_id as usize) >= n_parts {
                return Err(HistoryError::Corrupt {
                    region: region.region_number(),
                    detail: "part id out of bounds",
                }
                .into());
            }
            if !part_interned[part_id as usize] {
                part_interned[part_id as usize] = true;
                let pinfo = region.part_record(part_id)?;
                if let Some(pkind) = searchable_kind_for(pinfo.kind, nested_tool_response) {
                    part_kind_cache[part_id as usize] = pkind.tag();
                    let off = to_u32(part_slot_ids.len(), "part slot offset")?;
                    part_slot_off[part_id as usize] = off;
                    part_slot_len[part_id as usize] = to_u32(pinfo.texts_len, "part texts len")?;
                    for text_ord in 0..pinfo.texts_len {
                        let txt = region.text_str(pinfo, pinfo.texts_start + text_ord)?;
                        let slot_id = distinct.intern(txt, text_work)?;
                        part_slot_ids.push(slot_id, text_work)?;
                    }
                }
            }
            let Some(pkind) = PartKind::from_tag(part_kind_cache[part_id as usize]) else {
                continue;
            };
            let base = part_slot_off[part_id as usize] as usize;
            let count = part_slot_len[part_id as usize] as usize;
            let part_ordinal = to_u32(slot_ord, "part ordinal")?;
            for text_ord in 0..count {
                pending_occs.push(
                    PendingOcc {
                        slot_id: part_slot_ids[base + text_ord],
                        node_id,
                        part_ordinal,
                        text_ordinal: to_u32(text_ord, "text ordinal")?,
                        part_id,
                        role_id,
                        kind: pkind,
                    },
                    text_work,
                )?;
            }
        }
    }

    // 3. Iterative DFS emitting ordered endpoints + node [ep_lo, ep_hi) intervals.
    let node_start = to_u32(staging.node_count, "global node start")?;
    let ep_start = to_u32(staging.endpoint_count, "global endpoint start")?;
    let mut node_ep_lo: Charged<u32> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    node_ep_lo.extend_filled(n_nodes, 0, text_work)?;
    let mut node_ep_hi: Charged<u32> =
        Charged::with_capacity(n_nodes, text_work, ChargeKind::Scratch)?;
    node_ep_hi.extend_filled(n_nodes, 0, text_work)?;
    let mut stack: Charged<DfsFrame> = Charged::new(text_work, ChargeKind::Scratch);
    let mut stack_len = 0_usize;
    let mut reg_ep_count = 0_u32;

    let mut cur_root = root_head;
    while cur_root != NONE {
        let root_ep_lo = reg_ep_count;
        let mut ep_cur = ep_head[cur_root as usize];
        while ep_cur != NONE {
            staging
                .endpoints_raw
                .extend_from_slice(&ep_rows[ep_cur as usize].to_le_bytes(), text_work)?;
            staging
                .endpoints_raw
                .push(ep_fields[ep_cur as usize], text_work)?;
            reg_ep_count += 1;
            ep_cur = ep_next[ep_cur as usize];
        }
        let root_frame = DfsFrame {
            node_id: cur_root,
            next_child: child_head[cur_root as usize],
            ep_lo: root_ep_lo,
        };
        if stack_len < stack.len() {
            stack[stack_len] = root_frame;
        } else {
            stack.push(root_frame, text_work)?;
        }
        stack_len += 1;
        while stack_len > 0 {
            let top_idx = stack_len - 1;
            let child = stack[top_idx].next_child;
            if child == NONE {
                stack_len -= 1;
                let frame = stack[stack_len];
                node_ep_lo[frame.node_id as usize] = frame.ep_lo;
                node_ep_hi[frame.node_id as usize] = reg_ep_count;
            } else {
                stack[top_idx].next_child = next_sibling[child as usize];
                let child_ep_lo = reg_ep_count;
                let mut ep_cur = ep_head[child as usize];
                while ep_cur != NONE {
                    staging
                        .endpoints_raw
                        .extend_from_slice(&ep_rows[ep_cur as usize].to_le_bytes(), text_work)?;
                    staging
                        .endpoints_raw
                        .push(ep_fields[ep_cur as usize], text_work)?;
                    reg_ep_count += 1;
                    ep_cur = ep_next[ep_cur as usize];
                }
                let child_frame = DfsFrame {
                    node_id: child,
                    next_child: child_head[child as usize],
                    ep_lo: child_ep_lo,
                };
                if stack_len < stack.len() {
                    stack[stack_len] = child_frame;
                } else {
                    stack.push(child_frame, text_work)?;
                }
                stack_len += 1;
            }
        }
        cur_root = next_sibling[cur_root as usize];
    }

    for node_idx in 0..n_nodes {
        staging
            .nodes_raw
            .extend_from_slice(&node_ep_lo[node_idx].to_le_bytes(), text_work)?;
        staging
            .nodes_raw
            .extend_from_slice(&node_ep_hi[node_idx].to_le_bytes(), text_work)?;
        staging
            .nodes_raw
            .extend_from_slice(&node_msg[node_idx].to_le_bytes(), text_work)?;
        staging
            .nodes_raw
            .push(reachable_mask[node_idx], text_work)?;
    }

    // 4. Counting-sort scatter pending occurrences into slot-contiguous SlotOccurrences.
    let reg_slots = distinct.as_slice().len();
    let slot_start = to_u32(staging.slot_count, "global slot start")?;
    let occ_start = to_u32(staging.occ_count, "global occ start")?;
    let mut counts: Charged<u32> =
        Charged::with_capacity(reg_slots, text_work, ChargeKind::Scratch)?;
    counts.extend_filled(reg_slots, 0, text_work)?;
    for occ in pending_occs.iter() {
        counts[occ.slot_id as usize] += 1;
    }
    let mut offsets: Charged<u32> =
        Charged::with_capacity(reg_slots, text_work, ChargeKind::Scratch)?;
    let mut running = 0_u32;
    for &cnt in counts.iter() {
        offsets.push(running, text_work)?;
        staging
            .slot_spans_raw
            .extend_from_slice(&running.to_le_bytes(), text_work)?;
        staging
            .slot_spans_raw
            .extend_from_slice(&cnt.to_le_bytes(), text_work)?;
        running = running
            .checked_add(cnt)
            .ok_or_else(|| invalid_search("region slot occurrences overflow u32"))?;
    }
    let reg_occs = pending_occs.len();
    let occ_bytes_base = staging.occs_raw.len();
    staging
        .occs_raw
        .extend_filled(reg_occs * SLOT_OCC_BYTES, 0, text_work)?;
    for occ in pending_occs.iter() {
        let pos = offsets[occ.slot_id as usize] as usize;
        offsets[occ.slot_id as usize] += 1;
        let dst = occ_bytes_base + pos * SLOT_OCC_BYTES;
        staging.occs_raw[dst..dst + 4].copy_from_slice(&occ.node_id.to_le_bytes());
        staging.occs_raw[dst + 4..dst + 8].copy_from_slice(&occ.part_ordinal.to_le_bytes());
        staging.occs_raw[dst + 8..dst + 12].copy_from_slice(&occ.text_ordinal.to_le_bytes());
        staging.occs_raw[dst + 12..dst + 16].copy_from_slice(&occ.part_id.to_le_bytes());
        staging.occs_raw[dst + 16..dst + 20].copy_from_slice(&occ.role_id.to_le_bytes());
        staging.occs_raw[dst + 20] = occ.kind.tag();
    }

    // 5. Encode unique texts once per region via EncodedTextIndex::encode_strs.
    let scope_id = to_u32(staging.region_count, "region scope id")?;
    if scope_id == CANONICAL_SCOPE_ID {
        return Err(invalid_search("region count reached canonical scope sentinel").into());
    }
    for (local_slot, txt) in distinct.as_slice().iter().enumerate() {
        staging
            .ord_texts
            .register(txt, scope_id, to_u32(local_slot, "region slot")?, text_work)?;
    }
    let text_off = staging.text_blobs_raw.len() as u64;
    let encoded_text =
        EncodedTextIndex::encode_strs(distinct.as_slice(), inner_field_id, text_work)?;
    let text_len = encoded_text.as_bytes().len() as u64;
    staging
        .text_blobs_raw
        .extend_from_slice(encoded_text.as_bytes(), text_work)?;
    drop(encoded_text);

    // 6. Emit RegionDirEntry (64 bytes).
    let role_count = to_u32(region_roles.spans.len(), "region role count")?;
    staging
        .dir_raw
        .extend_from_slice(&(region.region_number() as u64).to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&text_off.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&text_len.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&node_start.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&to_u32(n_nodes, "node count")?.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&ep_start.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&reg_ep_count.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&slot_start.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&to_u32(reg_slots, "slot count")?.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&occ_start.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&to_u32(reg_occs, "occ count")?.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&role_start.to_le_bytes(), text_work)?;
    staging
        .dir_raw
        .extend_from_slice(&role_count.to_le_bytes(), text_work)?;

    staging.region_count += 1;
    staging.node_count += n_nodes;
    staging.endpoint_count += reg_ep_count as usize;
    staging.slot_count += reg_slots;
    staging.occ_count += reg_occs;
    Ok(())
}

/// Canonical pending occurrence prior to slot-contiguous scatter.
#[derive(Clone, Copy)]
struct PendingCanonical {
    /// Target unique canonical text slot id.
    slot_id: u32,
    /// Original batch row index.
    row: u64,
    /// Logical history field.
    field: LogicalField,
    /// Searchable part kind.
    kind: PartKind,
    /// Archive-global role id or [`NO_ROLE`].
    role_id: u32,
    /// Zero-based message ordinal.
    message: u32,
    /// Zero-based part ordinal.
    part_ordinal: u32,
    /// Zero-based text ordinal within the part.
    text_ordinal: u32,
}

/// Indexes canonical fallback rows when `history.canonical_count() > 0`.
///
/// # Errors
///
/// Returns [`CandidateError::History`] on corrupt canonical rows or cancellation, and
/// [`CandidateError::Search`] on resource refusal or interruption.
fn encode_canonical_rows(
    history: &ReopenedHistory<'_>,
    inner_field_id: i32,
    nested_tool_response: bool,
    staging: &mut Staging,
    history_work: &mut HistoryWork,
    text_work: &mut TextWork,
) -> Result<(), CandidateError> {
    let mut text_bytes: Charged<u8> = Charged::new(text_work, ChargeKind::Scratch);
    let mut text_spans: Charged<(usize, usize)> = Charged::new(text_work, ChargeKind::Scratch);
    let mut text_table = SlotTable::new(text_work);
    let mut pending: Charged<PendingCanonical> = Charged::new(text_work, ChargeKind::Scratch);
    let (role_base, mut canon_roles) = staging.roles.begin_region(text_work)?;

    let mut inner_err: Option<CandidateError> = None;
    history
        .for_each_canonical_occurrence(
            history_work,
            |row, field, role, kind, message, part_ord, text_ord, txt| {
                let Some(pkind) = searchable_kind_for(kind, nested_tool_response) else {
                    return Ok(());
                };
                let res: Result<(), CandidateError> = (|| {
                    let hash = bytes_hash(txt.as_bytes());
                    let slot_id = if let Some(existing) = text_table.find(hash, |id| {
                        let span = text_spans[id as usize];
                        &text_bytes[span.0..span.1] == txt.as_bytes()
                    }) {
                        existing
                    } else {
                        let slot = to_u32(text_spans.len(), "canonical distinct text count")?;
                        text_table.ensure(text_spans.len(), text_work)?;
                        let start = text_bytes.len();
                        text_bytes.extend_from_slice(txt.as_bytes(), text_work)?;
                        let end = text_bytes.len();
                        text_spans.push((start, end), text_work)?;
                        text_table.insert(hash, slot);
                        slot
                    };
                    let local_role = staging.roles.intern(&mut canon_roles, role, text_work)?;
                    let global_role = if local_role == NO_ROLE {
                        NO_ROLE
                    } else {
                        role_base + local_role
                    };
                    pending.push(
                        PendingCanonical {
                            slot_id,
                            row: row as u64,
                            field,
                            kind: pkind,
                            role_id: global_role,
                            message: to_u32(message, "canonical message")?,
                            part_ordinal: to_u32(part_ord, "canonical part")?,
                            text_ordinal: to_u32(text_ord, "canonical text")?,
                        },
                        text_work,
                    )?;
                    Ok(())
                })();
                if let Err(err) = res {
                    inner_err = Some(err);
                    return Err(HistoryError::Cancelled { parts: 0 });
                }
                Ok(())
            },
        )
        .map_err(|herr| inner_err.take().unwrap_or(CandidateError::History(herr)))?;
    if let Some(err) = inner_err {
        return Err(err);
    }
    if pending.is_empty() {
        return Ok(());
    }

    let canon_slots = text_spans.len();
    let mut distinct_refs: Charged<&str> =
        Charged::with_capacity(canon_slots, text_work, ChargeKind::Scratch)?;
    for (slot_idx, &(start, end)) in text_spans.iter().enumerate() {
        let s = std::str::from_utf8(&text_bytes[start..end])
            .map_err(|_| invalid_search("non-utf8 canonical text"))?;
        staging.ord_texts.register(
            s,
            CANONICAL_SCOPE_ID,
            to_u32(slot_idx, "canonical slot")?,
            text_work,
        )?;
        distinct_refs.push(s, text_work)?;
    }

    let mut counts: Charged<u32> =
        Charged::with_capacity(canon_slots, text_work, ChargeKind::Scratch)?;
    counts.extend_filled(canon_slots, 0, text_work)?;
    for occ in pending.iter() {
        counts[occ.slot_id as usize] += 1;
    }
    let mut offsets: Charged<u32> =
        Charged::with_capacity(canon_slots, text_work, ChargeKind::Scratch)?;
    let mut running = 0_u32;
    for &cnt in counts.iter() {
        offsets.push(running, text_work)?;
        staging
            .slot_spans_raw
            .extend_from_slice(&running.to_le_bytes(), text_work)?;
        staging
            .slot_spans_raw
            .extend_from_slice(&cnt.to_le_bytes(), text_work)?;
        running = running
            .checked_add(cnt)
            .ok_or_else(|| invalid_search("canonical occurrences overflow u32"))?;
    }
    let total_occs = pending.len();
    staging
        .canon_occs_raw
        .extend_filled(total_occs * CANONICAL_OCC_BYTES, 0, text_work)?;
    for occ in pending.iter() {
        let pos = offsets[occ.slot_id as usize] as usize;
        offsets[occ.slot_id as usize] += 1;
        let dst = pos * CANONICAL_OCC_BYTES;
        staging.canon_occs_raw[dst..dst + 8].copy_from_slice(&occ.row.to_le_bytes());
        staging.canon_occs_raw[dst + 8] = occ.field.tag();
        staging.canon_occs_raw[dst + 9] = occ.kind.tag();
        staging.canon_occs_raw[dst + 10..dst + 14].copy_from_slice(&occ.role_id.to_le_bytes());
        staging.canon_occs_raw[dst + 14..dst + 18].copy_from_slice(&occ.message.to_le_bytes());
        staging.canon_occs_raw[dst + 18..dst + 22].copy_from_slice(&occ.part_ordinal.to_le_bytes());
        staging.canon_occs_raw[dst + 22..dst + 26].copy_from_slice(&occ.text_ordinal.to_le_bytes());
    }

    let encoded_canon = EncodedTextIndex::encode_strs(&distinct_refs, inner_field_id, text_work)?;
    staging
        .canon_text_blob
        .extend_from_slice(encoded_canon.as_bytes(), text_work)?;
    drop(encoded_canon);
    staging.canonical_slot_count = canon_slots;
    staging.canonical_occ_count = total_occs;
    Ok(())
}

/// Pending standalone sensitive occurrence queued prior to slot-contiguous scatter.
#[derive(Clone, Copy)]
struct PendingSensitive {
    /// True when `slot_id` indexes `shared_slots` rather than standalone `text_spans`.
    shared: bool,
    /// Target unique sensitive-only slot id or shared ordinary-slot index.
    slot_id: u32,
    /// Original batch row index.
    row: u64,
    /// Target sensitive [`Field`].
    field: Field,
    /// Recorded part kind (`Text` or `ToolResponse`).
    kind: PartKind,
    /// Whether the recorded byte range in Variant `value` is JSON-escaped.
    escaped: bool,
    /// Archive-global role id or [`NO_ROLE`].
    role_id: u32,
    /// Zero-based message ordinal.
    message: u32,
    /// Zero-based part ordinal.
    part_ordinal: u32,
    /// Zero-based sibling text ordinal within the part.
    text_ordinal: u32,
    /// Direct byte offset inside the row's Variant `value` bytes.
    val_off: u32,
    /// Direct byte length inside the row's Variant `value` bytes.
    val_len: u32,
}

/// Indexes opted-in standalone sensitive attributes into `Section::Sensitive` using the exact same
/// shared [`extract_field_occurrences`] semantics as exact evaluation.
///
/// # Errors
///
/// Returns [`CandidateError::History`] on archive read/corruption/cancellation and
/// [`CandidateError::Search`] on resource refusal, invalid coverage sizes, or interruption.
fn encode_sensitive_rows(
    history: &ReopenedHistory<'_>,
    inner_field_id: i32,
    opt_in: HistoryTextOptIn,
    staging: &mut Staging,
    history_work: &mut HistoryWork,
    text_work: &mut TextWork,
) -> Result<(), CandidateError> {
    let mut active: [Option<(SensitiveField, &[String])>; 4] = [None; 4];
    let mut active_len = 0_usize;
    let mut fast_keys: [&[u8]; 4] = [&[]; 4];
    for sb in history.binding().sensitive_fields() {
        let sf = sb.sensitive_field();
        if !opt_in.covers_sensitive(sf) {
            continue;
        }
        let path = sb.path();
        staging.coverage_bytes.push(sf.tag(), text_work)?;
        let seg_count = u16::try_from(path.len())
            .map_err(|_| invalid_search("sensitive path segment count overflows u16"))?;
        staging
            .coverage_bytes
            .extend_from_slice(&seg_count.to_le_bytes(), text_work)?;
        for seg in path {
            let seg_len = u16::try_from(seg.len())
                .map_err(|_| invalid_search("sensitive path segment overflows u16"))?;
            staging
                .coverage_bytes
                .extend_from_slice(&seg_len.to_le_bytes(), text_work)?;
            staging
                .coverage_bytes
                .extend_from_slice(seg.as_bytes(), text_work)?;
        }
        active[active_len] = Some((sf, path));
        fast_keys[active_len] = path[0].as_bytes();
        active_len += 1;
    }
    if staging.coverage_bytes.len() > MAX_COVERAGE_BYTES {
        return Err(invalid_search("sensitive coverage header exceeds maximum size").into());
    }
    staging.coverage_path_count = u8::try_from(active_len)
        .map_err(|_| invalid_search("sensitive coverage count overflows u8"))?;
    if active_len == 0 {
        return Ok(());
    }

    let mut text_bytes: Charged<u8> = Charged::new(text_work, ChargeKind::Scratch);
    let mut text_spans: Charged<(usize, usize)> = Charged::new(text_work, ChargeKind::Scratch);
    let mut text_table = SlotTable::new(text_work);
    let mut shared_refs: Charged<(u32, u32)> = Charged::new(text_work, ChargeKind::Scratch);
    let mut shared_table = SlotTable::new(text_work);
    let mut pending: Charged<PendingSensitive> = Charged::new(text_work, ChargeKind::Scratch);
    let (role_base, mut sens_roles) = staging.roles.begin_region(text_work)?;
    let mut scratch = SensitiveScratch::new(text_work);

    history.for_each_sensitive_row(&fast_keys[..active_len], history_work, |row, meta, val| {
        for &(sf, path) in active[..active_len].iter().flatten() {
            let out_field = Field::from_tag(sf.tag())
                .ok_or_else(|| invalid_search("invalid sensitive field tag"))?;
            extract_field_occurrences(
                meta,
                val,
                path,
                sf,
                &mut scratch,
                text_work,
                |occ, work| {
                    let text_hash = bytes_hash(occ.text.as_bytes());
                    let (shared, slot_id) = if let Some((scope_id, local_slot, hash)) =
                        staging.ord_texts.lookup(occ.text, text_hash)
                    {
                        let sid = if let Some(existing) = shared_table.find(hash, |id| {
                            shared_refs[id as usize] == (scope_id, local_slot)
                        }) {
                            existing
                        } else {
                            let id = to_u32(shared_refs.len(), "shared sensitive slot count")?;
                            shared_table.ensure(shared_refs.len(), work)?;
                            shared_refs.push((scope_id, local_slot), work)?;
                            shared_table.insert(hash, id);
                            id
                        };
                        (true, sid)
                    } else {
                        let sid = if let Some(existing) = text_table.find(text_hash, |id| {
                            let span = text_spans[id as usize];
                            &text_bytes[span.0..span.1] == occ.text.as_bytes()
                        }) {
                            existing
                        } else {
                            let slot = to_u32(text_spans.len(), "sensitive distinct text count")?;
                            text_table.ensure(text_spans.len(), work)?;
                            let start = text_bytes.len();
                            text_bytes.extend_from_slice(occ.text.as_bytes(), work)?;
                            let end = text_bytes.len();
                            text_spans.push((start, end), work)?;
                            text_table.insert(text_hash, slot);
                            slot
                        };
                        (false, sid)
                    };
                    let local_role = staging.roles.intern(&mut sens_roles, occ.role, work)?;
                    let global_role = if local_role == NO_ROLE {
                        NO_ROLE
                    } else {
                        role_base + local_role
                    };
                    pending.push(
                        PendingSensitive {
                            shared,
                            slot_id,
                            row: row as u64,
                            field: out_field,
                            kind: occ.kind,
                            escaped: occ.escaped,
                            role_id: global_role,
                            message: to_u32(occ.message, "sensitive message")?,
                            part_ordinal: to_u32(occ.part, "sensitive part")?,
                            text_ordinal: to_u32(occ.text_ordinal, "sensitive text ordinal")?,
                            val_off: to_u32(occ.val_off, "sensitive val off")?,
                            val_len: to_u32(occ.val_len, "sensitive val len")?,
                        },
                        work,
                    )?;
                    Ok(true)
                },
            )?;
        }
        Ok(())
    })?;
    drop(scratch);

    if pending.is_empty() {
        return Ok(());
    }

    let sens_slots = text_spans.len();
    let shared_slots = shared_refs.len();
    let mut distinct_refs: Charged<&str> =
        Charged::with_capacity(sens_slots, text_work, ChargeKind::Scratch)?;
    for &(start, end) in text_spans.iter() {
        let s = std::str::from_utf8(&text_bytes[start..end])
            .map_err(|_| invalid_search("non-utf8 sensitive text"))?;
        distinct_refs.push(s, text_work)?;
    }

    let mut sens_counts: Charged<u32> =
        Charged::with_capacity(sens_slots, text_work, ChargeKind::Scratch)?;
    sens_counts.extend_filled(sens_slots, 0, text_work)?;
    let mut shared_counts: Charged<u32> =
        Charged::with_capacity(shared_slots, text_work, ChargeKind::Scratch)?;
    shared_counts.extend_filled(shared_slots, 0, text_work)?;
    for occ in pending.iter() {
        if occ.shared {
            shared_counts[occ.slot_id as usize] += 1;
        } else {
            sens_counts[occ.slot_id as usize] += 1;
        }
    }

    let mut sens_offsets: Charged<u32> =
        Charged::with_capacity(sens_slots, text_work, ChargeKind::Scratch)?;
    let mut running = 0_u32;
    for &cnt in sens_counts.iter() {
        sens_offsets.push(running, text_work)?;
        staging
            .sens_spans_raw
            .extend_from_slice(&running.to_le_bytes(), text_work)?;
        staging
            .sens_spans_raw
            .extend_from_slice(&cnt.to_le_bytes(), text_work)?;
        running = running
            .checked_add(cnt)
            .ok_or_else(|| invalid_search("sensitive occurrences overflow u32"))?;
    }

    let mut shared_order: Charged<u32> =
        Charged::with_capacity(shared_slots, text_work, ChargeKind::Scratch)?;
    for idx in 0..shared_slots {
        shared_order.push(to_u32(idx, "shared order index")?, text_work)?;
    }
    shared_order.sort_unstable_by_key(|&id| shared_refs[id as usize]);
    let mut shared_offsets: Charged<u32> =
        Charged::with_capacity(shared_slots, text_work, ChargeKind::Scratch)?;
    shared_offsets.extend_filled(shared_slots, 0, text_work)?;
    for &orig_id in shared_order.iter() {
        let (scope_id, local_slot) = shared_refs[orig_id as usize];
        let cnt = shared_counts[orig_id as usize];
        shared_offsets[orig_id as usize] = running;
        staging
            .sens_shared_raw
            .extend_from_slice(&scope_id.to_le_bytes(), text_work)?;
        staging
            .sens_shared_raw
            .extend_from_slice(&local_slot.to_le_bytes(), text_work)?;
        staging
            .sens_shared_raw
            .extend_from_slice(&running.to_le_bytes(), text_work)?;
        staging
            .sens_shared_raw
            .extend_from_slice(&cnt.to_le_bytes(), text_work)?;
        running = running
            .checked_add(cnt)
            .ok_or_else(|| invalid_search("sensitive occurrences overflow u32"))?;
    }

    let total_occs = pending.len();
    staging
        .sens_occs_raw
        .extend_filled(total_occs * SENSITIVE_OCC_BYTES, 0, text_work)?;
    for occ in pending.iter() {
        let pos = if occ.shared {
            let p = shared_offsets[occ.slot_id as usize] as usize;
            shared_offsets[occ.slot_id as usize] += 1;
            p
        } else {
            let p = sens_offsets[occ.slot_id as usize] as usize;
            sens_offsets[occ.slot_id as usize] += 1;
            p
        };
        let dst = pos * SENSITIVE_OCC_BYTES;
        staging.sens_occs_raw[dst..dst + 8].copy_from_slice(&occ.row.to_le_bytes());
        staging.sens_occs_raw[dst + 8] = occ.field.tag();
        staging.sens_occs_raw[dst + 9] = occ.kind.tag();
        staging.sens_occs_raw[dst + 10] = u8::from(occ.escaped);
        staging.sens_occs_raw[dst + 11..dst + 15].copy_from_slice(&occ.role_id.to_le_bytes());
        staging.sens_occs_raw[dst + 15..dst + 19].copy_from_slice(&occ.message.to_le_bytes());
        staging.sens_occs_raw[dst + 19..dst + 23].copy_from_slice(&occ.part_ordinal.to_le_bytes());
        staging.sens_occs_raw[dst + 23..dst + 27].copy_from_slice(&occ.text_ordinal.to_le_bytes());
        staging.sens_occs_raw[dst + 27..dst + 31].copy_from_slice(&occ.val_off.to_le_bytes());
        staging.sens_occs_raw[dst + 31..dst + 35].copy_from_slice(&occ.val_len.to_le_bytes());
    }

    if sens_slots > 0 {
        let encoded_sens =
            EncodedTextIndex::encode_strs(&distinct_refs, inner_field_id, text_work)?;
        staging
            .sens_text_blob
            .extend_from_slice(encoded_sens.as_bytes(), text_work)?;
    }
    staging.sensitive_slot_count = sens_slots;
    staging.sensitive_shared_count = shared_slots;
    staging.sensitive_occ_count = total_occs;
    Ok(())
}

/// Serializes header + paged CRC32C-guarded sections into final [`ChargeKind::Output`] buffer.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] if archive dimensions exceed limits, [`SearchError::Corrupt`]
/// if paged section sizing overflows, or [`SearchError::Resource`] on output budget refusal.
fn assemble_wyhx(
    history: &ReopenedHistory<'_>,
    staging: Staging,
    text_work: &mut TextWork,
) -> Result<EncodedHistoryText, SearchError> {
    let section_lens: [usize; SECTION_COUNT] = [
        paged_table_len(staging.region_count, REGION_DIR_BYTES)?,
        paged_table_len(staging.node_count, NODE_INTERVAL_BYTES)?,
        paged_table_len(staging.endpoint_count, ORDERED_ENDPOINT_BYTES)?,
        paged_table_len(
            staging.slot_count + staging.canonical_slot_count,
            SLOT_OCC_SPAN_BYTES,
        )?,
        paged_table_len(staging.occ_count, SLOT_OCC_BYTES)?,
        paged_table_len(staging.roles.total_roles, ROLE_DIR_BYTES)?,
        paged_bytes_len(staging.roles.bytes_raw.len())?,
        staging.text_blobs_raw.len(),
        if staging.canonical_occ_count == 0 {
            0
        } else {
            staging.canon_text_blob.len()
                + paged_table_len(staging.canonical_occ_count, CANONICAL_OCC_BYTES)?
        },
        if staging.sensitive_occ_count == 0 {
            0
        } else {
            staging.sens_text_blob.len()
                + paged_table_len(staging.sensitive_slot_count, SLOT_OCC_SPAN_BYTES)?
                + paged_table_len(staging.sensitive_shared_count, SENSITIVE_SHARED_SPAN_BYTES)?
                + paged_table_len(staging.sensitive_occ_count, SENSITIVE_OCC_BYTES)?
        },
    ];
    let header_len =
        FIXED_HEADER_BYTES + ANALYZER_PROFILE.len() + staging.coverage_bytes.len() + PAGE_CRC_BYTES;
    let total_len = section_lens
        .iter()
        .try_fold(header_len, |acc, &len| acc.checked_add(len))
        .ok_or_else(|| invalid_search("history text archive size overflows usize"))?;

    let mut out = Charged::with_capacity(total_len, text_work, ChargeKind::Output)?;
    out.extend_from_slice(HISTORY_INDEX_MAGIC, text_work)?;
    out.extend_from_slice(&HISTORY_INDEX_EDITION.to_le_bytes(), text_work)?;
    if let Some(fid) = history.containing_field_id() {
        out.push(1, text_work)?;
        out.extend_from_slice(&fid.to_le_bytes(), text_work)?;
    } else {
        out.push(0, text_work)?;
        out.extend_from_slice(&0_i32.to_le_bytes(), text_work)?;
    }
    out.push(binding_tag(history.binding()), text_work)?;
    let analyzer_len = u16::try_from(ANALYZER_PROFILE.len())
        .map_err(|_| invalid_search("analyzer len exceeds u16"))?;
    out.extend_from_slice(&analyzer_len.to_le_bytes(), text_work)?;
    out.extend_from_slice(&(history.row_count() as u64).to_le_bytes(), text_work)?;
    out.extend_from_slice(
        &to_u32(staging.region_count, "region count")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.node_count, "node count")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.endpoint_count, "endpoint count")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.slot_count, "slot count")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.occ_count, "occ count")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.roles.total_roles, "role count")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.roles.bytes_raw.len(), "role bytes len")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.canonical_slot_count, "canon slots")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.canonical_occ_count, "canon occs")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.canon_text_blob.len(), "canon text blob len")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.sensitive_slot_count, "sens slots")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.sensitive_shared_count, "sens shared slots")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.sensitive_occ_count, "sens occs")?.to_le_bytes(),
        text_work,
    )?;
    out.extend_from_slice(
        &to_u32(staging.sens_text_blob.len(), "sens text blob len")?.to_le_bytes(),
        text_work,
    )?;
    out.push(staging.opt_in.to_mask(), text_work)?;
    out.push(staging.coverage_path_count, text_work)?;
    let cov_len = u16::try_from(staging.coverage_bytes.len())
        .map_err(|_| invalid_search("sensitive coverage header overflows u16"))?;
    out.extend_from_slice(&cov_len.to_le_bytes(), text_work)?;
    for &len in &section_lens {
        out.extend_from_slice(&(len as u64).to_le_bytes(), text_work)?;
    }
    debug_assert_eq!(out.len(), FIXED_HEADER_BYTES);
    out.extend_from_slice(ANALYZER_PROFILE.as_bytes(), text_work)?;
    out.extend_from_slice(&staging.coverage_bytes, text_work)?;
    let header_crc = crc32c::crc32c(&out);
    out.extend_from_slice(&header_crc.to_le_bytes(), text_work)?;

    write_paged_records(
        HistoryTextSection::RegionDir,
        REGION_DIR_BYTES,
        staging.region_count,
        &staging.dir_raw,
        &mut out,
        text_work,
    )?;
    write_paged_records(
        HistoryTextSection::NodeIntervals,
        NODE_INTERVAL_BYTES,
        staging.node_count,
        &staging.nodes_raw,
        &mut out,
        text_work,
    )?;
    write_paged_records(
        HistoryTextSection::OrderedEndpoints,
        ORDERED_ENDPOINT_BYTES,
        staging.endpoint_count,
        &staging.endpoints_raw,
        &mut out,
        text_work,
    )?;
    write_paged_records(
        HistoryTextSection::SlotOccSpans,
        SLOT_OCC_SPAN_BYTES,
        staging.slot_count + staging.canonical_slot_count,
        &staging.slot_spans_raw,
        &mut out,
        text_work,
    )?;
    write_paged_records(
        HistoryTextSection::SlotOccurrences,
        SLOT_OCC_BYTES,
        staging.occ_count,
        &staging.occs_raw,
        &mut out,
        text_work,
    )?;
    write_paged_records(
        HistoryTextSection::RoleDir,
        ROLE_DIR_BYTES,
        staging.roles.total_roles,
        &staging.roles.dir_raw,
        &mut out,
        text_work,
    )?;
    write_paged_bytes(
        HistoryTextSection::RoleBytes,
        &staging.roles.bytes_raw,
        &mut out,
        text_work,
    )?;
    out.extend_from_slice(&staging.text_blobs_raw, text_work)?;
    if staging.canonical_occ_count > 0 {
        out.extend_from_slice(&staging.canon_text_blob, text_work)?;
        write_paged_records(
            HistoryTextSection::Canonical,
            CANONICAL_OCC_BYTES,
            staging.canonical_occ_count,
            &staging.canon_occs_raw,
            &mut out,
            text_work,
        )?;
    }
    if staging.sensitive_occ_count > 0 {
        out.extend_from_slice(&staging.sens_text_blob, text_work)?;
        write_paged_records(
            HistoryTextSection::Sensitive,
            SLOT_OCC_SPAN_BYTES,
            staging.sensitive_slot_count,
            &staging.sens_spans_raw,
            &mut out,
            text_work,
        )?;
        let span_crc_base =
            out.len() - paged_table_len(staging.sensitive_slot_count, SLOT_OCC_SPAN_BYTES)?;
        // Fix up Sensitive SlotOccSpan pages to use SENSITIVE_SPAN_TAG domain separation!
        retag_paged_records(
            SENSITIVE_SPAN_TAG,
            SLOT_OCC_SPAN_BYTES,
            staging.sensitive_slot_count,
            &mut out[span_crc_base..],
        )?;
        write_paged_records(
            HistoryTextSection::Sensitive,
            SENSITIVE_SHARED_SPAN_BYTES,
            staging.sensitive_shared_count,
            &staging.sens_shared_raw,
            &mut out,
            text_work,
        )?;
        let shared_crc_base = out.len()
            - paged_table_len(staging.sensitive_shared_count, SENSITIVE_SHARED_SPAN_BYTES)?;
        retag_paged_records(
            SENSITIVE_SHARED_SPAN_TAG,
            SENSITIVE_SHARED_SPAN_BYTES,
            staging.sensitive_shared_count,
            &mut out[shared_crc_base..],
        )?;
        write_paged_records(
            HistoryTextSection::Sensitive,
            SENSITIVE_OCC_BYTES,
            staging.sensitive_occ_count,
            &staging.sens_occs_raw,
            &mut out,
            text_work,
        )?;
    }
    debug_assert_eq!(out.len(), total_len);
    Ok(EncodedHistoryText { bytes: out })
}

/// Recomputes per-page CRC32C trailers over `buf` using explicit `tag`.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] if the page count overflows `u32`.
fn retag_paged_records(
    tag: u8,
    rec_bytes: usize,
    count: usize,
    buf: &mut [u8],
) -> Result<(), SearchError> {
    if count == 0 {
        return Ok(());
    }
    let pages = count.div_ceil(super::postings::PAGE_RECORDS);
    let mut cursor = 0_usize;
    for page_idx in 0..pages {
        let rec_lo = page_idx * super::postings::PAGE_RECORDS;
        let rec_hi = (rec_lo + super::postings::PAGE_RECORDS).min(count);
        let payload_len = (rec_hi - rec_lo) * rec_bytes;
        let page_u32 =
            u32::try_from(page_idx).map_err(|_| invalid_search("page index overflow"))?;
        let crc = super::postings::page_crc32c(tag, page_u32, &buf[cursor..cursor + payload_len]);
        buf[cursor + payload_len..cursor + payload_len + PAGE_CRC_BYTES]
            .copy_from_slice(&crc.to_le_bytes());
        cursor += payload_len + PAGE_CRC_BYTES;
    }
    Ok(())
}
