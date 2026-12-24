/// Record shape a direct single-key span writes, selected once per span
/// from its layout so the run loop never re-dispatches on shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectDrain {
    /// The 4-word `[fp_lo, fp_hi, count, rep]` record, written through the
    /// compact count writer and its 4-word bypass.
    Compact4w,
    /// The 6-word compact nullable single-key record without a non-NULL
    /// count slot: `[fp_lo, fp_hi, 0, count, rep, 0b11]`.
    CompactSingle6w,
    /// The 7-word compact nullable single-key record with a non-NULL count
    /// slot: `[fp_lo, fp_hi, 0, count, rep, count, 0b111]`.
    CompactSingle7w,
    /// The general engine row.
    Engine,
}

impl DirectDrain {
    /// Selects the record shape `lay` declares.
    fn of(lay: &EngineCountLayout) -> Self {
        let one_rep = lay.count_slot == 0 && lay.rep_slots.len() == 1 && lay.rep_slot == 1;
        if !one_rep {
            return Self::Engine;
        }
        match (lay.desc.key_words, lay.desc.validity, lay.desc.words, lay.nonnull_count_slot.is_some()) {
            (2, None, 4, _) => Self::Compact4w,
            (3, Some(5), 6, false) => Self::CompactSingle6w,
            (3, Some(6), 7, true) => Self::CompactSingle7w,
            _ => Self::Engine,
        }
    }
}

/// Code tiles of one direct span: the prepared code lane read from `start`,
/// the lane decode storage, the widening scratch tile, and the query cancel
/// token polled once per tile.
struct DirectTiles<'p, 'l> {
    prep: &'p crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
    start: usize,
    lane: &'l mut crate::vortex_scan::prepared_lanes::PreparedLaneStorage,
    scratch: &'l mut [u32; crate::vortex_scan::prepared_lanes::TILE_ROWS],
    cancel: Option<&'l CancellationToken>,
}

/// Maximal runs of equal row-valid codes over one direct single-key span of
/// one bound dictionary. The open run is carried across tile boundaries, so a
/// run spanning tiles (or interrupted only by NULL rows) emits one weighted
/// record. A run is emitted at most once: when a different code closes it or
/// [`Self::flush`] ends the span; an error that aborts the span drops it.
struct DirectCodeRuns<'b> {
    /// Fingerprints indexed by code.
    fps: &'b [[u64; 2]],
    /// Entries in the bound dictionary; a live code at or past it is malformed.
    dict_len: usize,
    /// `(code, rows)` run still open; `rows == 0` when none is.
    carry: (u32, u64),
    /// Row-valid rows emitted, NULL dictionary entries included.
    valid: u64,
    /// Row-NULL rows plus rows whose dictionary entry is NULL.
    nulls: u64,
}

impl<'b> DirectCodeRuns<'b> {
    /// Opens an empty span over `fps` for a `dict_len`-entry dictionary.
    const fn new(fps: &'b [[u64; 2]], dict_len: usize) -> Self {
        Self { fps, dict_len, carry: (0, 0), valid: 0, nulls: 0 }
    }

    /// Folds one tile's runs into the carry, emitting each run a different
    /// code closes; the tile's last run stays open. Row-NULL rows are counted
    /// and do not close a run.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::flush`] errors; runs closed before the failing one
    /// were emitted exactly once.
    fn feed<E>(&mut self, codes: &[u32], validity: vortex::encodings::fastlanes::TileValidity<'_>, emit: &mut E) -> DataFusionResult<()>
    where
        E: FnMut(u32, [u64; 2], u64) -> DataFusionResult<bool>,
    {
        let fps = self.fps;
        let nulls = crate::engine::front_light::for_each_code_run(codes, validity, fps, |code, rows| {
            if self.carry.0 != code {
                self.flush(emit)?;
            }
            self.carry = (code, self.carry.1 + rows);
            Ok(())
        })?;
        self.nulls += nulls as u64;
        Ok(())
    }

    /// Emits the open run, if any, exactly once and clears it. `emit` returns
    /// `false` for a NULL dictionary entry, whose rows are credited as NULL.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] for a code `>= dict_len` and
    /// propagates `emit` errors.
    fn flush<E>(&mut self, emit: &mut E) -> DataFusionResult<()>
    where
        E: FnMut(u32, [u64; 2], u64) -> DataFusionResult<bool>,
    {
        let (code, rows) = std::mem::take(&mut self.carry);
        if rows == 0 {
            return Ok(());
        }
        let dict_len = self.dict_len;
        let Some(&fp) = self.fps.get(code as usize).filter(|_| (code as usize) < dict_len) else {
            return Err(DataFusionError::Execution(format!("dict code {code} exceeds dict_len {dict_len}")));
        };
        self.valid += rows;
        if !emit(code, fp, rows)? {
            self.nulls += rows;
        }
        Ok(())
    }

    /// Streams `tiles` through [`Self::feed`], which flushes the carried run
    /// whenever the code changes. The carried run is also flushed at the
    /// span's end (the dictionary transition, since a span covers one bound
    /// dictionary), on the non-`u32` fallback (returning `false`), and on
    /// cancellation, so on those exits every run read is emitted exactly once.
    /// Tile decode and `u64` code narrowing errors propagate immediately via
    /// `?` without flushing the carry; the failed claim fails the query, so
    /// the unflushed run is never observed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation after flushing
    /// the carried run (a flush failure is returned instead of the
    /// cancellation error). Propagates tile decode, `u64` code narrowing, and
    /// [`Self::feed`] errors unflushed, and [`Self::flush`] errors from the
    /// fallback and final flushes.
    fn stream<E>(&mut self, tiles: DirectTiles<'_, '_>, mut emit: E) -> DataFusionResult<bool>
    where
        E: FnMut(u32, [u64; 2], u64) -> DataFusionResult<bool>,
    {
        use crate::vortex_scan::prepared_lanes::TILE_ROWS;

        let DirectTiles { prep, start, lane, scratch, cancel } = tiles;
        let mut off = start;
        while off < prep.len() {
            if let Err(cancelled) = check_cw_cancel(cancel) {
                self.flush(&mut emit)?;
                return Err(cancelled);
            }
            let end = (off + TILE_ROWS).min(prep.len());
            let tile = prep.decode_tile(off..end, lane).map_err(df_vortex_err)?;
            let Some((codes, validity)) = extract_u32_slice_opt(tile, scratch)? else {
                self.flush(&mut emit)?;
                return Ok(false);
            };
            self.feed(codes, validity, &mut emit)?;
            off = end;
        }
        self.flush(&mut emit)?;
        Ok(true)
    }

    /// Runs [`Self::stream`] with `emit` bound once to the span's dictionary
    /// entry validity: unchanged when `entries` is `None` (every entry
    /// valid), else wrapped so a run of a NULL entry is credited as NULL.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::stream`] errors.
    fn stream_entries<E>(
        &mut self,
        tiles: DirectTiles<'_, '_>,
        entries: DirectEntries<'_>,
        mut emit: E,
    ) -> DataFusionResult<bool>
    where
        E: FnMut(u32, [u64; 2], u64) -> DataFusionResult<bool>,
    {
        match entries {
            None => self.stream(tiles, emit),
            Some((dv, binding)) => self.stream(tiles, |code, fp, rows| {
                if dv.is_valid(code) && binding.is_valid(code) { emit(code, fp, rows) } else { Ok(false) }
            }),
        }
    }
}

/// Bound dictionary-entry validity of a direct span: `None` when every
/// entry is valid, else the entry bits and the binding whose NULL entries
/// credit their runs as NULL.
type DirectEntries<'b> = Option<(
    &'b crate::engine::front_light::DictEntryValidity,
    &'b crate::vortex_scan::prepared_lanes::dict::PreparedDictBinding,
)>;

impl FrontLightWorkerState<'_> {
    /// Streams a poorly amortized claim's rows from `start_off` into `T1`
    /// without counting: each maximal run of equal valid codes, carried
    /// across tiles, becomes one weighted record. Binds the claim's part and
    /// fingerprints, using the dictionary's all-valid fast path when no entry
    /// is NULL, then streams through [`Self::stream_direct_runs`]. Returns
    /// `false` when a tile is not a `u32` code slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when registering the
    /// claim's part is refused by the pool, [`DataFusionError::Internal`]
    /// when the dictionary was bound without fingerprints (every single-key
    /// binding requests them), and propagates [`Self::stream_direct_runs`]
    /// errors; a failed claim fails the query and is never retried.
    ///
    /// # Panics
    ///
    /// Panics if `id_key` is not a member of `self.dict_cache`. Callers reach
    /// this only through [`Self::try_consume_single_dict_leaf`], after
    /// [`Self::ensure_cached_dict_binding`] inserted `id_key` (the worker's
    /// cache never evicts). Also panics as [`Self::stream_direct_runs`] does.
    fn consume_single_direct_from(&mut self, id_key: DictIdentity, prep: &crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny, start_off: usize) -> DataFusionResult<bool> {
        use crate::engine::front_light::DictEntryValidity;

        let part_id = self.register_or_get_tuple_part(&[id_key])?;
        let (dict_len, binding, dv) = {
            let c = &self.dict_cache[&id_key];
            (c.dict_len, Arc::clone(&c.binding), c.dict_validity.clone())
        };
        let all_valid_fps = binding.valid_fingerprints().filter(|_| matches!(dv, DictEntryValidity::AllValid));
        let fps = all_valid_fps.or_else(|| binding.fingerprints_slice()).ok_or_else(|| {
            DataFusionError::Internal("direct single-key claim over a dictionary bound without fingerprints".to_owned())
        })?;
        let entries = all_valid_fps.is_none().then_some((&dv, binding.as_ref()));
        self.stream_direct_runs(part_id, DirectCodeRuns::new(fps, dict_len), entries, prep, start_off)
    }

    /// Streams `prep` from `start_off` through `runs` into `T1` as records of
    /// part `part_id`. The record shape is bound once per span into its own
    /// statically dispatched emitter: compact `[fp_lo, fp_hi, rows, rep]`
    /// records go through the retained 4-word bypass writer, switching to it
    /// mid-claim once `T1` enters bypass; the 6- and 7-word compact nullable
    /// records and engine rows each write a fixed shape. Row- and
    /// dictionary-level NULL rows are credited once: to the NULL total for
    /// compact records, else as NULL engine rows. Returns `false` when a tile
    /// is not a `u32` code slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] for a code `>= dict_len` or on
    /// cancellation, and propagates tile decode, `T1` append, and NULL-row
    /// errors, including those of the cancellation, fallback, and final run
    /// flushes.
    ///
    /// # Panics
    ///
    /// Panics if the worker has no first-key tile scratch; every worker is
    /// built with one `multi_u32_scratch` tile per key, so index `0` exists.
    fn stream_direct_runs(&mut self, part_id: u32, mut runs: DirectCodeRuns<'_>, entries: DirectEntries<'_>, prep: &crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny, start_off: usize) -> DataFusionResult<bool> {
        use crate::engine::front_light::CompactCountWriter;
        use crate::engine::key::CodeRepresentative;

        let (shared, lay) = (self.shared, &*self.shared.layout);
        let cancel_flag = self.front.cancel_flag();
        let tiles = DirectTiles { prep, start: start_off, lane: &mut self.lane, scratch: &mut self.multi_u32_scratch[0], cancel: shared.cancel.as_ref() };
        let (t1, store) = (&mut self.t1, &mut self.store);
        #[cfg(test)]
        let mut obs = (0_usize, 0_usize, 0_usize);
        let streamed = match DirectDrain::of(lay) {
            DirectDrain::Compact4w => {
                let mut writer = CompactCountWriter::open(t1, cancel_flag);
                runs.stream_entries(tiles, entries, |code, fp, rows| {
                    #[cfg(test)]
                    let held = !writer.is_bypass();
                    let rep = CodeRepresentative::new(part_id, code).word();
                    writer.push(fp, rows, rep, store)?;
                    #[cfg(test)]
                    {
                        obs = (
                            obs.0 + usize::from(held),
                            obs.1 + usize::from(!held),
                            obs.2 + usize::from(held && writer.is_bypass()),
                        );
                    }
                    Ok(true)
                })
            }
            DirectDrain::CompactSingle6w => {
                let mut writer = t1.writer(cancel_flag);
                runs.stream_entries(tiles, entries, |code, fp, rows| {
                    #[cfg(test)]
                    let held = !writer.is_bypass();
                    let key = [fp[0], fp[1], 0];
                    let rep = CodeRepresentative::new(part_id, code).word();
                    writer.emit_fixed::<6, 3>(&key, store, |tail| {
                        tail[0] = rows;
                        tail[1] = rep;
                        tail[2] = 0b11;
                    })?;
                    #[cfg(test)]
                    {
                        obs = (
                            obs.0 + usize::from(held),
                            obs.1 + usize::from(!held),
                            obs.2 + usize::from(held && writer.is_bypass()),
                        );
                    }
                    Ok(true)
                })
            }
            DirectDrain::CompactSingle7w => {
                let mut writer = t1.writer(cancel_flag);
                runs.stream_entries(tiles, entries, |code, fp, rows| {
                    #[cfg(test)]
                    let held = !writer.is_bypass();
                    let key = [fp[0], fp[1], 0];
                    let rep = CodeRepresentative::new(part_id, code).word();
                    writer.emit_fixed::<7, 3>(&key, store, |tail| {
                        tail[0] = rows;
                        tail[1] = rep;
                        tail[2] = rows;
                        tail[3] = 0b111;
                    })?;
                    #[cfg(test)]
                    {
                        obs = (
                            obs.0 + usize::from(held),
                            obs.1 + usize::from(!held),
                            obs.2 + usize::from(held && writer.is_bypass()),
                        );
                    }
                    Ok(true)
                })
            }
            DirectDrain::Engine => {
                let mut writer = t1.writer(cancel_flag);
                runs.stream_entries(tiles, entries, |code, fp, rows| {
                    #[cfg(test)]
                    {
                        obs.0 += 1;
                    }
                    let (keys, row_codes) = ([fp[0], fp[1], 0], [code]);
                    let rec = EngineRowWrite { part_id, keys: &keys[..lay.desc.key_words], null_bits: 0, codes: &row_codes, count: rows };
                    push_engine_row_rec(lay, &rec, &mut writer, store).map(|()| true)
                })
            }
        }?;
        if !streamed {
            return Ok(false);
        }
        #[cfg(test)]
        {
            let d = &mut self.direct_writes;
            *d = (d.0 + obs.0, d.1 + obs.1, d.2 + obs.2);
        }
        if let Some(diag) = shared.work_diag.as_ref() {
            diag.code_domain_rows.add(usize::try_from(runs.valid).unwrap_or(usize::MAX));
        }
        self.push_all_null_rows(usize::try_from(runs.nulls).unwrap_or(usize::MAX))?;
        Ok(true)
    }
}

/// `(emitted (code, rows) records, row-valid rows, NULL rows)` from
/// [`direct_runs_for_test`].
#[cfg(test)]
pub(crate) type DirectRunsOutcome = (Vec<(u32, u64)>, u64, u64);

/// Feeds `tiles` (`codes`, optional row mask) through one direct span over
/// `fps`, treating codes in `null_entries` as NULL dictionary entries, and
/// returns `(emitted (code, rows) records, row-valid rows, NULL rows)`.
///
/// # Errors
///
/// Propagates [`DirectCodeRuns::feed`] and [`DirectCodeRuns::flush`] errors.
#[cfg(test)]
pub(crate) fn direct_runs_for_test(
    fps: &[[u64; 2]],
    tiles: &[(&[u32], Option<&[bool]>)],
    null_entries: &[u32],
) -> DataFusionResult<DirectRunsOutcome> {
    use vortex::encodings::fastlanes::TileValidity;

    let mut emitted = Vec::new();
    let mut emit = |code: u32, _fp: [u64; 2], rows: u64| {
        emitted.push((code, rows));
        Ok(!null_entries.contains(&code))
    };
    let mut runs = DirectCodeRuns::new(fps, fps.len());
    for &(codes, mask) in tiles {
        let validity = mask.map_or(TileValidity::AllValid, TileValidity::Mask);
        runs.feed(codes, validity, &mut emit)?;
    }
    runs.flush(&mut emit)?;
    Ok((emitted, runs.valid, runs.nulls))
}
