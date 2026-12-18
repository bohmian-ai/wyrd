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
use super::binding::LogicalField;
use super::format::{ENDPOINT_RECORD_BYTES, NODE_RECORD_BYTES, RegionSection, ReopenedRegion};
use super::plan::Kind;
use super::postings::{
    CANONICAL_OCC_BYTES, EncodedHistoryText, FIXED_HEADER_BYTES, HISTORY_INDEX_EDITION,
    HISTORY_INDEX_MAGIC, HistoryTextSection, MAX_ANALYZER_REVISION_BYTES, NO_ROLE,
    NODE_INTERVAL_BYTES, ORDERED_ENDPOINT_BYTES, PAGE_CRC_BYTES, REGION_DIR_BYTES, ROLE_DIR_BYTES,
    SECTION_COUNT, SLOT_OCC_BYTES, SLOT_OCC_SPAN_BYTES, binding_tag, paged_bytes_len,
    paged_table_len, write_paged_bytes, write_paged_records,
};
use super::region::NONE;
use super::search::{
    CandidateError, DistinctTexts, PartKind, SlotTable, bytes_hash, invalid_search,
};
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

/// Converts internal `Kind` to searchable [`PartKind`], returning `None` for `Kind::Other`.
const fn searchable_kind(kind: Kind) -> Option<PartKind> {
    match kind {
        Kind::Text => Some(PartKind::Text),
        Kind::ToolResponse => Some(PartKind::ToolResponse),
        Kind::Other => None,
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
            local.hashes[id as usize] == hash
                && &self.bytes_raw[entry.0..entry.0 + entry.1] == role.as_bytes()
        }) {
            return Ok(id);
        }
        let id = to_u32(local.spans.len(), "region role count")?;
        let off = to_u32(self.bytes_raw.len(), "role byte offset")?;
        let len = to_u32(role.len(), "role byte length")?;
        local
            .table
            .ensure(local.spans.len(), |idx| local.hashes[idx as usize], work)?;
        self.bytes_raw.extend_from_slice(role.as_bytes(), work)?;
        self.dir_raw.extend_from_slice(&off.to_le_bytes(), work)?;
        self.dir_raw.extend_from_slice(&len.to_le_bytes(), work)?;
        local.spans.push((off as usize, len as usize), work)?;
        local.hashes.push(hash, work)?;
        local.table.insert(hash, id);
        self.total_roles += 1;
        Ok(id)
    }
}

/// Per-region exact-byte role lookup state in [`Charged`] scratch.
struct RegionRoles {
    /// Byte `(off, len)` in `RoleWriter::bytes_raw` indexed by region-local role id.
    spans: Charged<(usize, usize)>,
    /// Byte hashes parallel to `spans`.
    hashes: Charged<u64>,
    /// Open-addressing lookup table over `0..spans.len()`.
    table: SlotTable,
}

impl RegionRoles {
    /// Creates an empty per-region role table.
    fn new(work: &TextWork) -> Self {
        Self {
            spans: Charged::new(work, ChargeKind::Scratch),
            hashes: Charged::new(work, ChargeKind::Scratch),
            table: SlotTable::new(work),
        }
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
}

impl Staging {
    /// Initializes empty staging buffers charged to `work`.
    fn new(work: &TextWork) -> Self {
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
            region_count: 0,
            node_count: 0,
            endpoint_count: 0,
            slot_count: 0,
            occ_count: 0,
            canonical_slot_count: 0,
            canonical_occ_count: 0,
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
    /// Encodes all distinct eligible texts and compact prefix-tree reverse mappings across
    /// `history`'s sealed regions (and any canonical fallback rows) into a self-contained `WYHX`
    /// archive.
    ///
    /// Every distinct eligible decoded UTF-8 string is indexed at most once per region via
    /// [`EncodedTextIndex::encode_strs`], and shared prefix nodes / retries are visited at most
    /// once per field rather than re-walked per row.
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

        let mut staging = Staging::new(text_work);
        for reg_idx in 0..history.region_count() {
            let Some(region) = history.region(reg_idx) else {
                break;
            };
            encode_sealed_region(
                region,
                inner_field_id,
                &mut staging,
                history_work,
                text_work,
            )?;
        }
        if history.canonical_count() > 0 {
            encode_canonical_rows(
                history,
                inner_field_id,
                &mut staging,
                history_work,
                text_work,
            )?;
        }

        assemble_wyhx(history, staging, text_work).map_err(CandidateError::from)
    }

    /// Attempts [`Self::encode`] as optional index output: returns `Ok(None)` with all temporary
    /// and output reservations released when either memory budget refuses admission, while
    /// propagating corruption, input, profile, and cancellation/deadline failures.
    ///
    /// # Errors
    ///
    /// Propagates non-resource errors from [`Self::encode`].
    pub fn encode_optional(
        history: &ReopenedHistory<'_>,
        history_work: &mut HistoryWork,
        text_work: &mut TextWork,
    ) -> Result<Option<Self>, CandidateError> {
        match Self::encode(history, history_work, text_work) {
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
                if let Some(pkind) = searchable_kind(pinfo.kind) {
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
    staging: &mut Staging,
    history_work: &mut HistoryWork,
    text_work: &mut TextWork,
) -> Result<(), CandidateError> {
    let mut text_bytes: Charged<u8> = Charged::new(text_work, ChargeKind::Scratch);
    let mut text_spans: Charged<(usize, usize)> = Charged::new(text_work, ChargeKind::Scratch);
    let mut text_hashes: Charged<u64> = Charged::new(text_work, ChargeKind::Scratch);
    let mut text_table = SlotTable::new(text_work);
    let mut pending: Charged<PendingCanonical> = Charged::new(text_work, ChargeKind::Scratch);
    let (role_base, mut canon_roles) = staging.roles.begin_region(text_work)?;

    let mut inner_err: Option<CandidateError> = None;
    history
        .for_each_canonical_occurrence(
            history_work,
            |row, field, role, kind, message, part_ord, text_ord, txt| {
                let Some(pkind) = searchable_kind(kind) else {
                    return Ok(());
                };
                let res: Result<(), CandidateError> = (|| {
                    let hash = bytes_hash(txt.as_bytes());
                    let slot_id = if let Some(existing) = text_table.find(hash, |id| {
                        let span = text_spans[id as usize];
                        text_hashes[id as usize] == hash
                            && &text_bytes[span.0..span.1] == txt.as_bytes()
                    }) {
                        existing
                    } else {
                        let slot = to_u32(text_spans.len(), "canonical distinct text count")?;
                        text_table.ensure(
                            text_spans.len(),
                            |id| text_hashes[id as usize],
                            text_work,
                        )?;
                        let start = text_bytes.len();
                        text_bytes.extend_from_slice(txt.as_bytes(), text_work)?;
                        let end = text_bytes.len();
                        text_spans.push((start, end), text_work)?;
                        text_hashes.push(hash, text_work)?;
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
    for &(start, end) in text_spans.iter() {
        let s = std::str::from_utf8(&text_bytes[start..end])
            .map_err(|_| invalid_search("non-utf8 canonical text"))?;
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
    ];
    let header_len = FIXED_HEADER_BYTES + ANALYZER_PROFILE.len() + PAGE_CRC_BYTES;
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
    for &len in &section_lens {
        out.extend_from_slice(&(len as u64).to_le_bytes(), text_work)?;
    }
    debug_assert_eq!(out.len(), FIXED_HEADER_BYTES);
    out.extend_from_slice(ANALYZER_PROFILE.as_bytes(), text_work)?;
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
    debug_assert_eq!(out.len(), total_len);
    Ok(EncodedHistoryText { bytes: out })
}
