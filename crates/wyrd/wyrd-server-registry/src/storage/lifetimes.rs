//! Integration of recorded object lifetimes into whole UTC hours.
//!
//! [`StorageHours::integrate`] turns one tenant's opening balance and ordered
//! effects into each hour's byte-microseconds and closing balance. It does no
//! IO; the reducer supplies the facts and publishes the result.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, TimeDelta, Utc};
use wyrd_spec::storage::{ObjectOrigin, ObjectState};

/// One UTC hour.
pub(crate) const HOUR: TimeDelta = TimeDelta::hours(1);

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
    /// The object's storage path.
    pub(crate) path: String,
    /// Where the object came from.
    pub(crate) origin: ObjectOrigin,
    /// The state it left the object in.
    pub(crate) state: ObjectState,
    /// The object's size after it.
    pub(crate) size_bytes: i64,
    /// When it was confirmed.
    pub(crate) recorded_at: DateTime<Utc>,
    /// When its record first arrived.
    pub(crate) arrived_at: DateTime<Utc>,
}

impl Effect {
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

    /// Whether this effect and `next`, the following one on the same path,
    /// have no provable order: they disagree and either share an instant or
    /// arrived in the opposite order within `clock_bound`, the most two
    /// servers' clocks can differ by.
    fn unordered(&self, next: &Self, clock_bound: TimeDelta) -> bool {
        self.occupies() != next.occupies()
            && (self.recorded_at == next.recorded_at
                || (self.arrived_at > next.arrived_at
                    && next.recorded_at - self.recorded_at <= clock_bound))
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
    /// The first instant two effects have no provable order.
    pub(crate) ambiguous_from: Option<DateTime<Utc>>,
}

impl StorageHours {
    /// Integrates `effects`, every effect recorded in the `count` hours from
    /// `start`, over the balance `opening` holds at `start`.
    ///
    /// `prior` names what each changed path occupied at `start`, by path; a
    /// path absent from it occupied nothing. An effect exactly on an hour
    /// boundary belongs to the hour it starts. A repeated effect changes
    /// nothing, so a replay is not charged twice.
    ///
    /// # Errors
    /// Returns a diagnostic when a sum overflows, a balance goes negative,
    /// or an effect lies outside the range, each of which means the facts do
    /// not fit the opening balance.
    pub(crate) fn integrate(
        start: DateTime<Utc>,
        count: usize,
        opening: &BTreeMap<ObjectOrigin, Balance>,
        prior: &HashMap<String, Balance>,
        mut effects: Vec<Effect>,
        clock_bound: TimeDelta,
    ) -> Result<Self, String> {
        let hour_micros = i128::from(HOUR.num_microseconds().unwrap_or_default());
        effects.sort_by(|a, b| (&a.path, a.recorded_at).cmp(&(&b.path, b.recorded_at)));
        let mut ambiguous_from: Option<DateTime<Utc>> = None;
        let mut deltas = vec![BTreeMap::<ObjectOrigin, OriginHour>::new(); count];
        for object in effects.chunk_by(|a, b| a.path == b.path) {
            let mut occupied = prior.get(&object[0].path).copied().unwrap_or_default();
            for (index, effect) in object.iter().enumerate() {
                if let Some(next) = object.get(index + 1)
                    && effect.unordered(next, clock_bound)
                {
                    ambiguous_from = Some(
                        ambiguous_from.map_or(effect.recorded_at, |at| at.min(effect.recorded_at)),
                    );
                }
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
        let mut balance = opening.clone();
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
    /// The clock bound the cases integrate under.
    const BOUND: TimeDelta = TimeDelta::seconds(4);

    /// `minutes` and `seconds` after the first integrated hour starts.
    fn at(minutes: i64, seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_793_491_200, 0).expect("a UTC hour")
            + TimeDelta::minutes(minutes)
            + TimeDelta::seconds(seconds)
    }

    /// A File effect on `path` that leaves `size` bytes, `None` deleting it,
    /// recorded and arrived at `recorded_at`.
    fn effect(path: &str, size: Option<i64>, recorded_at: DateTime<Utc>) -> Effect {
        Effect {
            path: path.to_owned(),
            origin: ObjectOrigin::FileUpload,
            state: size.map_or(ObjectState::Deleted, |_| ObjectState::Completed),
            size_bytes: size.unwrap_or(0),
            recorded_at,
            arrived_at: recorded_at,
        }
    }

    /// Integrates `effects` over two hours holding `opening` bytes of the
    /// File `kept`, and returns each hour's File measure.
    ///
    /// # Panics
    /// Panics when the facts do not integrate.
    fn hours(opening: i64, effects: Vec<Effect>) -> (Vec<OriginHour>, Option<DateTime<Utc>>) {
        let held = Balance {
            bytes: opening,
            objects: i64::from(opening > 0),
        };
        let result = StorageHours::integrate(
            at(0, 0),
            2,
            &BTreeMap::from([(ObjectOrigin::FileUpload, held)]),
            &HashMap::from([("kept".to_owned(), held)]),
            effects,
            BOUND,
        )
        .expect("the facts integrate");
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

    /// Two disagreeing effects at one instant, or whose arrival contradicts
    /// their clocks within the bound, are ambiguous from the first of them;
    /// ordered or agreeing ones are not.
    ///
    /// # Panics
    /// Panics when an unprovable order is charged or a provable one refused.
    #[test]
    fn effects_without_a_provable_order_are_ambiguous() {
        let late = |mut effect: Effect| {
            effect.arrived_at += TimeDelta::minutes(1);
            effect
        };
        let written = || effect("a", Some(5), at(10, 0));
        for (effects, expected) in [
            (vec![written(), effect("a", None, at(10, 0))], true),
            (vec![late(written()), effect("a", None, at(10, 2))], true),
            (vec![late(written()), effect("a", None, at(10, 5))], false),
            (vec![written(), effect("a", None, at(10, 2))], false),
            (
                vec![late(written()), effect("a", Some(5), at(10, 2))],
                false,
            ),
        ] {
            let (_, ambiguous) = hours(0, effects.clone());
            assert_eq!(ambiguous, expected.then(|| at(10, 0)), "{effects:?}");
        }
    }

    /// Facts that do not fit the opening balance are refused, never clamped.
    ///
    /// # Panics
    /// Panics when a negative balance or a foreign hour integrates.
    #[test]
    fn facts_that_contradict_the_balance_are_refused() {
        let prior = HashMap::from([(
            "a".to_owned(),
            Balance {
                bytes: 5,
                objects: 1,
            },
        )]);
        for effects in [
            vec![effect("a", None, at(10, 0))],
            vec![effect("a", Some(1), at(-1, 0))],
            vec![effect("a", Some(1), at(120, 0))],
        ] {
            StorageHours::integrate(at(0, 0), 2, &BTreeMap::new(), &prior, effects, BOUND)
                .expect_err("the facts do not fit");
        }
    }
}
