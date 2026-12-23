use std::collections::BTreeMap;
use std::sync::Arc;

use datafusion::error::DataFusionError;
use datafusion::execution::disk_manager::DiskManagerBuilder;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::VarBinViewArray;
use wyrd_runtime::resources::ByteLedger;

use super::ByteExtremaRegistry;
use crate::engine::owner::fold_one_round_with_recovery;
use crate::engine::region::{GroupKeyKind, OwnerPlan, RUN_DIR_OFF, ResultForm};
use crate::engine::spill::SpillStore;
use crate::engine::topk::unpack_u32_pair;
use crate::engine::{FoldDesc, RecordDesc, SlotKind, fold_record, set_record_valid};
use crate::fused::distinct_exec::plan::TextPart;
use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};

/// Builds a one-key `MIN` record holding `rep` for `desc`.
fn min_record(desc: &RecordDesc, rep: u64) -> Vec<u64> {
    let mut rec = vec![0u64; desc.words()];
    rec[0] = 7;
    rec[desc.slots[0].offset] = rep;
    rec[desc.sentinel] = 1;
    set_record_valid(desc, &mut rec, 0);
    rec
}

/// Neither losing candidates offered to an open carry nor beaten values folded
/// between records accumulate; after sealing, nothing is released.
#[test]
fn winner_replacement_stays_bounded_and_charged() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let reg = ByteExtremaRegistry::new(&pool);
    let rep = reg
        .offer_plain(None, b"mmm", true)
        .expect("initial winner")
        .expect("wins over NULL");
    let one_slot = reg.plain_reserved_bytes();
    for i in 0..500u32 {
        let loser = format!("zzz-{i:04}-{}", "x".repeat(256));
        let taken = reg.offer_plain(Some(rep), loser.as_bytes(), true);
        assert_eq!(taken.expect("discard loser"), None);
        assert_eq!(reg.plain_reserved_bytes(), one_slot);
    }
    let longer = format!("b0-{}", "y".repeat(120));
    let taken = reg.offer_plain(Some(rep), longer.as_bytes(), true);
    assert_eq!(taken.expect("new winner"), Some(rep));
    assert_eq!(reg.plain_reserved_bytes(), one_slot - 3 + longer.len());

    let desc = RecordDesc::try_new(1, 1, &[SlotKind::MinBytes], None, true)
        .expect("desc")
        .with_byte_extrema(Arc::clone(&reg));
    let mut dst = min_record(&desc, rep);
    let mut settled = None;
    for i in 0..500u32 {
        // Alternate beaten incoming values with incoming winners.
        let text = if i % 2 == 0 {
            format!("z{i:0127}")
        } else {
            format!("a{:0127}", 1_000 - i)
        };
        let src = reg
            .offer_plain(None, text.as_bytes(), true)
            .expect("intern")
            .expect("wins over NULL");
        fold_record(&desc, &mut dst, &min_record(&desc, src)).expect("fold");
        if i >= 1 {
            assert_eq!(
                *settled.get_or_insert(reg.plain_reserved_bytes()),
                reg.plain_reserved_bytes(),
                "beaten value retained at fold {i}"
            );
        }
    }
    let winner = |rep| {
        reg.with_resolved_bytes(rep, <[u8]>::to_vec)
            .expect("resolve")
    };
    assert_eq!(
        winner(dst[desc.slots[0].offset]),
        format!("a{:0127}", 501).into_bytes()
    );

    reg.seal();
    let late = reg
        .offer_plain(None, b"zz-late", true)
        .expect("intern")
        .expect("wins over NULL");
    fold_record(&desc, &mut dst, &min_record(&desc, late)).expect("fold");
    assert_eq!(
        winner(late),
        b"zz-late",
        "a sealed registry keeps beaten values"
    );

    drop((desc, reg));
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn disk_refill_retains_cross_dictionary_winner() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let reg = ByteExtremaRegistry::new(&pool);

    // Dictionary A assigns code 0 -> "zeta", code 1 -> "beta"
    // Dictionary B assigns code 0 -> "alpha", code 1 -> "omega"
    let p_a = reg
        .register_part(TextPart::DirectVarBinView(VarBinViewArray::from_iter_str(
            ["zeta", "beta"],
        )))
        .expect("part A");
    let p_b = reg
        .register_part(TextPart::DirectVarBinView(VarBinViewArray::from_iter_str(
            ["alpha", "omega"],
        )))
        .expect("part B");

    let desc = RecordDesc::try_new(1, 1, &[SlotKind::MinBytes, SlotKind::MaxBytes], None, true)
        .expect("desc")
        .with_byte_extrema(Arc::clone(&reg));
    let rw = desc.words();
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: GroupKeyKind::SignedInt,
        groups: 16,
        rows: None,
        pbits: 2,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let ledger = ByteLedger::new(4 << 20);
    let (factory, _lazy) =
        crate::resources::spill::charged_spill_factory(dir.path(), 4 << 20, &ledger)
            .expect("spill factory");
    let dm = Arc::new(
        DiskManagerBuilder::default()
            .with_temp_file_factory(factory)
            .build()
            .expect("dm"),
    );

    let mut spill = SpillStore::new(&dm, 4, rw, &pool).expect("spill store");
    // Record 1: key=42, min="beta" (p_a, 1), max="zeta" (p_a, 0)
    let mut rec1 = vec![0u64; rw];
    rec1[0] = 42;
    rec1[desc.slots[0].offset] = ByteExtremaRegistry::pack_dict_rep(p_a, 1);
    rec1[desc.slots[1].offset] = ByteExtremaRegistry::pack_dict_rep(p_a, 0);
    rec1[desc.sentinel] = 1;
    set_record_valid(&desc, &mut rec1, 0);
    set_record_valid(&desc, &mut rec1, 1);
    spill.write_block(0, &rec1, None).expect("write rec1");

    // Record 2: key=42, min="alpha" (p_b, 0), max="omega" (p_b, 1)
    let mut rec2 = vec![0u64; rw];
    rec2[0] = 42;
    rec2[desc.slots[0].offset] = ByteExtremaRegistry::pack_dict_rep(p_b, 0);
    rec2[desc.slots[1].offset] = ByteExtremaRegistry::pack_dict_rep(p_b, 1);
    rec2[desc.sentinel] = 1;
    set_record_valid(&desc, &mut rec2, 0);
    set_record_valid(&desc, &mut rec2, 1);
    spill.write_block(0, &rec2, None).expect("write rec2");

    let sealed = spill.seal(None).expect("seal");
    assert_eq!(sealed.frames_written(), 2);

    let mut got: BTreeMap<u64, (String, String)> = BTreeMap::new();
    fold_one_round_with_recovery(
        "byte_extrema_spill_refill",
        &plan,
        sealed.as_ref(),
        &[0],
        &pool,
        &CancellationToken::new(),
        |out| {
            let words = out.words();
            let (_, nruns) = unpack_u32_pair(words[1]);
            for r in 0..nruns as usize {
                let (off_b, cnt) = unpack_u32_pair(words[RUN_DIR_OFF / 8 + r]);
                let base = off_b as usize / 8;
                for j in 0..cnt as usize {
                    let rec = &words[base + j * rw..base + (j + 1) * rw];
                    let min_s = reg.with_resolved_bytes(rec[desc.slots[0].offset], |bs| {
                        String::from_utf8(bs.to_vec()).expect("utf8")
                    })?;
                    let max_s = reg.with_resolved_bytes(rec[desc.slots[1].offset], |bs| {
                        String::from_utf8(bs.to_vec()).expect("utf8")
                    })?;
                    got.insert(rec[0], (min_s, max_s));
                }
            }
            Ok(())
        },
    )
    .expect("fold");

    // Cross-dictionary lexical winners: MIN="alpha", MAX="zeta".
    assert_eq!(got.get(&42), Some(&("alpha".to_owned(), "zeta".to_owned())));
    assert!(sealed.frames_read() >= 2);
    drop(sealed);
    drop(desc);
    drop(plan);
    drop(reg);
    assert_eq!(ledger.used(), 0);
    assert_eq!(pool.reserved(), 0);
}

/// A refused replacement leaves the prior winner and its exact charge intact.
#[test]
fn winner_growth_refusal_preserves_valid_state_and_settles() {
    // Admits the 40-byte winner and its slot, but not an 80-byte overlap.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(140));
    let reg = ByteExtremaRegistry::new(&pool);
    let initial = "b".repeat(40);
    let rep = reg
        .offer_plain(None, initial.as_bytes(), true)
        .expect("initial")
        .expect("wins over NULL");
    let charged = pool.reserved();

    let err = reg
        .offer_plain(Some(rep), "a".repeat(80).as_bytes(), true)
        .expect_err("overlap growth must refuse");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    let kept = reg
        .with_resolved_bytes(rep, <[u8]>::to_vec)
        .expect("resolve");
    assert_eq!(kept, initial.into_bytes());
    assert_eq!(pool.reserved(), charged);

    drop(reg);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a retained flat dictionary over `values`, flagged sorted exactly
/// when its entries strictly ascend, as the storage decoder flags it.
fn flat_part(values: &[&str]) -> TextPart {
    let (mut bytes, mut offsets) = (Vec::new(), vec![0_u32]);
    for value in values {
        bytes.extend_from_slice(value.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("u32 offset"));
    }
    TextPart::FlatDict(RetainedFlatDict::Uncached(Arc::new(
        UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: vortex::buffer::Buffer::<u32>::from(offsets),
                bytes,
                is_sorted: values.is_sorted_by(|a, b| a < b),
                empty_code: None,
                is_binary: false,
            },
            reservation: None,
        },
    )))
}

/// Builds a decoded view dictionary over `values`.
fn view_part(values: &[&str]) -> TextPart {
    TextPart::DirectVarBinView(VarBinViewArray::from_iter_str(values.iter().copied()))
}

/// Encodes `values` as a real front-coded dictionary and resolves the compact
/// entry a scan would retain, with the order proof its decoder recorded.
fn front_coded_part(values: &[&str], name: &str, pool: &Arc<dyn MemoryPool>) -> TextPart {
    let entries: Vec<Option<&str>> = values.iter().copied().map(Some).collect();
    let (session, raws) =
        crate::vortex_scan::deferred_front_coded_fixture(&[(&entries, name)], pool)
            .expect("front-coded fixture");
    let entry = crate::vortex_scan::try_resolve_front_coded_fingerprints(
        &raws[0],
        &mut session.create_execution_ctx(),
    )
    .expect("resolve entry")
    .expect("front-coded entry");
    TextPart::FrontCoded(entry)
}

/// One group's open record with a `MIN` slot `0` and a `MAX` slot `1`, folded
/// through the same record fold every worker and owner uses.
struct Group {
    /// Record layout bound to the registry under test.
    desc: RecordDesc,
    /// Open record words.
    rec: Vec<u64>,
}

impl Group {
    /// Slot index of the group's `MIN`.
    const MIN: usize = 0;
    /// Slot index of the group's `MAX`.
    const MAX: usize = 1;

    /// Builds a record whose slots `kinds` all hold `rep`.
    fn row(desc: &RecordDesc, rep: u64) -> Vec<u64> {
        let mut rec = min_record(desc, rep);
        for slot in 0..desc.riding_slots() {
            rec[desc.slots[slot].offset] = rep;
            set_record_valid(desc, &mut rec, slot);
        }
        rec
    }

    /// Opens a group over `kinds` whose first row is `rep`.
    fn open(reg: &Arc<ByteExtremaRegistry>, kinds: &[SlotKind], rep: u64) -> Self {
        let desc = RecordDesc::try_new(1, 1, kinds, None, true)
            .expect("desc")
            .with_byte_extrema(Arc::clone(reg));
        let rec = Self::row(&desc, rep);
        Self { desc, rec }
    }

    /// Folds one row holding `rep` in every slot.
    ///
    /// # Errors
    ///
    /// Propagates the record fold's error.
    fn fold(&mut self, rep: u64) -> Result<(), DataFusionError> {
        fold_record(&self.desc, &mut self.rec, &Self::row(&self.desc, rep))
    }

    /// Returns the current winner of `slot`.
    fn winner(&self, slot: usize) -> String {
        let reg = self.desc.byte_extrema.as_ref().expect("registry");
        let bytes = reg
            .with_resolved_bytes(self.rec[self.desc.slots[slot].offset], <[u8]>::to_vec)
            .expect("resolve");
        String::from_utf8(bytes).expect("utf8")
    }
}

/// Both slot kinds, in [`Group::MIN`], [`Group::MAX`] order.
const MIN_MAX: [SlotKind; 2] = [SlotKind::MinBytes, SlotKind::MaxBytes];

/// Rows of one proven byte-ordered dictionary fold on codes alone, whichever
/// retained form the dictionary has.
#[test]
fn ordered_dictionary_folds_without_reading_entries() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let owned: Vec<String> = (0..96).map(|i| format!("https://host-{i:03}/p")).collect();
    let values: Vec<&str> = owned.iter().map(String::as_str).collect();
    let parts = [
        ("flat", flat_part(&values)),
        ("view", view_part(&values)),
        (
            "front-coded",
            front_coded_part(&values, "ordered.vortex", &pool),
        ),
    ];
    for (label, part) in parts {
        let reg = ByteExtremaRegistry::new(&pool);
        let id = reg.register_part(part).expect("part");
        let rep = |code| ByteExtremaRegistry::pack_dict_rep(id, code);
        let mut group = Group::open(&reg, &MIN_MAX, rep(48));
        for row in 0..2_000_u32 {
            group.fold(rep((row * 37) % 96)).expect("fold");
        }
        assert_eq!(reg.dict_reads().value(), 0, "{label}");
        assert_eq!(reg.plain_reserved_bytes(), 0, "{label}");
        assert_eq!(group.winner(Group::MIN), values[0], "{label}");
        assert_eq!(group.winner(Group::MAX), values[95], "{label}");
    }
    assert_eq!(pool.reserved(), 0);
}

/// Across dictionaries each candidate is read once and the winner once in
/// total, whether the first value keeps winning or every value replaces it.
#[test]
fn cross_dictionary_winner_is_read_once() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    for (kind, want) in [(SlotKind::MinBytes, "m0"), (SlotKind::MaxBytes, "m7")] {
        let reg = ByteExtremaRegistry::new(&pool);
        let reps: Vec<u64> = (0..8)
            .map(|i| {
                let id = reg
                    .register_part(flat_part(&[&format!("m{i}")]))
                    .expect("part");
                ByteExtremaRegistry::pack_dict_rep(id, 0)
            })
            .collect();
        let mut group = Group::open(&reg, &[kind], reps[0]);
        for &rep in &reps[1..] {
            group.fold(rep).expect("fold");
        }
        assert_eq!(reg.dict_reads().value(), 8, "{kind:?}");
        assert_eq!(group.winner(0), want);
        assert_eq!(
            reg.dict_reads().value(),
            8,
            "{kind:?}: a held winner is not re-read"
        );
    }
}

/// After one row of an ordered dictionary loses to another dictionary's
/// winner, no row at or beyond that loser is read; better rows still are, and
/// the knowledge follows the dictionary being folded and any new winner.
#[test]
fn losers_of_the_current_dictionary_are_rejected_on_codes() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    for is_min in [true, false] {
        let reg = ByteExtremaRegistry::new(&pool);
        // Mirrors codes and the leading byte so MAX sees the same sequence.
        let register = |values: Vec<String>| {
            let mut values: Vec<&str> = values.iter().map(String::as_str).collect();
            values.sort_unstable();
            reg.register_part(flat_part(&values)).expect("part")
        };
        let lead = |min: char, max: char| if is_min { min } else { max };
        let other = register(vec!["m".to_owned()]);
        let far = register(
            (0..100)
                .map(|i| format!("{}{i:02}", lead('z', 'a')))
                .collect(),
        );
        let mixed = register(vec![
            format!("{}1", lead('a', 'z')),
            format!("{}0", lead('b', 'y')),
            format!("{}0", lead('y', 'b')),
        ]);
        let at = |id, len: u32, rank: u32| {
            let code = if is_min { rank } else { len - 1 - rank };
            ByteExtremaRegistry::pack_dict_rep(id, code)
        };
        let kind = if is_min {
            SlotKind::MinBytes
        } else {
            SlotKind::MaxBytes
        };
        let mut group = Group::open(&reg, &[kind], at(other, 1, 0));
        let mut fold = |rep, reads: usize, what: &str| {
            group.fold(rep).expect("fold");
            assert_eq!(reg.dict_reads().value(), reads, "{what} (min={is_min})");
        };
        fold(at(far, 100, 10), 2, "first cross-dictionary loss");
        for rank in 10..100 {
            fold(at(far, 100, rank), 2, "no better than the loser");
        }
        fold(at(far, 100, 9), 3, "better than the loser, still loses");
        for rank in 9..100 {
            fold(at(far, 100, rank), 3, "no better than the new loser");
        }
        fold(at(mixed, 3, 2), 4, "another dictionary replaces the loser");
        fold(
            at(far, 100, 50),
            5,
            "forgotten dictionary is compared again",
        );
        fold(at(mixed, 3, 1), 6, "a better row must win, not be rejected");
        fold(at(mixed, 3, 2), 6, "same dictionary as the held winner");
        fold(at(mixed, 3, 0), 6, "same dictionary wins on codes");
        fold(at(mixed, 3, 1), 6, "beaten winner");
        assert_eq!(group.winner(0), format!("{}", lead('a', 'z')) + "1");
    }
}

/// A dictionary whose order is not proven, because it is unsorted or holds a
/// NULL entry, compares bytes, and still never reads for an equal entry.
#[test]
fn unproven_order_compares_bytes() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let unsorted = ["d", "a", "c", "b", ""];
    let parts = [flat_part(&unsorted), view_part(&unsorted)];
    for part in parts {
        let reg = ByteExtremaRegistry::new(&pool);
        let id = reg.register_part(part).expect("part");
        let rep = |code| ByteExtremaRegistry::pack_dict_rep(id, code);
        let mut group = Group::open(&reg, &[SlotKind::MinBytes], rep(0));
        for (code, reads, winner) in [
            (0, 0, "d"),
            (1, 2, "a"),
            (1, 2, "a"),
            (2, 3, "a"),
            (2, 3, "a"),
            (3, 4, "a"),
            (4, 5, ""),
            (0, 6, ""),
        ] {
            let seen = reg.dict_reads().value();
            group.fold(rep(code)).expect("fold");
            assert_eq!(reg.dict_reads().value(), reads, "code {code} after {seen}");
            if code != 0 {
                assert_eq!(group.winner(0), winner);
            }
        }
    }

    let reg = ByteExtremaRegistry::new(&pool);
    let nullable = VarBinViewArray::from_iter_nullable_str([Some("a"), None, Some("b")]);
    let id = reg
        .register_part(TextPart::DirectVarBinView(nullable))
        .expect("part");
    let rep = |code| ByteExtremaRegistry::pack_dict_rep(id, code);
    let mut group = Group::open(&reg, &MIN_MAX, rep(0));
    group.fold(rep(2)).expect("fold");
    assert_eq!(
        (group.winner(0), group.winner(1)),
        ("a".to_owned(), "b".to_owned())
    );
    assert_eq!(reg.dict_reads().value(), 4, "two slots, two entries each");
}

/// Mixed dictionary forms, orders, and workers agree with a byte-wise oracle
/// for `MIN` and `MAX` after per-worker partial folds and a final merge.
#[test]
fn mixed_dictionaries_and_workers_match_a_byte_oracle() {
    const GROUPS: usize = 24;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let reg = ByteExtremaRegistry::new(&pool);
    let next = |state: &mut u64| {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(*state >> 40).expect("24 bits")
    };
    let partials: Vec<Vec<(Group, Vec<String>)>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4_u64)
            .map(|worker| {
                let (reg, pool, next) = (&reg, &pool, &next);
                scope.spawn(move || {
                    let mut seed = worker + 1;
                    let mut groups: Vec<Option<(Group, Vec<String>)>> = Vec::new();
                    groups.resize_with(GROUPS, || None);
                    for part in 0..12 {
                        let mut dict: Vec<String> = (0..=next(&mut seed) % 40)
                            .map(|_| {
                                let len = next(&mut seed) % 7;
                                (0..len)
                                    .map(|_| ["a", "b", "é", "zz"][next(&mut seed) % 4])
                                    .collect()
                            })
                            .collect();
                        dict.sort_unstable();
                        dict.dedup();
                        if part % 3 == 2 {
                            dict.reverse();
                        }
                        let views: Vec<&str> = dict.iter().map(String::as_str).collect();
                        let text = match part % 4 {
                            0 => flat_part(&views),
                            1 => front_coded_part(&views, &format!("mix-{worker}-{part}"), pool),
                            _ => view_part(&views),
                        };
                        let id = reg.register_part(text).expect("part");
                        for _ in 0..400 {
                            let code = next(&mut seed) % dict.len();
                            let rep = ByteExtremaRegistry::pack_dict_rep(
                                id,
                                u32::try_from(code).expect("u32"),
                            );
                            match &mut groups[next(&mut seed) % GROUPS] {
                                Some((group, seen)) => {
                                    group.fold(rep).expect("fold");
                                    seen.push(dict[code].clone());
                                }
                                open @ None => {
                                    let group = Group::open(reg, &MIN_MAX, rep);
                                    *open = Some((group, vec![dict[code].clone()]));
                                }
                            }
                        }
                    }
                    groups
                        .into_iter()
                        .map(|g| g.expect("every group has rows"))
                        .collect()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().expect("worker"))
            .collect()
    });
    for sealed in [false, true] {
        // Ingest owns each record once; sealed records are merged twice.
        if sealed {
            reg.seal();
        }
        for g in (0..GROUPS).filter(|g| (g % 2 == 0) != sealed) {
            for _ in 0..=usize::from(sealed) {
                let mut merged = Group {
                    desc: partials[0][g].0.desc.clone(),
                    rec: partials[0][g].0.rec.clone(),
                };
                for worker in &partials[1..] {
                    fold_record(&merged.desc, &mut merged.rec, &worker[g].0.rec).expect("merge");
                }
                let values = || partials.iter().flat_map(|worker| &worker[g].1);
                assert_eq!(
                    Some(&merged.winner(Group::MIN)),
                    values().min(),
                    "group {g}"
                );
                assert_eq!(
                    Some(&merged.winner(Group::MAX)),
                    values().max(),
                    "group {g}"
                );
            }
        }
    }
    drop((partials, reg));
    assert_eq!(pool.reserved(), 0);
}

/// A held winner is overwritten in place while the new value fits and grows
/// with slack otherwise, so its charge never exceeds twice the largest value.
#[test]
fn held_winner_reuses_capacity_and_releases_everything() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let reg = ByteExtremaRegistry::new(&pool);
    let value = |rank: u8, len: usize| char::from(b'z' - rank).to_string().repeat(len);
    let register = |text: &str| {
        let id = reg.register_part(flat_part(&[text])).expect("part");
        ByteExtremaRegistry::pack_dict_rep(id, 0)
    };
    let mut group = Group::open(&reg, &[SlotKind::MinBytes], register(&value(0, 100)));
    assert_eq!(
        reg.plain_reserved_bytes(),
        0,
        "a lone winner stays in its dictionary"
    );
    let mut overhead = None;
    for (rank, (len, capacity)) in (1_u8..).zip([
        (40, 100),
        (90, 100),
        (101, 200),
        (150, 200),
        (202, 400),
        (203, 400),
    ]) {
        group.fold(register(&value(rank, len))).expect("fold");
        let held = reg.plain_reserved_bytes();
        let overhead = *overhead.get_or_insert(held.saturating_sub(100));
        assert_eq!(held, overhead + capacity, "length {len}");
        assert_eq!(group.winner(0), value(rank, len));
    }
    // Losing values retain nothing.
    let held = reg.plain_reserved_bytes();
    for _ in 0..50 {
        group.fold(register(&value(0, 900))).expect("fold");
        assert_eq!(reg.plain_reserved_bytes(), held);
    }
    drop((group, reg));
    assert_eq!(pool.reserved(), 0);
}

/// Refusing the bytes of a first held winner or of its replacement reports
/// exhaustion, keeps the winner readable, and lets a later fold succeed.
#[test]
fn refused_dictionary_winner_keeps_the_previous_winner() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let reg = ByteExtremaRegistry::new(&pool);
    let better = "a".repeat(5_000);
    let first = reg.register_part(flat_part(&["mmmmmmmmmm"])).expect("part");
    let second = reg.register_part(flat_part(&[&better])).expect("part");
    let (first, second) = (
        ByteExtremaRegistry::pack_dict_rep(first, 0),
        ByteExtremaRegistry::pack_dict_rep(second, 0),
    );
    let mut group = Group::open(&reg, &[SlotKind::MinBytes], first);
    for headroom in [0, 1_000] {
        let ballast = MemoryConsumer::new("ballast").register(&pool);
        ballast
            .try_grow((1 << 20) - pool.reserved() - headroom)
            .expect("ballast");
        let err = group.fold(second).expect_err("refused");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "{err}"
        );
        assert_eq!(group.winner(0), "mmmmmmmmmm", "headroom {headroom}");
        drop(ballast);
    }
    group.fold(second).expect("fold");
    assert_eq!(group.winner(0), better);
    drop((group, reg));
    assert_eq!(pool.reserved(), 0);
}

/// Once sealed, a merge that cannot hold a dictionary winner's bytes keeps the
/// dictionary representative instead of failing recovery.
#[test]
fn sealed_merge_under_pressure_keeps_dictionary_representatives() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let reg = ByteExtremaRegistry::new(&pool);
    let reps: Vec<u64> = ["mm", "aa", "zz"]
        .iter()
        .map(|text| {
            let id = reg.register_part(flat_part(&[text])).expect("part");
            ByteExtremaRegistry::pack_dict_rep(id, 0)
        })
        .collect();
    reg.seal();
    let ballast = MemoryConsumer::new("ballast").register(&pool);
    ballast
        .try_grow((1 << 20) - pool.reserved())
        .expect("ballast");
    let mut group = Group::open(&reg, &MIN_MAX, reps[0]);
    group.fold(reps[1]).expect("fold");
    group.fold(reps[2]).expect("fold");
    assert_eq!(
        (group.winner(0), group.winner(1)),
        ("aa".to_owned(), "zz".to_owned())
    );
}

/// Registering one live dictionary again returns its existing id, so spans of
/// the same dictionary keep comparing by code; distinct dictionaries do not
/// share an id even when their entries are equal.
#[test]
fn one_dictionary_registers_once() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let reg = ByteExtremaRegistry::new(&pool);
    for part in [
        flat_part(&["a", "b"]),
        view_part(&["a", "b"]),
        front_coded_part(&["a", "b"], "once.vortex", &pool),
    ] {
        let id = reg.register_part(part.clone()).expect("part");
        assert_eq!(reg.register_part(part).expect("again"), id);
        assert_ne!(
            reg.register_part(flat_part(&["a", "b"])).expect("other"),
            id
        );
    }
}

/// Injecting an allocator refusal on the second vector inside
/// `HeldShard::grow_slots_with` rolls back the reservation charge and leaves
/// existing slot storage, capacities, and values untouched.
#[test]
fn grow_slots_rolls_back_transactional_failure_on_second_allocation() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let reg = ByteExtremaRegistry::new(&pool);
    let rep = reg
        .offer_plain(None, b"alpha", true)
        .expect("initial store")
        .expect("winner");
    let (shard_idx, _) = super::held_at(rep);
    let mut shard = reg.shard(shard_idx);
    let cap_before = (shard.values.capacity(), shard.free.capacity());
    let reserved_before = shard.reservation.reserved();
    let pool_before = pool.reserved();

    let err = shard
        .grow_slots_with(Vec::try_reserve_exact, |v, _| {
            v.try_reserve_exact(usize::MAX)
        })
        .expect_err("second allocation refusal must fail");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "{err}"
    );
    assert_eq!((shard.values.capacity(), shard.free.capacity()), cap_before);
    assert_eq!(shard.reservation.reserved(), reserved_before);
    assert_eq!(pool.reserved(), pool_before);
    assert_eq!(shard.values[0].as_slice(), b"alpha");
    drop(shard);
    drop(reg);
    assert_eq!(pool.reserved(), 0);
}

/// Comparing competing long values across distinct dictionaries after `seal()`
/// under zero remaining pool headroom succeeds without allocating a copy or
/// touching the pool.
#[test]
fn sealed_compare_reps_under_exhausted_pool_succeeds_without_holding() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let reg = ByteExtremaRegistry::new(&pool);
    let left_val = format!("a-{}", "x".repeat(8192));
    let right_val = format!("b-{}", "y".repeat(8192));
    let p_a = reg.register_part(flat_part(&[&left_val])).expect("part A");
    let p_b = reg.register_part(flat_part(&[&right_val])).expect("part B");
    let rep_a = ByteExtremaRegistry::pack_dict_rep(p_a, 0);
    let rep_b = ByteExtremaRegistry::pack_dict_rep(p_b, 0);
    let held_a = reg
        .offer_plain(None, left_val.as_bytes(), true)
        .expect("hold")
        .expect("winner");
    reg.seal();

    let ballast = MemoryConsumer::new("exhaust").register(&pool);
    ballast
        .try_grow((1 << 20) - pool.reserved())
        .expect("fill pool");
    assert_eq!(
        reg.compare_reps(rep_a, rep_b).expect("dict vs dict"),
        std::cmp::Ordering::Less
    );
    assert_eq!(
        reg.compare_reps(held_a, rep_b).expect("held vs dict"),
        std::cmp::Ordering::Less
    );
    assert_eq!(
        reg.compare_reps(rep_b, held_a).expect("dict vs held"),
        std::cmp::Ordering::Greater
    );
    drop(ballast);
    drop(reg);
    assert_eq!(pool.reserved(), 0);
}
