//! The Bifrost engine's experiments, run through `mise run benchmark:l1:bifrost-writes`,
//! `mise run benchmark:l1:bifrost-reads`
//! and `mise run bench:l2:bifrost`.
//!
//! Both read as the production journey they measure. One release
//! `wyrd-server` starts through the local-development guide (`migrate`,
//! serve, `setup`) on the whole host; an application then uses the public
//! Rust client exactly as the guide's `WYRD_SERVER_URL` and `WYRD_API_KEY`
//! configure it. Every query is checked against its exact answer and every
//! write resolves at its durable acknowledgement. Evidence comes from client
//! timings, the benchmark snapshot, and the OS's readings of the server process.
//!
//! - **L1** ([`isolated`]), three experiments at 1 and 64 closed-loop
//!   clients ([`Experiment`]): `writes-parquet` sweeps native Arrow, OTLP
//!   spans, and OTLP logs writes under the Parquet Scribe settings, each
//!   repetition a full window of fresh identities; `hot` reads 10M events and 1M spans held in memtables;
//!   `parquet` reads them published as Parquet, with span Bloom, shredding,
//!   and pruning checks and each write path's storage ratio; `production`
//!   loads them and the UI journey once under production settings and reads
//!   whatever layout that left, recording it before and after each query.
//! - **L2, `competing`** ([`competing`]): the heavy 100M-row fixture with
//!   Forge compaction on, one stateful step whose every repetition runs open
//!   loop mixed ingest at a rate calibrated from the newest compatible L1
//!   record, mixed queries open loop at 12/s with at most 32 in flight, and
//!   three client-queue lanes, through capacity → overload → recovery.

mod competing;
mod isolated;
mod logs;
mod run;
mod telemetry;
pub mod ui;
mod workload;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::{Duration, Instant};

use num_traits::ToPrimitive;
use secrecy::SecretString;
use serde_json::{Value, json};
use wyrd_client::config::ClientConfig;
use wyrd_client::{GlobalConfig, Platform, WyrdClient};
use wyrd_testing::capacity::Population;
use wyrd_testing::experiment::{
    Criterion, Declaration, Derive, Direction, Engine, HISTORY_DIRECTORY, Level, Metric, Mode, Op,
    Reading, Reason, Record, Repetition, Role, Status, Step, Verdict, WINDOW_SECONDS,
};
use wyrd_testing::release_server::{LocalServer, SERVER_URL};

use crate::levels::{Context, Plan};

/// Error type of the server and client steps a workload runs.
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Closed-loop client counts of every Bifrost L1 sweep: unloaded latency
/// and cost at 1, the SLO at 64.
pub const PAIR: [u64; 2] = [1, 64];

/// The one-client step of a read measured only unloaded.
const ONE: [u64; 1] = [1];

/// The fixture sizes a Bifrost plan loads: the declared full sizes, or a
/// smoke's smaller sizes of the same shape, which still write every path
/// and table, publish, scan, and settle as the full run does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Scale {
    /// Rows of the standard events fixture the read experiments load.
    pub standard: i64,
    /// Rows of the L2 heavy events fixture.
    pub heavy: i64,
    /// Spans the `hot` and `parquet` read fixtures load through OTLP.
    pub spans: i64,
    /// Rows `parquet` loads into each native and logs storage sample.
    pub storage: i64,
    /// Rows of the events fixture `production` loads: in full, with
    /// [`Self::production_spans`], about 1.5 times the standard pod's
    /// memtable budget (about 23 GiB of Arrow at about 425 bytes a row), so
    /// Scribe moves rows out of memtables under its own pressure flushes.
    pub production: i64,
    /// Spans `production` loads through OTLP, sized with
    /// [`Self::production`].
    pub production_spans: i64,
}

impl Scale {
    /// The full experiment's fixtures.
    pub const FULL: Self = Self {
        standard: workload::STANDARD_ROWS,
        heavy: workload::HEAVY_ROWS,
        spans: 1_000_000,
        storage: 200_000,
        production: 55_000_000,
        production_spans: 5_500_000,
    };

    /// A smoke's fixtures: many ingest requests and aggregate variants each,
    /// so loading, publication, and pruning keep their shape.
    pub const SMOKE: Self = Self {
        standard: 640_000,
        heavy: 1_280_000,
        spans: 64_000,
        storage: 32_768,
        production: 640_000,
        production_spans: 64_000,
    };

    /// [`Self::SMOKE`] for a smoke, [`Self::FULL`] otherwise.
    #[must_use]
    pub const fn of(smoke: bool) -> Self {
        if smoke { Self::SMOKE } else { Self::FULL }
    }
}

/// The fixed open-loop ingest rate a Bifrost L2 smoke declares, rows per
/// second, in place of a calibration a smoke must never take or give.
const SMOKE_INGEST_ROWS_PER_S: f64 = 20_000.0;

/// Rows the read experiments' native and OTLP fixtures spread over their
/// day of event time; rows past it continue into the following days.
pub const WRITE_FIXTURE_ROWS: i64 = 2_000_000;

/// Rows per day of event time the L1 write cases send: one row per
/// microsecond, so event time advances like a live stream of a million rows
/// a second. A case's rows then stay within one hourly partition, as live
/// traffic's near-current timestamps do, instead of sweeping a synthetic day
/// that splits every shard generation into one staged member per hour.
pub const WRITE_EVENT_ROWS_PER_DAY: i64 = 86_400_000_000;

/// Tenants [`WriteOp::TenantLogs`] spreads its records over, the `bench`
/// tenant first, unless `--tenants <n>` sets another count: the
/// tenant-and-table keys staging cost is measured per, not only per row.
pub const DEFAULT_WRITE_TENANTS: usize = 50;

/// Small tenants [`WriteOp::SkewedLogs`] sends every other request to, one
/// in turn, beside the big `bench` tenant; [`WriteOp::tenants`] provisions
/// them after `bench`, so [`WriteOp::TenantLogs`]' tenants are `bench` and
/// the first tenant count less one.
pub const SKEWED_SMALL_TENANTS: usize = 1_000;

/// Tables of the `bench` tenant [`WriteOp::NativeTables`] spreads its native
/// writes over, one request per table in turn.
pub const WRITE_TABLES: usize = 100;

/// Strict point-lookup p99 objective, milliseconds; equality misses.
pub const POINT_P99_MS: f64 = 5.0;

/// Native write peak sanity floor, rows per second.
pub const NATIVE_PEAK_FLOOR: f64 = 200_000.0;

/// OTLP write peak sanity floor, uncompressed OTLP input MiB per server CPU-second.
pub const OTLP_PEAK_FLOOR: f64 = 30.0;

/// The `writes-parquet` budget, seconds: its measured windows, the
/// publication each path after the first waits for (about 62 s each),
/// and its drain take about 433 s, over the L1 300 s every other
/// experiment keeps.
const WRITES_BUDGET_SECONDS: u64 = 480;

/// The L2 experiment and step id.
pub const COMPETING: &str = "competing";

/// Fraction of calibrated mixed capacity the L2 open-loop ingest offers.
pub const HEADROOM: f64 = 0.7;

/// Declared server cores the L2 calibration scales by, unless
/// `--server-cores` names another.
pub const SERVER_CORES: f64 = 8.0;

/// The L2 ingest split by rows, in [`WriteOp`] order of spans, logs, native.
pub const SPLIT: [(WriteOp, f64); 3] = [
    (WriteOp::Spans, 0.5),
    (WriteOp::Logs, 0.3),
    (WriteOp::Native, 0.2),
];

/// Scribe's operator settings that publish every row as Parquet: default
/// sizes, so writes roll production-sized objects, and a 10 s retention so
/// the residue publishes. Every key starts empty at once, so the first
/// dwell-driven staging wave lands together; a retention well inside the
/// 30 s warmup keeps that wave and its drain out of the measured windows.
const PARQUET_ENV: [(&str, &str); 1] = [("WYRD_MAX_FILE_RETENTION_TIME", "10")];

/// Scribe's operator settings under which no `hot` row moves by itself:
/// a 16,384 MB memtable limit, which also derives a retained WAL cap and
/// segment too large to flush or rotate, and a 24-hour retention, so rows
/// stage and publish only when the benchmark control asks. Only the `hot`
/// reads use them, over a fixture loaded once before any window; a write
/// workload under them would hold every row it writes in memory.
pub const HOT_ENV: [(&str, &str); 2] = [
    ("WYRD_MAX_FILE_SIZE_IN_MEMORY", "16384"),
    ("WYRD_MAX_FILE_RETENTION_TIME", "86400"),
];

/// The Bifrost L1 experiments, each its own record, verdict, and L1
/// budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Experiment {
    /// The routine reads: one load of the events, spans and UI journey
    /// fixtures through the production write path under production
    /// settings, then each query against whatever layout that load left,
    /// with no tier forced and nothing waited for.
    Production,
    /// Native, OTLP spans, and OTLP logs writes under the `parquet` Scribe
    /// settings, whose windows
    /// pay for the staging and publication they cause; nothing waits for
    /// publication inside a window.
    WritesParquet,
    /// Reads over unpublished rows, half staged and half in memtables, in
    /// the span Variant layout the server learned first.
    Hot,
    /// Reads after every row is published as Parquet.
    Parquet,
    /// The original UI SQL over the deterministic journey in each
    /// residence.
    UiSql,
    /// [`Self::UiSql`] over ten times the journey's requests.
    UiSql10x,
    /// [`Self::UiSql`] after a published span sample taught the server a
    /// span Variant layout.
    UiSqlLearned,
}

impl Experiment {
    /// The experiments the routine Bifrost sweeps' cases belong to, then
    /// the forced-tier read experiments their targeted cases run.
    pub const ALL: [Self; 5] = [
        Self::WritesParquet,
        Self::Production,
        Self::Hot,
        Self::Parquet,
        Self::UiSql,
    ];

    /// The extended experiments, whose cases are all targeted: never part of
    /// the routine Bifrost sweep.
    pub const EXTENDED: [Self; 2] = [Self::UiSql10x, Self::UiSqlLearned];

    /// The experiment id: its command word and record directory.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::WritesParquet => "writes-parquet",
            Self::Production => "production",
            Self::Hot => "hot",
            Self::Parquet => "parquet",
            Self::UiSql => "ui-sql",
            Self::UiSql10x => "ui-sql-10x",
            Self::UiSqlLearned => "ui-sql-learned",
        }
    }

    /// The experiment `name` selects.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .chain(Self::EXTENDED)
            .find(|experiment| experiment.name() == name)
    }

    /// The ui-sql arm the experiment runs, or `None` for the other
    /// experiments.
    #[must_use]
    pub const fn ui_arm(self) -> Option<ui::Arm> {
        match self {
            Self::UiSql => Some(ui::Arm::DEFAULT),
            Self::UiSql10x => Some(ui::Arm::TEN_X),
            Self::UiSqlLearned => Some(ui::Arm::LEARNED),
            Self::WritesParquet | Self::Production | Self::Hot | Self::Parquet => None,
        }
    }

    /// Whether the experiment measures writes rather than reads.
    #[must_use]
    pub const fn writes(self) -> bool {
        matches!(self, Self::WritesParquet)
    }

    /// The Scribe settings the server runs with: none for
    /// [`Self::Production`], which runs production defaults.
    const fn env(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Production => &[],
            Self::WritesParquet | Self::Parquet => &PARQUET_ENV,
            Self::Hot | Self::UiSql | Self::UiSql10x | Self::UiSqlLearned => &HOT_ENV,
        }
    }

    /// The read steps: each op, what it asks, and its client counts.
    const fn reads(self) -> &'static [(&'static str, Read, &'static [u64])] {
        match self {
            Self::WritesParquet | Self::UiSql | Self::UiSql10x | Self::UiSqlLearned => &[],
            Self::Production => &PRODUCTION_READS,
            Self::Hot => &HOT_READS,
            Self::Parquet => &PARQUET_READS,
        }
    }
}

/// What a read step asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    /// An events-fixture case.
    Events(workload::Case),
    /// A span `trace_id` lookup, read through its Bloom filter.
    Trace,
    /// A span filter on a shredded attribute key.
    Shredded,
    /// A span filter on a long-tail key below the shredding threshold.
    LongTail,
    /// An events case over one `hot` [`Half`]'s rows alone.
    HalfEvents(workload::Case, Half),
    /// The [`Read::Shredded`] filter over one `hot` [`Half`]'s spans alone.
    HalfShredded(Half),
    /// The [`Read::LongTail`] filter over one `hot` [`Half`]'s spans alone.
    HalfLongTail(Half),
}

impl Read {
    /// The closed benchmark case its queries carry.
    #[must_use]
    pub const fn case(self) -> &'static str {
        match self {
            Self::Events(case) | Self::HalfEvents(case, _) => case.label(),
            Self::Trace => "trace-lookup",
            Self::Shredded | Self::HalfShredded(_) => "shredded-filter",
            Self::LongTail | Self::HalfLongTail(_) => "long-tail-filter",
        }
    }
}

/// Where one half of the `hot` fixture sits while every window runs.
///
/// The staged half loads and stages before the memtable half loads, and
/// nothing else moves rows under [`HOT_ENV`], so each half stays put.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Half {
    /// Events `0..E/2` and spans `0..S/2`, in staged runs.
    Staged,
    /// Events `E/2..E` and spans `S/2..S`, in memtables.
    Memtable,
}

impl Half {
    /// Both halves, in load order.
    pub const ALL: [Self; 2] = [Self::Staged, Self::Memtable];

    /// The half-open range the half holds of a fixture of `rows` rows or
    /// spans; `rows / 2` is a whole number of traces at every scale.
    #[must_use]
    pub const fn range(self, rows: i64) -> (i64, i64) {
        match self {
            Self::Staged => (0, rows / 2),
            Self::Memtable => (rows / 2, rows),
        }
    }
}

/// The `hot` read steps: each question against the memtable half, then the
/// staged half.
const HOT_READS: [(&str, Read, &[u64]); 8] = [
    (
        "point-memtable",
        Read::HalfEvents(workload::Case::Selective, Half::Memtable),
        &PAIR,
    ),
    (
        "point-staged",
        Read::HalfEvents(workload::Case::Selective, Half::Staged),
        &ONE,
    ),
    (
        "small-aggregate-memtable",
        Read::HalfEvents(workload::Case::SmallAggregate, Half::Memtable),
        &ONE,
    ),
    (
        "small-aggregate-staged",
        Read::HalfEvents(workload::Case::SmallAggregate, Half::Staged),
        &ONE,
    ),
    (
        "span-shredded-memtable",
        Read::HalfShredded(Half::Memtable),
        &ONE,
    ),
    (
        "span-shredded-staged",
        Read::HalfShredded(Half::Staged),
        &ONE,
    ),
    (
        "span-long-tail-memtable",
        Read::HalfLongTail(Half::Memtable),
        &ONE,
    ),
    (
        "span-long-tail-staged",
        Read::HalfLongTail(Half::Staged),
        &ONE,
    ),
];

/// The `parquet` read steps.
const PARQUET_READS: [(&str, Read, &[u64]); 6] = [
    ("point", Read::Events(workload::Case::Selective), &PAIR),
    (
        "small-aggregate",
        Read::Events(workload::Case::SmallAggregate),
        &ONE,
    ),
    ("full-scan", Read::Events(workload::Case::FullScan), &ONE),
    ("span-trace", Read::Trace, &PAIR),
    ("span-shredded", Read::Shredded, &ONE),
    ("span-long-tail", Read::LongTail, &ONE),
];

/// The 64-client count alone.
const MANY: [u64; 1] = [PAIR[1]];

/// The `production` read steps, in the order they run, before its UI page
/// step ([`PRODUCTION_UI`]).
const PRODUCTION_READS: [(&str, Read, &[u64]); 5] = [
    ("point", Read::Events(workload::Case::Selective), &PAIR),
    ("full-scan", Read::Events(workload::Case::FullScan), &ONE),
    ("span-trace", Read::Trace, &MANY),
    ("span-shredded", Read::Shredded, &ONE),
    ("span-long-tail", Read::LongTail, &ONE),
];

/// The `production` UI page step's op, and its client count.
pub const PRODUCTION_UI: (&str, u64) = ("ui-sql", 8);

/// The ingest paths an experiment writes through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOp {
    /// Native Arrow writes into `bifrost.datasets.events_ingest`.
    Native,
    /// OTLP spans of about 340 wire bytes into `bifrost.traces.spans`.
    Spans,
    /// OTLP spans of about 1 KiB of wire into `bifrost.traces.spans`, the
    /// wide [`telemetry::Telemetry`] fixture; L1 only, never in [`SPLIT`].
    WideSpans,
    /// OTLP bulky Kubernetes logs into `bifrost.logs.records`.
    Logs,
    /// The [`Self::Logs`] records spread over the selected tenant count, each
    /// request sent as the next tenant in turn, so every rotation freezes one
    /// staged member per tenant as a multi-tenant collector would.
    TenantLogs,
    /// The [`Self::Logs`] records with every other request sent as the big
    /// `bench` tenant and the rest as the next of [`SKEWED_SMALL_TENANTS`]
    /// small tenants in turn: one hot key among many quiet ones.
    SkewedLogs,
    /// The [`Self::Native`] rows of one tenant spread over [`WRITE_TABLES`]
    /// tables, each request written to the next table in turn.
    NativeTables,
}

impl WriteOp {
    /// Every path, in L1 sweep order: native last, so no later path's
    /// warmup waits for its far larger backlog to publish.
    pub const ALL: [Self; 7] = [
        Self::Spans,
        Self::WideSpans,
        Self::Logs,
        Self::TenantLogs,
        Self::SkewedLogs,
        Self::Native,
        Self::NativeTables,
    ];

    /// The table this path writes, as `vala.<segment>.<name>`; the first of
    /// [`Self::NativeTables`]' tables shares the [`Self::Native`] prefix.
    #[must_use]
    pub const fn table(self) -> &'static str {
        match self {
            Self::Native | Self::NativeTables => workload::INGEST_TABLE,
            Self::Spans | Self::WideSpans => telemetry::TABLE,
            Self::Logs | Self::TenantLogs | Self::SkewedLogs => "bifrost.logs.records",
        }
    }

    /// The step-id prefix and `op` parameter of this path.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Native => "native-write",
            Self::Spans => "otlp-spans",
            Self::WideSpans => "otlp-spans-1k",
            Self::Logs => "otlp-logs",
            Self::TenantLogs => "otlp-logs-tenants",
            Self::SkewedLogs => "otlp-logs-skewed",
            Self::NativeTables => "native-write-tables",
        }
    }

    /// The paths whose `-c1`, `-c64`, or `-peak` steps `steps` selects, in
    /// [`Self::ALL`] order; every path when nothing is selected. A case
    /// process provisions tenants and tables only for these paths.
    #[must_use]
    pub fn selected(steps: Option<&[String]>) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|op| {
                steps.is_none_or(|steps| {
                    steps.iter().any(|step| {
                        step.strip_prefix(op.name())
                            .is_some_and(|rest| matches!(rest, "-c1" | "-c64" | "-peak"))
                    })
                })
            })
            .collect()
    }

    /// The tenants a write experiment over `ops` provisions: `bench`, then
    /// the small tenants the widest selected tenant spread needs, where
    /// [`Self::TenantLogs`] spreads over `tenants`.
    #[must_use]
    pub fn tenants(ops: &[Self], tenants: usize) -> usize {
        let spread = if ops.contains(&Self::TenantLogs) {
            tenants
        } else {
            1
        };
        if ops.contains(&Self::SkewedLogs) {
            (1 + SKEWED_SMALL_TENANTS).max(spread)
        } else if ops.contains(&Self::TenantLogs) {
            tenants
        } else {
            1
        }
    }

    /// The path an `op` step parameter names.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.name() == name)
    }

    /// The server timing boundary of this path's requests: Gate's write
    /// acknowledgement or the OTLP export's response handoff.
    #[must_use]
    pub const fn boundary(self) -> &'static str {
        match self {
            Self::Native | Self::NativeTables => "bifrost.gate.write",
            Self::Spans | Self::WideSpans => "bifrost.otlp.traces",
            Self::Logs | Self::TenantLogs | Self::SkewedLogs => "bifrost.otlp.logs",
        }
    }

    /// The server timing boundary of this path's OTLP protobuf decode, or
    /// `None` for native writes, whose Arrow IPC decode is Scribe's
    /// `decode` phase.
    #[must_use]
    pub const fn decode_boundary(self) -> Option<&'static str> {
        match self {
            Self::Native | Self::NativeTables => None,
            Self::Spans | Self::WideSpans => Some("bifrost.otlp.traces.decode"),
            Self::Logs | Self::TenantLogs | Self::SkewedLogs => Some("bifrost.otlp.logs.decode"),
        }
    }
}

/// Each Scribe write phase the server times beside a write step's boundary,
/// as the `phase_<id>_*` metric segment it fills and its benchmark timing
/// boundary. `scribe` is Scribe's whole part of one acknowledged append;
/// `wal_append`, `wal_sync`, and `visibility` are group stages every append
/// of the group carries whole, so phases overlap and are never summed.
pub const WRITE_PHASES: [(&str, &str); 9] = [
    ("scribe", "bifrost.scribe.write"),
    ("admission", "bifrost.scribe.write.admission"),
    ("decode", "bifrost.scribe.write.decode"),
    ("preprocess", "bifrost.scribe.write.preprocess"),
    ("shard_wait", "bifrost.scribe.write.shard_wait"),
    ("wal_append", "bifrost.scribe.write.wal_append"),
    ("wal_sync", "bifrost.scribe.write.wal_sync"),
    ("visibility", "bifrost.scribe.write.visibility"),
    ("ack", "bifrost.scribe.write.ack"),
];

/// The `phase_<id>_*` metric segment of an OTLP step's protobuf decode,
/// timed at [`WriteOp::decode_boundary`].
pub const OTLP_DECODE_PHASE: &str = "otlp_decode";

/// The statistics each write phase reports, as the metric id suffix and
/// nearest-rank quantile.
pub const PHASE_STATISTICS: [(&str, f64); 2] = [("p50", 0.5), ("p99", 0.99)];

/// The read an `op` step parameter names.
fn read_op(name: &str) -> Option<Read> {
    PARQUET_READS
        .iter()
        .chain(&HOT_READS)
        .find(|(op, ..)| *op == name)
        .map(|(_, read, _)| *read)
}

/// The L1 experiment `arguments[1]` names (program name first).
///
/// # Errors
///
/// Returns a message when it is absent or unknown.
pub fn experiment(arguments: &[String]) -> std::result::Result<Experiment, String> {
    arguments
        .get(1)
        .and_then(|name| Experiment::parse(name))
        .ok_or_else(|| {
            format!(
                "l1 bifrost takes one experiment of {:?} or {:?} before its flags",
                Experiment::ALL.map(Experiment::name),
                Experiment::EXTENDED.map(Experiment::name)
            )
        })
}

/// Plans the Bifrost experiment at the context's level, at L1 the one its
/// first argument names: refuses unknown flags, declares it, and builds the
/// workload, which starts the server only once the run admits it.
///
/// # Errors
///
/// Returns a message for a missing or unknown L1 experiment, an unknown
/// flag, or an invalid `--server-cores`.
pub fn plan(context: &Context<'_>, base: Declaration) -> std::result::Result<Plan, String> {
    let (experiment, flags) = match context.level {
        Level::One => {
            let experiment = experiment(context.arguments)?;
            let flags: Vec<String> = context
                .arguments
                .iter()
                .take(1)
                .chain(context.arguments.iter().skip(2))
                .cloned()
                .collect();
            (Some(experiment), flags)
        }
        Level::Two => (None, context.arguments.to_vec()),
    };
    let valued: &[&str] = match context.level {
        Level::One => &["--tenants"],
        Level::Two => &["--server-cores"],
    };
    Context {
        arguments: &flags,
        ..*context
    }
    .known(valued, &[])?;
    let mut declaration = declare(experiment, &flags, base, context.root)?;
    let logs = context.output(Engine::Bifrost, &declaration.experiment);
    let scale = Scale::of(context.smoke());
    if context.smoke()
        && let Some(Value::Object(fixture)) = declaration.controls.get_mut("fixture")
    {
        fixture.insert("smoke_rows".to_owned(), json!(scale));
    }
    let workload: Box<dyn wyrd_testing::experiment::Workload> =
        match (experiment, experiment.and_then(Experiment::ui_arm)) {
            (_, Some(arm)) => Box::new(ui::workload::Ui::new(logs, arm)),
            (Some(experiment), None) => {
                let steps = crate::flags::list(&flags, "--steps", "step ids", |step| {
                    Some(step.to_owned())
                })?;
                Box::new(isolated::Isolated::new(
                    logs,
                    experiment,
                    scale,
                    WriteOp::selected(steps.as_deref()),
                    write_tenants(&flags)?,
                ))
            }
            (None, None) => Box::new(competing::Competing::new(logs, scale)),
        };
    Ok(Plan {
        declaration,
        workload,
    })
}

/// The Bifrost declaration over `base`: the L1 `experiment`, or L2 when
/// `None`, reading `--server-cores` and `--smoke` from `arguments` (program
/// name first), and, at L2, the L1 records under
/// `root/benchmarks/history/bifrost/writes-parquet/`. Pure otherwise: it starts
/// nothing.
///
/// A missing or unusable calibration is a declaration refusal
/// (`calibration.missing`), never a substituted rate; a smoke declares
/// [`SMOKE_INGEST_ROWS_PER_S`] and reads no calibration.
///
/// # Errors
///
/// Returns a message for a `--server-cores` that is not a positive number.
pub fn declare(
    experiment: Option<Experiment>,
    arguments: &[String],
    base: Declaration,
    root: &Path,
) -> std::result::Result<Declaration, String> {
    let declaration = if let Some(experiment) = experiment {
        l1_declaration(experiment, base, write_tenants(arguments)?)
    } else {
        let cores = server_cores(arguments)?;
        let records = if arguments.iter().any(|argument| argument == "--smoke") {
            None
        } else {
            Some(l1_records(root))
        };
        competing_declaration(base, cores, records.as_deref())
    };
    Ok(declaration)
}

/// The `--server-cores` value, or [`SERVER_CORES`].
///
/// # Errors
///
/// Returns a message when it is not a positive number.
fn server_cores(arguments: &[String]) -> std::result::Result<f64, String> {
    let Some(position) = arguments
        .iter()
        .position(|argument| argument == "--server-cores")
    else {
        return Ok(SERVER_CORES);
    };
    arguments
        .get(position + 1)
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|cores| cores.is_finite() && *cores > 0.0)
        .ok_or_else(|| "--server-cores takes a positive number of cores".to_owned())
}

/// The `--tenants` value, or [`DEFAULT_WRITE_TENANTS`].
///
/// # Errors
///
/// Returns a message when it is not a positive whole number.
fn write_tenants(arguments: &[String]) -> std::result::Result<usize, String> {
    let Some(position) = arguments
        .iter()
        .position(|argument| argument == "--tenants")
    else {
        return Ok(DEFAULT_WRITE_TENANTS);
    };
    arguments
        .get(position + 1)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|tenants| *tenants > 0)
        .ok_or_else(|| "--tenants takes a positive whole number of tenants".to_owned())
}

/// Every readable record under
/// `root/`[`HISTORY_DIRECTORY`]`/bifrost/writes-parquet/`; an unreadable
/// one is skipped, since calibration only needs a valid one.
fn l1_records(root: &Path) -> Vec<Record> {
    let directory = root
        .join(HISTORY_DIRECTORY)
        .join(Engine::Bifrost.name())
        .join(Experiment::WritesParquet.name());
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|path| Record::read(&path).ok())
        .collect()
}

/// The fixture control a write record over `tenants` spread tenants
/// declares, which a calibrating L2 must match.
fn write_fixture(tenants: usize) -> Value {
    json!({
        "native": format!("native-live: events rows into bifrost.datasets.events_ingest, {WRITE_EVENT_ROWS_PER_DAY} rows per day, fresh ids every window"),
        "spans": format!("spans-live: GenAI/HTTP spans into bifrost.traces.spans, {WRITE_EVENT_ROWS_PER_DAY} spans per day, fresh ids every window"),
        "spans_1k": format!("spans-1k-live: the spans-live spans at about 1 KiB of OTLP wire each (Kubernetes and SDK resource attributes, twelve more span attributes, a prompt and a log event per span) into bifrost.traces.spans, {WRITE_EVENT_ROWS_PER_DAY} spans per day, ids distinct from spans-live, fresh ids every window"),
        "logs": format!("logs-live: bulky Kubernetes logs into bifrost.logs.records, {WRITE_EVENT_ROWS_PER_DAY} records per day, fresh ids every window"),
        "logs_tenants": format!("logs-tenants-live: the logs-live records into bifrost.logs.records of {tenants} tenants, each request sent as the next tenant in turn, {WRITE_EVENT_ROWS_PER_DAY} records per day, fresh ids every window"),
        "logs_skewed": format!("logs-skewed-live: the logs-live records into bifrost.logs.records, every other request as the big bench tenant and the rest as the next of {SKEWED_SMALL_TENANTS} small tenants in turn, {WRITE_EVENT_ROWS_PER_DAY} records per day, fresh ids every window"),
        "native_tables": format!("native-tables-live: the native rows of the bench tenant into {WRITE_TABLES} tables {}_000 onwards, each request written to the next table in turn, {WRITE_EVENT_ROWS_PER_DAY} rows per day, fresh ids every window", workload::INGEST_TABLE),
    })
}

/// The `hot` fixture control: the learning sample, the two halves, and
/// how each is placed before any read step.
fn hot_fixture() -> Value {
    json!({
        "layout": format!("spans-learn: {} day-2 spans of the spans-2m generator, published first so the server learns its bifrost.traces Variant layout", Scale::FULL.spans / 2),
        "read": "standard-10m-hot: 10,000,000 events rows in bifrost.datasets.events; event_id 0..5,000,000 load and stage, then 5,000,000..10,000,000 load and stay in memtables",
        "spans": format!("spans-1m-hot: {} day-1 spans of the spans-2m generator into bifrost.traces.spans in the learned layout, the first half staged with the events' first half and the second half in memtables", Scale::FULL.spans),
        "placement": "the bench-built server's platform stage and publish requests move rows; nothing rotates, ages, or publishes by itself under the limits",
    })
}

/// The fixture control of a read experiment: the events fixture and the
/// spans loaded before it, as the `tier` holds them.
fn read_fixture(tier: &str) -> Value {
    json!({
        "read": format!("standard-10m-{tier}: 10,000,000 events rows in bifrost.datasets.events, loaded before any read step"),
        "spans": format!("spans-1m-{tier}: {} spans of the spans-2m generator into bifrost.traces.spans, loaded before any read step", Scale::FULL.spans),
    })
}

/// The Scribe shard-count setting a server run inherits from the driver's
/// environment, the one experiment variable an operator sets on the command.
const SHARD_COUNT: &str = "WYRD_SCRIBE_SHARD_COUNT";

/// The `WYRD_SCRIBE_SHARD_COUNT` this run's server inherits, when set.
fn shard_override() -> Option<String> {
    std::env::var(SHARD_COUNT).ok()
}

/// The limits control of a server run with Scribe settings `settings` and
/// the inherited `shards` override.
///
/// An unset override leaves the text a default-shard record has always
/// carried, so calibration and comparison select only records run at the
/// same shard count.
fn limits(settings: &[(&str, &str)], shards: Option<&str>) -> Value {
    let settings: Vec<String> = settings
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .chain(shards.map(|shards| format!("{SHARD_COUNT}={shards}")))
        .collect();
    if settings.is_empty() {
        return json!("server defaults on the whole host; no resource quota");
    }
    json!(format!(
        "server defaults on the whole host except {}; no resource quota",
        settings.join(", ")
    ))
}

/// The metrics every L1 step reads, raw or derived, then each write
/// phase's [`PHASE_STATISTICS`].
fn isolated_metrics() -> Vec<Metric> {
    let derived = |id: &str, unit: &str, boundary: &str, direction, derive| {
        Metric::derived(id, unit, boundary, direction, derive)
    };
    let work = |id: &str, scale: f64| (id.to_owned(), scale);
    let per_cpu = |(work, scale): (String, f64)| Derive::PerCpu { work, scale };
    let per_vcpu = |(work, scale): (String, f64)| Derive::PerVcpu { work, scale };
    let cpu_per = |(work, scale): (String, f64)| Derive::CpuPer { work, scale };
    let rate = |(work, scale): (String, f64)| Derive::Rate { work, scale };
    let mut metrics = vec![
        Metric::cores(),
        Metric::raw(
            "requests",
            "requests",
            "successful requests in the window: answered queries or acknowledged write requests",
        ),
        Metric::raw("errors", "errors", "failed requests of every stable code"),
        Metric::raw("server_failures", "requests", SERVER_FAILURES),
        Metric::raw(
            "wrong_results",
            "queries",
            "answered queries whose rows differ from the exact answer",
        ),
        Metric::raw("p50_ms", "ms", SERVER_TIME),
        Metric::raw("p95_ms", "ms", SERVER_TIME),
        Metric::raw("p99_ms", "ms", SERVER_TIME),
        Metric::raw("client_p50_ms", "ms", CLIENT_TIME),
        Metric::raw("client_p95_ms", "ms", CLIENT_TIME),
        Metric::raw("client_p99_ms", "ms", CLIENT_TIME),
        Metric::raw(
            "queries",
            "queries",
            "exactly answered queries in the window; read steps only",
        ),
        Metric::raw(
            "scanned_rows_per_query",
            "rows/query",
            "mean rows each successful query's own executed-plan file scans output (`bifrost.oracle.stream` `rows_scanned` on its trace); read steps only",
        ),
        Metric::raw(
            "scanned_bytes_per_query",
            "B/query",
            "mean bytes each successful query's own executed plan scanned (`bifrost.oracle.stream` `bytes_scanned` on its trace); read steps only",
        ),
        Metric::raw(
            "rows",
            "rows",
            "durably acknowledged rows in the window; write steps only",
        ),
        Metric::raw(
            "retained_mib",
            "MiB",
            "uncompressed Arrow bytes Scribe inserted into memtables (`bifrost_scribe_memtable_bytes_inserted_total`) between the window open and its measured stop, the CPU interval, 2^20 bytes; write steps only",
        ),
        Metric::raw(
            "wire_bytes",
            "B",
            "encoded OTLP protobuf bytes of acknowledged exports, before framing and compression; OTLP steps only",
        ),
        Metric::raw(
            "wire_bytes_per_row",
            "B/row",
            "`wire_bytes` per durably acknowledged row of the same window: the measured OTLP payload size; OTLP steps only",
        ),
        Metric::raw(
            "published_files",
            "files",
            "Parquet files Scribe published (`bifrost_scribe_publication_files_total`) between the window open and its measured stop, the CPU interval: the publication the window's server CPU paid for, zero when none ran; write steps only",
        ),
        Metric::raw(
            "published_mib",
            "MiB",
            "Parquet MiB Scribe published (`bifrost_scribe_publication_bytes_total`) between the window open and its measured stop, 2^20 bytes; write steps only",
        ),
        Metric::raw(
            "wal_bytes_per_row",
            "B/row",
            "WAL record bytes Scribe appended (`bifrost_scribe_wal_append_bytes_total`) between the window open and its measured stop, per acknowledged row of the window; write steps only",
        ),
        Metric::raw(
            "staged_bytes_per_row",
            "B/row",
            "encoded staged-run bytes Scribe wrote (`bifrost_scribe_persistence_encoded_bytes_total`) between the window open and its measured stop, per acknowledged row of the window; staging lags acknowledgement, so the bytes may stage earlier rows; write steps only",
        ),
        Metric::raw(
            "published_bytes_per_row",
            "B/row",
            "Parquet bytes Scribe published (`bifrost_scribe_publication_bytes_total`) between the window open and its measured stop, per acknowledged row of the window; publication lags acknowledgement; write steps only",
        ),
        Metric::raw(
            "wal_syncs",
            "syncs",
            "WAL `fdatasync` calls (`bifrost_scribe_wal_fsync_total`) between the window open and its measured stop; a sync an earlier one already covered is not counted; write steps only",
        ),
        Metric::raw(
            "stage_syncs",
            "syncs",
            "staged file and directory fsyncs (`bifrost_scribe_stage_fsyncs_total`) between the window open and its measured stop; write steps only",
        ),
        Metric::raw(
            "flushes",
            "flushes",
            "Scribe flushes (`bifrost_scribe_flush_total`) between the window open and its measured stop: each lifecycle decision that froze at least one member, a whole-shard rotation or one selective seal pass; write steps only",
        ),
        Metric::raw(
            "flush_members",
            "members",
            "members those flushes froze (`bifrost_scribe_flush_members_total`) between the window open and its measured stop; write steps only",
        ),
        Metric::raw(
            "members_per_flush",
            "members/flush",
            "`flush_members` per `flushes` of the same window, missing when no flush ran; write steps only",
        ),
        Metric::raw(
            "flushes_age",
            "flushes",
            "the window's `flushes` selected by age (`trigger=\"age\"`); write steps only",
        ),
        Metric::raw(
            "flushes_size",
            "flushes",
            "the window's `flushes` selected by size: a key's own size, or a whole-shard rotation's WAL or memtable byte threshold (`trigger` `size`, `wal_encoded`, `wal_uncompressed`, `memtable_json`, `memtable_arrow`); write steps only",
        ),
        Metric::raw(
            "flushes_pressure",
            "flushes",
            "the window's `flushes` selected by memory pressure (`trigger=\"pressure\"`); write steps only",
        ),
        Metric::raw(
            "flushes_wal_cap",
            "flushes",
            "the window's `flushes` selected because their keys pinned the oldest WAL segment over the volume WAL cap (`trigger=\"wal_cap\"`); write steps only",
        ),
        Metric::raw(
            "memtable_backlog_mib",
            "MiB",
            "Arrow MiB still in active and immutable memtables (`bifrost_scribe_active_memtable_bytes`, `bifrost_scribe_immutable_memtable_bytes`) at the measured stop, 2^20 bytes; write steps only",
        ),
        Metric::raw(
            "staged_backlog_mib",
            "MiB",
            "staged MiB not yet published (`bifrost_scribe_staging_live_bytes`) at the measured stop, 2^20 bytes; write steps only",
        ),
        Metric::raw(
            "visibility_p99_ms",
            "ms",
            "acknowledgement until the rows are queryable",
        ),
        Metric::raw(
            "storage_ratio",
            "ratio",
            "the path's table growth in published Parquet bytes per retained Arrow byte inserted while one 200,000-row sample of the path loaded before the windows, settled with the read fixture; the inserted bytes include server-internal rows written meanwhile, and WAL, staging, and catalog bytes are excluded; write steps only",
        ),
        Metric::raw("scaling", "ratio", "Q_N/(N × Q_1) of `rate`"),
        Metric::raw("base_rate", "requests/s", "the one-client step's `rate`"),
        Metric::raw("scaled_rate", "requests/s", "the 64-client step's `rate`"),
        derived(
            "rate",
            "requests/s",
            "successful requests per wall second",
            Direction::Higher,
            rate(work("requests", 1.0)),
        ),
        derived(
            "queries_per_s_per_vcpu",
            "queries/s/vCPU",
            "(W/T)/P: exactly answered queries per wall second per provisioned vCPU",
            Direction::Higher,
            per_vcpu(work("queries", 1.0)),
        ),
        derived(
            "queries_per_cpu_s",
            "queries/cpu-s",
            "W/C: exactly answered queries per server CPU-second used",
            Direction::Higher,
            per_cpu(work("queries", 1.0)),
        ),
        derived(
            "cpu_ms_per_query",
            "ms/query",
            "server CPU per exactly answered query",
            Direction::Lower,
            cpu_per(work("queries", 1e3)),
        ),
        derived(
            "input_mib_per_s_per_vcpu",
            "MiB/s/vCPU",
            "(W/T)/P: the headline ingest rate: uncompressed OTLP protobuf MiB the clients sent and the server acknowledged, per wall second per provisioned vCPU; OTLP steps only",
            Direction::Higher,
            per_vcpu(work("wire_bytes", 1.0 / 1_048_576.0)),
        ),
        derived(
            "input_mib_per_cpu_s",
            "MiB/cpu-s",
            "W/C: uncompressed OTLP protobuf MiB the clients sent and the server acknowledged, per server CPU-second used; OTLP steps only",
            Direction::Higher,
            per_cpu(work("wire_bytes", 1.0 / 1_048_576.0)),
        ),
        derived(
            "rows_per_s",
            "rows/s",
            "durably acknowledged rows per wall second",
            Direction::Higher,
            rate(work("rows", 1.0)),
        ),
        derived(
            "rows_per_s_per_vcpu",
            "rows/s/vCPU",
            "(W/T)/P: durably acknowledged rows per wall second per provisioned vCPU",
            Direction::Higher,
            per_vcpu(work("rows", 1.0)),
        ),
        derived(
            "rows_per_cpu_s",
            "rows/cpu-s",
            "W/C: durably acknowledged rows per server CPU-second used",
            Direction::Higher,
            per_cpu(work("rows", 1.0)),
        ),
        derived(
            "cpu_us_per_row",
            "µs/row",
            "server CPU per durably acknowledged row",
            Direction::Lower,
            cpu_per(work("rows", 1e6)),
        ),
        derived(
            "memory_per_mib_s",
            "B/(MiB/s)",
            "sampled peak server resident bytes per retained Arrow MiB/s achieved; a sampled peak, not an exact OS high-water mark",
            Direction::Lower,
            Derive::MemoryPer {
                work: "retained_mib".to_owned(),
            },
        ),
        derived(
            "stored_mib_per_s_per_vcpu",
            "MiB/s/vCPU",
            "(W/T)/P: uncompressed Arrow MiB the server stored per wall second per provisioned vCPU; it falls when the schema stores less per row, so it is not an ingest rate",
            Direction::Higher,
            per_vcpu(work("retained_mib", 1.0)),
        ),
        derived(
            "stored_mib_per_cpu_s",
            "MiB/cpu-s",
            "W/C: uncompressed Arrow MiB the server stored per server CPU-second used; not an ingest rate",
            Direction::Higher,
            per_cpu(work("retained_mib", 1.0)),
        ),
    ];
    let phases = WRITE_PHASES
        .iter()
        .map(|(phase, boundary)| (*phase, format!("`{boundary}`")))
        .chain([(
            OTLP_DECODE_PHASE,
            "`bifrost.otlp.traces.decode` or `bifrost.otlp.logs.decode`".to_owned(),
        )]);
    for (phase, boundary) in phases {
        for (statistic, _) in PHASE_STATISTICS {
            metrics.push(Metric::raw(
                &format!("phase_{phase}_{statistic}_ms"),
                "ms",
                &format!(
                    "server diagnostic: nearest-rank {statistic} of the window's successful {boundary} times, its histogram bucket's bounds and sample count; one observation per Scribe append or OTLP export, group stages shared by every append of the group, so phases overlap and are never summed; write steps only"
                ),
            ));
        }
    }
    metrics.extend(Population::root_metrics(
        Role::Driver,
        &[run::OTLP_DRIVER_ROOT],
    ));
    metrics
}

/// The boundary of every judged Bifrost request time.
const SERVER_TIME: &str = "server handler entry until the complete query result is handed off (`bifrost.query`), Gate's durable write acknowledgement (`bifrost.gate.write`), or the OTLP export response (`bifrost.otlp.traces`, `bifrost.otlp.logs`): successful requests' nearest-rank bucket bounds of the server's timing histograms";

/// The boundary of the diagnostic client round trip, which never judges.
const CLIENT_TIME: &str =
    "diagnostic only: client send until its terminal or durable acknowledgement, never judged";

/// What `server_failures` counts.
const SERVER_FAILURES: &str = "server timings at the step's boundary whose outcome is not `success`, counted in their own outcome series and never judged";

/// The settled-state facts the `parquet` experiment reads once after its
/// settlement, outside every window, and reports on the step each
/// describes: `(step, metric, unit, description)`. Each OTLP path's
/// `compression` is the headline storage figure; `storage_ratio` stays as
/// the Arrow-relative diagnostic every path, native included, reports.
pub const SETTLED: [(&str, &str, &str, &str); 7] = [
    (
        "span-shredded-c1",
        "span_shredding_faults",
        "count",
        "1 when the published span files' `attributes` Variant does not shred exactly the keys on at least 10% of spans, or no file shredded; 0 otherwise; read once after settlement",
    ),
    (
        "span-trace-c1",
        "span_window_pruned",
        "count",
        "1 when a one-hour `start_time_unix_nano` window scanned fewer files or row groups (`oracle_query_files_scanned_total`, `oracle_query_row_groups_scanned_total`) than the whole span table; read once after settlement",
    ),
    (
        "full-scan-c1",
        "storage_ratio.otlp-spans",
        "ratio",
        STORAGE_RATIO,
    ),
    (
        "full-scan-c1",
        "storage_ratio.otlp-logs",
        "ratio",
        STORAGE_RATIO,
    ),
    (
        "full-scan-c1",
        "storage_ratio.native-write",
        "ratio",
        STORAGE_RATIO,
    ),
    (
        "full-scan-c1",
        "compression.otlp-spans",
        "ratio",
        COMPRESSION,
    ),
    (
        "full-scan-c1",
        "compression.otlp-logs",
        "ratio",
        COMPRESSION,
    ),
];

/// What each `compression.<path>` reading is.
const COMPRESSION: &str = "uncompressed OTLP protobuf bytes the clients sent and the server acknowledged while the path's sample loaded alone, per byte of its table's growth in published Parquet: input over stored, higher is smaller; WAL, staging, and catalog bytes are excluded";

/// What each `storage_ratio.<path>` reading is.
const STORAGE_RATIO: &str = "the path's table growth in published Parquet bytes per retained Arrow byte inserted while its sample loaded alone: 200,000 rows for native and logs, the 1M-row span fixture for spans, all settled together; the inserted bytes include server-internal rows written meanwhile, and WAL, staging, and catalog bytes are excluded";

/// The L1 declaration of `experiment`: its read steps and their scaling,
/// or the write sweeps and their peaks, the exactness, error, SLO,
/// sanity-floor, scan-fact, and settled-check criteria, within the
/// experiment's own budget: [`WRITES_BUDGET_SECONDS`] for `writes-parquet`,
/// the L1 budget otherwise.
fn l1_declaration(experiment: Experiment, mut base: Declaration, tenants: usize) -> Declaration {
    experiment.name().clone_into(&mut base.experiment);
    if experiment.writes() {
        base.timing.budget_seconds = WRITES_BUDGET_SECONDS;
    }
    let limits = limits(experiment.env(), shard_override().as_deref());
    let (question, fixture, workload) = match experiment {
        Experiment::WritesParquet => (
            "Under the Parquet Scribe settings, whose windows pay for the staging and publication they cause, what does each native, OTLP spans, and OTLP logs write cost the server per CPU-second and per provisioned vCPU at 1 and 64 closed-loop clients up to its durable acknowledgement, with no error, how much publication ran and what backlog remained, and do the native and OTLP write peaks clear their sanity floors?",
            write_fixture(tenants),
            "closed-loop public-client clients, each sending its next request once the last is acknowledged: native `write_batch` of 16,384 rows; OTLP exports of 512 spans or log records with the client's exchanged bearer",
        ),
        Experiment::Hot => (
            "With 10M events rows and 1M spans hot in the span Variant layout the server learned, half staged and half in memtables, does a memtable point lookup keep p99 strictly under 5 ms at 64 closed-loop clients with every answer exact, and what does each read cost the server per CPU-second from each source, for a shredded and a long-tail span key?",
            hot_fixture(),
            "closed-loop public-client clients, each sending its next query once the last answers, every answer checked exactly and bounded to one half: Bifrost SQL events point lookups and 78k-row aggregates; span `attributes ->>` filters on a shredded and a long-tail key, bounded to the half's start times",
        ),
        Experiment::Parquet => (
            "With 10M events rows and 1M spans published as Parquet, does a point lookup keep p99 strictly under 5 ms at 64 closed-loop clients with every answer exact, what does each read cost per CPU-second and scan per query, do the span files shred exactly the keys over the threshold, does a span-time window prune, and what does each write path store per retained byte?",
            read_fixture("parquet"),
            "closed-loop public-client clients, each sending its next query once the last answers, every answer checked exactly: Bifrost SQL events point lookups, 100k-row aggregates, and full scans; span `trace_id` lookups and `attributes ->>` filters on a shredded and a long-tail key",
        ),
        Experiment::UiSql | Experiment::UiSql10x | Experiment::UiSqlLearned => {
            let arm = experiment.ui_arm().unwrap_or(ui::Arm::DEFAULT);
            return ui::declare(base, isolated_metrics(), limits, arm);
        }
        Experiment::Production => return production_declaration(base, limits),
    };
    question.clone_into(&mut base.question);
    base.variables.insert("clients".to_owned(), json!(PAIR));
    base.controls.insert("fixture".to_owned(), fixture);
    base.controls.insert("limits".to_owned(), limits);
    base.controls.insert("workload".to_owned(), json!(workload));
    base.metrics = isolated_metrics();
    if experiment == Experiment::Parquet {
        base.metrics.extend(
            SETTLED
                .iter()
                .map(|(_, metric, unit, description)| Metric::raw(metric, unit, description)),
        );
    }
    let mut reads = Vec::new();
    for (op, _, clients) in experiment.reads() {
        for clients in *clients {
            let id = format!("{op}-c{clients}");
            base.steps.push(windowed(
                experiment,
                &id,
                json!({ "op": op, "clients": clients }),
            ));
            reads.push(id);
        }
    }
    for (op, _, clients) in experiment.reads() {
        if *clients == PAIR {
            base.steps.push(Step::scaling(
                &format!("{op}-scaling"),
                &format!("{op}-c1"),
                &format!("{op}-c64"),
                64.0,
                "rate",
            ));
        }
    }
    let mut writes = Vec::new();
    if experiment.writes() {
        for op in WriteOp::ALL {
            let sweep: Vec<String> = PAIR
                .iter()
                .map(|clients| format!("{}-c{clients}", op.name()))
                .collect();
            for (id, clients) in sweep.iter().zip(PAIR) {
                base.steps.push(windowed(
                    experiment,
                    id,
                    json!({ "op": op.name(), "clients": clients }),
                ));
            }
            base.steps.push(Step::peak(
                &format!("{}-peak", op.name()),
                &sweep,
                "rows_per_s",
            ));
            writes.extend(sweep);
        }
    }
    let measured: Vec<String> = reads.iter().chain(&writes).cloned().collect();
    base.criteria = vec![Criterion::every(
        "no-errors",
        "errors",
        &measured,
        Op::Le,
        0.0,
    )];
    if experiment.writes() {
        for (id, metric, step, floor) in [
            (
                "native-peak-floor",
                "rows_per_s",
                "native-write-peak",
                NATIVE_PEAK_FLOOR,
            ),
            (
                "otlp-spans-peak-floor",
                "input_mib_per_cpu_s",
                "otlp-spans-peak",
                OTLP_PEAK_FLOOR,
            ),
            (
                "otlp-logs-peak-floor",
                "input_mib_per_cpu_s",
                "otlp-logs-peak",
                OTLP_PEAK_FLOOR,
            ),
        ] {
            base.criteria.push(Criterion::limit(
                id,
                metric,
                &[step.to_owned()],
                Op::Ge,
                floor,
            ));
        }
    } else {
        base.criteria.extend([
            Criterion::every("exact-answers", "wrong_results", &reads, Op::Le, 0.0),
            Criterion::limit(
                "point-p99-slo",
                "p99_ms",
                &[format!("{}-c64", experiment.reads()[0].0)],
                Op::Lt,
                POINT_P99_MS,
            )
            .percentile(99),
        ]);
    }
    if experiment == Experiment::Parquet {
        // A settled query must report its own scan; zero is a fact, a
        // missing reading is INVALID evidence.
        for metric in ["scanned_rows_per_query", "scanned_bytes_per_query"] {
            base.criteria.push(Criterion::every(
                &format!("scan-facts.{metric}"),
                metric,
                &reads,
                Op::Ge,
                0.0,
            ));
        }
        base.criteria.extend([
            Criterion::every(
                "span-shredding",
                "span_shredding_faults",
                &["span-shredded-c1".to_owned()],
                Op::Le,
                0.0,
            ),
            Criterion::every(
                "span-pruning",
                "span_window_pruned",
                &["span-trace-c1".to_owned()],
                Op::Ge,
                1.0,
            ),
        ]);
    }
    base
}

/// The tenant the `production` UI journey loads into, beside the events
/// and spans of the first tenant: its own tenant keeps the journey's row
/// counts and answers apart from the larger fixtures.
pub const PRODUCTION_UI_TENANT: usize = 1;

/// The least share of the inserted Arrow bytes that must have left the
/// memtables after the `production` load before any query runs.
const MOVED_SHARE: f64 = 0.25;

/// How long the `production` load waits for [`MOVED_SHARE`] after its last
/// row is acknowledged: Scribe's flushes run in the background.
pub const MOVED_TIMEOUT: Duration = Duration::from_mins(5);

/// Each layout reading's name, unit and what it reads, recorded before
/// and after every `production` step as `layout_before.<name>` and
/// `layout_after.<name>` ([`Residence::set`]).
const LAYOUT: [(&str, &str, &str); 8] = [
    (
        "memtable_rows",
        "rows",
        "rows resident in active and immutable memtables; the server exports no resident row gauge, so it is always unavailable",
    ),
    (
        "memtable_mib",
        "MiB",
        "Arrow MiB in active and immutable memtables (`bifrost_scribe_active_memtable_bytes` + `bifrost_scribe_immutable_memtable_bytes`)",
    ),
    (
        "staged_members",
        "members",
        "durable staged members not yet published (`bifrost_scribe_staging_live_members`)",
    ),
    (
        "staged_mib",
        "MiB",
        "encoded MiB of those staged members (`bifrost_scribe_staging_live_bytes`)",
    ),
    (
        "published_objects",
        "objects",
        "published Parquet objects in the store, every table and tenant",
    ),
    ("published_mib", "MiB", "the summed size of those objects"),
    (
        "published_object_min_mib",
        "MiB",
        "the smallest published object",
    ),
    (
        "published_object_max_mib",
        "MiB",
        "the largest published object",
    ),
];

/// The `production` declaration over `base` under the server's `limits`:
/// one load of the `parquet` events and spans fixtures into the first
/// tenant and the default `ui-sql` journey into
/// [`PRODUCTION_UI_TENANT`], through the production write path under
/// production settings, then each [`PRODUCTION_READS`] step and the
/// [`PRODUCTION_UI`] page step in order against whatever layout the load
/// left. Every step also reports its one cold request and the layout before
/// and after it; each step is judged on errors and exact answers, the
/// 64-client point lookup on its p99 target, and the page step on its p95
/// sample floor.
fn production_declaration(mut base: Declaration, limits: Value) -> Declaration {
    let journey = ui::Arm::DEFAULT.journey;
    "With 55M events rows and 5.5M spans, about 1.5 times the memtable budget, and the UI journey, loaded once through the production write path under production settings, with no tier forced and at least a quarter of the loaded bytes moved out of the memtables by Scribe's own flushes, what does each query cost the server per CPU-second with every answer exact, how long does its first, cold request take, and where were the rows before and after it?".clone_into(&mut base.question);
    base.variables.insert("clients".to_owned(), json!(PAIR));
    base.controls.insert(
        "fixture".to_owned(),
        json!({
            "read": format!("events-55m-as-loaded: {} events rows in bifrost.datasets.events of tenant `bench`", Scale::FULL.production),
            "spans": format!("spans-5m5-as-loaded: {} spans of the spans-2m generator into bifrost.traces.spans of tenant `bench`", Scale::FULL.production_spans),
            "journey": journey,
            "journey_tenant": "bench-001",
            "placement": format!("loaded once before any step through the production ingest paths under production settings; no stage, publish or compaction is forced; before the first step the load waits up to {}s until at least {:.0}% of the Arrow bytes Scribe inserted have left the memtables (staged or published by its own flushes), or every step is not run (a smoke, far below the budget, skips the wait); publication and Forge may still move rows during the steps; each step records the layout before and after it", MOVED_TIMEOUT.as_secs(), MOVED_SHARE * 100.0),
        }),
    );
    base.controls.insert("limits".to_owned(), limits);
    base.controls.insert(
        "workload".to_owned(),
        json!("closed-loop public-client clients, one step at a time in declared order, each step first asking one cold request outside every window: Bifrost SQL events point lookups and full scans, span `trace_id` lookups and `attributes ->>` filters on a shredded and a long-tail key, then the original UI pages cycled by 8 clients; every answer checked exactly"),
    );
    base.controls.insert(
        "corpus".to_owned(),
        json!({ "sha256": ui::corpus_digest() }),
    );
    base.metrics = ui::page_metrics(isolated_metrics());
    base.metrics.push(Metric::raw(
        "cold_ms",
        "ms",
        "diagnostic: client, the step's one cold request (one page for UI steps) from sent to its answer checked, before the step's warmup; network and client included",
    ));
    for when in ["before", "after"] {
        for (name, unit, description) in LAYOUT {
            base.metrics.push(Metric::raw(
                &format!("layout_{when}.{name}"),
                unit,
                &format!(
                    "diagnostic: {when} the step ({}), {description}",
                    if when == "before" {
                        "before its cold request"
                    } else {
                        "after this window"
                    }
                ),
            ));
        }
    }
    let mut reads = Vec::new();
    for (op, _, clients) in PRODUCTION_READS {
        for clients in clients {
            let id = format!("{op}-c{clients}");
            base.steps.push(windowed(
                Experiment::Production,
                &id,
                json!({ "op": op, "clients": clients }),
            ));
            reads.push(id);
        }
    }
    let (op, clients) = PRODUCTION_UI;
    let page = format!("{op}-c{clients}");
    base.steps.push(Step::measured(
        &page,
        json!({ "op": op, "clients": clients }),
    ));
    let measured: Vec<String> = reads.iter().cloned().chain([page.clone()]).collect();
    base.criteria = vec![
        Criterion::every("no-errors", "errors", &measured, Op::Le, 0.0),
        Criterion::every("exact-answers", "wrong_results", &measured, Op::Le, 0.0),
        Criterion::limit(
            "point-p99-slo",
            "p99_ms",
            &[format!("{}-c64", PRODUCTION_READS[0].0)],
            Op::Lt,
            POINT_P99_MS,
        )
        .percentile(99),
        Criterion::every("p95-samples", "p95_ms", &[page], Op::Ge, 0.0).percentile(95),
    ];
    base
}

/// The measured step `id` of `experiment` with `params`, declaring the
/// 10 s window of a step whose 5 s L1 window would leave under 1.25 times
/// its latency percentile's sample floor at TASK-005's observed rates:
/// Parquet c1 aggregates (~930 per 5 s against 1,000) and span trace
/// lookups (~930), c1 native and OTLP spans writes (~150 and ~190 against
/// 200; 1 KiB spans send fewer requests still), and c64 native writes
/// (~1,090 against 1,000); the 100-table native case keeps native's
/// windows.
fn windowed(experiment: Experiment, id: &str, mut params: Value) -> Step {
    let long = match experiment {
        Experiment::Parquet => matches!(id, "small-aggregate-c1" | "span-trace-c1"),
        Experiment::WritesParquet => {
            matches!(
                id,
                "native-write-c1"
                    | "otlp-spans-c1"
                    | "otlp-spans-1k-c1"
                    | "native-write-c64"
                    | "native-write-tables-c1"
                    | "native-write-tables-c64"
            )
        }
        Experiment::Production
        | Experiment::Hot
        | Experiment::UiSql
        | Experiment::UiSql10x
        | Experiment::UiSqlLearned => false,
    };
    if long {
        params[WINDOW_SECONDS] = json!(10);
    }
    Step::measured(id, params)
}

/// The per-signal rows per server CPU-second an L2 rate is calibrated from,
/// and the L1 record it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    /// The L1 record's start, RFC 3339, naming it.
    pub record: String,
    /// The L1 record's measured source commit.
    pub commit: String,
    /// Peak median rows per server CPU-second of each path, in [`SPLIT`]
    /// order of spans, logs, native.
    pub rows_per_cpu_s: [f64; 3],
}

impl Calibration {
    /// Rows per server CPU-second of the [`SPLIT`] mix: the harmonic
    /// combination `1 / Σ(f_i / r_i)`.
    #[must_use]
    pub fn mixed_capacity(&self) -> f64 {
        1.0 / SPLIT
            .iter()
            .zip(self.rows_per_cpu_s)
            .map(|((_, share), rate)| share / rate)
            .sum::<f64>()
    }

    /// The L2 open-loop ingest rate, rows per second:
    /// [`HEADROOM`] × [`Self::mixed_capacity`] × `cores`.
    #[must_use]
    pub fn initial_rate(&self, cores: f64) -> f64 {
        HEADROOM * self.mixed_capacity() * cores
    }
}

/// The calibration the newest compatible valid L1 record gives `base`: a
/// Bifrost level-1 `writes-parquet` record from the same host fingerprint and
/// build profile, flags, and compiler, with the current L1 fixture and
/// limits controls, no validity reason, full (never smoke) mode wherever
/// the record now lives, and a measured non-INVALID sweep step of every
/// write path. Each path's rate is the highest median
/// `rows_per_cpu_s` over its sweep.
///
/// # Errors
///
/// Returns a message naming why no record qualifies.
pub fn calibrate(
    records: &[Record],
    base: &Declaration,
) -> std::result::Result<Calibration, String> {
    let build = |value: &Value, key: &str| value.get(key).cloned();
    let mut compatible: Vec<&Record> = records
        .iter()
        .filter(|record| {
            record.engine == Engine::Bifrost
                && record.level == Level::One
                && record.experiment == Experiment::WritesParquet.name()
                && record.host.fingerprint == base.host.fingerprint
                && ["profile", "rustflags", "compiler"]
                    .iter()
                    .all(|key| build(&record.build, key) == build(&base.build, key))
                && record.controls.values.get("fixture")
                    == Some(&write_fixture(DEFAULT_WRITE_TENANTS))
                && record.controls.values.get("limits")
                    == Some(&limits(&PARQUET_ENV, shard_override().as_deref()))
                && record.validity.reasons.is_empty()
                && record.mode == Mode::Full
                && record.lifecycle.is_none()
        })
        .collect();
    compatible.sort_by_key(|record| std::cmp::Reverse(record.started_at));
    let rate = |record: &Record, op: WriteOp| {
        record
            .steps
            .iter()
            .filter(|step| {
                step.status == Status::Measured
                    && step.verdict != Verdict::Invalid
                    && step.params.get("op").and_then(Value::as_str) == Some(op.name())
            })
            .filter_map(|step| step.summary.get("rows_per_cpu_s"))
            .filter_map(|summary| {
                summary
                    .median
                    .value
                    .filter(|_| summary.median.above.is_none())
            })
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .max_by(f64::total_cmp)
    };
    compatible
        .iter()
        .find_map(|record| {
            let [spans, logs, native] = SPLIT.map(|(op, _)| rate(record, op));
            Some(Calibration {
                record: record.started_at.to_rfc3339(),
                commit: record.commit.clone(),
                rows_per_cpu_s: [spans?, logs?, native?],
            })
        })
        .ok_or_else(|| {
            format!(
                "no compatible valid historical schema-3 L1 `writes-parquet` record measures every write path: {} records read, {} compatible; L1 case-protocol records never calibrate L2",
                records.len(),
                compatible.len()
            )
        })
}

/// The boundary of every judged L2 query time.
const QUERY_TIME: &str = "server: handler entry until the complete query result is handed off (`bifrost.query`), each query class's own case; nearest-rank bucket bounds of the server's timing histograms";

/// The L2 phase metrics of `phase`, with their criteria on the one step.
fn phase_metrics(phase: &str, step: &[String]) -> (Vec<Metric>, Vec<Criterion>) {
    let id = |name: &str| format!("{phase}.{name}");
    let after = if phase == "recovery" {
        ", read only from 30 s after overload ends, so meeting it means the SLOs were restored within 30 s"
    } else {
        ""
    };
    let metrics = vec![
        Metric::raw(
            &id("point_p99_ms"),
            "ms",
            &format!("{QUERY_TIME}: point lookups{after}"),
        ),
        Metric::raw(
            &id("small_p95_ms"),
            "ms",
            &format!("{QUERY_TIME}: dashboard 100k-row aggregates{after}"),
        ),
        Metric::raw(
            &id("million_p95_ms"),
            "ms",
            &format!("{QUERY_TIME}: dashboard 1M-row aggregates{after}"),
        ),
        Metric::raw(
            &id("table_p95_ms"),
            "ms",
            &format!("{QUERY_TIME}: whole-table aggregates{after}; reported, not judged"),
        ),
        Metric::raw(
            &id("scan_p95_ms"),
            "ms",
            &format!("{QUERY_TIME}: heavy full scans{after}"),
        ),
        Metric::raw(
            &id("write_ack_p99_ms"),
            "ms",
            &format!(
                "server: handler entry until the durable write acknowledgement (`bifrost.gate.write`) or OTLP export response (`bifrost.otlp.traces`, `bifrost.otlp.logs`), every successful write that ended in the phase, the client-queue lanes' included; nearest-rank bucket bounds of the server's timing histograms{after}"
            ),
        ),
        Metric::raw(
            &id("visibility_max_ms"),
            "ms",
            &format!(
                "diagnostic only, client: slowest native acknowledgement until its last row is queryable, censored at the 30 s poll limit; never judged{after}"
            ),
        ),
        Metric::raw(
            &id("backlog_growth_s"),
            "s",
            "growth of unacknowledged offered rows over the phase, in seconds of offered ingest",
        ),
        Metric::raw(
            &id("queries"),
            "queries",
            "exactly answered queries in the phase",
        ),
        Metric::raw(
            &id("ingest_rows"),
            "rows",
            "durably acknowledged ingest rows in the phase",
        ),
    ];
    let criteria = vec![
        Criterion::limit(
            &id("point-p99-slo"),
            &id("point_p99_ms"),
            step,
            Op::Lt,
            POINT_P99_MS,
        )
        .percentile(99),
        Criterion::limit(
            &id("small-p95-slo"),
            &id("small_p95_ms"),
            step,
            Op::Lt,
            100.0,
        )
        .percentile(95),
        Criterion::limit(
            &id("million-p95-slo"),
            &id("million_p95_ms"),
            step,
            Op::Lt,
            300.0,
        )
        .percentile(95),
        Criterion::limit(
            &id("scan-p95-slo"),
            &id("scan_p95_ms"),
            step,
            Op::Lt,
            2_000.0,
        )
        .percentile(95),
        Criterion::limit(
            &id("write-ack-p99-slo"),
            &id("write_ack_p99_ms"),
            step,
            Op::Le,
            100.0,
        )
        .percentile(99),
        Criterion::limit(
            &id("backlog-bounded"),
            &id("backlog_growth_s"),
            step,
            Op::Le,
            1.0,
        ),
    ];
    (metrics, criteria)
}

/// The L2 `competing` declaration at `cores` declared server cores, its
/// ingest rate calibrated from the newest compatible record in `records`,
/// or a smoke's [`SMOKE_INGEST_ROWS_PER_S`] when `records` is `None`.
fn competing_declaration(
    mut base: Declaration,
    cores: f64,
    records: Option<&[Record]>,
) -> Declaration {
    let step = vec![COMPETING.to_owned()];
    COMPETING.clone_into(&mut base.experiment);
    base.question = String::from(
        "With 100M events rows published as Parquet and Forge compaction on, does open-loop mixed ingest at 70% of calibrated capacity beside mixed queries offered open loop at 12/s with at most 32 in flight keep point p99 under 5 ms, dashboard p95 under 100/300 ms, heavy scan p95 under 2 s, server write acknowledgements p99 within 100 ms, with every answer exact, every client-queue row durable exactly once, a bounded backlog, a declared queue-full refusal only under overload, and the SLOs restored within 30 s after it?",
    );
    let calibration = records.map(|records| calibrate(records, &base));
    let rate = match &calibration {
        None => SMOKE_INGEST_ROWS_PER_S,
        Some(Ok(calibration)) => calibration.initial_rate(cores),
        Some(Err(message)) => {
            base.refusals
                .push(Reason::new("calibration.missing", message.clone()));
            0.0
        }
    };
    base.variables
        .insert("ingest_rows_per_s".to_owned(), json!(rate));
    base.controls
        .insert("server_cores".to_owned(), json!(cores));
    base.controls.insert(
        "calibration".to_owned(),
        match &calibration {
            None => json!({ "smoke": "a fixed declared rate; a smoke neither takes nor gives a calibration" }),
            Some(Ok(calibration)) => json!({
                "record": calibration.record,
                "commit": calibration.commit,
                "rows_per_cpu_s": { "spans": calibration.rows_per_cpu_s[0], "logs": calibration.rows_per_cpu_s[1], "native": calibration.rows_per_cpu_s[2] },
                "mixed_rows_per_cpu_s": calibration.mixed_capacity(),
                "headroom": HEADROOM,
            }),
            Some(Err(message)) => json!({ "missing": message }),
        },
    );
    base.controls
        .insert("ingest_rows_per_s".to_owned(), json!(rate));
    base.controls.insert(
        "fixture".to_owned(),
        json!({
            "read": "heavy-100m-parquet: 100,000,000 events rows in bifrost.datasets.events, published as Parquet before the step",
            "ingest": write_fixture(DEFAULT_WRITE_TENANTS),
            "client_queue": "one Service tenant emitting Drift observations of 100 features (100 rows each) through `WyrdState`",
        }),
    );
    base.controls.insert(
        "limits".to_owned(),
        limits(&PARQUET_ENV, shard_override().as_deref()),
    );
    base.controls.insert(
        "workload".to_owned(),
        json!({
            "ingest": "open loop by rows: 50% OTLP spans, 30% OTLP logs, 20% native writes; Forge compaction enabled (trigger 2 snapshots) on every ingest table",
            "queries": "open loop at 12 queries/s independent of answers, at most 32 in flight (a due query finding 32 unanswered is missed): 60% point lookup, 25% dashboard (15% 100k-row, 10% 1M-row aggregate), 10% whole-table aggregate, 5% full scan",
            "dashboard_split": { "small": 0.6, "million": 0.4 },
            "client_queue": "three lanes, each a fresh WyrdState per repetition: headroom 1,000 obs/s, ack-delay 500 obs/s behind a 50 ms acknowledgement proxy, in-flight 500 obs/s with max_in_flight 1",
            "phases": "capacity 5/12 of the window; overload fills Oracle's 1,000 queue places behind held slots while ingest continues, then one more query; recovery to the window's end",
            "admission_refusal": run::QUEUE_FULL,
        }),
    );
    base.steps = vec![Step::measured(
        COMPETING,
        json!({ "op": "competing", "query_clients": competing::QUERY_CLIENTS, "query_rate": competing::QUERY_RATE, "ingest_rows_per_s": rate }),
    )];
    let mut metrics = Vec::new();
    let mut criteria = Vec::new();
    for phase in ["capacity", "recovery"] {
        let (phase_metrics, phase_criteria) = phase_metrics(phase, &step);
        metrics.extend(phase_metrics);
        criteria.extend(phase_criteria);
    }
    metrics.extend([
        Metric::raw("overload.queued", "queries", "highest `oracle_queries_queued` while filling"),
        Metric::raw("overload.overflow_refused", "count", "1 when the query sent into the full queue was refused with the queue-full code"),
        Metric::raw("overload.queue_drain_s", "s", "disconnecting the waiters until the queue is empty"),
        Metric::raw("overload.queue_full", "refusals", "queue-full refusals mixed queries saw from overload start until 30 s after it"),
        Metric::raw("errors", "errors", "failed requests of every code, except queue-full during overload and its 30 s grace"),
        Metric::raw("wrong_results", "queries", "answered queries whose rows differ from the exact answer"),
        Metric::raw("drain_s", "s", "window end until every in-flight ingest request is acknowledged"),
        Metric::raw("queries", "queries", "exactly answered mixed queries in the window"),
        Metric::raw("table_aggregates", "queries", "exactly answered whole-table aggregates in the window"),
        Metric::raw("ingest_rows", "rows", "durably acknowledged ingest rows in the window"),
        Metric::raw("queries_after_window", "queries", "exactly answered mixed queries in flight at the window end, answered after it and outside every work-per-CPU metric"),
        Metric::raw("scanned_rows_per_query", "rows/query", "mean rows each in-window mixed query's own executed-plan file scans output (`bifrost.oracle.stream` `rows_scanned` on its trace)"),
        Metric::raw("scanned_bytes_per_query", "B/query", "mean bytes each in-window mixed query's own executed plan scanned (`bifrost.oracle.stream` `bytes_scanned` on its trace)"),
        Metric::raw("retained_mib", "MiB", "retained Arrow MiB the server inserted from the window open to its measured stop, the CPU interval, never during the drain (`bifrost_scribe_memtable_bytes_inserted_total`), including client-queue lanes and server-internal rows"),
        Metric::raw("otlp_wire_mib", "MiB", "encoded OTLP protobuf MiB of ingest acknowledged before the window end, before framing and compression"),
        Metric::raw("ingest_rows_after_window", "rows", "ingest rows in flight at the window end, acknowledged during the drain and outside every work-per-CPU metric"),
        Metric::raw("p50_ms", "ms", "server: capacity-phase point lookup handler entry until its result handoff (`bifrost.query`), exact nanoseconds (12 queries/s, at most 32 in flight, not the L1 64-client objective)"),
        Metric::raw("p95_ms", "ms", "server: capacity-phase point lookup handler entry until its result handoff (`bifrost.query`), exact nanoseconds (12 queries/s, at most 32 in flight)"),
        Metric::raw("p99_ms", "ms", "server: capacity-phase point lookup handler entry until its result handoff (`bifrost.query`), exact nanoseconds (12 queries/s, at most 32 in flight)"),
        Metric::derived("rate", "queries/s", "exactly answered mixed queries per wall second", Direction::Higher, Derive::Rate { work: "queries".to_owned(), scale: 1.0 }),
        Metric::derived("queries_per_cpu_s", "queries/cpu-s", "mixed queries per server CPU-second; the denominator also pays for ingest", Direction::Higher, Derive::PerCpu { work: "queries".to_owned(), scale: 1.0 }),
        Metric::derived("table_aggregates_per_cpu_s", "queries/cpu-s", "whole-table aggregates per server CPU-second; the denominator also pays for everything else", Direction::Higher, Derive::PerCpu { work: "table_aggregates".to_owned(), scale: 1.0 }),
        Metric::derived("ingest_rows_per_cpu_s", "rows/cpu-s", "ingest rows per server CPU-second; the denominator also pays for queries", Direction::Higher, Derive::PerCpu { work: "ingest_rows".to_owned(), scale: 1.0 }),
        Metric::derived("queries_per_s_per_vcpu", "queries/s/vCPU", "mixed queries per wall second per provisioned logical CPU, (W/T)/P", Direction::Higher, Derive::PerVcpu { work: "queries".to_owned(), scale: 1.0 }),
        Metric::derived("stored_mib_per_s_per_vcpu", "MiB/s/vCPU", "(W/T)/P: retained Arrow MiB the server stored per wall second per provisioned logical CPU; not an ingest rate", Direction::Higher, Derive::PerVcpu { work: "retained_mib".to_owned(), scale: 1.0 }),
        Metric::derived("stored_mib_per_cpu_s", "MiB/cpu-s", "W/C: retained Arrow MiB the server stored per server CPU-second; not an ingest rate; the denominator also pays for queries", Direction::Higher, Derive::PerCpu { work: "retained_mib".to_owned(), scale: 1.0 }),
        Metric::derived("input_mib_per_s_per_vcpu", "MiB/s/vCPU", "(W/T)/P: the headline ingest rate: uncompressed OTLP protobuf MiB the clients sent and the server acknowledged, per wall second per provisioned logical CPU", Direction::Higher, Derive::PerVcpu { work: "otlp_wire_mib".to_owned(), scale: 1.0 }),
        Metric::derived("input_mib_per_cpu_s", "MiB/cpu-s", "W/C: uncompressed OTLP protobuf MiB the clients sent and the server acknowledged, per server CPU-second; the denominator also pays for native ingest and queries", Direction::Higher, Derive::PerCpu { work: "otlp_wire_mib".to_owned(), scale: 1.0 }),
        Metric::derived("cpu_ms_per_query", "cpu-ms/query", "server CPU per mixed query, C/W; the numerator also pays for ingest", Direction::Lower, Derive::CpuPer { work: "queries".to_owned(), scale: 1e3 }),
        Metric::derived("ingest_rows_per_s_per_vcpu", "rows/s/vCPU", "ingest rows per wall second per provisioned logical CPU, (W/T)/P", Direction::Higher, Derive::PerVcpu { work: "ingest_rows".to_owned(), scale: 1.0 }),
        Metric::derived("cpu_us_per_ingest_row", "cpu-µs/row", "server CPU per ingest row, C/W; the numerator also pays for queries", Direction::Lower, Derive::CpuPer { work: "ingest_rows".to_owned(), scale: 1e6 }),
    ]);
    criteria.extend([
        Criterion::every(
            "overload.queue-filled",
            "overload.queued",
            &step,
            Op::Ge,
            f64::from(u32::try_from(run::QUEUE_PLACES).unwrap_or(u32::MAX)),
        ),
        Criterion::every(
            "overload.overflow-refused",
            "overload.overflow_refused",
            &step,
            Op::Ge,
            1.0,
        ),
        Criterion::every(
            "overload.queue-drained",
            "overload.queue_drain_s",
            &step,
            Op::Le,
            60.0,
        ),
        Criterion::every("no-errors", "errors", &step, Op::Le, 0.0),
        Criterion::every("exact-answers", "wrong_results", &step, Op::Le, 0.0),
        Criterion::every("drained", "drain_s", &step, Op::Le, 60.0),
    ]);
    let message_bytes = wyrd_client::QueueConfig::default().max_message_bytes;
    for lane in crate::client_queue::LANES {
        let id = |name: &str| format!("queue.{}.{name}", lane.name);
        metrics.extend([
            Metric::raw(&id("refusals"), "observations", "client queue-full refusals outside overload and its 30 s grace"),
            Metric::raw(&id("overload_refusals"), "observations", "client queue-full refusals during overload and its 30 s grace"),
            Metric::raw(&id("row_mismatch"), "rows", "|durable − expected| rows under the lane's run_id, plus record_ids without exactly 100 rows"),
            Metric::raw(&id("bytes_growth"), "B", "least-squares growth of client-owned bytes over the last 10 s of emission"),
            Metric::raw(&id("drain_s"), "s", "`flush` once emission stops"),
            Metric::raw(&id("achieved_rate"), "observations/s", "admitted observations per second of emission"),
        ]);
        criteria.extend([
            Criterion::every(&id("no-refusals"), &id("refusals"), &step, Op::Le, 0.0),
            Criterion::every(&id("exactly-once"), &id("row_mismatch"), &step, Op::Le, 0.0),
            Criterion::limit(
                &id("bytes-bounded"),
                &id("bytes_growth"),
                &step,
                Op::Le,
                message_bytes as f64,
            ),
            Criterion::every(&id("drained"), &id("drain_s"), &step, Op::Le, 60.0),
        ]);
    }
    base.metrics = metrics;
    base.criteria = criteria;
    base
}

/// A tenant-scoped public client of the local server, presenting the
/// server's setup credential as the guide's `WYRD_API_KEY`.
///
/// # Errors
///
/// Returns the client configuration failure.
fn client(server: &LocalServer) -> Result<WyrdClient> {
    tenant_client(server.api_key())
}

/// One public client per tenant `server` provisioned, in setup order, so the
/// first is [`client`]'s `bench` tenant.
///
/// # Errors
///
/// Returns the first client configuration failure.
fn clients(server: &LocalServer) -> Result<Vec<WyrdClient>> {
    server
        .tenants()
        .iter()
        .map(|tenant| tenant_client(&tenant.api_key))
        .collect()
}

/// A public client presenting one tenant's setup `credential`.
///
/// # Errors
///
/// Returns the client configuration failure.
fn tenant_client(credential: &SecretString) -> Result<WyrdClient> {
    Ok(WyrdClient::with_config(ClientConfig {
        credential: Some(credential.clone()),
        ..ClientConfig::from_global_with_overrides(&GlobalConfig::default(), Some(SERVER_URL), None)
    })?)
}

/// Scribe's gauge of cached learned Variant layouts, by namespace.
const LAYOUTS_LEARNED: &str = "bifrost_scribe_variant_layouts_learned";

/// Publishes everything `server`'s Scribe holds through the benchmark
/// control and requires the publish to have taught it a `bifrost.traces`
/// Variant layout, so later span rows are written in that learned layout.
///
/// # Errors
///
/// Returns a failed platform sign-in or publish, an empty publish, or no
/// learned layout.
pub async fn learn_span_layout(server: &LocalServer) -> Result<()> {
    let claims = platform(server).await?.publish_scribe().await?;
    let learned = server
        .metrics()
        .await?
        .sum(LAYOUTS_LEARNED, &["namespace=\"bifrost.traces\""]);
    if claims == 0 || learned < 1.0 {
        return Err(format!(
            "publishing the span sample published {claims} claims and taught {learned} bifrost.traces Variant layouts"
        )
        .into());
    }
    Ok(())
}

/// The platform session on `server` of the platform root credential its
/// first `setup` disclosed: the only identity the benchmark control admits.
///
/// # Errors
///
/// Returns an error when `setup` disclosed no credential, or the exchange
/// for a platform session fails.
async fn platform(server: &LocalServer) -> Result<Platform> {
    let credential = server
        .platform_credential()
        .ok_or("`wyrd-server setup` disclosed no platform credential")?;
    let client = WyrdClient::with_config(ClientConfig {
        credential: Some(credential.clone()),
        ..ClientConfig::from_global_with_overrides(&GlobalConfig::default(), Some(SERVER_URL), None)
    })?;
    Ok(Platform::connect_with(&client).await?)
}

/// Starts the release server with Scribe settings `settings` and `tenants`
/// tenants: `bench`, then `bench-001` onwards.
///
/// # Errors
///
/// Returns the binary lookup or start failure.
async fn start(settings: &[(&str, &str)], tenants: usize) -> Result<LocalServer> {
    let binary = wyrd_testing::capacity::release_binary()?;
    let slugs: Vec<String> = std::iter::once("bench".to_owned())
        .chain((1..tenants).map(|tenant| format!("bench-{tenant:03}")))
        .collect();
    let slugs: Vec<&str> = slugs.iter().map(String::as_str).collect();
    Ok(LocalServer::start(&binary, &slugs, settings).await?)
}

/// One write path's sender and the cursor every later window continues.
pub type Lane = (WriteOp, run::Sender, Arc<AtomicI64>);

/// Every write path of `ops`, in that order, over the public `client`, each
/// cursor at zero, spreading `rows_per_day` rows over each day of event time:
/// [`WRITE_EVENT_ROWS_PER_DAY`] for measured ingest (the L1 write cases and
/// L2 `competing`), [`WRITE_FIXTURE_ROWS`] for the storage samples read
/// experiments load.
///
/// # Errors
///
/// Returns the native writer's connection or registration failure, or the
/// OTLP connection failure.
async fn lanes(
    clients: &[WyrdClient],
    ops: &[WriteOp],
    rows_per_day: i64,
    tenants: usize,
) -> Result<Vec<Lane>> {
    let client = clients.first().ok_or("the server provisioned no tenant")?;
    let otlp = run::Otlp::connect(std::slice::from_ref(client)).await?;
    let mut lanes = Vec::new();
    for op in ops {
        let sender = match op {
            WriteOp::Native => {
                run::Sender::native(
                    client,
                    &[workload::INGEST_TABLE],
                    workload::Fixture {
                        first: 0,
                        rows: rows_per_day,
                    },
                )
                .await?
            }
            WriteOp::NativeTables => {
                let tables: Vec<String> = (0..WRITE_TABLES)
                    .map(|table| format!("{}_{table:03}", workload::INGEST_TABLE))
                    .collect();
                let tables: Vec<&str> = tables.iter().map(String::as_str).collect();
                run::Sender::native(
                    client,
                    &tables,
                    workload::Fixture {
                        first: 0,
                        rows: rows_per_day,
                    },
                )
                .await?
            }
            WriteOp::Spans | WriteOp::WideSpans => run::Sender::Spans(
                otlp.clone(),
                telemetry::Telemetry {
                    spans: rows_per_day,
                    wide: *op == WriteOp::WideSpans,
                },
            ),
            WriteOp::Logs => run::Sender::Logs(
                otlp.clone(),
                logs::Logs {
                    records: rows_per_day,
                },
            ),
            WriteOp::TenantLogs => run::Sender::Logs(
                run::Otlp::connect(&clients[..tenants.min(clients.len())]).await?,
                logs::Logs {
                    records: rows_per_day,
                },
            ),
            WriteOp::SkewedLogs => {
                // Request `n` presents `skewed[n % len]`: even slots are
                // `bench`, odd slots each small tenant once per cycle.
                let small = clients
                    .get(1..)
                    .filter(|small| !small.is_empty())
                    .ok_or("the skewed case needs small tenants beside `bench`")?;
                let skewed: Vec<WyrdClient> = small
                    .iter()
                    .flat_map(|tenant| [client.clone(), tenant.clone()])
                    .collect();
                run::Sender::Logs(
                    run::Otlp::connect(&skewed).await?,
                    logs::Logs {
                        records: rows_per_day,
                    },
                )
            }
        };
        lanes.push((*op, sender, Arc::new(AtomicI64::new(0))));
    }
    Ok(lanes)
}

/// Where Scribe holds rows, from one benchmark snapshot and the store.
#[derive(Debug)]
struct Residence {
    /// Arrow bytes in active and immutable memtables.
    memtable_bytes: f64,
    /// Durable staged members not yet published.
    staged_members: f64,
    /// Encoded bytes of those staged members.
    staged_bytes: f64,
    /// Claims taken but not yet published.
    outstanding_claims: f64,
    /// Each published Parquet object's size in the store, in bytes.
    published: Vec<u64>,
    /// Arrow bytes Scribe has inserted into memtables since it started.
    inserted_bytes: f64,
}

impl Residence {
    /// Reads the server's memtable, staging, and claim gauges and the
    /// store's Parquet objects.
    ///
    /// # Errors
    ///
    /// Returns the scrape failure.
    async fn read(server: &LocalServer) -> Result<Self> {
        let metrics = server.metrics().await?;
        Ok(Self {
            memtable_bytes: metrics.sum("bifrost_scribe_active_memtable_bytes", &[])
                + metrics.sum("bifrost_scribe_immutable_memtable_bytes", &[]),
            staged_members: metrics.sum("bifrost_scribe_staging_live_members", &[]),
            staged_bytes: metrics.sum("bifrost_scribe_staging_live_bytes", &[]),
            outstanding_claims: metrics.sum("bifrost_scribe_staging_outstanding_claims", &[]),
            published: parquet(&server.storage_dir())
                .into_iter()
                .map(|(_, bytes)| bytes)
                .collect(),
            inserted_bytes: metrics.sum(isolated::INSERTED, &[]),
        })
    }

    /// The share of every Arrow byte Scribe inserted that has left the
    /// memtables (staged or published), 0 when nothing was inserted.
    fn moved_share(&self) -> f64 {
        if self.inserted_bytes > 0.0 {
            1.0 - self.memtable_bytes / self.inserted_bytes
        } else {
            0.0
        }
    }

    /// Waits until at least [`MOVED_SHARE`] of the inserted Arrow bytes have
    /// left the memtables, polling every second for at most `timeout`: the
    /// proof that a load went through Scribe's own flushes rather than
    /// staying in memory.
    ///
    /// # Errors
    ///
    /// Returns a scrape failure, or a message giving the layout when
    /// `timeout` passed first.
    async fn await_moved(server: &LocalServer, timeout: Duration) -> Result<()> {
        let started = Instant::now();
        loop {
            let residence = Self::read(server).await?;
            if residence.moved_share() >= MOVED_SHARE {
                tracing::info!(
                    seconds = started.elapsed().as_secs_f64(),
                    moved = residence.moved_share(),
                    "the load left the memtables"
                );
                return Ok(());
            }
            if started.elapsed() >= timeout {
                return Err(format!(
                    "the load stayed in memtables: after {}s {:.0}% of {:.0} MiB inserted had left them (need {:.0}%); memtable {:.0} MiB, {} staged, {} published files",
                    timeout.as_secs(),
                    residence.moved_share() * 100.0,
                    residence.inserted_bytes / isolated::MIB,
                    MOVED_SHARE * 100.0,
                    residence.memtable_bytes / isolated::MIB,
                    residence.staged_members,
                    residence.published.len()
                )
                .into());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Sets this layout on `repetition` as each [`LAYOUT`] reading under
    /// `prefix` (`layout_before` or `layout_after`): exact gauges and
    /// object sizes, the size extremes missing when nothing is published,
    /// and memtable rows always missing, since no gauge reads them.
    fn set(&self, repetition: &mut Repetition, prefix: &str) {
        let mib = |bytes: f64| Reading::exact(bytes / isolated::MIB);
        let size = |extreme: Option<&u64>| {
            extreme.map_or_else(
                || Reading::missing("no Parquet object is published"),
                |bytes| mib(bytes.to_f64().unwrap_or(f64::MAX)),
            )
        };
        let readings = [
            Reading::missing("the server exports no resident memtable row gauge"),
            mib(self.memtable_bytes),
            Reading::exact(self.staged_members),
            mib(self.staged_bytes),
            Reading::count(self.published.len() as u64),
            mib(self
                .published
                .iter()
                .sum::<u64>()
                .to_f64()
                .unwrap_or(f64::MAX)),
            size(self.published.iter().min()),
            size(self.published.iter().max()),
        ];
        for ((name, ..), reading) in LAYOUT.iter().zip(readings) {
            repetition.set(&format!("{prefix}.{name}"), reading);
        }
    }

    /// Whether every row is published: nothing in a memtable, staged, or
    /// claimed, and at least one Parquet object in the store.
    fn all_published(&self) -> bool {
        self.memtable_bytes == 0.0
            && self.staged_members == 0.0
            && self.outstanding_claims == 0.0
            && !self.published.is_empty()
    }

    /// Waits until every written row is published as Parquet, polling every
    /// second for at most `timeout`.
    ///
    /// # Errors
    ///
    /// Returns a scrape failure, or a message saying where the rows still
    /// were when `timeout` passed.
    async fn settle(server: &LocalServer, timeout: Duration) -> Result<()> {
        let started = Instant::now();
        loop {
            let residence = Self::read(server).await?;
            if residence.all_published() {
                tracing::info!(
                    seconds = started.elapsed().as_secs_f64(),
                    "fixture published"
                );
                return Ok(());
            }
            if started.elapsed() >= timeout {
                return Err(format!(
                    "not all published after {}s: memtable {:.0} MiB, {} staged, {} claims, {} published files",
                    timeout.as_secs(),
                    residence.memtable_bytes / f64::from(1 << 20),
                    residence.staged_members,
                    residence.outstanding_claims,
                    residence.published.len()
                )
                .into());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// The published Parquet files of `table` under the `file://` store rooted
/// at `root`.
pub fn table_files(root: &Path, table: &str) -> Vec<std::path::PathBuf> {
    let segment = segment(table);
    parquet(root)
        .into_iter()
        .map(|(path, _)| path)
        .filter(|path| path.to_string_lossy().contains(&segment))
        .collect()
}

/// The `/<segment>/<name>/` key part of `table`'s objects: the name without
/// its `bifrost` catalog, which object keys do not carry.
fn segment(table: &str) -> String {
    let name = table.strip_prefix("bifrost.").unwrap_or(table);
    format!("/{}/", name.replace('.', "/"))
}

/// Sums the sizes of `table`'s Parquet objects under the `file://` store
/// rooted at `root`, whose keys hold `/<segment>/<name>/` after the tenant.
pub fn parquet_bytes(root: &Path, table: &str) -> u64 {
    let segment = segment(table);
    parquet(root)
        .iter()
        .filter(|(path, _)| path.to_string_lossy().contains(&segment))
        .map(|(_, bytes)| bytes)
        .sum()
}

/// Every Parquet object under the `file://` store rooted at `root`, with
/// its size.
fn parquet(root: &Path) -> Vec<(std::path::PathBuf, u64)> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for path in std::fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
        {
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "parquet")
            {
                let bytes = std::fs::metadata(&path).map_or(0, |metadata| metadata.len());
                found.push((path, bytes));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `production` load counts as moved only once a quarter of the
    /// inserted Arrow bytes have left the memtables; an all-memtable load,
    /// or one with nothing inserted, never does.
    #[test]
    fn a_load_moves_only_when_a_quarter_left_the_memtables() {
        let residence = |memtable_bytes: f64, inserted_bytes: f64| Residence {
            memtable_bytes,
            staged_members: 0.0,
            staged_bytes: 0.0,
            outstanding_claims: 0.0,
            published: Vec::new(),
            inserted_bytes,
        };
        assert!(residence(100.0, 100.0).moved_share() < MOVED_SHARE);
        assert!(residence(76.0, 100.0).moved_share() < MOVED_SHARE);
        assert!(residence(75.0, 100.0).moved_share() >= MOVED_SHARE);
        assert!(residence(0.0, 0.0).moved_share() < MOVED_SHARE);
    }

    /// A default-shard run keeps the limits text earlier records carry, and
    /// a shard override is named so it never matches a default record.
    #[test]
    fn limits_name_only_a_set_shard_override() {
        assert_eq!(
            limits(&PARQUET_ENV, None),
            json!(
                "server defaults on the whole host except WYRD_MAX_FILE_RETENTION_TIME=10; no resource quota"
            )
        );
        let sharded = limits(&PARQUET_ENV, Some("4"));
        assert_eq!(
            sharded,
            json!(
                "server defaults on the whole host except WYRD_MAX_FILE_RETENTION_TIME=10, WYRD_SCRIBE_SHARD_COUNT=4; no resource quota"
            )
        );
        assert_ne!(sharded, limits(&PARQUET_ENV, None));
    }

    /// Measured ingest sends near-live event time: even the fastest case's
    /// rows (native at about 2.6M rows/s over a 150 s case, under 400M rows)
    /// stay inside the first hourly partition on every write path.
    #[test]
    fn measured_ingest_stays_within_one_hourly_partition() {
        const CASE_ROWS: i64 = 400_000_000;
        let hour_nanos = workload::HOUR_MS * 1_000_000;
        let native = workload::Fixture {
            first: 0,
            rows: WRITE_EVENT_ROWS_PER_DAY,
        };
        assert!(
            native.event_time(CASE_ROWS) - native.event_time(0) < workload::HOUR_MS,
            "native"
        );
        let spans = telemetry::Telemetry {
            spans: WRITE_EVENT_ROWS_PER_DAY,
            wide: false,
        };
        assert!(
            spans.start_nanos(CASE_ROWS) - spans.start_nanos(0) < hour_nanos,
            "spans"
        );
        let logs = logs::Logs {
            records: WRITE_EVENT_ROWS_PER_DAY,
        };
        assert!(
            logs.time_nanos(CASE_ROWS) - logs.time_nanos(0) < hour_nanos,
            "logs"
        );
    }

    /// The two hot halves split each fixture into whole traces whose start
    /// times do not overlap each other or the day-2 learning sample, so
    /// each bounded read counts one half alone.
    ///
    /// # Panics
    ///
    /// Panics when a half splits a trace or two start-time ranges overlap.
    #[test]
    fn hot_halves_hold_disjoint_whole_trace_ranges() {
        let generator = telemetry::Telemetry {
            spans: WRITE_FIXTURE_ROWS,
            wide: false,
        };
        for scale in [Scale::FULL, Scale::SMOKE] {
            let [staged, memtable] = Half::ALL.map(|half| half.range(scale.spans));
            assert!(
                [staged, memtable]
                    .iter()
                    .all(|(first, last)| first % telemetry::SPANS_PER_TRACE == 0
                        && last % telemetry::SPANS_PER_TRACE == 0
                        && first < last),
                "{staged:?} {memtable:?} split a trace"
            );
            assert_eq!((staged.1, memtable.1), (memtable.0, scale.spans));
            assert!(
                generator.start_nanos(staged.1 - 1) < generator.start_nanos(memtable.0)
                    && generator.start_nanos(memtable.1)
                        <= generator.start_nanos(WRITE_FIXTURE_ROWS),
                "the halves' start-time bounds overlap"
            );
            assert_eq!(
                Half::ALL.map(|half| half.range(scale.standard)),
                [
                    (0, scale.standard / 2),
                    (scale.standard / 2, scale.standard)
                ]
            );
        }
    }

    /// Every write path and read the experiments label is a benchmark case
    /// the server classifies, so no request is timed as an unknown case.
    ///
    /// # Panics
    ///
    /// Panics when a case is missing from the server's closed set.
    #[test]
    fn every_benchmark_case_is_declared_to_the_server() {
        let reads = PARQUET_READS
            .iter()
            .chain(&HOT_READS)
            .map(|(_, read, _)| read.case());
        for case in WriteOp::ALL.map(WriteOp::name).into_iter().chain(reads) {
            assert!(wyrd_benchmark::CASES.contains(&case), "{case}");
        }
    }

    /// A case process opens lanes only for the paths its steps select and
    /// provisions the tenants the widest of them spreads over; a path whose
    /// name prefixes another's is not selected by the longer one's steps.
    ///
    /// # Panics
    ///
    /// Panics when a selection or tenant count drifts.
    #[test]
    fn write_selection_provisions_only_the_selected_spread() {
        let steps = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let only = WriteOp::selected(Some(&steps(&["otlp-logs-skewed-c1"])));
        assert_eq!(only, [WriteOp::SkewedLogs]);
        assert_eq!(
            WriteOp::tenants(&only, DEFAULT_WRITE_TENANTS),
            1 + SKEWED_SMALL_TENANTS
        );
        assert_eq!(
            WriteOp::tenants(&only, 5_000),
            1 + SKEWED_SMALL_TENANTS,
            "a skewed-only run ignores the tenant spread"
        );
        let tables = WriteOp::selected(Some(&steps(&["native-write-tables-peak"])));
        assert_eq!(tables, [WriteOp::NativeTables]);
        assert_eq!(WriteOp::tenants(&tables, DEFAULT_WRITE_TENANTS), 1);
        let tenants = WriteOp::selected(Some(&steps(&["otlp-logs-tenants-c64", "otlp-logs-c1"])));
        assert_eq!(tenants, [WriteOp::Logs, WriteOp::TenantLogs]);
        assert_eq!(
            WriteOp::tenants(&tenants, DEFAULT_WRITE_TENANTS),
            DEFAULT_WRITE_TENANTS
        );
        assert_eq!(WriteOp::tenants(&tenants, 7), 7);
        assert_eq!(WriteOp::selected(None), WriteOp::ALL);
    }

    /// A table's stored bytes sum only its own Parquet objects, never a
    /// sibling table's or a non-Parquet object.
    ///
    /// # Panics
    ///
    /// Panics when another object is counted.
    #[test]
    fn parquet_bytes_count_only_the_tables_own_objects() {
        let root = tempfile::tempdir().expect("store");
        for (key, bytes) in [
            ("tenants/t/traces/spans/data/a.parquet", 3),
            ("tenants/t/traces/spans/data/b.parquet", 4),
            ("tenants/t/traces/spans/metadata/v1.json", 50),
            ("tenants/t/traces/spans_old/data/c.parquet", 100),
            ("tenants/t/logs/records/data/d.parquet", 200),
        ] {
            let path = root.path().join(key);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            std::fs::write(path, vec![0; bytes]).expect("object");
        }
        assert_eq!(parquet_bytes(root.path(), WriteOp::Spans.table()), 7);
        assert_eq!(parquet_bytes(root.path(), WriteOp::Native.table()), 0);
    }

    /// The harmonic mix weights each path by its share of rows, and the
    /// initial rate is 70% of it per declared core.
    ///
    /// # Panics
    ///
    /// Panics when the arithmetic drifts.
    #[test]
    fn calibration_mixes_harmonically() {
        let calibration = Calibration {
            record: String::new(),
            commit: String::new(),
            rows_per_cpu_s: [100_000.0, 30_000.0, 400_000.0],
        };
        let mixed = 1.0 / (0.5 / 100_000.0 + 0.3 / 30_000.0 + 0.2 / 400_000.0);
        assert!((calibration.mixed_capacity() - mixed).abs() < 1e-6);
        assert!((calibration.initial_rate(8.0) - 0.7 * mixed * 8.0).abs() < 1e-6);
        let equal = Calibration {
            rows_per_cpu_s: [1_000.0; 3],
            ..calibration
        };
        assert!((equal.mixed_capacity() - 1_000.0).abs() < 1e-9);
    }

    /// `--server-cores` defaults to eight and refuses a non-positive value.
    ///
    /// # Panics
    ///
    /// Panics when the flag is misread.
    #[test]
    fn server_cores_defaults_and_validates() {
        let arguments = |rest: &[&str]| -> Vec<String> {
            std::iter::once("capacity")
                .chain(rest.iter().copied())
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(server_cores(&arguments(&[])), Ok(SERVER_CORES));
        assert_eq!(server_cores(&arguments(&["--server-cores", "4"])), Ok(4.0));
        assert!(server_cores(&arguments(&["--server-cores", "0"])).is_err());
        assert!(server_cores(&arguments(&["--server-cores"])).is_err());
    }
}
