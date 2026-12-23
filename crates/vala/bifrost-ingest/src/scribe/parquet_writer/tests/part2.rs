/// A real sealed file decodes every row back exactly as written, in
/// order, from the bytes on disk rather than the builder that produced it.
#[test]
fn sealed_file_decodes_every_row_as_written() {
    let tenant = DataTenantId::new_v7();
    let rows = 4_096;
    let timestamps: Vec<i64> = (0..rows).map(|row| 1_767_312_000_000_000 + row).collect();
    let frozen = build_test_frozen(
        crate::test_support::day_partition(2026, 7, 14),
        tenant,
        vec!["api"; usize::try_from(rows).expect("row count fits usize")],
        timestamps.clone(),
    );
    let binding =
        TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone())).expect("binding");
    let (_scratch, encoded) = encode_for_test(&frozen, &binding, tenant);

    let artifact = encoded
        .artifacts
        .as_slice()
        .first()
        .expect("seal produced one artifact");
    let batches = read_sealed(artifact.local_file().expect("local artifact"));
    let decoded_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(
        decoded_rows,
        usize::try_from(rows).expect("row count fits usize")
    );
    let mut decoded_times = Vec::with_capacity(decoded_rows);
    for batch in &batches {
        let column = batch
            .column_by_name("event_time")
            .expect("decoded event-time column")
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("decoded event-time is microsecond timestamps");
        decoded_times.extend(column.values().iter().copied());
    }
    assert_eq!(decoded_times, timestamps);
}

#[test]
fn tenant_binding_mismatch_fails_before_encoding() {
    let seal_tenant = DataTenantId::new_v7();
    let binding_tenant = DataTenantId::new_v7();
    let frozen = build_test_frozen(
        crate::test_support::day_partition(2026, 7, 14),
        seal_tenant,
        vec!["api"],
        vec![1],
    );
    let binding =
        TenantTableBinding::resolve((binding_tenant, frozen.seal_key.table.clone())).unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
    let error = encode_batch(
        &frozen,
        &binding,
        staged_plan(seal_tenant, scratch.path(), "object", &layout),
        crate::resources::ScribeResources::for_test(),
    )
    .unwrap_err();
    assert!(
        matches!(error, ScribeError::Internal { detail } if detail.contains("binding mismatch"))
    );
}

/// One staged run of `rows` Variant values parsed from `json`, one per row.
///
/// Event times start at `first_timestamp`, so runs merge in order.
fn variant_run(first_timestamp: i64, json: &[&str]) -> RecordBatch {
    let json: arrow::array::ArrayRef = Arc::new(StringArray::from(json.to_vec()));
    let variant: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&json)
        .expect("valid JSON")
        .into();
    let variant = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage casts to the stored shape");
    let rows = i64::try_from(json.len()).expect("test row count fits i64");
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
            wyrd_types::variant::variant_field("v", true),
        ])),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from_iter_values(
                    first_timestamp..first_timestamp + rows,
                )
                .with_timezone("+00:00"),
            ),
            variant,
        ],
    )
    .expect("variant run")
}

/// The shredded `typed_value` field names of column `v` in one sealed
/// artifact's physical layout, sorted, and its JSON values.
fn read_variant_artifact(path: &Path) -> (Vec<String>, Vec<String>) {
    let mut shredded = Vec::<String>::new();
    for (field, _) in sealed(path)
        .footer()
        .compressed_field_sizes()
        .expect("the footer attributes field sizes")
        .iter()
    {
        if let ["v", name, "typed_value"] =
            crate::vortex::evidence::field_names(field).as_slice()
            && !shredded.iter().any(|known| known == name)
        {
            shredded.push((*name).to_owned());
        }
    }
    shredded.sort_unstable();
    let batches = read_sealed(path);
    let batch = concat_batches(&batches[0].schema(), &batches).expect("artifact batch");
    let column = batch.column_by_name("v").expect("variant column");
    let variant = parquet_variant_compute::VariantArray::try_new(column.as_ref())
        .expect("variant storage");
    let logical: arrow::array::ArrayRef = parquet_variant_compute::unshred_variant(&variant)
        .expect("unshred")
        .into();
    let json = parquet_variant_compute::variant_to_json(&logical).expect("variant JSON");
    (
        shredded,
        json.iter()
            .map(|value| value.expect("non-null").to_owned())
            .collect(),
    )
}

/// The claim plan these tests seal under for `tenant`, with a target no test reaches.
fn claim_plan<'a>(
    scratch: &'a Path,
    layout: &'a PhysicalLayout,
    tenant: DataTenantId,
) -> ArtifactPlan<'a> {
    ArtifactPlan {
        destination: ArtifactDestination::Local(scratch),
        object_base: "s3://bucket/table/day=2026-07-14/scribe-claim-0",
        layout,
        first_ordinal: 0,
        target_object_bytes: u64::MAX,
        tenant,
        table_version: TableVersion::INITIAL,
        partition: &STAGED_PARTITION,
        member_facts: None,
    }
}

/// Encodes `batch` as one recovery-stage run and returns its scratch and artifact paths.
fn recovery_run(
    batch: &RecordBatch,
    tenant: DataTenantId,
) -> (tempfile::TempDir, Vec<PathBuf>) {
    let binding = TenantTableBinding::resolve((
        tenant,
        TableRef::new(BifrostNamespace::Bifrost, "events"),
    ))
    .expect("tenant binding");
    let frozen = FrozenMemtable {
        seal_id: 0,
        seal_key: SealKey::new(
            tenant,
            TableRef::new(BifrostNamespace::Bifrost, "events"),
            crate::test_support::day_partition(2026, 7, 14),
        ),
        shard_id: 0,
        schema: batch.schema(),
        batches: vec![batch.clone()].into(),
        statistics: Arc::default(),
        metas: vec![],
        opened_at: std::time::Instant::now(),
        closed_at: std::time::Instant::now(),
        arrow_bytes: 0,
        charge: Arc::default(),
        usage: None,
        oldest_usage_at_micros: None,
    };
    let (scratch, encoded) = encode_for_test(&frozen, &binding, tenant);
    let paths = encoded
        .artifacts
        .iter()
        .map(|artifact| artifact.local_path.clone().expect("local artifact"))
        .collect();
    (scratch, paths)
}

/// Samples the claim over `runs` and encodes their rows into final objects.
fn encode_sampled_claim(
    runs: &[PathBuf],
    batches: &[RecordBatch],
    scratch: &Path,
    tenant: DataTenantId,
) -> BoundedParquetArtifactSet {
    let schema = batches[0].schema();
    let claim =
        crate::scribe::assembly::StagingClaimId::from_hex(&"07".repeat(32)).expect("claim id");
    let variant_layout =
        crate::scribe::claim_sample::ClaimVariantSample::new(claim, runs, tenant, &schema)
            .layout(&crate::resources::ScribeResources::for_test())
            .expect("claim sample");
    let layout = crate::tables::hourly_test_layout(schema.as_ref());
    encode_ordered_claim(
        claim_plan(scratch, &layout, tenant),
        &crate::resources::ScribeResources::for_test(),
        variant_layout,
        schema,
        batches.iter().cloned().map(Ok),
    )
    .expect("claim encodes")
    .0
}

/// Recovery-stage runs stay unshredded; the final object takes the claim's sampled layout.
///
/// The two runs hold values that alone would shred different fields (`a`
/// only, `b` only). Each run's `encode_batch` artifact has no
/// `typed_value`, so the runs merge under one exact schema; the claim
/// sample over both runs shreds `a` and `b`, and the final object reads
/// back every value unchanged.
#[test]
fn recovery_runs_are_unshredded_and_the_claim_sample_shreds() {
    let tenant = DataTenantId::new_v7();
    let first = variant_run(1, &[r#"{"a":1}"#, r#"{"a":2}"#]);
    let second = variant_run(3, &[r#"{"b":"x"}"#, r#"{"b":"y"}"#]);
    let (_first_scratch, mut runs) = recovery_run(&first, tenant);
    let (_second_scratch, second_runs) = recovery_run(&second, tenant);
    runs.extend(second_runs);
    for run in &runs {
        let (shredded, _) = read_variant_artifact(run);
        assert!(shredded.is_empty(), "a recovery run is never shredded");
    }

    let scratch = tempfile::tempdir().expect("claim scratch");
    let artifacts = encode_sampled_claim(&runs, &[first, second], scratch.path(), tenant);
    assert_eq!(artifacts.len(), 1, "one final hot object");
    let (shredded, values) =
        read_variant_artifact(artifacts[0].local_file().expect("local artifact"));
    assert_eq!(shredded, ["a", "b"]);
    assert_eq!(
        values,
        [r#"{"a":1}"#, r#"{"a":2}"#, r#"{"b":"x"}"#, r#"{"b":"y"}"#]
    );
}

/// Re-running the same claim picks the same sample and writes byte-identical objects.
#[test]
fn rerun_claim_writes_byte_identical_objects() {
    let tenant = DataTenantId::new_v7();
    let json: Vec<String> = (0..5_000)
        .map(|row| match row % 3 {
            0 => format!(r#"{{"a":{row}}}"#),
            1 => format!(r#"{{"b":"{row}","c":{row}}}"#),
            _ => format!(r#"{{"a":"{row}"}}"#),
        })
        .collect();
    let json: Vec<&str> = json.iter().map(String::as_str).collect();
    let batch = variant_run(1, &json);
    let (_run_scratch, runs) = recovery_run(&batch, tenant);

    let checksums = || {
        let scratch = tempfile::tempdir().expect("claim scratch");
        encode_sampled_claim(&runs, std::slice::from_ref(&batch), scratch.path(), tenant)
            .iter()
            .map(|artifact| artifact.checksum.clone())
            .collect::<Vec<_>>()
    };
    let first = checksums();
    assert!(!first.is_empty());
    assert_eq!(first, checksums(), "a re-run claim writes the same bytes");
}

/// Final objects record the residual-share metric; recovery runs do not.
#[test]
fn final_objects_record_residual_share_and_recovery_runs_do_not() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    let tenant = DataTenantId::new_v7();
    let batch = variant_run(1, &[r#"{"a":1}"#, r#"{"a":2}"#]);
    metrics::with_local_recorder(&recorder, || {
        let (_run_scratch, runs) = recovery_run(&batch, tenant);
        assert!(
            !recorder
                .snapshot()
                .contains_family("bifrost_variant_residual_share"),
            "a recovery run is not measured"
        );
        let scratch = tempfile::tempdir().expect("claim scratch");
        encode_sampled_claim(&runs, std::slice::from_ref(&batch), scratch.path(), tenant);
    });
    let snapshot = recorder.snapshot();
    let samples: Vec<_> = snapshot
        .histograms
        .iter()
        .filter(|(series, _)| series.contains("bifrost_variant_residual_share"))
        .collect();
    assert_eq!(samples.len(), 1, "one writer series: {samples:?}");
    assert!(samples[0].0.contains("scribe"), "{samples:?}");
    assert_eq!(samples[0].1.count, 1, "one final object");
}

/// Writes `batch` as one staged run in `layout` and returns the run's path.
fn staged_run(
    batch: &RecordBatch,
    layout: VariantLayout,
    scratch: &Path,
    tenant: DataTenantId,
) -> PathBuf {
    let logical = batch.schema();
    let physical_layout = crate::tables::hourly_test_layout(logical.as_ref());
    let native = layout
        .shred(batch)
        .expect("native input in the run's layout");
    let mut writer = RollingArtifactWriter::new(
        claim_plan(scratch, &physical_layout, tenant),
        VariantPlan::Staged { logical },
        &crate::resources::ScribeResources::for_test(),
    );
    writer
        .append_ordered_batch(&native)
        .expect("native input writes as is");
    let (artifacts, _) = writer.finish().expect("staged run seals");
    artifacts[0].local_path.clone().expect("local artifact")
}

/// Runs staged in different Variant layouts merge into one claim whose
/// fresh sample still finds a key one run kept only in its residual.
///
/// The first run is unshredded. The second is staged in a layout that
/// shreds only `a`, so its `b` values live in the residual `value`. The
/// claim merge accepts the layout difference after its footer names the
/// claim's logical schema and tenant, reconstructs complete values, and the
/// claim sample shreds both `a` and `b`; every value round-trips. A run
/// whose footer names another tenant is refused before any row is merged.
#[test]
fn mixed_staged_layouts_preserve_values_and_fresh_discovery() {
    let tenant = DataTenantId::new_v7();
    let scratch = tempfile::tempdir().expect("run scratch");
    let first = variant_run(1, &[r#"{"a":1}"#, r#"{"a":2}"#]);
    let second = variant_run(3, &[r#"{"a":3,"b":"x"}"#, r#"{"b":"y"}"#]);
    let schema = first.schema();
    let claim =
        crate::scribe::assembly::StagingClaimId::from_hex(&"07".repeat(32)).expect("claim id");
    let a_only_dir = scratch.path().join("a-only");
    std::fs::create_dir_all(&a_only_dir).expect("layout scratch");
    let a_only_run = staged_run(&first, VariantLayout::default(), &a_only_dir, tenant);
    let a_only = crate::scribe::claim_sample::ClaimVariantSample::new(
        claim,
        std::slice::from_ref(&a_only_run),
        tenant,
        &schema,
    )
    .layout(&crate::resources::ScribeResources::for_test())
    .expect("a-only layout");
    assert!(!a_only.is_unshredded(), "the a-only sample shreds `a`");

    let runs_dir = scratch.path().join("runs");
    std::fs::create_dir_all(&runs_dir).expect("run scratch");
    let first_dir = runs_dir.join("first");
    let second_dir = runs_dir.join("second");
    std::fs::create_dir_all(&first_dir).expect("first scratch");
    std::fs::create_dir_all(&second_dir).expect("second scratch");
    let runs = vec![
        staged_run(&first, VariantLayout::default(), &first_dir, tenant),
        staged_run(&second, a_only.clone(), &second_dir, tenant),
    ];
    let (shredded, values) = read_variant_artifact(&runs[1]);
    assert_eq!(
        shredded,
        ["a"],
        "the staged run keeps its generation's layout"
    );
    assert_eq!(values, [r#"{"a":3,"b":"x"}"#, r#"{"b":"y"}"#]);

    let fresh =
        crate::scribe::claim_sample::ClaimVariantSample::new(claim, &runs, tenant, &schema)
            .layout(&crate::resources::ScribeResources::for_test())
            .expect("claim sample over mixed layouts");
    let layout = crate::tables::hourly_test_layout(schema.as_ref());
    let merge = crate::scribe::claim_merge::StagedRunMerge::open(
        &runs,
        Arc::clone(&schema),
        fresh.clone(),
        tenant,
        &layout,
        1,
        &crate::resources::ScribeResources::for_test(),
    )
    .expect("a layout difference merges after logical and tenant checks");
    let claim_scratch = tempfile::tempdir().expect("claim scratch");
    let (artifacts, _) = encode_ordered_claim(
        claim_plan(claim_scratch.path(), &layout, tenant),
        &crate::resources::ScribeResources::for_test(),
        fresh,
        Arc::clone(&schema),
        merge,
    )
    .expect("claim encodes");
    let (shredded, values) =
        read_variant_artifact(artifacts[0].local_file().expect("local artifact"));
    assert_eq!(
        shredded,
        ["a", "b"],
        "a key found only in a residual is discoverable"
    );
    assert_eq!(
        values,
        [
            r#"{"a":1}"#,
            r#"{"a":2}"#,
            r#"{"a":3,"b":"x"}"#,
            r#"{"b":"y"}"#
        ]
    );

    let refusal = crate::scribe::claim_merge::StagedRunMerge::open(
        &runs,
        schema,
        VariantLayout::default(),
        DataTenantId::new_v7(),
        &layout,
        1,
        &crate::resources::ScribeResources::for_test(),
    )
    .expect_err("another tenant's shredded run is refused");
    assert!(
        refusal.to_string().contains("tenant"),
        "the refusal names the tenant: {refusal}"
    );
}

/// Identity of the claim the layout-reuse tests sample and assemble.
fn reuse_claim() -> crate::scribe::assembly::StagingClaimId {
    crate::scribe::assembly::StagingClaimId::from_hex(&"07".repeat(32)).expect("claim id")
}

/// Variant documents whose `a` is mostly typed, and whose residual holds
/// `b`, a nested list, a mixed-type `a`, JSON nulls and arrays.
fn reuse_documents(rows: usize, offset: usize) -> Vec<String> {
    (offset..offset + rows)
        .map(|row| match row % 5 {
            0 => format!(r#"{{"a":{row},"b":"x{row}"}}"#),
            1 => format!(r#"{{"a":{row},"c":{{"d":[1,{row}]}},"b":"y"}}"#),
            2 => r#"{"a":"text","b":null}"#.to_owned(),
            3 => "null".to_owned(),
            _ => format!(r#"[{row},{{"b":1}}]"#),
        })
        .collect()
}

/// A run of `documents` whose event times start at `first_timestamp`.
fn reuse_run(first_timestamp: i64, documents: &[String]) -> RecordBatch {
    let json: Vec<&str> = documents.iter().map(String::as_str).collect();
    variant_run(first_timestamp, &json)
}

/// Which rows of a one-run, one-stratum claim over `logical` the claim sample keeps.
fn kept_rows(logical: &RecordBatch) -> Vec<bool> {
    use iceberg::writer::file_writer::variant_shredding::VariantSampler;

    let mut seed = [0_u8; 8];
    seed.copy_from_slice(&reuse_claim().as_bytes()[..8]);
    let mut probe = VariantSampler::new(
        &logical.schema(),
        crate::parquet::BIFROST_VARIANT_SHREDDING,
        u64::from_le_bytes(seed),
        &[logical.num_rows()],
    );
    (0..logical.num_rows())
        .map(|row| {
            let before = probe.sampled_rows();
            probe
                .offer(&logical.slice(row, 1), &[0], row as u64)
                .expect("probe offer");
            probe.sampled_rows() > before
        })
        .collect()
}

/// `physical` with the residual bytes of every row not `kept` replaced by an invalid Variant.
///
/// Reconstructing any such row fails, so a step that succeeds on the
/// result never reconstructed a row outside `kept`.
fn poison_unkept(physical: &RecordBatch, kept: &[bool]) -> RecordBatch {
    const INVALID_VARIANT: &[u8] = &[0xFF];
    let index = physical.schema().index_of("v").expect("variant column");
    let storage = physical.column(index).as_struct();
    let residual = storage.column_by_name("value").expect("residual value");
    let residual_type = residual.data_type().clone();
    let residual = arrow::compute::cast(residual, &DataType::Binary).expect("residual bytes");
    let residual = residual.as_binary::<i32>();
    let poisoned: arrow::array::BinaryArray = (0..physical.num_rows())
        .map(|row| {
            residual.is_valid(row).then(|| {
                if kept[row] {
                    residual.value(row)
                } else {
                    INVALID_VARIANT
                }
            })
        })
        .collect();
    let children = storage
        .fields()
        .iter()
        .zip(storage.columns())
        .map(|(field, child)| {
            if field.name() == "value" {
                arrow::compute::cast(&poisoned, &residual_type).expect("residual type")
            } else {
                Arc::clone(child)
            }
        })
        .collect();
    let storage = arrow::array::StructArray::new(
        storage.fields().clone(),
        children,
        storage.nulls().cloned(),
    );
    let mut columns = physical.columns().to_vec();
    columns[index] = Arc::new(storage);
    RecordBatch::try_new(physical.schema(), columns).expect("poisoned run")
}

/// Writes an already physical `batch` of `logical` as one staged run under `dir`.
fn physical_run(
    batch: &RecordBatch,
    logical: &Arc<Schema>,
    dir: &Path,
    tenant: DataTenantId,
) -> PathBuf {
    std::fs::create_dir_all(dir).expect("run scratch");
    let sort_layout = crate::tables::hourly_test_layout(logical.as_ref());
    let mut writer = RollingArtifactWriter::new(
        claim_plan(dir, &sort_layout, tenant),
        VariantPlan::Staged {
            logical: Arc::clone(logical),
        },
        &crate::resources::ScribeResources::for_test(),
    );
    writer.append_ordered_batch(batch).expect("physical run");
    let (artifacts, _) = writer.finish().expect("physical run seals");
    artifacts[0].local_path.clone().expect("local artifact")
}

/// The layout the reuse claim's sample selects over `runs`.
fn sampled_layout(
    tenant: DataTenantId,
    runs: &[PathBuf],
    logical: &Arc<Schema>,
) -> VariantLayout {
    crate::scribe::claim_sample::ClaimVariantSample::new(reuse_claim(), runs, tenant, logical)
        .layout(&crate::resources::ScribeResources::for_test())
        .expect("claim sample")
}

/// Samples, merges and encodes `runs` as the reuse claim, returning the
/// objects, the selected layout and the rows the merge converted.
fn assemble_reuse_claim(
    runs: &[PathBuf],
    logical: &Arc<Schema>,
    scratch: &Path,
    tenant: DataTenantId,
) -> (BoundedParquetArtifactSet, VariantLayout, usize) {
    try_assemble_reuse_claim(
        runs,
        logical,
        scratch,
        tenant,
        &crate::resources::ScribeResources::for_test(),
    )
    .expect("claim assembles")
}

/// [`assemble_reuse_claim`] charging the sample, merge and writer to `memory`.
fn try_assemble_reuse_claim(
    runs: &[PathBuf],
    logical: &Arc<Schema>,
    scratch: &Path,
    tenant: DataTenantId,
    memory: &crate::resources::ScribeResources,
) -> Result<(BoundedParquetArtifactSet, VariantLayout, usize), ScribeError> {
    std::fs::create_dir_all(scratch).expect("claim scratch");
    let variant_layout = crate::scribe::claim_sample::ClaimVariantSample::new(
        reuse_claim(),
        runs,
        tenant,
        logical,
    )
    .layout(memory)?;
    let sort_layout = crate::tables::hourly_test_layout(logical.as_ref());
    let mut merge = crate::scribe::claim_merge::StagedRunMerge::open(
        runs,
        Arc::clone(logical),
        variant_layout.clone(),
        tenant,
        &sort_layout,
        crate::scribe::claim_assembly::MERGE_BATCH_ROWS,
        memory,
    )?;
    let (artifacts, _) = encode_ordered_claim(
        claim_plan(scratch, &sort_layout, tenant),
        memory,
        variant_layout.clone(),
        Arc::clone(logical),
        &mut merge,
    )?;
    Ok((artifacts, variant_layout, merge.converted_rows()))
}

/// The field names `layout` shreds in column `v` of `logical`, sorted.
fn shredded_names(layout: &VariantLayout, logical: &Arc<Schema>) -> Vec<String> {
    let physical = layout.physical_schema(logical).expect("physical schema");
    let DataType::Struct(storage) = physical.field_with_name("v").expect("v").data_type()
    else {
        return Vec::new();
    };
    match storage
        .find("typed_value")
        .map(|(_, field)| field.data_type())
    {
        Some(DataType::Struct(fields)) => {
            let mut names = fields.iter().map(|f| f.name().clone()).collect::<Vec<_>>();
            names.sort_unstable();
            names
        }
        _ => Vec::new(),
    }
}

/// Samples the layout of one 64-row run whose only Variant path is `a`,
/// staged under `root`.
///
/// # Panics
///
/// Panics when the run does not stage or the sample fails.
fn a_only_layout(tenant: DataTenantId, schema: &Arc<Schema>, root: &Path) -> VariantLayout {
    sampled_layout(
        tenant,
        &[physical_run(
            &variant_run(1, &[r#"{"a":1}"#; 64]),
            schema,
            &root.join("a-only"),
            tenant,
        )],
        schema,
    )
}

/// Scribe resources under a root of `limit` bytes.
///
/// # Panics
///
/// Panics when the composed resources hold no Scribe capability.
fn scribe_resources_within(limit: usize) -> crate::resources::ScribeResources {
    crate::resources::BifrostRuntimeResources::composed_for_test(
        limit,
        512 * 1024 * 1024,
        [crate::resources::BifrostRole::Scribe],
    )
    .scribe()
    .expect("Scribe capability")
}

/// Returns each artifact's checksum, in artifact order.
fn artifact_checksums(artifacts: &BoundedParquetArtifactSet) -> Vec<String> {
    artifacts
        .iter()
        .map(|artifact| artifact.checksum.clone())
        .collect()
}

/// A claim of wide rows converting one run holds only what it reserves.
///
/// Two runs of 64 KiB payload rows, one staged in the claim's layout and
/// one in another, are sampled, merged and encoded under a 40 MiB root.
/// Every decoded, converted and buffered batch is byte-shaped and
/// reserved before it is built, so the claim fits; 4 MiB of headroom
/// refuses it as busy without leaking a reservation, and two claims run
/// concurrently under one root both finish and release everything.
#[test]
fn claim_conversion_overlap_stays_within_reserved_bytes() {
    let tenant = DataTenantId::new_v7();
    let scratch = tempfile::tempdir().expect("claim scratch");
    let root = scratch.path();
    let payload = "x".repeat(64 * 1024);
    let wide = |offset: usize| {
        (offset..offset + 320)
            .map(|row| format!(r#"{{"a":{row},"p":"{payload}"}}"#))
            .collect::<Vec<_>>()
    };
    let first = reuse_run(0, &wide(0));
    let second = reuse_run(160, &wide(320));
    let schema = first.schema();
    let selected = sampled_layout(
        tenant,
        &[
            physical_run(&first, &schema, &root.join("cold-0"), tenant),
            physical_run(&second, &schema, &root.join("cold-1"), tenant),
        ],
        &schema,
    );
    let other = a_only_layout(tenant, &schema, root);
    assert_ne!(selected, other);
    let runs = vec![
        physical_run(
            &selected.shred(&first).expect("selected layout"),
            &schema,
            &root.join("matching"),
            tenant,
        ),
        physical_run(
            &other.shred(&second).expect("other layout"),
            &schema,
            &root.join("converting"),
            tenant,
        ),
    ];
    let resources = scribe_resources_within;
    let used = |memory: &crate::resources::ScribeResources| {
        memory.memory_snapshot().scribe_total_bytes
    };

    let memory = resources(40 * 1024 * 1024);
    let baseline = used(&memory);
    let (artifacts, layout, converted) =
        try_assemble_reuse_claim(&runs, &schema, &root.join("fits"), tenant, &memory)
            .expect("a byte-shaped claim fits its reservation");
    assert_eq!(layout, selected);
    assert_eq!(converted, 320, "only the converting run is converted");
    assert_eq!(
        artifacts
            .iter()
            .map(|artifact| artifact.row_count)
            .sum::<usize>(),
        640
    );
    assert_eq!(used(&memory), baseline, "a finished claim holds nothing");

    let occupied = memory
        .try_reserve_maintenance(
            crate::resources::scribe_memory::MemoryCategory::Persistence,
            36 * 1024 * 1024,
        )
        .expect("another owner occupies the root");
    let refusal =
        try_assemble_reuse_claim(&runs, &schema, &root.join("tight"), tenant, &memory)
            .expect_err("headroom smaller than one batch refuses the claim");
    assert!(
        matches!(refusal, ScribeError::IngestBusy { .. }),
        "the refusal is retryable: {refusal}"
    );
    drop(occupied);
    assert_eq!(used(&memory), baseline, "a refused claim holds nothing");

    let shared = resources(80 * 1024 * 1024);
    let baseline = used(&shared);
    std::thread::scope(|scope| {
        let claims: Vec<_> = ["concurrent-0", "concurrent-1"]
            .into_iter()
            .map(|name| {
                let (runs, schema, shared) = (&runs, &schema, &shared);
                scope.spawn(move || {
                    try_assemble_reuse_claim(runs, schema, &root.join(name), tenant, shared)
                })
            })
            .collect();
        for claim in claims {
            claim
                .join()
                .expect("claim thread")
                .expect("concurrent claims fit one root");
        }
    });
    assert_eq!(
        used(&shared),
        baseline,
        "concurrent claims release everything"
    );
}

/// The claim sample reconstructs only the observations it keeps.
///
/// A learned run shreds `a`, so `b`, a nested list, mixed `a` types, null
/// Variants and JSON nulls live in its residual. Every row the claim's
/// seeded sample does not keep has its residual bytes replaced with an
/// invalid Variant, so reconstructing any unsampled row fails. The learned
/// run must still sample to exactly the layout the same rows sample to
/// cold, which includes the residual-only `b`.
#[test]
fn claim_sampling_reconstructs_only_selected_observations() {
    let tenant = DataTenantId::new_v7();
    let logical = reuse_run(1, &reuse_documents(20_000, 0));
    let schema = logical.schema();
    let kept = kept_rows(&logical);
    let sampled = kept.iter().filter(|kept| **kept).count();
    assert!(
        sampled > 0 && sampled < logical.num_rows() / 2,
        "the sample keeps {sampled} of {} rows",
        logical.num_rows()
    );

    let scratch = tempfile::tempdir().expect("run scratch");
    let cold_run = physical_run(&logical, &schema, &scratch.path().join("cold"), tenant);
    let cold = sampled_layout(tenant, std::slice::from_ref(&cold_run), &schema);
    assert!(
        shredded_names(&cold, &schema).contains(&"b".to_owned()),
        "the cold sample shreds `b`"
    );

    let a_only_run = physical_run(
        &variant_run(1, &[r#"{"a":1}"#; 64]),
        &schema,
        &scratch.path().join("a-only"),
        tenant,
    );
    let learned = sampled_layout(tenant, std::slice::from_ref(&a_only_run), &schema);
    assert_eq!(shredded_names(&learned, &schema), ["a"]);
    let poisoned = poison_unkept(&learned.shred(&logical).expect("learned layout"), &kept);
    assert!(
        crate::schema::logical_batch(&poisoned, &schema).is_err(),
        "reconstructing an unsampled row fails"
    );
    let warm_run = physical_run(&poisoned, &schema, &scratch.path().join("learned"), tenant);
    assert_eq!(
        sampled_layout(tenant, std::slice::from_ref(&warm_run), &schema),
        cold,
        "a learned run samples the same rows and layout as a cold one, reconstructing only those rows"
    );
}

/// Runs staged in the claim's selected layout reach its objects as stored.
///
/// Cold runs choose the claim's layout. The same rows staged in that
/// layout select it again, convert no row, and publish objects
/// byte-identical to the cold claim's, with the same footer identity,
/// values and order; a retry writes the same bytes. A claim mixing a
/// matching run with one staged in another layout converts only the
/// mismatched run's rows and still publishes the same bytes. A matching run
/// whose unsampled residuals are invalid Variants still publishes, so
/// neither the merge nor the writer reconstructs or reshreds its rows.
#[test]
fn matching_layouts_publish_without_variant_roundtrip() {
    let tenant = DataTenantId::new_v7();
    let scratch = tempfile::tempdir().expect("claim scratch");
    let root = scratch.path();
    let first = reuse_run(0, &reuse_documents(3_000, 0));
    let second = reuse_run(1_500, &reuse_documents(3_000, 3_000));
    let schema = first.schema();
    let cold_runs = vec![
        physical_run(&first, &schema, &root.join("cold-0"), tenant),
        physical_run(&second, &schema, &root.join("cold-1"), tenant),
    ];
    let (cold, selected, converted) =
        assemble_reuse_claim(&cold_runs, &schema, &root.join("cold"), tenant);
    assert!(!selected.is_unshredded(), "the claim shreds `v`");
    assert_eq!(
        converted, 6_000,
        "cold runs are converted to the selected layout"
    );
    let checksums = artifact_checksums;
    let (shredded, values) =
        read_variant_artifact(cold[0].local_file().expect("local artifact"));
    assert_eq!(shredded, shredded_names(&selected, &schema));
    assert_eq!(values.len(), 6_000);
    assert_eq!(
        cold[0].schema_fingerprint,
        hex::encode(crate::schema::SchemaFingerprint::from_arrow_schema_exact(&schema).0),
        "the footer names the logical schema"
    );

    let shred = |batch: &RecordBatch, layout: &VariantLayout| {
        layout.shred(batch).expect("staged layout")
    };
    let learned_runs = vec![
        physical_run(
            &shred(&first, &selected),
            &schema,
            &root.join("learned-0"),
            tenant,
        ),
        physical_run(
            &shred(&second, &selected),
            &schema,
            &root.join("learned-1"),
            tenant,
        ),
    ];
    let (learned, layout, converted) =
        assemble_reuse_claim(&learned_runs, &schema, &root.join("learned"), tenant);
    assert_eq!(
        layout, selected,
        "the fresh sample selects the staged layout"
    );
    assert_eq!(converted, 0, "matching runs are not converted");
    assert_eq!(
        checksums(&learned),
        checksums(&cold),
        "matching runs publish the same bytes"
    );
    let (retry, _, _) =
        assemble_reuse_claim(&learned_runs, &schema, &root.join("retry"), tenant);
    assert_eq!(
        checksums(&retry),
        checksums(&learned),
        "a retry writes the same bytes"
    );

    let a_only = a_only_layout(tenant, &schema, root);
    assert_ne!(a_only, selected);
    let mixed_runs = vec![
        learned_runs[0].clone(),
        physical_run(
            &shred(&second, &a_only),
            &schema,
            &root.join("mixed-1"),
            tenant,
        ),
    ];
    let (mixed, layout, converted) =
        assemble_reuse_claim(&mixed_runs, &schema, &root.join("mixed"), tenant);
    assert_eq!(layout, selected);
    assert_eq!(converted, 3_000, "only the mismatched run is converted");
    assert_eq!(
        checksums(&mixed),
        checksums(&cold),
        "a mixed claim publishes the same bytes"
    );

    let alone = sampled_layout(tenant, &cold_runs[..1], &schema);
    let poisoned = poison_unkept(&shred(&first, &alone), &kept_rows(&first));
    let poisoned_run = physical_run(&poisoned, &schema, &root.join("poisoned"), tenant);
    let (published, layout, converted) = assemble_reuse_claim(
        std::slice::from_ref(&poisoned_run),
        &schema,
        &root.join("poisoned-claim"),
        tenant,
    );
    assert_eq!(layout, alone, "the run's own layout is selected again");
    assert_eq!(
        converted, 0,
        "a matching run is published without reconstruction"
    );
    assert_eq!(published[0].row_count, 3_000);
}

/// A sealed object's bounds are read from the table's own time column, and
/// a nanosecond column narrows to the microsecond interval containing it.
///
/// The fixture also carries an unrelated earlier timestamp, so a reader
/// keyed on any other column would report the wrong interval.
///
/// # Panics
///
/// Panics when the fixture cannot be encoded or the bounds are not the
/// floored minimum and ceiled maximum of `start_time_unix_nano`.
#[test]
fn sealed_bounds_read_the_time_column() {
    let time_column = "start_time_unix_nano";
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            time_column,
            DataType::Timestamp(TimeUnit::Nanosecond, Some("+00:00".into())),
            false,
        ),
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        ),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(
                arrow::array::TimestampNanosecondArray::from(vec![1_500_i64, 7_001])
                    .with_timezone("+00:00"),
            ),
            Arc::new(TimestampMicrosecondArray::from(vec![0_i64, 0]).with_timezone("+00:00")),
        ],
    )
    .expect("time-column fixture");
    let tenant = DataTenantId::new_v7();
    let scratch = tempfile::tempdir().expect("bounds scratch");
    let path = scratch.path().join("t.vortex");
    std::fs::write(
        &path,
        crate::vortex::tests::write_sealed(&batch, &[], tenant),
    )
    .expect("sealed fixture");
    let file_size = std::fs::metadata(&path).expect("fixture size").len();
    let evidence = inspect_sealed_artifact(
        sealed(&path).footer(),
        schema.as_ref(),
        "t.vortex",
        time_column,
        2,
        file_size,
    )
    .expect("the time column carries exact bounds");
    let [stats] = evidence.row_group_stats.as_slice() else {
        panic!("one statistic per sealed object");
    };
    assert_eq!(stats.row_count, 2);
    assert_eq!(stats.min_event_time, Some(1));
    assert_eq!(stats.max_event_time, Some(8));
}
