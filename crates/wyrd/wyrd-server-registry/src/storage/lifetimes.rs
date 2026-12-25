//! Integration of recorded object lifetimes into whole UTC hours.
//!
//! [`StorageHours::integrate`] turns one tenant's opening balance and recorded
//! effects into each hour's byte-microseconds and closing balance. It does no
//! IO; the reducer supplies the facts and publishes the result.
//!
//! [`Effect`] owns what the inventory's rows mean: which physical object a
//! fact is about, and whether two facts on it have a provable order.

use std::collections::BTreeMap;

use chrono::{DateTime, TimeDelta, Utc};
use uuid::Uuid;
use wyrd_spec::storage::{ObjectOrigin, ObjectState, StorageBackendKind};

use crate::storage::coverage::CLOCK_BOUND;

/// One UTC hour.
pub(crate) const HOUR: TimeDelta = TimeDelta::hours(1);

/// The most two servers' clocks can differ by.
pub(crate) const ORDER_BOUND: TimeDelta =
    TimeDelta::seconds((CLOCK_BOUND.as_secs() * 2).cast_signed());

/// Bytes and objects stored at one instant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Balance {
    /// Stored bytes.
    pub(crate) bytes: i64,
    /// Stored objects.
    pub(crate) objects: i64,
}

/// One origin's measure of one hour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OriginHour {
    /// The balance when the hour ended.
    pub(crate) closing: Balance,
    /// Byte-microseconds stored during the hour.
    pub(crate) byte_microseconds: i128,
}

/// One recorded effect on one physical object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Effect {
    /// The backend that holds the object.
    pub(crate) backend: StorageBackendKind,
    /// The object's storage path, which names it only within its backend.
    pub(crate) path: String,
    /// Where the object came from.
    pub(crate) origin: ObjectOrigin,
    /// The state it left the object in.
    pub(crate) state: ObjectState,
    /// The object's size after it.
    pub(crate) size_bytes: i64,
    /// When it was confirmed.
    pub(crate) recorded_at: DateTime<Utc>,
    /// The recorder whose clock stamped it, nil for the database's.
    pub(crate) recorder: Uuid,
    /// When it was issued; the backend applied it between this and
    /// [`Self::recorded_at`].
    pub(crate) began_at: DateTime<Utc>,
}

impl Effect {
    /// The physical object's identity: the same path on two backends is two
    /// objects.
    pub(crate) fn object(&self) -> (StorageBackendKind, &str) {
        (self.backend, &self.path)
    }

    /// Sorts `effects` by object, then by when each was recorded.
    pub(crate) fn sort(effects: &mut [Self]) {
        effects.sort_by(|a, b| (a.object(), a.recorded_at).cmp(&(b.object(), b.recorded_at)));
    }

    /// When the first of one object's `effects`, sorted by [`Self::sort`],
    /// that has no provable order with a later one was recorded. Only later
    /// ones at or past index `from` count, since a provably later effect
    /// settles whatever came before it.
    pub(crate) fn first_unordered(effects: &[Self], from: usize) -> Option<DateTime<Utc>> {
        (from..effects.len())
            .flat_map(|index| {
                let (earlier, next) = (&effects[..index], &effects[index]);
                earlier
                    .iter()
                    .rev()
                    .take_while(|effect| effect.recorded_at + ORDER_BOUND >= next.began_at)
                    .filter(|effect| effect.unordered(next))
                    .map(|effect| effect.recorded_at)
            })
            .min()
    }

    /// What the object occupies after this effect.
    pub(crate) fn occupies(&self) -> Balance {
        match self.state {
            ObjectState::Completed => Balance {
                bytes: self.size_bytes,
                objects: 1,
            },
            ObjectState::Deleted => Balance::default(),
        }
    }

    /// Whether this effect and `next`, one on the same object recorded no
    /// earlier, have no provable order: they disagree and `next` may have
    /// been issued before this one was confirmed.
    ///
    /// The backend applies an effect at an unknown instant between the two, so
    /// neither when effects were confirmed nor when their records arrived says
    /// which came first. Between two recorders their clocks may also differ by
    /// [`ORDER_BOUND`].
    fn unordered(&self, next: &Self) -> bool {
        let overlaps = if self.recorder == next.recorder {
            next.began_at < self.recorded_at
        } else {
            next.began_at <= self.recorded_at + ORDER_BOUND
        };
        self.occupies() != next.occupies() && (overlaps || self.recorded_at == next.recorded_at)
    }
}

/// Consecutive whole hours of one tenant's standalone storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StorageHours {
    /// Start of the first hour.
    pub(crate) start: DateTime<Utc>,
    /// Each hour's measure by origin; an origin absent from the map held
    /// nothing all hour.
    pub(crate) hours: Vec<BTreeMap<ObjectOrigin, OriginHour>>,
    /// The first instant two effects have no provable order. It precedes
    /// `start` when an earlier effect is one of them.
    pub(crate) ambiguous_from: Option<DateTime<Utc>>,
}

impl StorageHours {
    /// Integrates `effects` over the `count` hours from `start`.
    ///
    /// `effects` holds every effect recorded in those hours and, for each
    /// object they change, the last before `start` and any other whose order
    /// with that one or with a later effect is not proven. `opening` is the balance at `start`; `None` takes it from the
    /// earlier effects, which must then cover every object. An effect exactly
    /// on an hour boundary belongs to the hour it starts. A repeated effect
    /// changes nothing, so a replay is not charged twice.
    ///
    /// # Errors
    /// Returns a diagnostic when a sum overflows, a balance goes negative,
    /// or an effect lies after the range, each of which means the facts do
    /// not fit the opening balance.
    pub(crate) fn integrate(
        start: DateTime<Utc>,
        count: usize,
        opening: Option<BTreeMap<ObjectOrigin, Balance>>,
        mut effects: Vec<Effect>,
    ) -> Result<Self, String> {
        let hour_micros = i128::from(HOUR.num_microseconds().unwrap_or_default());
        Effect::sort(&mut effects);
        let mut ambiguous_from: Option<DateTime<Utc>> = None;
        let mut held = BTreeMap::<ObjectOrigin, Balance>::new();
        let mut deltas = vec![BTreeMap::<ObjectOrigin, OriginHour>::new(); count];
        for object in effects.chunk_by(|a, b| a.object() == b.object()) {
            let opens = object.partition_point(|effect| effect.recorded_at < start);
            let (before, during) = object.split_at(opens);
            ambiguous_from = ambiguous_from
                .into_iter()
                .chain(Effect::first_unordered(object, opens.saturating_sub(1)))
                .min();
            let mut occupied = before.last().map(Effect::occupies).unwrap_or_default();
            if let Some(last) = before.last() {
                let balance = held.entry(last.origin).or_default();
                balance.bytes = balance
                    .bytes
                    .checked_add(occupied.bytes)
                    .ok_or("stored bytes overflow")?;
                balance.objects += occupied.objects;
            }
            for effect in during {
                let offset = i128::from(
                    (effect.recorded_at - start)
                        .num_microseconds()
                        .ok_or("an effect is out of range")?,
                );
                let hour = usize::try_from(offset.div_euclid(hour_micros))
                    .ok()
                    .and_then(|hour| deltas.get_mut(hour))
                    .ok_or("an effect lies outside the integrated hours")?;
                let after = effect.occupies();
                let bytes = after.bytes - occupied.bytes;
                let delta = hour.entry(effect.origin).or_default();
                delta.closing.bytes = delta
                    .closing
                    .bytes
                    .checked_add(bytes)
                    .ok_or("stored bytes overflow")?;
                delta.closing.objects += after.objects - occupied.objects;
                delta.byte_microseconds = i128::from(bytes)
                    .checked_mul(hour_micros - offset.rem_euclid(hour_micros))
                    .and_then(|time| time.checked_add(delta.byte_microseconds))
                    .ok_or("byte time overflows")?;
                occupied = after;
            }
        }
        let mut balance = opening.unwrap_or(held);
        let hours = deltas
            .into_iter()
            .map(|hour| {
                let mut measured = BTreeMap::new();
                for origin in ObjectOrigin::ALL {
                    let before = balance.get(&origin).copied().unwrap_or_default();
                    let delta = hour.get(&origin).copied().unwrap_or_default();
                    let after = OriginHour {
                        closing: Balance {
                            bytes: before
                                .bytes
                                .checked_add(delta.closing.bytes)
                                .ok_or("stored bytes overflow")?,
                            objects: before.objects + delta.closing.objects,
                        },
                        byte_microseconds: i128::from(before.bytes)
                            .checked_mul(hour_micros)
                            .and_then(|time| time.checked_add(delta.byte_microseconds))
                            .ok_or("byte time overflows")?,
                    };
                    if after.closing.bytes < 0
                        || after.closing.objects < 0
                        || after.byte_microseconds < 0
                    {
                        return Err(format!("{} would hold less than nothing", origin.as_str()));
                    }
                    balance.insert(origin, after.closing);
                    if after != OriginHour::default() {
                        measured.insert(origin, after);
                    }
                }
                Ok(measured)
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            start,
            hours,
            ambiguous_from,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One GiB.
    const GIB: i64 = 1 << 30;
    /// Microseconds in one minute.
    const MINUTE: i128 = 60_000_000;

    /// `minutes` and `seconds` after the first integrated hour starts.
    fn at(minutes: i64, seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_793_491_200, 0).expect("a UTC hour")
            + TimeDelta::minutes(minutes)
            + TimeDelta::seconds(seconds)
    }

    /// A File effect on `path` that leaves `size` bytes, `None` deleting it,
    /// issued and confirmed at `recorded_at` by one recorder.
    fn effect(path: &str, size: Option<i64>, recorded_at: DateTime<Utc>) -> Effect {
        Effect {
            backend: StorageBackendKind::S3,
            path: path.to_owned(),
            origin: ObjectOrigin::FileUpload,
            state: size.map_or(ObjectState::Deleted, |_| ObjectState::Completed),
            size_bytes: size.unwrap_or(0),
            recorded_at,
            recorder: Uuid::nil(),
            began_at: recorded_at,
        }
    }

    /// `effect` as another replica's recorder saw it, issued `seconds` before
    /// it was confirmed.
    fn elsewhere(mut effect: Effect, seconds: i64) -> Effect {
        effect.recorder = Uuid::max();
        effect.began_at -= TimeDelta::seconds(seconds);
        effect
    }

    /// Integrates `effects` over two hours that open holding `opening` bytes of
    /// the File `kept`, and returns each hour's File measure.
    ///
    /// # Panics
    /// Panics when the facts do not integrate.
    fn hours(opening: i64, mut effects: Vec<Effect>) -> (Vec<OriginHour>, Option<DateTime<Utc>>) {
        if opening > 0 {
            effects.push(effect("kept", Some(opening), at(-60, 0)));
        }
        let result =
            StorageHours::integrate(at(0, 0), 2, None, effects).expect("the facts integrate");
        let files = result
            .hours
            .iter()
            .map(|hour| hour.get(&ObjectOrigin::FileUpload).copied())
            .map(Option::unwrap_or_default)
            .collect();
        (files, result.ambiguous_from)
    }

    /// Sixty GiB stored for one minute is one GiB-hour, however many times
    /// its facts are replayed, and leaves nothing behind.
    ///
    /// # Panics
    /// Panics when the minute is charged as anything else.
    #[test]
    fn sixty_gib_for_one_minute_is_one_gib_hour() {
        let facts = [
            effect("a", Some(60 * GIB), at(10, 0)),
            effect("a", Some(60 * GIB), at(10, 0)),
            effect("a", None, at(11, 0)),
            effect("a", None, at(11, 0)),
        ];
        let (files, ambiguous) = hours(0, facts.to_vec());
        assert_eq!(files[0].byte_microseconds, i128::from(GIB) * 60 * MINUTE);
        assert_eq!(files[0].closing, Balance::default());
        assert_eq!(files[1], OriginHour::default());
        assert_eq!(ambiguous, None);
    }

    /// A replacement ends the earlier size at its instant, a deletion on the
    /// boundary belongs to the next hour, and the balance carries over.
    ///
    /// # Panics
    /// Panics when a size is held for the wrong time.
    #[test]
    fn a_resize_and_a_boundary_deletion_split_the_time() {
        let (files, _) = hours(
            100,
            vec![
                effect("kept", Some(40), at(30, 0)),
                effect("kept", None, at(60, 0)),
            ],
        );
        assert_eq!(files[0].byte_microseconds, (100 + 40) * 30 * MINUTE);
        assert_eq!(
            files[0].closing,
            Balance {
                bytes: 40,
                objects: 1
            },
            "the object is still held when the first hour ends"
        );
        assert_eq!(files[1], OriginHour::default(), "deleted as it starts");
        let (idle, _) = hours(100, Vec::new());
        assert_eq!(idle[0], idle[1], "an idle hour holds the same balance");
        assert_eq!(idle[1].byte_microseconds, 100 * 60 * MINUTE);
    }

    /// Two disagreeing effects are ambiguous from the first confirmed unless
    /// the second was provably issued after it: by the same recorder, or by
    /// another one further apart than their clocks can differ. A write the
    /// backend applied before a deletion but answered long after it is
    /// confirmed second, and is not taken for the later one.
    ///
    /// # Panics
    /// Panics when an unprovable order is charged or a provable one refused.
    #[test]
    fn effects_without_a_provable_order_are_ambiguous() {
        let written = || effect("a", Some(5), at(10, 0));
        let deleted = |minutes, seconds| effect("a", None, at(minutes, seconds));
        let slow = |mut effect: Effect| {
            effect.began_at -= TimeDelta::seconds(3);
            effect
        };
        for (effects, expected) in [
            (vec![written(), deleted(10, 0)], true),
            (vec![written(), deleted(10, 2)], false),
            (vec![written(), slow(deleted(10, 2))], true),
            (vec![written(), elsewhere(deleted(10, 2), 0)], true),
            (vec![written(), elsewhere(deleted(10, 5), 0)], false),
            (
                vec![
                    effect("a", None, at(10, 0)),
                    elsewhere(effect("a", Some(5), at(10, 40)), 41),
                ],
                true,
            ),
            (
                vec![written(), elsewhere(effect("a", Some(5), at(10, 2)), 2)],
                false,
            ),
        ] {
            let (_, ambiguous) = hours(0, effects.clone());
            assert_eq!(ambiguous, expected.then(|| at(10, 0)), "{effects:?}");
        }
    }

    /// Unordered effects on either side of the first integrated hour are
    /// ambiguous from the earlier one, before the hours begin, even when an
    /// agreeing replay lies between them. Two that both precede the state the
    /// hours open with are not, once a later effect settled it.
    ///
    /// # Panics
    /// Panics when a conflict across the boundary is missed, or a settled one
    /// is reported.
    #[test]
    fn a_conflict_across_the_opening_boundary_is_ambiguous() {
        let written = effect("a", Some(5), at(0, -2));
        let replayed = effect("a", Some(5), at(0, -1));
        let deleted = elsewhere(effect("a", None, at(0, 1)), 0);
        for effects in [
            vec![written.clone(), deleted.clone()],
            vec![written.clone(), replayed, deleted],
        ] {
            let (_, ambiguous) = hours(0, effects);
            assert_eq!(ambiguous, Some(at(0, -2)));
        }
        let settled = vec![
            effect("a", Some(5), at(-20, 0)),
            elsewhere(effect("a", None, at(-20, 1)), 0),
            effect("a", Some(7), at(-10, 0)),
        ];
        assert_eq!(hours(0, settled).1, None);
    }

    /// One path on two backends is two objects: deleting one leaves the other
    /// stored, and effects at one instant on both do not conflict.
    ///
    /// # Panics
    /// Panics when either object's time or state is taken for the other's.
    #[test]
    fn one_path_on_two_backends_is_two_objects() {
        let on_gcs = |mut effect: Effect| {
            effect.backend = StorageBackendKind::Gcs;
            effect
        };
        let (files, ambiguous) = hours(
            0,
            vec![
                effect("a", Some(5), at(-30, 0)),
                on_gcs(effect("a", Some(7), at(-30, 0))),
                effect("a", None, at(30, 0)),
                on_gcs(effect("a", Some(7), at(30, 0))),
            ],
        );
        assert_eq!(files[0].byte_microseconds, (5 * 30 + 7 * 60) * MINUTE);
        assert_eq!(
            files[1].closing,
            Balance {
                bytes: 7,
                objects: 1
            }
        );
        assert_eq!(ambiguous, None);
    }

    /// Facts that do not fit the opening balance are refused, never clamped.
    ///
    /// # Panics
    /// Panics when a negative balance or a foreign hour integrates.
    #[test]
    fn facts_that_contradict_the_balance_are_refused() {
        for effects in [
            vec![
                effect("a", Some(5), at(-10, 0)),
                effect("a", None, at(10, 0)),
            ],
            vec![effect("a", Some(1), at(120, 0))],
        ] {
            StorageHours::integrate(at(0, 0), 2, Some(BTreeMap::new()), effects)
                .expect_err("the facts do not fit");
        }
    }
}
