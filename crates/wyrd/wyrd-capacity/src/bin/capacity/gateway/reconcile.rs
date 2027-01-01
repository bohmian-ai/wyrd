//! Reads back every call a case was answered for and judges what Bifrost
//! retained of it.
//!
//! After the last window drained, the answered calls of every window and
//! warmup are sorted by request id and read in bounded slices of
//! `bifrost.gateway.calls`, one statement a slice ([`crate::readback`]).
//! Nothing is sampled: a call counts as matched only when its request id has
//! exactly one succeeded row naming its model and mode, whose captured
//! bodies are exactly the request that call sent and the answer its upstream
//! gave under payload capture, and both absent under metadata capture.

use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use tokio::time::Instant;
use uuid::Uuid;
use wyrd_capacity::gateway_upstream::sized_completion;
use wyrd_client::Bifrost;

use crate::gateway::workload::{CONTENT_POINTER, CapturePolicy, Shape, Template, marker};
use crate::gateway::{Case, Result};
use crate::readback::{NAMED_PROBLEMS, Reader, VISIBLE_POLL, VISIBLE_WAIT, name, range, sliced};

/// Answered calls one slice reads back without bodies.
const SLICE: usize = 16_384;

/// Answered calls one slice reads back with both bodies, at most 32 MiB of
/// 64 KiB messages.
const PAYLOAD_SLICE: usize = 256;

/// One answered call whose record must be retained.
#[derive(Debug, Clone, Copy)]
pub struct Owed {
    /// The request id the server answered with.
    pub request: Uuid,
    /// The call's sequence, which fixes both bodies.
    pub sequence: u32,
    /// The case it ran in.
    pub case: Case,
    /// Whether the discarded warmup sent it.
    pub warmup: bool,
}

/// Calls answered and the ones whose record matched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Count {
    /// Calls answered.
    pub expected: u64,
    /// Those retained exactly once with the right metadata and bodies.
    pub matched: u64,
}

/// What a readback found, complete or not.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Reconciled {
    /// The measured windows' calls, late ones included.
    pub measured: Count,
    /// The warmup's calls.
    pub warmup: Count,
    /// Records retained that no answered call owns.
    pub unexpected: u64,
    /// Encoded response bytes read.
    pub bytes: u64,
    /// Statements run.
    pub statements: u64,
    /// Seconds from the first statement until the last row was judged.
    pub seconds: f64,
    /// Whether every slice was read before the time allowed ran out.
    pub complete: bool,
    /// The first problems found.
    pub problems: Vec<String>,
}

impl Reconciled {
    /// Whether everything owed, and nothing else, was retained.
    pub fn holds(&self) -> bool {
        self.complete
            && self.unexpected == 0
            && [self.measured, self.warmup]
                .iter()
                .all(|count| count.matched == count.expected)
    }

    /// The count `warmup` calls are kept in.
    const fn count(&mut self, warmup: bool) -> &mut Count {
        if warmup {
            &mut self.warmup
        } else {
            &mut self.measured
        }
    }
}

/// What every call of one case must leave behind.
struct Record {
    /// The case.
    case: Case,
    /// Its call shape.
    shape: Shape,
    /// The request and response bodies, when its policy captures them.
    bodies: Option<[Template; 2]>,
}

impl Record {
    /// What `case`'s calls must leave behind.
    ///
    /// # Errors
    ///
    /// Returns an error when a body holds no marker, or a payload case
    /// streams, whose captured answer is not its upstream's.
    fn of(case: Case) -> Result<Self> {
        let shape = case.shape();
        let bodies = match case.capture() {
            CapturePolicy::Metadata => None,
            CapturePolicy::Payload if shape.stream => {
                return Err(format!("`{}` captures a streamed answer", case.id()).into());
            }
            CapturePolicy::Payload => Some([
                shape.canonical()?,
                Template::canonical({
                    let mut answer = sized_completion(shape.expected);
                    if let Some(serde_json::Value::String(content)) =
                        answer.pointer_mut(CONTENT_POINTER)
                    {
                        content.replace_range(..8, &marker(u32::MAX));
                    }
                    answer
                })?,
            ]),
        };
        Ok(Self {
            case,
            shape,
            bodies,
        })
    }

    /// Why a retained row of call `marker` is not its own, or `None` when
    /// it is: `outcome`, `streaming`, the requested `deployment/model`, and
    /// the two captured bodies, empty when absent.
    fn wrong(
        &self,
        marker: &str,
        [outcome, streaming, deployment, model, request, response]: [&str; 6],
    ) -> Option<&'static str> {
        if outcome != "succeeded" {
            return Some("did not succeed");
        }
        if streaming != self.shape.stream.to_string()
            || self.shape.model.split_once('/') != Some((deployment, model))
        {
            return Some("names another model or mode");
        }
        match &self.bodies {
            None if request.is_empty() && response.is_empty() => None,
            None => Some("holds a body its policy excludes"),
            Some(_) if request.is_empty() => Some("lacks its request body"),
            Some(_) if response.is_empty() => Some("lacks its response body"),
            Some([sent, _]) if !sent.holds(marker, request) => Some("holds another request body"),
            Some([_, got]) if !got.holds(marker, response) => Some("holds another response body"),
            Some(_) => None,
        }
    }
}

/// What one read of a slice found for one owed call.
#[derive(Debug, Clone, Copy, Default)]
struct Found {
    /// Its rows.
    rows: u32,
    /// Whether a row contradicts it.
    wrong: bool,
}

/// One read of one slice, judged row by row.
struct Slice<'a> {
    /// What each case's calls leave behind.
    records: &'a [Record],
    /// The calls owed, in request id order.
    owed: &'a [Owed],
    /// What was found for each.
    found: Vec<Found>,
    /// Rows in the slice's range that are not owed.
    unexpected: u64,
    /// The first problems found.
    problems: Vec<String>,
}

impl<'a> Slice<'a> {
    /// A read of `owed`, sorted by request id, that has seen no row.
    fn new(records: &'a [Record], owed: &'a [Owed]) -> Self {
        Self {
            records,
            owed,
            found: vec![Found::default(); owed.len()],
            unexpected: 0,
            problems: Vec::new(),
        }
    }

    /// Names `problem` while there is room.
    fn name(&mut self, problem: impl FnOnce() -> String) {
        if self.problems.len() < NAMED_PROBLEMS {
            self.problems.push(problem());
        }
    }

    /// Judges the retained row of `request`.
    fn row(&mut self, request: &str, columns: [&str; 6]) {
        let owed = request.parse::<Uuid>().ok().and_then(|request| {
            self.owed
                .binary_search_by_key(&request, |owed| owed.request)
                .ok()
        });
        let Some(at) = owed else {
            self.unexpected += 1;
            self.name(|| format!("request {request} was never answered"));
            return;
        };
        self.found[at].rows += 1;
        let Owed { sequence, case, .. } = self.owed[at];
        let wrong = self
            .records
            .iter()
            .find(|record| record.case == case)
            .map_or(Some("ran in no selected case"), |record| {
                record.wrong(&marker(sequence), columns)
            });
        if let Some(wrong) = wrong {
            self.found[at].wrong = true;
            self.name(|| format!("request {request} {wrong}"));
        }
    }

    /// Whether some owed call still lacks its row and nothing else is wrong,
    /// so another read may find it.
    fn trails(&self) -> bool {
        self.unexpected == 0
            && self.found.iter().all(|found| !found.wrong)
            && self.found.iter().any(|found| found.rows == 0)
    }

    /// Adds the calls found exactly once and right to `total`, and names
    /// those that were not.
    fn close(mut self, total: &mut Reconciled) {
        for (owed, found) in self.owed.iter().zip(std::mem::take(&mut self.found)) {
            if found.rows == 1 && !found.wrong {
                total.count(owed.warmup).matched += 1;
            } else if found.rows != 1 {
                self.name(|| format!("request {} has {} records", owed.request, found.rows));
            }
        }
        total.unexpected += self.unexpected;
        name(&mut total.problems, self.problems);
    }
}

/// The readback shared by its readers.
struct Readback {
    /// The reader of the benchmark tenant.
    reader: Reader,
    /// What each case's calls leave behind.
    records: Vec<Record>,
    /// Everything owed, in request id order.
    owed: Vec<Owed>,
    /// Calls a slice holds.
    slice: usize,
    /// The slices judged so far.
    total: Mutex<Reconciled>,
}

impl Readback {
    /// Reads and judges the slice starting at `from`, again while it only
    /// trails its publication, and adds it to the total.
    ///
    /// # Errors
    ///
    /// Returns a [`Reader::rows`] failure.
    async fn slice(&self, from: usize) -> Result<()> {
        let to = (from + self.slice).min(self.owed.len());
        let range = range("request_id", &self.owed, from, to, |owed| {
            owed.request.to_string()
        });
        let calls = format!(
            "SELECT request_id, outcome, streaming, requested_deployment, requested_model['model'], \
             to_json(request_payload), to_json(response_payload) \
             FROM bifrost.gateway.calls WHERE {range}"
        );
        let until = Instant::now() + VISIBLE_WAIT;
        let slice = loop {
            let mut slice = Slice::new(&self.records, &self.owed[from..to]);
            self.reader
                .rows(&calls, |row| {
                    slice.row(row[0], [row[1], row[2], row[3], row[4], row[5], row[6]]);
                })
                .await?;
            if !slice.trails() || Instant::now() >= until {
                break slice;
            }
            tokio::time::sleep(VISIBLE_POLL).await;
        };
        slice.close(&mut self.total());
        Ok(())
    }

    /// The running total.
    fn total(&self) -> std::sync::MutexGuard<'_, Reconciled> {
        self.total.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reads back everything `owed` through `bifrost` until done or `deadline`,
/// and returns what was found by then; one that ran out of time is not
/// [`Reconciled::complete`] and keeps its counts.
///
/// # Errors
///
/// Returns an error when a case declares no reconcilable record.
pub async fn reconcile(
    bifrost: Bifrost,
    mut owed: Vec<Owed>,
    deadline: Instant,
) -> Result<Reconciled> {
    let started = Instant::now();
    owed.sort_unstable_by_key(|owed| owed.request);
    let records = Case::ALL
        .into_iter()
        .filter(|case| owed.iter().any(|owed| owed.case == *case))
        .map(Record::of)
        .collect::<Result<Vec<_>>>()?;
    let mut total = Reconciled::default();
    for owed in &owed {
        total.count(owed.warmup).expected += 1;
    }
    let slice = if records.iter().any(|record| record.bodies.is_some()) {
        PAYLOAD_SLICE
    } else {
        SLICE
    };
    let readback = Arc::new(Readback {
        reader: Reader::new(bifrost),
        records,
        slice,
        total: Mutex::new(total),
        owed,
    });
    let shared = Arc::clone(&readback);
    let unread = sliced(readback.owed.len(), slice, deadline, move |from| {
        let readback = Arc::clone(&shared);
        async move { readback.slice(from).await }
    })
    .await;
    let mut total = readback.total().clone();
    total.complete = unread.is_empty();
    total.problems.extend(unread);
    total.bytes = readback.reader.bytes();
    total.statements = readback.reader.statements();
    total.seconds = started.elapsed().as_secs_f64();
    Ok(total)
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{Count, Owed, Reconciled, Record, Slice};
    use crate::gateway::Case;
    use crate::gateway::workload::marker;

    /// A retained row: its request id and the six judged columns.
    type Row = (String, [String; 6]);

    /// Two answered calls of `case`, one warming up, in request id order.
    fn owed(case: Case) -> [Owed; 2] {
        [(1, true), (2, false)].map(|(sequence, warmup)| Owed {
            request: Uuid::from_u128(u128::from(sequence)),
            sequence,
            case,
            warmup,
        })
    }

    /// The rows a correct server retains for `owed`.
    ///
    /// # Panics
    ///
    /// Panics when the case declares no record.
    fn rows(owed: &[Owed]) -> Vec<Row> {
        owed.iter()
            .map(|owed| {
                let record = Record::of(owed.case).expect("a reconcilable case");
                let (deployment, model) = record.shape.model.split_once('/').expect("qualified");
                let marker = marker(owed.sequence);
                let [request, response] =
                    record
                        .bodies
                        .as_ref()
                        .map_or([String::new(), String::new()], |bodies| {
                            [0, 1].map(|body| {
                                String::from_utf8(bodies[body].fill(&marker).to_vec())
                                    .expect("text")
                            })
                        });
                let columns = [
                    "succeeded".to_owned(),
                    record.shape.stream.to_string(),
                    deployment.to_owned(),
                    model.to_owned(),
                    request,
                    response,
                ];
                (owed.request.to_string(), columns)
            })
            .collect()
    }

    /// What one complete read of `rows` concludes about `owed`.
    fn judged(owed: &[Owed], rows: &[Row]) -> Reconciled {
        let records = [Record::of(owed[0].case).expect("a reconcilable case")];
        let mut slice = Slice::new(&records, owed);
        for (request, columns) in rows {
            slice.row(request, columns.each_ref().map(String::as_str));
        }
        let mut total = Reconciled {
            complete: true,
            ..Reconciled::default()
        };
        for owed in owed {
            total.count(owed.warmup).expected += 1;
        }
        slice.close(&mut total);
        total
    }

    /// Two payload calls of equal size reconcile only when each request id
    /// holds its own two bodies: removing either body, swapping only the
    /// requests, or swapping only the responses between the two ids fails
    /// although every count and length still matches, as do a lost, repeated,
    /// unowned or failed record.
    ///
    /// # Panics
    ///
    /// Panics when a wrong record reconciles or a right one does not.
    #[test]
    fn payload_bodies_reconcile_by_request_id() {
        const REQUEST: usize = 4;
        const RESPONSE: usize = 5;
        let owed = owed(Case::Buffered64KibCapturePayload);
        let right = rows(&owed);
        for body in [REQUEST, RESPONSE] {
            assert_eq!(right[0].1[body].len(), right[1].1[body].len());
            assert_ne!(right[0].1[body], right[1].1[body]);
        }
        let clean = judged(&owed, &right);
        assert!(clean.holds(), "{:?}", clean.problems);
        let one = Count {
            expected: 1,
            matched: 1,
        };
        assert_eq!((clean.warmup, clean.measured), (one, one));

        let refused = |what: &str, change: &dyn Fn(&mut Vec<Row>), problem: &str| {
            let mut rows = right.clone();
            change(&mut rows);
            let found = judged(&owed, &rows);
            assert!(!found.holds(), "{what} must not reconcile");
            assert!(
                found.problems.iter().any(|named| named.contains(problem)),
                "{what}: {:?}",
                found.problems
            );
        };
        let swap = |rows: &mut Vec<Row>, body: usize| {
            let (first, second) = rows.split_at_mut(1);
            std::mem::swap(&mut first[0].1[body], &mut second[0].1[body]);
        };
        refused(
            "a missing request",
            &|rows| rows[0].1[REQUEST].clear(),
            "lacks its request body",
        );
        refused(
            "a missing response",
            &|rows| rows[1].1[RESPONSE].clear(),
            "lacks its response body",
        );
        refused(
            "swapped requests",
            &|rows| swap(rows, REQUEST),
            "holds another request body",
        );
        refused(
            "swapped responses",
            &|rows| swap(rows, RESPONSE),
            "holds another response body",
        );
        refused("a lost record", &|rows| drop(rows.pop()), "has 0 records");
        refused(
            "a repeated record",
            &|rows| rows.push(rows[0].clone()),
            "has 2 records",
        );
        refused(
            "an unowned record",
            &|rows| rows.push((Uuid::from_u128(9).to_string(), rows[0].1.clone())),
            "was never answered",
        );
        refused(
            "a failed record",
            &|rows| rows[0].1[0] = "failed".to_owned(),
            "did not succeed",
        );
    }

    /// A metadata case's record reconciles without bodies, buffered or
    /// streamed, and a retained body or another mode is wrong.
    ///
    /// # Panics
    ///
    /// Panics when a body passes under metadata capture.
    #[test]
    fn metadata_capture_retains_no_body() {
        for case in [
            Case::Streamed1KibCaptureMetadata,
            Case::Buffered64KibCaptureMetadata,
        ] {
            let owed = owed(case);
            let right = rows(&owed);
            assert!(judged(&owed, &right).holds());
            for body in [4, 5] {
                let mut kept = right.clone();
                "{}".clone_into(&mut kept[1].1[body]);
                let found = judged(&owed, &kept);
                assert!(!found.holds());
                assert_eq!(found.warmup.matched, 1, "the other call still matches");
            }
            let mut other = right;
            other[0].1[1] = (!case.shape().stream).to_string();
            assert!(!judged(&owed, &other).holds());
        }
    }

    /// A readback that ran out of time never holds, and only a missing row is
    /// read again.
    ///
    /// # Panics
    ///
    /// Panics when an incomplete readback holds or a wrong row is retried.
    #[test]
    fn incomplete_readback_never_holds() {
        let owed = owed(Case::Buffered64KibCaptureMetadata);
        let rows = rows(&owed);
        let mut late = judged(&owed, &rows);
        late.complete = false;
        assert!(!late.holds());

        let records = [Record::of(owed[0].case).expect("a reconcilable case")];
        let mut slice = Slice::new(&records, &owed);
        slice.row(&rows[0].0, rows[0].1.each_ref().map(String::as_str));
        assert!(slice.trails(), "the second row may still be published");
        slice.row(
            &rows[1].0,
            ["failed", "false", "bench-capture", "gpt-4o", "", ""],
        );
        assert!(!slice.trails(), "a wrong row is never read again");
    }
}
