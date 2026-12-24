//! Native tile producer for composite group keys: packed fixed columns plus one
//! or more string keys, any of which may be a `CASE` over integer predicates.
//!
//! Every row's complete key image is built in one worker-owned record image and
//! compared with the open carry run, so equal neighbours fold in place and no
//! row allocates.

use datafusion::error::Result as DataFusionResult;

use super::{
    EngineAggPlan, FixedTileAccess, TileCol, TileIngestBuffers, TileInputs, TileSink,
    arrow_bytes_at, dict_fingerprint_at, encode_prepared_agg_op, extract_numeric_slot_bits,
    fold_aggs_range, read_fixed_row, write_fixed_key_words, zero_carry_words,
};
use crate::aggregate_exec::ingest::recycle_vec;
use crate::aggregate_exec::key_layout::{CaseIntPred, CompositeStrCol, KeyLayout};
use crate::engine::key::CodeRepresentative;
use crate::engine::{MINCODE_NONE, set_record_valid};
use crate::vortex_scan::prepared_lanes::dict::PreparedDictCodeTile;
use crate::vortex_scan::prepared_lanes::tile_row_valid;
use arrow::array::Array;
use arrow::datatypes::DataType;
use datafusion::common::DataFusionError;

/// Identity and representative of one `CASE` key's bound `ELSE` literal.
#[derive(Clone, Copy)]
struct CaseLiteral {
    /// Fingerprint shared with every equal dictionary or Arrow value.
    fp: [u64; 2],
    /// Representative word of the literal bytes interned once per worker.
    rep: u64,
}

/// One tile's view of a string key's source column.
#[derive(Clone, Copy)]
enum StrTile<'a> {
    /// Dictionary codes with their precomputed entry fingerprints.
    Dict {
        /// Codes and validity of the tile.
        tile: PreparedDictCodeTile<'a>,
        /// Fingerprint of every dictionary entry.
        fps: Option<&'a [[u64; 2]]>,
        /// Text part holding the entries.
        part_id: u32,
    },
    /// Plain string or binary values.
    Arrow {
        /// Values covering the span.
        arr: &'a dyn Array,
        /// Position of the tile's first row in `arr`.
        offset: usize,
        /// Validity inherited from enclosing structs.
        ancestor_valid: &'a [bool],
    },
}

/// Worker-owned composite key scratch reused by every tile. Its bytes are
/// admitted with the rest of the tile scratch before [`Self::for_plan`] allocates.
#[derive(Default)]
pub(in crate::aggregate_exec) struct CompositeScratch {
    /// Record image of the current row: key words and representatives.
    row: Vec<u64>,
    /// Bound `ELSE` literal per string key; empty until the first tile.
    literals: Vec<Option<CaseLiteral>>,
    /// Per-tile string sources, empty between tiles.
    str_tiles: Vec<StrTile<'static>>,
    /// Rows keyed by this producer.
    pub(in crate::aggregate_exec) rows: usize,
}

impl CompositeScratch {
    /// Bytes [`Self::for_plan`] allocates: zero for a non-composite plan.
    pub(in crate::aggregate_exec) fn bytes(plan: &EngineAggPlan) -> usize {
        let strs = plan.composite_rep_slots.len();
        if strs == 0 {
            return 0;
        }
        plan.record.words() * size_of::<u64>()
            + strs * (size_of::<Option<CaseLiteral>>() + size_of::<StrTile<'static>>())
    }

    /// Allocates the scratch `plan` needs; empty for a non-composite plan.
    pub(in crate::aggregate_exec) fn for_plan(plan: &EngineAggPlan) -> Self {
        let strs = plan.composite_rep_slots.len();
        if strs == 0 {
            return Self::default();
        }
        Self {
            row: vec![0; plan.record.words()],
            literals: Vec::with_capacity(strs),
            str_tiles: Vec::with_capacity(strs),
            rows: 0,
        }
    }

    /// Fingerprints and interns every `CASE` key's `ELSE` literal on the
    /// worker's first tile, so an equal dictionary value is the same group.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the text registry
    /// cannot admit the literal bytes.
    fn bind_literals(
        &mut self,
        plan: &EngineAggPlan,
        str_cols: &[CompositeStrCol],
        bufs: &mut TileIngestBuffers,
    ) -> DataFusionResult<()> {
        if !self.literals.is_empty() {
            return Ok(());
        }
        for col in str_cols {
            let else_bytes = col.case_sel.as_ref().and_then(|c| c.else_bytes.as_deref());
            let literal = match else_bytes {
                Some(bytes) => Some(CaseLiteral {
                    fp: plan.fp_keys.fingerprint(bytes),
                    rep: bufs
                        .text_reg
                        .intern_raw_bytes_admitted(bytes, &mut bufs.text_res)?,
                }),
                None => None,
            };
            self.literals.push(literal);
        }
        Ok(())
    }

    /// Builds tile row `r`'s key image and representatives in `self.row`. A
    /// plain Arrow value leaves its representative at [`MINCODE_NONE`], to be
    /// interned only if the row opens a new carry run.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] when a predicate column is not an integer
    /// or a dictionary code has no fingerprint.
    fn encode_row(
        &mut self,
        inputs: &TileInputs<'_>,
        str_cols: &[CompositeStrCol],
        str_tiles: &[StrTile<'_>],
        r: usize,
    ) -> DataFusionResult<()> {
        let plan = inputs.plan;
        let null_word = plan.record.key_words - 1;
        for (k, (col, tile)) in str_cols.iter().zip(str_tiles).enumerate() {
            let takes_else = match &col.case_sel {
                Some(case) => eval_pred(&case.pred, inputs.tile_cols, r)? != Some(true),
                None => false,
            };
            let value = if takes_else {
                self.literals[k].map(|l| (l.fp, l.rep))
            } else {
                match *tile {
                    StrTile::Dict { tile, fps, part_id } => {
                        if tile_row_valid(tile.validity, r) {
                            let code = tile.codes[r];
                            let rep = CodeRepresentative::new(part_id, code).word();
                            Some((dict_fingerprint_at(fps, code)?, rep))
                        } else {
                            None
                        }
                    }
                    StrTile::Arrow {
                        arr,
                        offset,
                        ancestor_valid,
                    } => {
                        if ancestor_valid[r] && arr.is_valid(offset + r) {
                            let bytes = arrow_bytes_at(arr, offset + r)?;
                            Some((plan.fp_keys.fingerprint(bytes), MINCODE_NONE))
                        } else {
                            None
                        }
                    }
                }
            };
            let rep_off = plan.composite_rep_offset(k);
            if let Some((fp, rep)) = value {
                let at = plan.fixed_words + 2 * k;
                self.row[at..at + 2].copy_from_slice(&fp);
                self.row[rep_off] = rep;
                set_record_valid(&plan.record, &mut self.row, plan.composite_rep_slots[k]);
            } else {
                self.row[null_word] |= 1 << k;
                self.row[rep_off] = MINCODE_NONE;
            }
        }
        Ok(())
    }
}

/// Evaluates `pred` at tile row `r` under SQL three-valued logic; `None` is
/// `NULL`, for which a `CASE` takes its `ELSE` branch.
///
/// # Errors
///
/// Returns [`DataFusionError`] when a referenced column is not an integer.
fn eval_pred(
    pred: &CaseIntPred,
    tile_cols: &[TileCol<'_>],
    r: usize,
) -> DataFusionResult<Option<bool>> {
    let read = |proj_col: usize, as_type: &DataType| {
        let col = &tile_cols[proj_col];
        let stored = match col {
            TileCol::Arrow { arr, .. } => arr.data_type(),
            _ => as_type,
        };
        extract_numeric_slot_bits(col, r, stored, as_type)
    };
    Ok(match pred {
        CaseIntPred::ColCmpI64 { proj_col, op, rhs } => {
            read(*proj_col, &DataType::Int64)?.map(|v| op.eval_i64(v.cast_signed(), *rhs))
        }
        CaseIntPred::ColCmpU64 { proj_col, op, rhs } => {
            read(*proj_col, &DataType::UInt64)?.map(|v| op.eval_u64(v, *rhs))
        }
        CaseIntPred::And(a, b) => match eval_pred(a, tile_cols, r)? {
            Some(false) => Some(false),
            lhs => match eval_pred(b, tile_cols, r)? {
                Some(true) => lhs,
                rhs => rhs,
            },
        },
        CaseIntPred::Or(a, b) => match eval_pred(a, tile_cols, r)? {
            Some(true) => Some(true),
            lhs => match eval_pred(b, tile_cols, r)? {
                Some(false) => lhs,
                rhs => rhs,
            },
        },
        CaseIntPred::Not(inner) => eval_pred(inner, tile_cols, r)?.map(|v| !v),
    })
}

/// Opens string key `col`'s source view for one tile.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when the column decoded as numeric.
fn open_str_tile<'a>(
    col: &CompositeStrCol,
    tile_cols: &[TileCol<'a>],
) -> DataFusionResult<StrTile<'a>> {
    match tile_cols[col.proj_col] {
        TileCol::Dict {
            tile,
            lane,
            part_id,
            ..
        } => Ok(StrTile::Dict {
            tile,
            fps: lane.binding().fingerprints_slice(),
            part_id,
        }),
        TileCol::Arrow {
            arr,
            offset,
            ancestor_valid,
        } => Ok(StrTile::Arrow {
            arr,
            offset,
            ancestor_valid,
        }),
        TileCol::Primitive(_) | TileCol::RunEnd { .. } | TileCol::Constant { .. } => Err(
            DataFusionError::Execution("unexpected numeric lane for string key".to_owned()),
        ),
    }
}

/// Folds one tile of a composite-key plan into the open carry run and `T1`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on a mistyped column, a refused text admission,
/// an aggregate extraction failure, or a `T1` push failure.
pub(super) fn push_composite_tile(
    inputs: &TileInputs<'_>,
    fixed: &FixedTileAccess<'_>,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    let KeyLayout::Composite(schema) = &inputs.plan.layout else {
        return Err(DataFusionError::Internal(
            "composite tile producer requires a composite layout".to_owned(),
        ));
    };
    let mut scratch = std::mem::take(&mut bufs.composite);
    let mut str_tiles: Vec<StrTile<'_>> = std::mem::take(&mut scratch.str_tiles);
    let mut res = scratch.bind_literals(inputs.plan, &schema.str_cols, bufs);
    if res.is_ok() {
        for col in &schema.str_cols {
            match open_str_tile(col, inputs.tile_cols) {
                Ok(tile) => str_tiles.push(tile),
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
    }
    if res.is_ok() {
        res = push_rows(
            inputs,
            fixed,
            (&schema.str_cols, &str_tiles),
            &mut scratch,
            bufs,
            sink,
        );
    }
    scratch.str_tiles = recycle_vec(str_tiles);
    bufs.composite = scratch;
    res
}

/// Folds every row of the tile, opening a new carry run when the key changes.
///
/// # Errors
///
/// Propagates [`push_composite_tile`]'s row-level errors.
fn push_rows(
    inputs: &TileInputs<'_>,
    fixed: &FixedTileAccess<'_>,
    strs: (&[CompositeStrCol], &[StrTile<'_>]),
    scratch: &mut CompositeScratch,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    let plan = inputs.plan;
    let key_words = plan.record.key_words;
    let (str_cols, str_tiles) = strs;
    for r in 0..inputs.tile_len {
        zero_carry_words(&mut scratch.row);
        write_fixed_key_words(fixed, read_fixed_row(fixed, bufs, r), &mut scratch.row);
        scratch.encode_row(inputs, str_cols, str_tiles, r)?;
        if bufs.carry_open && bufs.carry_rec[..key_words] == scratch.row[..key_words] {
            fold_aggs_range(inputs, r..r + 1, &mut bufs.carry_rec)?;
            continue;
        }
        if bufs.carry_open {
            sink.t1.push(&bufs.carry_rec, sink.store)?;
            bufs.hashes += 1;
        }
        for (k, tile) in str_tiles.iter().enumerate() {
            let rep_off = plan.composite_rep_offset(k);
            if let StrTile::Arrow { arr, offset, .. } = *tile
                && scratch.row[rep_off] == MINCODE_NONE
                && !plan.composite_is_null(&scratch.row, k)
            {
                bufs.fallback_rows += 1;
                scratch.row[rep_off] = bufs.text_reg.intern_raw_bytes_admitted(
                    arrow_bytes_at(arr, offset + r)?,
                    &mut bufs.text_res,
                )?;
            }
        }
        bufs.carry_rec.copy_from_slice(&scratch.row);
        if plan.record.implicit_count {
            bufs.carry_rec[plan.record.sentinel] = 1;
        }
        for op in inputs.agg_ops {
            encode_prepared_agg_op(inputs, op, r, &mut bufs.carry_rec)?;
        }
        bufs.carry_open = true;
    }
    scratch.rows += inputs.tile_len;
    Ok(())
}

#[cfg(test)]
#[path = "tile_ingest_composite_tests.rs"]
mod tests;
