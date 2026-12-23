//! Tests for owner output reconstruction and its memory admission in
//! [`super`].

use std::fmt::{self, Display, Formatter};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::datatypes::{Field, Schema};
use datafusion::datasource::physical_plan::FileScanConfigBuilder;
use datafusion::execution::memory_pool::{
    GreedyMemoryPool, MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion_datasource::TableSchema;
use datafusion_datasource::file::FileSource;
use vortex::array::arrays::VarBinViewArray;
use vortex_datafusion::VortexSource;

use vortex::array::VortexSessionExecute as _;

use super::*;
use crate::aggregate_exec::key_layout::StrKeySchema;
use crate::engine::byte_extrema::ByteExtremaRegistry;
use crate::engine::key::{CodeRepresentative, write_str_image};
use crate::engine::owner::InMemoryPartitionInput;
use crate::engine::{open_record_keys, set_record_valid};
use crate::fused::dictionary::countwalk::DictValuesSlice;
use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;

/// Greedy pool that remembers the most bytes it ever held reserved.
#[derive(Debug)]
struct PeakMemoryPool {
    inner: GreedyMemoryPool,
    peak: AtomicUsize,
}

impl Display for PeakMemoryPool {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PeakMemoryPool(peak={})",
            self.peak.load(AtomicOrdering::Relaxed)
        )
    }
}

impl PeakMemoryPool {
    fn new(limit: usize) -> Self {
        Self {
            inner: GreedyMemoryPool::new(limit),
            peak: AtomicUsize::new(0),
        }
    }

    fn update_peak(&self) {
        self.peak
            .fetch_max(self.inner.reserved(), AtomicOrdering::AcqRel);
    }
}

impl MemoryPool for PeakMemoryPool {
    fn name(&self) -> &'static str {
        "PeakMemoryPool"
    }
    fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.register(consumer);
    }
    fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.unregister(consumer);
    }
    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        self.update_peak();
    }
    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
    }
    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        self.inner.try_grow(reservation, additional)?;
        self.update_peak();
        Ok(())
    }
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
    fn memory_limit(&self) -> MemoryLimit {
        self.inner.memory_limit()
    }
}

fn build_multibatch_varlen_owned_output(
    num_groups: usize,
) -> (
    VortexAggregateSpec,
    EngineAggPlan,
    OwnedOutput,
    Vec<Vec<TextPart>>,
) {
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, false),
        Field::new("c", DataType::Int64, false),
    ]));
    let aggs = vec![AggKind::CountStar];
    let source = Arc::new(VortexSource::new(
        TableSchema::from(Arc::clone(&out_schema)),
        vortex::session::VortexSession::empty(),
    ));
    let source_dyn: Arc<dyn FileSource> = Arc::clone(&source) as Arc<dyn FileSource>;
    let spec = VortexAggregateSpec {
        file_scan_config: FileScanConfigBuilder::new(
            ObjectStoreUrl::local_filesystem(),
            source_dyn,
        )
        .build(),
        vortex_source: source,
        needed_scan_cols: vec![0],
        computed_cols: Vec::new(),
        layout: KeyLayout::SingleString(StrKeySchema {
            proj_col: 0,
            data_type: DataType::Utf8,
            nullable: false,
        }),
        aggs,
        output_mode: AggregateOutputMode::Final,
        having: Vec::new(),
        top_k: None,
        output_partitions: 1,
        output_schema: out_schema,
    };
    let plan = EngineAggPlan::try_compile(&spec).expect("compile plan");
    let strings: Vec<String> = (0..num_groups)
        .map(|i| format!("varlen-multibatch-group-key-{i:08}-payload"))
        .collect();
    let part = TextPart::DirectVarBinView(VarBinViewArray::from_iter_str(
        strings.iter().map(String::as_str),
    ));
    let rw = plan.record.words();
    let mut input = InMemoryPartitionInput::new(rw);
    let mut block = vec![0_u64; num_groups * rw];
    let cnt_slot = plan.agg_slot_indices[0];
    let cnt_off = plan.record.slots[cnt_slot].offset;
    let rep_slot = plan.str_rep_slot_idx.expect("rep slot");
    let rep_off = plan.record.slots[rep_slot].offset;
    let mut key_words = [0_u64; 3];
    for (i, s) in strings.iter().enumerate() {
        let fp = plan.fp_keys.fingerprint(s.as_bytes());
        write_str_image(fp, false, false, &mut key_words).expect("str image");
        let rec = &mut block[i * rw..(i + 1) * rw];
        open_record_keys(&plan.record, rec, &key_words[..plan.record.key_words]);
        rec[cnt_off] = 1;
        set_record_valid(&plan.record, rec, cnt_slot);
        let rep = CodeRepresentative::new(0, u32::try_from(i).expect("group idx"));
        rec[rep_off] = rep.word();
        set_record_valid(&plan.record, rec, rep_slot);
    }
    input.push_block(0, block);
    let setup_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let owner_plan = OwnerPlan {
        fold: FoldDesc::ordinary(plan.record.clone()),
        group_key: GroupKeyKind::UnsignedInt,
        groups: num_groups,
        rows: Some(u64::try_from(num_groups).expect("rows")),
        pbits: 0,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let mut owned_out_opt = None;
    fold_one_round_with_recovery(
        "test_multibatch",
        &owner_plan,
        &input,
        &[0],
        &setup_pool,
        &CancellationToken::new(),
        |out| {
            owned_out_opt = Some(out);
            Ok(())
        },
    )
    .expect("fold");
    let owned_out = owned_out_opt.expect("owned output");
    (spec, plan, owned_out, vec![vec![part]])
}

#[test]
fn multibatch_varlen_output_exact_funding_and_one_byte_short_refusal() {
    let num_groups = OUTPUT_BATCH_ROWS * 3 + 1;
    let (spec, plan, owned_out, worker_parts) = build_multibatch_varlen_owned_output(num_groups);
    let cancel = CancellationToken::new();
    let emit_for_pool = |pool: &Arc<dyn MemoryPool>| {
        let decode = KeyDecodeSource::Standard {
            plan: &plan,
            worker_parts: &worker_parts,
        };
        let (batches, meta_res) = emit_owned_output_batches_raw(
            OutputEmitCtx {
                spec: &spec,
                desc: &plan.record,
                agg_slot_indices: &plan.agg_slot_indices,
                owned_out: &owned_out,
                form: ResultForm::Runs,
                pool,
                cancel: &cancel,
            },
            &decode,
        )?;
        Ok::<RetainedBatches, DataFusionError>(if batches.is_empty() {
            RetainedBatches::empty(Arc::clone(&spec.output_schema))
        } else {
            RetainedBatches::from_parts(batches, vec![meta_res])
        })
    };

    let probe_pool = Arc::new(PeakMemoryPool::new(64 << 20));
    let probe_dyn: Arc<dyn MemoryPool> = Arc::clone(&probe_pool) as Arc<dyn MemoryPool>;
    let probe_retained = emit_for_pool(&probe_dyn).expect("probe emission");
    let peak_bytes = probe_pool.peak.load(AtomicOrdering::Acquire);
    let probe_batches = probe_retained.into_batches();
    assert_eq!(probe_batches.len(), 4);
    assert!(
        peak_bytes < probe_batches[0].get_array_memory_size() * 2,
        "multi-batch admission must charge shared buffers once, peak={peak_bytes}"
    );
    drop(probe_batches);
    assert_eq!(probe_pool.reserved(), 0);

    let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(peak_bytes));
    let exact_retained = emit_for_pool(&exact_pool).expect("exact-funded emission must fit");
    assert_eq!(exact_retained.total_rows(), num_groups);
    assert_eq!(exact_retained.into_batches().len(), 4);
    assert_eq!(exact_pool.reserved(), 0);

    let short_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(peak_bytes - 1));
    let err = emit_for_pool(&short_pool).expect_err("1 byte short must be refused");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(short_pool.reserved(), 0);
}

/// Encodes `values` as a front-coded dictionary whose entries decode lazily,
/// charging `pool`.
///
/// # Panics
///
/// Panics if the dictionary cannot be built.
fn front_coded_entry(
    values: &[String],
    name: &str,
    pool: &Arc<dyn MemoryPool>,
) -> Arc<CachedFrontCodedFingerprintsEntry> {
    let values: Vec<Option<&str>> = values.iter().map(|v| Some(v.as_str())).collect();
    let (session, raws) =
        crate::vortex_scan::deferred_front_coded_fixture(&[(&values, name)], pool)
            .expect("front-coded fixture");
    crate::vortex_scan::try_resolve_front_coded_fingerprints(
        &raws[0],
        &mut session.create_execution_ctx(),
    )
    .expect("resolve entry")
    .expect("front-coded entry")
}

/// Grouping by two strings, keeping the first `limit` groups by the first.
///
/// # Panics
///
/// Panics if two strings have no composite layout.
fn two_string_top_k_spec(limit: usize) -> VortexAggregateSpec {
    let key = |i, name| (i, Arc::new(Field::new(name, DataType::Utf8, true)));
    let layout = KeyLayout::try_choose(&[key(0, "s1"), key(1, "s2")]).expect("composite layout");
    let first = TopKSortCol {
        output_col: 0,
        descending: false,
        nulls_first: false,
    };
    let (spec, ..) = build_multibatch_varlen_owned_output(1);
    VortexAggregateSpec {
        layout,
        top_k: Some(TopKSpec {
            limit,
            sort_cols: vec![first],
        }),
        ..spec
    }
}

/// Ordering by a dictionary string decodes both compared keys at once. Both
/// are charged: room for one refuses the sort, and nothing stays reserved.
#[test]
fn string_top_k_charges_both_compared_keys() {
    const LEN: usize = 64 << 10;
    let peak_pool = Arc::new(PeakMemoryPool::new(64 << 20));
    let pool: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
    let values = ["b", "a"].map(|lead| format!("{lead}{}", "x".repeat(LEN)));
    let entry = front_coded_entry(&values, "top-k-compare.vortex", &pool);
    let table = FrontLightPartTable::from_dictionaries(vec![
        DictValuesSlice::FrontCodedFingerprints(Arc::clone(&entry)),
        DictValuesSlice::FrontCodedFingerprints(Arc::clone(&entry)),
    ]);
    let kinds = [SlotKind::Count, SlotKind::MinCode, SlotKind::MinCode];
    let desc = RecordDesc::try_new(5, 5, &kinds, Some(0), true).expect("desc");
    let rows = [0_u32, 1].map(|code| {
        let mut rec = vec![0_u64; desc.words()];
        for slot in [1, 2] {
            rec[desc.slots[slot].offset] = CodeRepresentative::new(0, code).word();
        }
        rec
    });
    let records = [rows[0].as_slice(), rows[1].as_slice()];
    let accs = [AccSlot::default(); 2];
    let spec = two_string_top_k_spec(2);
    let KeyLayout::Composite(comp) = &spec.layout else {
        panic!("two strings use the composite layout");
    };
    let top_k = spec.top_k.as_ref().expect("top-k");
    let cancel = CancellationToken::new();
    let sort = || {
        let mut stage = TrackedReservation::new("stage", &pool);
        let decode = KeyDecodeSource::MultiKey {
            comp,
            parts_table: &table,
            rep_slots: &[1, 2],
        };
        apply_runs_top_k(
            &spec,
            &desc,
            (&records, &accs),
            top_k,
            &decode,
            (&mut stage, &cancel),
        )
        .map(|(kept, _)| {
            kept.iter()
                .map(|rec| rec[desc.slots[1].offset])
                .collect::<Vec<_>>()
        })
    };

    let base = pool.reserved();
    let ballast = MemoryConsumer::new("ballast").register(&pool);
    ballast
        .try_grow((64 << 20) - base - LEN * 3 / 2)
        .expect("ballast");
    let err = sort().expect_err("room for one key must refuse two");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "{err}"
    );
    drop(ballast);
    assert_eq!(pool.reserved(), base);

    peak_pool.peak.store(base, AtomicOrdering::Release);
    let order = sort().expect("sort");
    assert_eq!(
        order,
        [1, 0].map(|code| CodeRepresentative::new(0, code).word())
    );
    assert!(peak_pool.peak.load(AtomicOrdering::Acquire) - base >= 2 * LEN);
    assert_eq!(pool.reserved(), base);
}

/// Output is sized from dictionary lengths: a refused output charge has
/// decoded no key.
#[test]
fn output_refusal_precedes_every_key_decode() {
    const GROUPS: usize = 100;
    let (spec, plan, owned_out, _) = build_multibatch_varlen_owned_output(GROUPS);
    let ample: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let keys: Vec<String> = (0..GROUPS)
        .map(|i| format!("varlen-multibatch-group-key-{i:08}-payload"))
        .collect();
    let entry = front_coded_entry(&keys, "output-lengths.vortex", &ample);
    entry.reset_resolve_block_calls();
    let worker_parts = vec![vec![TextPart::FrontCoded(Arc::clone(&entry))]];
    let cancel = CancellationToken::new();
    let emit = |pool: &Arc<dyn MemoryPool>| {
        emit_owned_output_batches_raw(
            OutputEmitCtx {
                spec: &spec,
                desc: &plan.record,
                agg_slot_indices: &plan.agg_slot_indices,
                owned_out: &owned_out,
                form: ResultForm::Runs,
                pool,
                cancel: &cancel,
            },
            &KeyDecodeSource::Standard {
                plan: &plan,
                worker_parts: &worker_parts,
            },
        )
    };
    let stage_only: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 10));
    let err = emit(&stage_only).err().expect("output must be refused");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "{err}"
    );
    assert_eq!(entry.resolve_block_calls(), 0, "sizing must not decode");

    let (batches, _) = emit(&ample).expect("emit");
    assert_eq!(
        entry.resolve_block_calls(),
        GROUPS,
        "each key is decoded once"
    );
    assert_eq!(
        batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        GROUPS
    );
}

/// Two-string group keys are sized from dictionary lengths with `NULL` empty,
/// and a dictionary extremum is charged at its value bytes; neither decodes.
#[test]
fn string_columns_are_sized_from_lengths_without_decoding() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let values = [3_usize, 5_000].map(|len| "x".repeat(len));
    let entry = front_coded_entry(&values, "sized-columns.vortex", &pool);
    entry.reset_resolve_block_calls();
    let cancel = CancellationToken::new();
    let kinds = [SlotKind::Count, SlotKind::MinCode, SlotKind::MinCode];
    let desc = RecordDesc::try_new(5, 5, &kinds, Some(0), true).expect("desc");
    let table = FrontLightPartTable::from_dictionaries(vec![
        DictValuesSlice::FrontCodedFingerprints(Arc::clone(&entry)),
        DictValuesSlice::FrontCodedFingerprints(Arc::clone(&entry)),
    ]);
    // Row 1's second key is NULL, whatever its representative says.
    let rows = [(0_u32, 1_u32, 0_u64), (1, 1, 0b10)].map(|(first, second, nulls)| {
        let mut rec = vec![0_u64; desc.words()];
        rec[4] = nulls;
        rec[desc.slots[1].offset] = CodeRepresentative::new(0, first).word();
        rec[desc.slots[2].offset] = CodeRepresentative::new(0, second).word();
        rec
    });
    let records = [rows[0].as_slice(), rows[1].as_slice()];
    let mut spec = two_string_top_k_spec(2);
    let KeyLayout::Composite(comp) = spec.layout.clone() else {
        panic!("two strings use the composite layout");
    };
    let decode = KeyDecodeSource::MultiKey {
        comp: &comp,
        parts_table: &table,
        rep_slots: &[1, 2],
    };
    let counts = [AccSlot::default(); 2];
    let size = measure_output_arrow_bytes(&spec, &desc, (&records, &counts), &decode, &cancel)
        .expect("measure keys");
    assert_eq!(size.key_payloads, [5_003, 5_000]);
    assert!(size.total >= 10_003);

    let registry = ByteExtremaRegistry::new(&pool);
    let part = registry
        .register_part(TextPart::FrontCoded(Arc::clone(&entry)))
        .expect("part");
    let desc = desc.with_byte_extrema(Arc::clone(&registry));
    spec.aggs = vec![AggKind::MaxBytes {
        proj_col: 0,
        data_type: DataType::Utf8,
    }];
    let extrema = [
        AccSlot {
            lo: ByteExtremaRegistry::pack_dict_rep(part, 1),
            hi: 1,
        },
        AccSlot::default(),
    ];
    let with_max = measure_output_arrow_bytes(&spec, &desc, (&records, &extrema), &decode, &cancel)
        .expect("measure extremum");
    assert_eq!(with_max.agg_payloads, [5_000]);
    assert!(with_max.total >= size.total + 5_000 - fixed_arrow_col_bytes(2));
    assert_eq!(entry.resolve_block_calls(), 0, "sizing must not decode");
}

/// A key that fails to decode while the selected groups are rendered fails the
/// output with that error, and every charge taken on the way is released.
#[test]
fn undecodable_winner_fails_output_and_releases_charges() {
    const GROUPS: usize = 32;
    const KEY: [u8; 3] = [b'k', 0xFF, b'k'];
    let (mut spec, plan, owned_out, _) = build_multibatch_varlen_owned_output(GROUPS);
    spec.top_k = Some(TopKSpec {
        limit: 2,
        sort_cols: vec![TopKSortCol {
            output_col: 1,
            descending: true,
            nulls_first: false,
        }],
    });
    let worker_parts = vec![vec![TextPart::RawBytes {
        offsets: (0..32).map(|i| (i * 3, 3)).collect(),
        data: KEY.repeat(GROUPS),
    }]];
    let peak_pool = Arc::new(PeakMemoryPool::new(1 << 20));
    let pool: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
    let err = emit_owned_output_batches_raw(
        OutputEmitCtx {
            spec: &spec,
            desc: &plan.record,
            agg_slot_indices: &plan.agg_slot_indices,
            owned_out: &owned_out,
            form: ResultForm::Runs,
            pool: &pool,
            cancel: &CancellationToken::new(),
        },
        &KeyDecodeSource::Standard {
            plan: &plan,
            worker_parts: &worker_parts,
        },
    )
    .err()
    .expect("the key is not UTF-8");
    assert!(err.to_string().contains("invalid UTF-8 group key"), "{err}");
    assert!(peak_pool.peak.load(AtomicOrdering::Acquire) > 0);
    assert_eq!(pool.reserved(), 0);
}
