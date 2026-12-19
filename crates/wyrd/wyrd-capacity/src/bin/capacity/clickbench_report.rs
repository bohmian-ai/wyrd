//! ClickBench result verification and JSON, Markdown, and console reporting.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use arrow::array::RecordBatch;
use chrono::Utc;
use datafusion::prelude::SessionContext;
use wyrd_capacity::profile::ProfileNote;
use wyrd_capacity::release_server::{Host, SERVER_MEMORY_BYTES, SERVER_VCPUS};
use wyrd_client::bifrost::{Bifrost, CollectedQueryLimits};
use wyrd_spec::vala::api::BifrostQueryRequest;

use super::work_diagnostics::{
    EvidenceStatus, WorkDiagnosticsReport, render_work_diagnostics_markdown,
};
use super::work_reports::{
    ClickBenchWorkAndMemoryReport, FourMemoryFamiliesReport, ReportProvenance,
    build_work_and_memory_report, render_work_and_memory_markdown,
};
use super::{
    ClickBenchConfig, ClickBenchResultJson, HITS_TABLE, LoadMetrics, QUERY_DEADLINE_MS,
    QueryRssMetrics, QueryTiming, TOTAL_PARTITIONS, TOTAL_QUERIES, WyrdMetadata,
};

/// All 43 official DataFusion ClickBench queries, one per line.
const QUERIES_SQL: &str =
    include_str!("../../../../../../benchmarks/fixtures/bifrost/clickbench/queries.sql");

/// Returns the 43 bundled ClickBench queries (`Q0..=Q42`).
///
/// # Errors
///
/// Returns an error if the bundled fixture does not contain exactly 43 queries.
pub fn bundled_queries() -> Result<Vec<String>, String> {
    let queries: Vec<String> = QUERIES_SQL
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if queries.len() != TOTAL_QUERIES {
        return Err(format!(
            "bundled ClickBench fixture has {} queries, expected {TOTAL_QUERIES}",
            queries.len()
        ));
    }
    Ok(queries)
}

/// Rewrites `FROM hits` in a ClickBench query to target `bifrost.datasets.hits`.
#[must_use]
pub fn rewrite_hits_sql(sql: &str) -> String {
    sql.replace("FROM hits", &format!("FROM {HITS_TABLE}"))
}

/// Bounded collection limits for ClickBench query results.
pub(super) const fn query_limits() -> CollectedQueryLimits {
    CollectedQueryLimits {
        max_rows: 1_000_000,
        max_encoded_bytes: 256 * 1024 * 1024,
    }
}

/// Queries `SELECT COUNT(*) FROM bifrost.datasets.hits` and returns the count.
pub(super) async fn count_hits_rows(bifrost: &Bifrost) -> Result<u64, String> {
    let request = BifrostQueryRequest {
        sql: format!("SELECT COUNT(*) FROM {HITS_TABLE}"),
        params: Vec::new(),
        deadline_ms: Some(QUERY_DEADLINE_MS),
    };

    let collected = bifrost
        .collect_bounded(&request, query_limits())
        .await
        .map_err(|error| format!("COUNT(*) on {HITS_TABLE}: {error}"))?;
    let batch = collected
        .batches
        .first()
        .ok_or_else(|| "COUNT(*) returned no batches".to_owned())?;
    let col = batch
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::Int64Array>()
        .ok_or_else(|| {
            format!(
                "COUNT(*) column had unexpected type {:?}",
                batch.column(0).data_type()
            )
        })?;
    u64::try_from(col.value(0)).map_err(|_| format!("negative COUNT(*): {}", col.value(0)))
}

/// Formats Arrow batches into a canonical `rows x cols` string matrix for `--verify`.
pub(super) fn canonical_rows(batches: &[RecordBatch]) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    for batch in batches {
        let formatters: Vec<_> = batch
            .columns()
            .iter()
            .map(|col| {
                arrow::util::display::ArrayFormatter::try_new(
                    col.as_ref(),
                    &arrow::util::display::FormatOptions::default(),
                )
            })
            .collect::<Result<_, _>>()
            .map_err(|error| format!("build Arrow formatter: {error}"))?;
        for row in 0..batch.num_rows() {
            let mut cells = Vec::with_capacity(formatters.len());
            for fmt in &formatters {
                let mut cell = String::new();
                let _ = write!(&mut cell, "{}", fmt.value(row));
                cells.push(cell);
            }
            rows.push(cells);
        }
    }
    Ok(rows)
}

/// Aligns `SELECT *` columns (Q23) by column name when DataFusion's `hits` view
/// reorders `EventDate` to the end or Bifrost appends managed metadata columns.
pub(super) fn align_rows_by_column_name(
    query_id: usize,
    bf_col_names: &[String],
    bf_rows: &[Vec<String>],
    df_col_names: &[String],
) -> Vec<Vec<String>> {
    if query_id != 23 || bf_col_names.is_empty() || bf_col_names == df_col_names {
        return bf_rows.to_vec();
    }
    let indices: Option<Vec<usize>> = df_col_names
        .iter()
        .map(|name| bf_col_names.iter().position(|c| c == name))
        .collect();
    let Some(indices) = indices else {
        return bf_rows.to_vec();
    };
    bf_rows
        .iter()
        .map(|row| {
            indices
                .iter()
                .map(|&idx| row.get(idx).cloned().unwrap_or_default())
                .collect()
        })
        .collect()
}

/// Queries local DataFusion for the exact `(UserID, SearchPhrase) -> COUNT(*)`
/// group counts of every `UserID` returned by Bifrost across all runs of Q17.
///
/// # Errors
///
/// Returns an error if the DataFusion reference query fails or a returned
/// `UserID` cannot be parsed as an integer.
pub(super) async fn fetch_q17_reference_groups(
    ctx: &SessionContext,
    captured_runs: &[(usize, &[Vec<String>])],
) -> Result<std::collections::HashMap<(String, String), String>, String> {
    let mut user_ids = std::collections::BTreeSet::new();
    for (_, rows) in captured_runs {
        for row in *rows {
            if let Some(uid_str) = row.first() {
                let uid: i64 = uid_str
                    .parse()
                    .map_err(|error| format!("invalid Q17 UserID {uid_str:?}: {error}"))?;
                user_ids.insert(uid);
            }
        }
    }
    if user_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let in_list = user_ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let ref_sql = format!(
        r#"SELECT "UserID", "SearchPhrase", COUNT(*) FROM hits WHERE "UserID" IN ({in_list}) GROUP BY "UserID", "SearchPhrase""#
    );
    let batches = ctx
        .sql(&ref_sql)
        .await
        .map_err(|error| format!("DataFusion plan Q17 reference: {error}"))?
        .collect()
        .await
        .map_err(|error| format!("DataFusion exec Q17 reference: {error}"))?;
    let rows = canonical_rows(&batches)?;
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        if row.len() >= 3 {
            map.insert((row[0].clone(), row[1].clone()), row[2].clone());
        }
    }
    Ok(map)
}

/// Queries local DataFusion for all `(EventTime, SearchPhrase)` rows up to and
/// including the `expected_len`-th `EventTime` boundary for Q24.
///
/// # Errors
///
/// Returns an error if either DataFusion reference query fails or the boundary
/// `EventTime` cannot be parsed.
pub(super) async fn fetch_q24_reference_boundary(
    ctx: &SessionContext,
    expected_len: usize,
) -> Result<Vec<(String, String)>, String> {
    if expected_len == 0 {
        return Ok(Vec::new());
    }
    let top_sql = format!(
        r#"SELECT "EventTime", "SearchPhrase" FROM hits WHERE "SearchPhrase" <> '' ORDER BY "EventTime" LIMIT {expected_len}"#
    );
    let top_batches = ctx
        .sql(&top_sql)
        .await
        .map_err(|error| format!("DataFusion plan Q24 boundary: {error}"))?
        .collect()
        .await
        .map_err(|error| format!("DataFusion exec Q24 boundary: {error}"))?;
    let top_rows = canonical_rows(&top_batches)?;
    let Some(boundary_str) = top_rows.last().and_then(|r| r.first()) else {
        return Ok(Vec::new());
    };
    let boundary: i64 = boundary_str
        .parse()
        .map_err(|error| format!("invalid Q24 boundary EventTime {boundary_str:?}: {error}"))?;
    let pool_sql = format!(
        r#"SELECT "EventTime", "SearchPhrase" FROM hits WHERE "SearchPhrase" <> '' AND "EventTime" <= {boundary} ORDER BY "EventTime""#
    );
    let pool_batches = ctx
        .sql(&pool_sql)
        .await
        .map_err(|error| format!("DataFusion plan Q24 pool: {error}"))?
        .collect()
        .await
        .map_err(|error| format!("DataFusion exec Q24 pool: {error}"))?;
    let pool_rows = canonical_rows(&pool_batches)?;
    Ok(pool_rows
        .into_iter()
        .filter(|r| r.len() >= 2)
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect())
}

/// Queries local DataFusion for all rows matching any boundary sort-key value
/// in `boundary_keys` from `sql` with its trailing `LIMIT`/`OFFSET` clause
/// removed, so tied boundary rows returned by Bifrost can be checked against
/// the true reference boundary multiset.
///
/// # Errors
///
/// Returns an error if `sql` has no trailing `LIMIT` clause, the sort column is
/// absent from `df_batches`, or the DataFusion reference query fails.
pub(super) async fn fetch_ordered_boundary_pool(
    ctx: &SessionContext,
    sql: &str,
    key_col: usize,
    df_batches: &[RecordBatch],
    boundary_keys: &[String],
) -> Result<Vec<Vec<String>>, String> {
    if boundary_keys.is_empty() {
        return Ok(Vec::new());
    }
    let Some(batch) = df_batches.first() else {
        return Ok(Vec::new());
    };
    let field = batch
        .schema()
        .fields()
        .get(key_col)
        .cloned()
        .ok_or_else(|| format!("boundary sort column index {key_col} out of range"))?;
    let upper = sql.to_ascii_uppercase();
    let limit_pos = upper
        .rfind(" LIMIT ")
        .ok_or_else(|| format!("ordered boundary query missing trailing LIMIT clause: {sql}"))?;
    let inner_sql = sql[..limit_pos].trim().trim_end_matches(';');
    let escaped_col = field.name().replace('"', "\"\"");
    let is_numeric = matches!(
        field.data_type(),
        arrow::datatypes::DataType::Int8
            | arrow::datatypes::DataType::Int16
            | arrow::datatypes::DataType::Int32
            | arrow::datatypes::DataType::Int64
            | arrow::datatypes::DataType::UInt8
            | arrow::datatypes::DataType::UInt16
            | arrow::datatypes::DataType::UInt32
            | arrow::datatypes::DataType::UInt64
            | arrow::datatypes::DataType::Float16
            | arrow::datatypes::DataType::Float32
            | arrow::datatypes::DataType::Float64
            | arrow::datatypes::DataType::Decimal128(_, _)
            | arrow::datatypes::DataType::Decimal256(_, _)
    );
    let mut predicates = Vec::with_capacity(boundary_keys.len());
    for key in boundary_keys {
        if key.is_empty() && is_numeric {
            predicates.push(format!(r#""{escaped_col}" IS NULL"#));
        } else if is_numeric {
            predicates.push(format!(r#""{escaped_col}" = {key}"#));
        } else {
            let escaped_val = key.replace('\'', "''");
            predicates.push(format!(r#""{escaped_col}" = '{escaped_val}'"#));
        }
    }
    let pool_sql = format!(
        "SELECT * FROM ({inner_sql}) AS _cb_ref WHERE {}",
        predicates.join(" OR ")
    );
    let batches = ctx
        .sql(&pool_sql)
        .await
        .map_err(|error| format!("DataFusion plan boundary pool: {error}"))?
        .collect()
        .await
        .map_err(|error| format!("DataFusion exec boundary pool: {error}"))?;
    canonical_rows(&batches)
}

/// Validates every captured run of a standard ClickBench query against
/// DataFusion's reference rows (and an optional boundary tie pool for ordered
/// `LIMIT`/`OFFSET` queries).
///
/// # Errors
///
/// Returns an error naming the failing run index when any cold or warm run
/// disagrees with `df_rows`.
pub(super) fn verify_all_runs(
    query_id: usize,
    bf_col_names: &[String],
    df_col_names: &[String],
    run_rows: &[Option<Vec<Vec<String>>>],
    df_rows: &[Vec<String>],
    boundary_pool: Option<&[Vec<String>]>,
) -> Result<(), String> {
    for (run_idx, maybe_rows) in run_rows.iter().enumerate() {
        let Some(bifrost_rows) = maybe_rows else {
            continue;
        };
        let aligned = align_rows_by_column_name(query_id, bf_col_names, bifrost_rows, df_col_names);
        verify_query_rows(query_id, df_col_names, &aligned, df_rows, boundary_pool)
            .map_err(|err| format!("run {}: {err}", run_idx + 1))?;
    }
    Ok(())
}

/// Validates Q17 (`GROUP BY "UserID", "SearchPhrase" LIMIT 10`) by verifying
/// exact row count, distinct group keys, and exact group-count membership in
/// DataFusion's reference groups.
///
/// # Errors
///
/// Returns an error if row count differs, duplicate `(UserID, SearchPhrase)`
/// groups appear, or any returned group/count is absent from
/// `reference_groups`.
pub(super) fn verify_q17_membership(
    bifrost_rows: &[Vec<String>],
    reference_groups: &std::collections::HashMap<(String, String), String>,
    expected_len: usize,
) -> Result<(), String> {
    if bifrost_rows.len() != expected_len {
        return Err(format!(
            "verification mismatch on Q17: Bifrost returned {} rows, expected {expected_len}",
            bifrost_rows.len()
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(bifrost_rows.len());
    for (idx, row) in bifrost_rows.iter().enumerate() {
        if row.len() != 3 {
            return Err(format!(
                "verification mismatch on Q17 row {idx}: expected 3 columns, got {}",
                row.len()
            ));
        }
        let key = (row[0].clone(), row[1].clone());
        if !seen.insert(key.clone()) {
            return Err(format!(
                "verification mismatch on Q17 row {idx}: duplicate group key {key:?}"
            ));
        }
        match reference_groups.get(&key) {
            Some(expected_count) if cells_match(&row[2], expected_count) => {}
            Some(expected_count) => {
                return Err(format!(
                    "verification mismatch on Q17 row {idx} key {key:?}: Bifrost count={:?}, DataFusion count={expected_count:?}",
                    row[2]
                ));
            }
            None => {
                return Err(format!(
                    "verification mismatch on Q17 row {idx}: group {key:?} does not exist in DataFusion reference"
                ));
            }
        }
    }
    Ok(())
}

/// Validates Q24 (`SELECT "SearchPhrase" ... ORDER BY "EventTime" LIMIT 10`)
/// against all `(EventTime, SearchPhrase)` rows up to the boundary `EventTime`.
///
/// Every non-boundary `EventTime` group must appear in exact `EventTime` order
/// (with arbitrary tie order within an equal `EventTime`), and any remaining
/// slots at the boundary `EventTime` must be drawn from the boundary multiset.
///
/// # Errors
///
/// Returns an error if row count differs, any non-boundary `EventTime` group
/// is out of order or missing, or any boundary value is fabricated.
pub(super) fn verify_q24_ordered_boundary(
    bifrost_rows: &[Vec<String>],
    reference_timed_rows: &[(String, String)],
    expected_len: usize,
) -> Result<(), String> {
    if bifrost_rows.len() != expected_len {
        return Err(format!(
            "verification mismatch on Q24: Bifrost returned {} rows, expected {expected_len}",
            bifrost_rows.len()
        ));
    }
    if expected_len == 0 {
        return Ok(());
    }
    let Some((boundary_time, _)) = reference_timed_rows.last() else {
        return Err("Q24 reference boundary is empty for non-empty result".to_owned());
    };

    // Group reference rows by consecutive equal EventTime.
    let mut offset = 0_usize;
    let mut idx = 0_usize;
    while idx < reference_timed_rows.len() && offset < bifrost_rows.len() {
        let group_time = &reference_timed_rows[idx].0;
        let mut end = idx;
        while end < reference_timed_rows.len() && &reference_timed_rows[end].0 == group_time {
            end += 1;
        }
        let group_phrases: Vec<&str> = reference_timed_rows[idx..end]
            .iter()
            .map(|(_, phrase)| phrase.as_str())
            .collect();
        if group_time == boundary_time {
            let mut remaining: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for phrase in group_phrases {
                *remaining.entry(phrase).or_insert(0) += 1;
            }
            for (slot, row) in bifrost_rows[offset..].iter().enumerate() {
                let phrase = row.first().map_or("", String::as_str);
                match remaining.get_mut(phrase) {
                    Some(count) if *count > 0 => *count -= 1,
                    _ => {
                        return Err(format!(
                            "verification mismatch on Q24 boundary row {}: {phrase:?} is not in EventTime={boundary_time} candidate pool",
                            offset + slot
                        ));
                    }
                }
            }
            offset = bifrost_rows.len();
        } else {
            let group_len = group_phrases.len();
            if offset + group_len > bifrost_rows.len() {
                return Err(format!(
                    "verification mismatch on Q24: non-boundary EventTime={group_time} group exceeds limit"
                ));
            }
            let mut bf_group: Vec<&str> = bifrost_rows[offset..offset + group_len]
                .iter()
                .map(|r| r.first().map_or("", String::as_str))
                .collect();
            let mut ref_group = group_phrases;
            bf_group.sort_unstable();
            ref_group.sort_unstable();
            if bf_group != ref_group {
                return Err(format!(
                    "verification mismatch on Q24 EventTime={group_time} group: Bifrost={bf_group:?}, DataFusion={ref_group:?}"
                ));
            }
            offset += group_len;
        }
        idx = end;
    }
    if offset != bifrost_rows.len() {
        return Err(format!(
            "verification mismatch on Q24: only verified {offset} of {} rows",
            bifrost_rows.len()
        ));
    }
    Ok(())
}

/// Strictly compares Bifrost's query output against DataFusion's reference output.
///
/// - Uses exact equality for integers, strings, dates, and nulls, and `1e-9`
///   relative tolerance for floating-point values (`AVG`).
/// - For `Q26` (`ORDER BY "EventTime", "SearchPhrase" LIMIT 10`), the projected
///   column is the final tiebreaker, so exact row-for-row order is required.
/// - For ordered queries (`Q7..=Q16`, `Q18`, `Q21..=Q23`, `Q25`, `Q27`, `Q28`,
///   `Q30..=Q42`), ordering is verified **before** any multiset comparison: the
///   sort-key column sequence must match in exact order, and every non-boundary
///   equal-sort-key group must match as a multiset.
/// - For unordered non-`LIMIT` queries (`Q0..=Q6`, `Q19`, `Q20`, `Q29`), every
///   row and cell must match (as a multiset).
/// - `Q17` and `Q24` are validated separately via [`verify_q17_membership`] and
///   [`verify_q24_ordered_boundary`].
///
/// # Errors
///
/// Returns an error describing the first ordering, row-count, or cell mismatch.
pub(super) fn verify_query_rows(
    query_id: usize,
    col_names: &[String],
    bifrost_rows: &[Vec<String>],
    df_rows: &[Vec<String>],
    boundary_pool: Option<&[Vec<String>]>,
) -> Result<(), String> {
    if bifrost_rows.len() != df_rows.len() {
        return Err(format!(
            "verification mismatch on Q{query_id}: Bifrost returned {} rows, DataFusion returned {} rows",
            bifrost_rows.len(),
            df_rows.len()
        ));
    }
    if bifrost_rows.is_empty() {
        return Ok(());
    }

    // Fast path: exact row-for-row match (with float tolerance).
    if bifrost_rows
        .iter()
        .zip(df_rows.iter())
        .all(|(bf, df)| row_cells_match(bf, df))
    {
        return Ok(());
    }

    // Q26 projects only SearchPhrase and orders by (EventTime, SearchPhrase),
    // making its output 100% deterministic in exact order.
    if query_id == 26 {
        return Err(format!(
            "verification mismatch on Q26 (deterministic order): Bifrost={bifrost_rows:?}, DataFusion={df_rows:?}"
        ));
    }

    // Check ordering BEFORE unordered multiset equality for every ordered query
    // so reversed or mis-ordered results are always rejected.
    if let Some((key_col, has_limit, has_offset)) = ordered_sort_key_column(query_id, col_names) {
        for (idx, (bf, df)) in bifrost_rows.iter().zip(df_rows.iter()).enumerate() {
            let bf_key = bf.get(key_col).map_or("", String::as_str);
            let df_key = df.get(key_col).map_or("", String::as_str);
            if !cells_match(bf_key, df_key) {
                return Err(format!(
                    "verification mismatch on Q{query_id} row {idx} sort key (col {key_col}): Bifrost={bf_key:?}, DataFusion={df_key:?}"
                ));
            }
        }
        let first_key = df_rows
            .first()
            .and_then(|r| r.get(key_col))
            .map_or("", String::as_str);
        let last_key = df_rows
            .last()
            .and_then(|r| r.get(key_col))
            .map_or("", String::as_str);
        // Validate every non-boundary equal-sort-key group as a multiset.
        let mut start = 0_usize;
        while start < df_rows.len() {
            let group_key = df_rows[start].get(key_col).map_or("", String::as_str);
            let mut end = start + 1;
            while end < df_rows.len()
                && cells_match(
                    df_rows[end].get(key_col).map_or("", String::as_str),
                    group_key,
                )
            {
                end += 1;
            }
            let is_top_boundary = has_offset && cells_match(group_key, first_key);
            let is_bottom_boundary = has_limit && cells_match(group_key, last_key);
            let group_matches = sorted_rows_match(&bifrost_rows[start..end], &df_rows[start..end]);
            if !group_matches {
                let valid_boundary_selection = (is_top_boundary || is_bottom_boundary)
                    && boundary_pool
                        .is_some_and(|pool| rows_are_submultiset(&bifrost_rows[start..end], pool));
                if !valid_boundary_selection {
                    return Err(format!(
                        "verification mismatch on Q{query_id} sort-key group {group_key:?}: Bifrost={:?}, DataFusion={:?}",
                        &bifrost_rows[start..end],
                        &df_rows[start..end]
                    ));
                }
            }
            start = end;
        }
        return Ok(());
    }

    // Unordered non-LIMIT queries may return rows in any order.
    if sorted_rows_match(bifrost_rows, df_rows) {
        return Ok(());
    }

    Err(format!(
        "verification mismatch on Q{query_id}: Bifrost={bifrost_rows:?}, DataFusion={df_rows:?}"
    ))
}

/// Returns `Some((sort_key_col_index, has_limit, has_offset))` for ordered
/// ClickBench queries whose sort key is projected in the output.
pub(super) fn ordered_sort_key_column(
    query_id: usize,
    col_names: &[String],
) -> Option<(usize, bool, bool)> {
    match query_id {
        7 => Some((1, false, false)),
        8 | 10 | 12 | 13 | 15 | 27 | 28 | 33 | 36 | 37 => Some((1, true, false)),
        9 | 11 | 14 | 16 | 21 | 30 | 31 | 32 | 34 => Some((2, true, false)),
        18 | 22 => Some((3, true, false)),
        23 => col_names
            .iter()
            .position(|name| name == "EventTime")
            .map(|idx| (idx, true, false)),
        25 => Some((0, true, false)),
        35 => Some((4, true, false)),
        38 => Some((1, true, true)),
        39 => Some((5, true, true)),
        40 | 41 => Some((2, true, true)),
        42 => Some((0, true, true)),
        _ => None,
    }
}

/// Compares two formatted cells with exact equality for non-floats and `1e-9`
/// relative tolerance for floating-point strings.
pub(super) fn cells_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let is_float = |s: &str| s.contains('.') || s.contains('e') || s.contains('E');
    if is_float(a)
        && is_float(b)
        && let (Ok(fa), Ok(fb)) = (a.parse::<f64>(), b.parse::<f64>())
        && fa.is_finite()
        && fb.is_finite()
    {
        let scale = fa.abs().max(fb.abs()).max(1.0);
        return (fa - fb).abs() <= 1e-9 * scale;
    }
    false
}

/// Reports whether every row in `candidate` matches a distinct unused row in
/// `pool` (respecting floating-point tolerance via [`row_cells_match`]).
pub(super) fn rows_are_submultiset(candidate: &[Vec<String>], pool: &[Vec<String>]) -> bool {
    let mut used = vec![false; pool.len()];
    for cand in candidate {
        let Some(pos) = pool
            .iter()
            .enumerate()
            .position(|(idx, ref_row)| !used[idx] && row_cells_match(cand, ref_row))
        else {
            return false;
        };
        used[pos] = true;
    }
    true
}

/// Reports whether two rows have identical length and every cell matches.
pub(super) fn row_cells_match(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| cells_match(x, y))
}

/// Reports whether two row slices match as multisets (with `cells_match`).
pub(super) fn sorted_rows_match(a: &[Vec<String>], b: &[Vec<String>]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut sa = a.to_vec();
    let mut sb = b.to_vec();
    sa.sort();
    sb.sort();
    sa.iter()
        .zip(sb.iter())
        .all(|(ra, rb)| row_cells_match(ra, rb))
}

/// Shared inputs for rendering ClickBench JSON and Markdown reports.
pub(crate) struct ReportContext<'a> {
    pub(crate) host: &'a Host,
    pub(crate) commit: &'a str,
    pub(crate) dirty: bool,
    pub(crate) config: &'a ClickBenchConfig,
    pub(crate) load: &'a LoadMetrics,
    pub(crate) timings: &'a [QueryTiming],
    pub(crate) profile_note: &'a ProfileNote,
    pub(crate) verified: bool,
    pub(crate) failures: &'a [String],
}

/// Reads the current git HEAD SHA and dirty status.
pub(super) fn git_revision(root: &Path) -> Result<(String, bool), String> {
    let head = std::process::Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--short=10", "HEAD"])
        .output()
        .map_err(|error| format!("git rev-parse: {error}"))?;
    let commit = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    let status = std::process::Command::new("git")
        .current_dir(root)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|error| format!("git status: {error}"))?;
    let dirty = !status.stdout.is_empty();
    Ok((commit, dirty))
}

/// Converts bytes to GiB as `f64`.
pub(crate) fn to_gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

/// Merges server-reported portable `current_rss_bytes` and `peak_rss_bytes`
/// from settled [`WorkDiagnosticsReport`] records into each matching
/// [`QueryTiming`], keeping the monotonic maximum for `peak_rss_bytes`.
pub(super) fn merge_work_diagnostics_rss(
    timings: &mut [QueryTiming],
    report: &WorkDiagnosticsReport,
) {
    let mut running_peak: Option<u64> = None;
    for timing in timings {
        let mut diag_current: Option<u64> = None;
        let mut diag_peak: Option<u64> = None;
        for rep in report
            .repetitions
            .iter()
            .filter(|r| r.query_id == timing.query_id)
        {
            if let Some(curr) = rep.counts.current_rss_bytes {
                diag_current = Some(curr);
            }
            if let Some(peak) = rep.counts.peak_rss_bytes {
                diag_peak = Some(diag_peak.map_or(peak, |prev| prev.max(peak)));
            }
        }
        if diag_current.is_some() || diag_peak.is_some() || running_peak.is_some() {
            let entry = timing.rss.get_or_insert_with(QueryRssMetrics::default);
            if diag_current.is_some() {
                entry.current_rss_bytes = diag_current;
            }
            for candidate in [entry.peak_rss_bytes, entry.current_rss_bytes, diag_peak]
                .into_iter()
                .flatten()
            {
                running_peak = Some(running_peak.map_or(candidate, |prev| prev.max(candidate)));
            }
            entry.peak_rss_bytes = running_peak;
        }
    }
}

/// Builds the ClickBench-compatible JSON result document.
pub(crate) fn build_result_json(ctx: &ReportContext<'_>) -> ClickBenchResultJson {
    let mut matrix: Vec<Vec<Option<f64>>> = vec![vec![None; ctx.config.runs]; TOTAL_QUERIES];
    let mut query_rss: Vec<Option<QueryRssMetrics>> = vec![None; TOTAL_QUERIES];
    let mut server_current_rss_bytes: Option<u64> = None;
    let mut server_peak_rss_bytes: Option<u64> = None;
    for timing in ctx.timings {
        if timing.query_id < TOTAL_QUERIES {
            matrix[timing.query_id].clone_from(&timing.run_secs);
            query_rss[timing.query_id] = timing.rss;
        }
        if let Some(rss) = timing.rss {
            if let Some(curr) = rss.current_rss_bytes {
                server_current_rss_bytes = Some(curr);
                server_peak_rss_bytes =
                    Some(server_peak_rss_bytes.map_or(curr, |prev| prev.max(curr)));
            }
            if let Some(peak) = rss.peak_rss_bytes {
                server_peak_rss_bytes =
                    Some(server_peak_rss_bytes.map_or(peak, |prev| prev.max(peak)));
            }
        }
    }

    let (pod_vcpus, pod_mem_bytes) = effective_server_pod_budget(ctx.host);
    ClickBenchResultJson {
        system: "Bifrost".to_owned(),
        date: Utc::now().format("%Y-%m-%d").to_string(),
        machine: ctx.host.describe(),
        cluster_size: 1,
        comment: format!(
            "Wyrd Bifrost ({} vCPU / {} GiB pod, {}, {}/{} partitions, {}, commit {}{})",
            pod_vcpus,
            pod_mem_bytes >> 30,
            ctx.load.storage_format,
            ctx.config.files,
            TOTAL_PARTITIONS,
            if ctx.config.tuned {
                "tuned: sorted + Bloom"
            } else {
                "default: unsorted"
            },
            ctx.commit,
            if ctx.dirty { "-dirty" } else { "" }
        ),
        tags: vec![
            "rust".to_owned(),
            "iceberg".to_owned(),
            ctx.load.storage_format.clone(),
            "datafusion".to_owned(),
        ],
        load_time: ctx.load.load_time_secs,
        data_size: ctx.load.total_disk_bytes,
        result: matrix,
        wyrd: WyrdMetadata {
            commit: ctx.commit.to_owned(),
            dirty: ctx.dirty,
            files: ctx.config.files,
            server_vcpus: pod_vcpus,
            server_memory_gib: pod_mem_bytes >> 30,
            rows_loaded: ctx.load.rows_loaded,
            rows_per_sec: ctx.load.rows_per_sec,
            live_data_bytes: ctx.load.data_size_bytes,
            published_objects: ctx.load.published_objects,
            live_vortex_bytes: ctx.load.live_vortex_bytes,
            live_vortex_objects: ctx.load.live_vortex_objects,
            live_parquet_bytes: ctx.load.live_parquet_bytes,
            live_parquet_objects: ctx.load.live_parquet_objects,
            total_disk_bytes: ctx.load.total_disk_bytes,
            total_vortex_bytes: ctx.load.total_vortex_bytes,
            total_vortex_objects: ctx.load.total_vortex_objects,
            verified: ctx.verified,
            tuned: ctx.config.tuned,
            profile_mode: (!ctx.config.mode.official_latency_eligible())
                .then(|| ctx.config.mode.slug().to_owned()),
            profile_notes: ctx.profile_note.notes.clone(),
            server_current_rss_bytes,
            server_peak_rss_bytes,
            query_rss,
            failures: ctx.failures.to_vec(),
        },
    }
}

/// Resolves the effective server `(vcpus, memory_bytes)` pod budget from the
/// same environment contract [`LocalServer`] applies on boot:
/// `WYRD_USE_NATIVE_RESOURCES=1` reports the host's native CPU and RAM;
/// otherwise explicit `WYRD_CPU_LIMIT` / `WYRD_MEMORY_LIMIT_BYTES` overrides
/// take precedence over the default `SERVER_VCPUS` / `SERVER_MEMORY_BYTES` pod.
pub(super) fn effective_server_pod_budget(host: &Host) -> (usize, u64) {
    let use_native = std::env::var("WYRD_USE_NATIVE_RESOURCES")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if use_native {
        return (host.cpus, host.memory_bytes);
    }
    let vcpus = std::env::var("WYRD_CPU_LIMIT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(SERVER_VCPUS);
    let mem_bytes = std::env::var("WYRD_MEMORY_LIMIT_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(SERVER_MEMORY_BYTES);
    (vcpus, mem_bytes)
}

/// Renders the human-readable Markdown summary table (`summary.md`).
pub(super) fn render_summary_markdown(ctx: &ReportContext<'_>) -> String {
    render_summary_markdown_with_diagnostics(ctx, None)
}

/// Renders the human-readable Markdown summary table (`summary.md`), including
/// a `Work Diagnostics` section and Cold/Warm/4-Family-Memory tables when
/// CPU diagnostic profiling or `--diagnostics` is active.
pub(super) fn render_summary_markdown_with_diagnostics(
    ctx: &ReportContext<'_>,
    work_diagnostics: Option<&WorkDiagnosticsReport>,
) -> String {
    let generated = work_diagnostics.map(|report| {
        let mem = FourMemoryFamiliesReport::from_work_diagnostics(report);
        let prov = ReportProvenance {
            candidate_source: report
                .source_provenance
                .clone()
                .unwrap_or_else(|| "work_diagnostics.json".to_owned()),
            work_schema_version: report.schema_version,
            commit: Some(ctx.commit.to_owned()),
            dirty: Some(ctx.dirty),
            capture_mode: ctx.config.mode.slug().to_owned(),
            control_source: None,
        };
        build_work_and_memory_report(ctx.timings, report, mem, prov, None)
    });
    render_summary_markdown_with_reports(ctx, work_diagnostics, generated.as_ref())
}

/// Renders the human-readable Markdown summary table (`summary.md`) with
/// optional precomputed Cold/Warm/4-Family-Memory/Delta report sections.
pub(super) fn render_summary_markdown_with_reports(
    ctx: &ReportContext<'_>,
    work_diagnostics: Option<&WorkDiagnosticsReport>,
    work_and_memory: Option<&ClickBenchWorkAndMemoryReport>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# ClickBench — Wyrd Bifrost\n");
    let _ = writeln!(
        out,
        "- **Commit:** `{}`{}",
        ctx.commit,
        if ctx.dirty { " (dirty)" } else { "" }
    );
    let (pod_vcpus, pod_mem_bytes) = effective_server_pod_budget(ctx.host);
    let _ = writeln!(out, "- **Host:** {}", ctx.host.describe());
    let _ = writeln!(
        out,
        "- **Pod budget:** {} vCPU / {} GiB",
        pod_vcpus,
        pod_mem_bytes >> 30
    );
    let _ = writeln!(
        out,
        "- **Dataset:** {}/{} partitions (`{}` rows){}",
        ctx.config.files,
        TOTAL_PARTITIONS,
        ctx.load.rows_loaded,
        if ctx.config.tuned {
            " — **tuned** (`Balanced` Vortex / `LZ4_RAW` Parquet, sorted by `CounterID, EventDate, UserID, EventTime`, Bloom filters)"
        } else {
            ""
        }
    );
    let _ = writeln!(
        out,
        "- **Load time:** {:.2} s ({:.0} rows/s)",
        ctx.load.load_time_secs, ctx.load.rows_per_sec
    );
    let _ = writeln!(
        out,
        "- **Live {} size:** {:.2} GiB ({} objects; live Vortex: {:.2} GiB / {} objects, live Parquet: {:.2} GiB / {} objects)",
        ctx.load.storage_format,
        to_gib(ctx.load.data_size_bytes),
        ctx.load.published_objects,
        to_gib(ctx.load.live_vortex_bytes),
        ctx.load.live_vortex_objects,
        to_gib(ctx.load.live_parquet_bytes),
        ctx.load.live_parquet_objects,
    );
    let _ = writeln!(
        out,
        "- **Total disk footprint:** {:.2} GiB (total Vortex on disk: {:.2} GiB / {} objects)",
        to_gib(ctx.load.total_disk_bytes),
        to_gib(ctx.load.total_vortex_bytes),
        ctx.load.total_vortex_objects,
    );
    let _ = writeln!(
        out,
        "- **Runs per query:** {} (1 cold + {} hot)",
        ctx.config.runs,
        ctx.config.runs.saturating_sub(1)
    );
    let _ = writeln!(out, "- **DataFusion verified:** {}", ctx.verified);
    if let Some(mode) = ctx.config.mode.profile_mode() {
        let _ = writeln!(out, "- **Profile mode:** `{mode:?}` (diagnostic)");
    } else if !ctx.config.mode.official_latency_eligible() {
        let _ = writeln!(
            out,
            "- **Measurement mode:** `{}` (diagnostic; not official latency eligible)",
            ctx.config.mode.slug()
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "| Query | Rows | Cold (ms) | Hot 1 (ms) | Hot 2 (ms) | Best Hot (ms) | Status |"
    );
    let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|---|");

    let mut cold_sum = 0.0_f64;
    let mut hot_sum = 0.0_f64;
    let mut cold_log_sum = 0.0_f64;
    let mut hot_log_sum = 0.0_f64;
    let mut cold_ok = 0_usize;
    let mut hot_ok = 0_usize;

    for t in ctx.timings {
        let rows = t.rows.map_or_else(|| "-".to_owned(), |r| r.to_string());
        let fmt_ms = |opt: Option<f64>| {
            opt.map_or_else(|| "-".to_owned(), |s| format!("{:.1}", s * 1_000.0))
        };
        let cold = t.cold_secs();
        let hot1 = t.run_secs.get(1).copied().flatten();
        let hot2 = t.run_secs.get(2).copied().flatten();
        let best_hot = t.best_hot_secs();
        if let Some(c) = cold {
            cold_sum += c;
            cold_log_sum += c.max(1e-6).ln();
            cold_ok += 1;
        }
        if let Some(h) = best_hot {
            hot_sum += h;
            hot_log_sum += h.max(1e-6).ln();
            hot_ok += 1;
        }
        let status = t
            .error
            .as_ref()
            .map_or_else(|| "OK".to_owned(), |e| format!("ERR: {e}"));
        let _ = writeln!(
            out,
            "| Q{:02} | {} | {} | {} | {} | {} | {} |",
            t.query_id,
            rows,
            fmt_ms(cold),
            fmt_ms(hot1),
            fmt_ms(hot2),
            fmt_ms(best_hot),
            status
        );
    }

    let _ = writeln!(out);
    if cold_ok > 0 {
        let cold_geomean_ms = (cold_log_sum / cold_ok as f64).exp() * 1_000.0;
        let _ = writeln!(
            out,
            "- **Cold total ({cold_ok}/{}):** {:.2} s (geomean: {cold_geomean_ms:.1} ms)",
            ctx.timings.len(),
            cold_sum
        );
    }
    if hot_ok > 0 {
        let hot_geomean_ms = (hot_log_sum / hot_ok as f64).exp() * 1_000.0;
        let _ = writeln!(
            out,
            "- **Best-hot total ({hot_ok}/{}):** {:.2} s (geomean: {hot_geomean_ms:.1} ms)",
            ctx.timings.len(),
            hot_sum
        );
    }
    if !ctx.profile_note.notes.is_empty() {
        let _ = writeln!(out, "\n### Profile Notes");
        for note in &ctx.profile_note.notes {
            let _ = writeln!(out, "- {note}");
        }
    }
    if ctx.config.work_diagnostics_enabled() {
        out.push_str(&render_work_diagnostics_markdown(work_diagnostics));
        if let Some(wm) = work_and_memory {
            out.push_str(&render_work_and_memory_markdown(wm));
        }
    }
    out
}

/// Renders a concise per-query console diagnostics table when `--diagnostics`
/// is passed, pairing each query's best latency with its substrate counters
/// and per-stage millisecond timings.
#[must_use]
pub(super) fn render_diagnostics_console_table(
    timings: &[QueryTiming],
    report: &WorkDiagnosticsReport,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\n### Query Substrate Diagnostics");
    let _ = writeln!(
        out,
        "| Query | Best (ms) | Scans | Files | Segments | Bytes | Hashes | DictMat | Sched (ms) | Decode (ms) | Ingest (ms) | Merge (ms) |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for timing in timings {
        let best_ms = timing
            .best_hot_secs()
            .map_or_else(|| "-".to_owned(), |s| format!("{:.1}", s * 1_000.0));
        let rep = timing
            .best_run_idx()
            .and_then(|run_idx| report.repetition_for_query(timing.query_id, run_idx));
        if let Some(rep) = rep
            && matches!(
                rep.status,
                EvidenceStatus::Complete | EvidenceStatus::Partial
            )
        {
            let c = &rep.counts;
            let count = |v: Option<u64>| v.map_or_else(|| "-".to_owned(), |n| n.to_string());
            let ms = |v: Option<u64>| {
                v.map_or_else(
                    || "-".to_owned(),
                    |ns| format!("{:.2}", ns as f64 / 1_000_000.0),
                )
            };
            let _ = writeln!(
                out,
                "| Q{:02} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                timing.query_id,
                best_ms,
                count(c.scans_built),
                count(c.files_opened),
                count(c.segments_scanned),
                count(c.bytes_read),
                count(c.hashes_computed),
                count(c.dict_slices_materialized),
                ms(c.scan_schedule_ns),
                ms(c.decode_ns),
                ms(c.ingest_ns),
                ms(c.merge_ns),
            );
        } else {
            let _ = writeln!(
                out,
                "| Q{:02} | {} | - | - | - | - | - | - | - | - | - | - |",
                timing.query_id, best_ms
            );
        }
    }
    out
}

/// Flushes a finished run's evidence, then decides qualification.
///
/// `result.json` and `summary.md` are written and the summary, `console`
/// diagnostics, and artifact paths are printed before anything can fail the
/// run, so a dirty teardown still leaves its evidence. A `stop_error` (the
/// server exited unsuccessfully, for example on a fatal shutdown residual)
/// then fails qualification, as does `work_diagnostics` evidence that is
/// incomplete for any repetition; otherwise query failures map to exit code
/// `2`.
///
/// # Errors
///
/// Returns an error when an artifact cannot be serialized or written, or
/// once every artifact is flushed, carries `stop_error` or names the
/// repetitions whose work diagnostics are incomplete.
pub(super) fn publish_and_qualify(
    out_dir: &Path,
    result_json: &ClickBenchResultJson,
    summary_md: &str,
    console: &str,
    work_diagnostics: Option<(&Path, &WorkDiagnosticsReport)>,
    stop_error: Option<String>,
    queries_failed: bool,
) -> Result<u8, String> {
    let json_path = out_dir.join("result.json");
    let md_path = out_dir.join("summary.md");
    let json = serde_json::to_string_pretty(result_json)
        .map_err(|error| format!("serialize result.json: {error}"))?;
    fs::write(&json_path, json)
        .map_err(|error| format!("write {}: {error}", json_path.display()))?;
    fs::write(&md_path, summary_md)
        .map_err(|error| format!("write {}: {error}", md_path.display()))?;

    print!("{summary_md}{console}");
    println!();
    println!("result:  {}", json_path.display());
    println!("summary: {}", md_path.display());
    if let Some((path, _)) = work_diagnostics {
        println!("work:    {}", path.display());
    }

    if let Some(error) = stop_error {
        return Err(format!("stop wyrd-server after queries: {error}"));
    }
    if let Some(defect) = work_diagnostics.and_then(|(_, report)| report.incomplete()) {
        return Err(format!("work diagnostics incomplete: {defect}"));
    }
    Ok(if queries_failed { 2 } else { 0 })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::{ClickBenchMode, ClickBenchRunMode};
    use super::*;

    #[test]
    fn verify_query_rows_fails_on_value_mismatch_and_handles_float_and_limit_ties() {
        let r = |vals: &[&str]| -> Vec<String> { vals.iter().map(|s| (*s).to_owned()).collect() };

        // Exact scalar mismatch hard-fails.
        assert!(verify_query_rows(0, &[], &[r(&["100"])], &[r(&["101"])], None).is_err());

        // Float AVG within 1e-9 passes; larger drift hard-fails.
        assert!(
            verify_query_rows(
                3,
                &[],
                &[r(&["1234567890.1234567"])],
                &[r(&["1234567890.1234569"])],
                None,
            )
            .is_ok()
        );
        assert!(verify_query_rows(3, &[], &[r(&["100.0"])], &[r(&["100.5"])], None).is_err());

        // ORDER BY c DESC LIMIT tie at boundary: valid selection from the
        // reference boundary pool passes, while fabricated non-sort-key cells
        // or excess duplicates fail.
        let bf = vec![r(&["1", "10", "50"]), r(&["2", "20", "5"])];
        let df = vec![r(&["1", "10", "50"]), r(&["9", "99", "5"])];
        let boundary_pool = vec![r(&["9", "99", "5"]), r(&["2", "20", "5"])];
        assert!(verify_query_rows(30, &[], &bf, &df, Some(&boundary_pool)).is_ok());
        assert!(
            verify_query_rows(30, &[], &bf, &df, None).is_err(),
            "boundary mismatch without reference pool must fail"
        );
        let fabricated_boundary = vec![r(&["1", "10", "50"]), r(&["999", "fabricated", "5"])];
        assert!(
            verify_query_rows(30, &[], &fabricated_boundary, &df, Some(&boundary_pool)).is_err(),
            "fabricated non-sort-key cells at LIMIT boundary must fail"
        );
        let dup_bf = vec![r(&["2", "20", "5"]), r(&["2", "20", "5"])];
        let dup_df = vec![r(&["9", "99", "5"]), r(&["2", "20", "5"])];
        assert!(
            verify_query_rows(30, &[], &dup_bf, &dup_df, Some(&boundary_pool)).is_err(),
            "duplicate boundary row exceeding pool multiplicity must fail"
        );

        // Wrong sort key value hard-fails.
        let bad_key = vec![r(&["1", "10", "50"]), r(&["9", "99", "4"])];
        assert!(verify_query_rows(30, &[], &bf, &bad_key, Some(&boundary_pool)).is_err());

        // Wrong non-tied prefix row hard-fails.
        let bad_prefix = vec![r(&["1", "999", "50"]), r(&["2", "20", "5"])];
        assert!(verify_query_rows(30, &[], &bf, &bad_prefix, Some(&boundary_pool)).is_err());

        // Reversed ordered results MUST be rejected even when the
        // unordered multiset matches (checked before multiset comparison).
        let ordered_df = vec![r(&["1", "10", "50"]), r(&["2", "20", "5"])];
        let reversed_bf = vec![r(&["2", "20", "5"]), r(&["1", "10", "50"])];
        assert!(
            verify_query_rows(30, &[], &reversed_bf, &ordered_df, None).is_err(),
            "reversed ORDER BY ... LIMIT result must fail"
        );
        let q7_df = vec![r(&["2", "500"]), r(&["3", "100"])];
        let q7_reversed = vec![r(&["3", "100"]), r(&["2", "500"])];
        assert!(
            verify_query_rows(7, &[], &q7_reversed, &q7_df, None).is_err(),
            "reversed Q7 (ORDER BY without LIMIT) must fail"
        );

        // Fabricated or reordered Q26 values MUST be rejected.
        let q26_df = vec![r(&["alpha"]), r(&["beta"])];
        let q26_fabricated = vec![r(&["fabricated_1"]), r(&["fabricated_2"])];
        assert!(
            verify_query_rows(26, &[], &q26_fabricated, &q26_df, None).is_err(),
            "fabricated Q26 values must fail"
        );
        let q26_reversed = vec![r(&["beta"]), r(&["alpha"])];
        assert!(
            verify_query_rows(26, &[], &q26_reversed, &q26_df, None).is_err(),
            "reordered Q26 values must fail"
        );
        assert!(verify_query_rows(26, &[], &q26_df, &q26_df, None).is_ok());

        // Changed warm-run values with unchanged row counts MUST fail.
        let runs = vec![
            Some(vec![r(&["42"])]),
            Some(vec![r(&["99"])]),
            Some(vec![r(&["42"])]),
        ];
        let err = verify_all_runs(0, &[], &[], &runs, &[r(&["42"])], None)
            .expect_err("corrupted warm run 2 must fail verification");
        assert!(
            err.contains("run 2"),
            "error should identify failing warm run: {err}"
        );
    }

    /// Q17 membership and Q24 ordered-boundary verification
    /// accept valid nondeterministic selections and reject fabricated values,
    /// wrong counts, duplicates, and out-of-order groups.
    #[test]
    fn verify_q17_and_q24_reject_fabricated_and_out_of_order_values() {
        let r = |vals: &[&str]| -> Vec<String> { vals.iter().map(|s| (*s).to_owned()).collect() };

        // Q17: valid distinct groups with exact counts pass.
        let ref_groups = std::collections::HashMap::from([
            (("10".to_owned(), "cat".to_owned()), "3".to_owned()),
            (("20".to_owned(), "dog".to_owned()), "5".to_owned()),
        ]);
        assert!(
            verify_q17_membership(
                &[r(&["10", "cat", "3"]), r(&["20", "dog", "5"])],
                &ref_groups,
                2
            )
            .is_ok()
        );
        // Fabricated group fails.
        assert!(
            verify_q17_membership(
                &[r(&["10", "cat", "3"]), r(&["99", "fake", "1"])],
                &ref_groups,
                2
            )
            .is_err()
        );
        // Wrong aggregate count fails.
        assert!(
            verify_q17_membership(
                &[r(&["10", "cat", "4"]), r(&["20", "dog", "5"])],
                &ref_groups,
                2
            )
            .is_err()
        );
        // Duplicate group fails.
        assert!(
            verify_q17_membership(
                &[r(&["10", "cat", "3"]), r(&["10", "cat", "3"])],
                &ref_groups,
                2
            )
            .is_err()
        );

        // Q24: EventTime=100 has ("a"), EventTime=200 (boundary) has ("b", "c").
        let ref_timed = vec![
            ("100".to_owned(), "a".to_owned()),
            ("200".to_owned(), "b".to_owned()),
            ("200".to_owned(), "c".to_owned()),
        ];
        assert!(verify_q24_ordered_boundary(&[r(&["a"]), r(&["c"])], &ref_timed, 2).is_ok());
        // Fabricated boundary value fails.
        assert!(verify_q24_ordered_boundary(&[r(&["a"]), r(&["fake"])], &ref_timed, 2).is_err());
        // Reversed EventTime order fails.
        assert!(verify_q24_ordered_boundary(&[r(&["b"]), r(&["a"])], &ref_timed, 2).is_err());
    }

    /// `build_result_json` and `render_summary_markdown` expose both live
    /// snapshot size and total on-disk footprint so un-GC'd bloat is never
    /// hidden, while ClickBench's top-level `data_size` reports
    /// `total_disk_bytes` (matching `du -sb`) and `wyrd.live_data_bytes`
    /// preserves live snapshot bytes.
    #[test]
    fn result_json_and_summary_report_live_and_total_disk_footprint() {
        let load = LoadMetrics {
            load_time_secs: 42.5,
            rows_loaded: 1_000_000,
            rows_per_sec: 23_529.4,
            data_size_bytes: 12 * (1 << 30),
            published_objects: 6,
            live_vortex_bytes: 12 * (1 << 30),
            live_vortex_objects: 6,
            live_parquet_bytes: 0,
            live_parquet_objects: 0,
            total_disk_bytes: 23 * (1 << 30),
            total_vortex_bytes: 22 * (1 << 30),
            total_vortex_objects: 235,
            storage_format: "vortex".to_owned(),
        };
        let config = ClickBenchConfig {
            files: 100,
            queries: None,
            runs: 3,
            data_dir: PathBuf::from("/tmp/hits"),
            keep_state: None,
            reuse_state: None,
            run_mode: ClickBenchRunMode::Full,
            verify: true,
            tuned: true,
            allow_dirty: false,
            mode: ClickBenchMode::Default,
            run_id: None,
            reuse_regime: None,
            control_diagnostics: None,
            control_hardware: None,
        };
        let host = Host {
            cpu_model: "Test CPU".to_owned(),
            cpus: 16,
            memory_bytes: 32 * (1 << 30),
            os: "Linux",
            os_version: "6.0".to_owned(),
            arch: "x86_64",
        };
        let profile_note = ProfileNote::default();
        let ctx = ReportContext {
            config: &config,
            commit: "deadbeef",
            dirty: false,
            host: &host,
            load: &load,
            timings: &[],
            verified: true,
            profile_note: &profile_note,
            failures: &[],
        };

        let result = build_result_json(&ctx);
        assert_eq!(result.data_size, 23 * (1 << 30));
        assert_eq!(result.wyrd.live_data_bytes, 12 * (1 << 30));
        assert_eq!(result.wyrd.live_vortex_bytes, 12 * (1 << 30));
        assert_eq!(result.wyrd.live_vortex_objects, 6);
        assert_eq!(result.wyrd.live_parquet_bytes, 0);
        assert_eq!(result.wyrd.live_parquet_objects, 0);
        assert_eq!(result.wyrd.total_disk_bytes, 23 * (1 << 30));
        assert_eq!(result.wyrd.total_vortex_bytes, 22 * (1 << 30));
        assert_eq!(result.wyrd.total_vortex_objects, 235);

        let md = render_summary_markdown(&ctx);
        assert!(md.contains("Live vortex size:"));
        assert!(md.contains("12.00 GiB (6 objects"));
        assert!(md.contains("live Parquet: 0.00 GiB / 0 objects"));
        assert!(md.contains("Total disk footprint:"));
        assert!(md.contains("23.00 GiB"));
        assert!(md.contains("235 objects"));
    }
}
