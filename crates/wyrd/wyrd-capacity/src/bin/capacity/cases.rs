//! The L1 case registry: every independently executed L1 case of each
//! category, its family, and which sweeps run it ([`Sweeps`]).
//!
//! A **case** is one declared workload, fixture and load configuration; a
//! **sweep** is one category invocation over selected cases. The routine
//! selection, `--list-cases`, `--cases` validation and the order a default
//! sweep runs in all read [`Category::cases`], so the three cannot disagree.
//! A selector is the case id, or `family/id` where the id recurs within its
//! category; `family/id` is always accepted. Resolution refuses unknown,
//! ambiguous or repeated selectors before any build artifact is read or case
//! launched.

use std::fmt::Write as _;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use wyrd_capacity::experiment::{Allowances, Engine};
use wyrd_capacity::profile::ProfileMode;

use crate::flags;

/// The four L1 categories, each one `mise run benchmark:l1:<category>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// Direct verification through the public SDKs.
    Verification,
    /// The AI gateway's added overhead.
    Gateway,
    /// Bifrost ingest through durable acknowledgement.
    BifrostWrites,
    /// Bifrost queries over each storage tier.
    BifrostReads,
}

/// How long a case warms up and measures; nothing else differs between two
/// clocks of one case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Clock {
    /// 10 s of warmup, then three 10 s windows: iterating on a change.
    Fast,
    /// The category's whole clock, the only one history accepts.
    Full,
}

impl Clock {
    /// The clock's label, and its `capacity case --clock` value.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Full => "full",
        }
    }

    /// The clock [`Self::name`] names.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Fast, Self::Full]
            .into_iter()
            .find(|clock| clock.name() == name)
    }
}

/// Which sweeps of its category run a case that no `--cases` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sweeps {
    /// Every sweep.
    Routine,
    /// Only a `--soak` sweep, after the routine cases.
    Soak,
    /// None: the case runs only when selected.
    Targeted,
}

impl Sweeps {
    /// The registry and `--list-cases` status.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Routine => "routine",
            Self::Soak => "soak",
            Self::Targeted => "targeted",
        }
    }
}

/// One registered L1 case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Case {
    /// The category whose command runs it.
    pub category: Category,
    /// The family: the experiment that declares the case's step.
    pub family: &'static str,
    /// The step id within its family.
    pub id: &'static str,
    /// The sweeps that run it unselected.
    pub sweeps: Sweeps,
}

/// The registry: `category, family, id, routine|soak|targeted` lines, which
/// `scripts/benchmarks/l1.sh` also reads to list cases without a build.
const REGISTRY: &str = include_str!("cases.tsv");

/// Every registered case of every category, in registry order.
static CASES: LazyLock<Vec<Case>> = LazyLock::new(|| {
    REGISTRY
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let fields: Vec<&'static str> = line.split('\t').collect();
            let [category, family, id, sweep] = fields[..] else {
                panic!("cases.tsv line `{line}` has not four fields");
            };
            Case {
                category: Category::parse(category)
                    .unwrap_or_else(|| panic!("cases.tsv names no category `{category}`")),
                family,
                id,
                sweeps: [Sweeps::Routine, Sweeps::Soak, Sweeps::Targeted]
                    .into_iter()
                    .find(|sweeps| sweeps.name() == sweep)
                    .unwrap_or_else(|| {
                        panic!("cases.tsv status `{sweep}` is not routine, soak or targeted")
                    }),
            }
        })
        .collect()
});

/// The family whose selected cases share one case process: one server
/// loads the fixture once through the production write path, then each
/// selected query runs against the layout that load produced.
pub const SHARED_FAMILY: &str = "production";

/// The setup allowance of the shared load, seconds: the 55M-row events and
/// 5.5M-span load (165M rows loaded in about 180 s, so about 70 s), the UI
/// journey, and the wait of at most 300 s for the load to leave the
/// memtables.
pub const LOAD_SECONDS: u64 = 480;

/// Flags a category command accepts beside `--cases` and `--profile`.
const SWITCHES: [&str; 3] = ["--list-cases", "--allow-dirty", "--soak"];

impl Category {
    /// Every category, in documentation order.
    pub const ALL: [Self; 4] = [
        Self::Verification,
        Self::Gateway,
        Self::BifrostWrites,
        Self::BifrostReads,
    ];

    /// The category's command word, as in `benchmark:l1:<name>`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Verification => "verification",
            Self::Gateway => "gateway",
            Self::BifrostWrites => "bifrost-writes",
            Self::BifrostReads => "bifrost-reads",
        }
    }

    /// The category `name` selects.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|category| category.name() == name)
    }

    /// The engine whose workloads run the category's cases.
    #[must_use]
    pub const fn engine(self) -> Engine {
        match self {
            Self::Verification => Engine::Verification,
            Self::Gateway => Engine::Gateway,
            Self::BifrostWrites | Self::BifrostReads => Engine::Bifrost,
        }
    }

    /// The clock a sweep runs on, with `--soak` when `soak`: Verification
    /// and Gateway iterate on the fast clock and soak on the full one;
    /// Bifrost has only its full clock.
    ///
    /// # Errors
    ///
    /// Returns a message for `soak` in a category with one clock.
    pub fn clock(self, soak: bool) -> Result<Clock, String> {
        match (self, soak) {
            (Self::Verification | Self::Gateway, false) => Ok(Clock::Fast),
            (Self::Verification | Self::Gateway, true) | (_, false) => Ok(Clock::Full),
            (_, true) => Err(format!(
                "--soak is not a {} flag: its sweep always runs the full clock",
                self.name()
            )),
        }
    }

    /// The phase envelope every case of the category runs inside on `clock`:
    /// the writes envelope for Bifrost writes, which has no fast clock, and
    /// the L1 one otherwise.
    #[must_use]
    pub const fn allowances(self, clock: Clock) -> Allowances {
        match (self, clock) {
            (Self::BifrostWrites, _) => Allowances::L1_WRITES,
            (_, Clock::Fast) => Allowances::L1_FAST,
            (_, Clock::Full) => Allowances::L1,
        }
    }

    /// Valued flags the category forwards to each case: Gateway's
    /// `--pace <requests/s>` offers each window open loop at that rate;
    /// Bifrost writes' `--tenants <n>` sets how many tenants the
    /// multi-tenant cases spread over.
    #[must_use]
    pub const fn valued(self) -> &'static [&'static str] {
        match self {
            Self::Gateway => &["--pace"],
            Self::BifrostWrites => &["--tenants"],
            Self::Verification | Self::BifrostReads => &[],
        }
    }

    /// Every registered case of the category, in registry order: routine
    /// cases first, then soak ones, in the order the sweeps run them.
    ///
    /// # Panics
    ///
    /// Panics when the compiled-in `cases.tsv` is malformed, an invariant
    /// the registry tests hold.
    #[must_use]
    pub fn cases(self) -> Vec<Case> {
        CASES
            .iter()
            .filter(|case| case.category == self)
            .copied()
            .collect()
    }

    /// The sweep without `--cases`, in declared order: the routine cases,
    /// then the soak ones under `soak`.
    #[must_use]
    pub fn sweep(self, soak: bool) -> Vec<Case> {
        self.cases()
            .into_iter()
            .filter(|case| case.sweeps == Sweeps::Routine || (soak && case.sweeps == Sweeps::Soak))
            .collect()
    }

    /// The `--list-cases` output: one line per case with its exact
    /// selector, family and status, in registry order.
    #[must_use]
    pub fn list(self) -> String {
        let cases = self.cases();
        let count = |sweeps| cases.iter().filter(|case| case.sweeps == sweeps).count();
        let mut out = format!(
            "{} L1 cases ({} routine, {} soak, {} targeted)\n",
            self.name(),
            count(Sweeps::Routine),
            count(Sweeps::Soak),
            count(Sweeps::Targeted)
        );
        for case in &cases {
            let _ = writeln!(
                out,
                "{}\t{}\t{}",
                case.selector(),
                case.family,
                case.sweeps.name()
            );
        }
        out
    }

    /// The case `selector` names: `family/id`, or a bare id that names
    /// exactly one case of the category.
    ///
    /// # Errors
    ///
    /// Returns a message naming an unknown selector, or every
    /// family-qualified candidate of an ambiguous one.
    pub fn case(self, selector: &str) -> Result<Case, String> {
        let cases = self.cases();
        if let Some((family, id)) = selector.split_once('/') {
            return cases
                .into_iter()
                .find(|case| case.family == family && case.id == id)
                .ok_or_else(|| {
                    format!(
                        "`{selector}` is not a {} case; run with --list-cases",
                        self.name()
                    )
                });
        }
        let matching: Vec<Case> = cases
            .into_iter()
            .filter(|case| case.id == selector)
            .collect();
        match matching.as_slice() {
            [case] => Ok(*case),
            [] => Err(format!(
                "`{selector}` is not a {} case; run with --list-cases",
                self.name()
            )),
            several => Err(format!(
                "`{selector}` is ambiguous; name one of {}",
                several
                    .iter()
                    .map(|case| format!("`{}/{}`", case.family, case.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

impl Case {
    /// Whether another case of the category shares this id, so its
    /// selector needs its family.
    fn recurs(&self) -> bool {
        self.category
            .cases()
            .iter()
            .filter(|case| case.id == self.id)
            .count()
            > 1
    }

    /// Whether the case shares one case process with the other selected
    /// [`SHARED_FAMILY`] cases instead of running alone.
    #[must_use]
    pub fn shared(&self) -> bool {
        self.family == SHARED_FAMILY
    }

    /// Whether the case needs PostgreSQL: every one but the engine cases,
    /// which run no server.
    #[must_use]
    pub fn hosted(&self) -> bool {
        self.family != crate::verification::engine::EXPERIMENT
    }

    /// The phase allowances one case is judged against on `clock`: its
    /// category's, except that a shared case's setup is the shared load's
    /// [`LOAD_SECONDS`].
    #[must_use]
    pub fn allowances(&self, clock: Clock) -> Allowances {
        let allowances = self.category.allowances(clock);
        if self.shared() {
            Allowances {
                setup_seconds: LOAD_SECONDS,
                ..allowances
            }
        } else {
            allowances
        }
    }

    /// The case's exact selector: its id, or `family/id` when the id
    /// recurs within the category.
    #[must_use]
    pub fn selector(&self) -> String {
        if self.recurs() {
            format!("{}/{}", self.family, self.id)
        } else {
            self.id.to_owned()
        }
    }

    /// The command line, after the program name, of the engine plan that
    /// declares exactly the cases of `unit`, one family's, in run order:
    /// `l1 <engine> [family] --steps <id,...>` with the forwarded `flags`.
    /// Every selection of a case alone produces the same plan arguments.
    ///
    /// # Panics
    ///
    /// Panics when `unit` is empty, which [`Case::units`] never yields.
    #[must_use]
    pub fn plan_arguments(unit: &[Self], flags: &[String]) -> Vec<String> {
        let first = unit.first().expect("a unit holds at least one case");
        let mut arguments = vec!["capacity".to_owned()];
        if first.category.engine() == Engine::Bifrost {
            arguments.push(first.family.to_owned());
        }
        let ids: Vec<&str> = unit.iter().map(|case| case.id).collect();
        arguments.extend(["--steps".to_owned(), ids.join(",")]);
        arguments.extend(flags.iter().cloned());
        arguments
    }

    /// The case processes a sweep of `cases` starts, in run order: every
    /// shared case runs in the one unit placed where the first of them was
    /// selected, in selection order, and every other case runs alone.
    #[must_use]
    pub fn units(cases: &[Self]) -> Vec<Vec<Self>> {
        let mut units: Vec<Vec<Self>> = Vec::new();
        let mut shared: Option<usize> = None;
        for case in cases {
            match shared {
                Some(unit) if case.shared() => units[unit].push(*case),
                _ => {
                    if case.shared() {
                        shared = Some(units.len());
                    }
                    units.push(vec![*case]);
                }
            }
        }
        units
    }
}

/// What a category command asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// `--list-cases`: print [`Category::list`] and run nothing.
    List,
    /// Run `cases` in order.
    Sweep(Selection),
}

/// A resolved sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// The category.
    pub category: Category,
    /// The selected cases, in the order they run: selection order, except
    /// that every shared case runs where the first of them was selected
    /// ([`Case::units`]).
    pub cases: Vec<Case>,
    /// Whether `--cases` selected them; otherwise the category's own sweep.
    pub explicit: bool,
    /// The clock every case runs on.
    pub clock: Clock,
    /// The `--profile` mode, when profiling.
    pub profile: Option<ProfileMode>,
    /// Flags every case receives unchanged, such as `--allow-dirty` and
    /// Gateway's `--pace <rate>`.
    pub forwarded: Vec<String>,
}

/// Reads a category command line (program name first, then the flags
/// after the category): `--list-cases`, or a sweep of the category's own
/// cases ([`Category::sweep`]) or of exactly the `--cases` selection, in the
/// requested order with the shared cases together ([`Case::units`]).
///
/// # Errors
///
/// Returns a message for an unknown flag, an invalid `--profile`, a
/// `--soak` the category has no clock for, a `--list-cases` combined with a
/// selection, or an unknown, ambiguous,
/// empty or repeated selector; nothing is built or launched.
pub fn resolve(category: Category, arguments: &[String]) -> Result<Request, String> {
    let valued: Vec<&str> = ["--cases"]
        .iter()
        .chain(category.valued())
        .copied()
        .collect();
    if arguments.iter().any(|argument| argument == "--smoke") {
        return Err(
            "unknown argument `--smoke`: the L1 smoke runs in the harness test lane".to_owned(),
        );
    }
    crate::levels::known(arguments, &valued, &SWITCHES)?;
    let profile = crate::levels::profile(arguments)?;
    let listing = arguments.iter().any(|argument| argument == "--list-cases");
    let soak = arguments.iter().any(|argument| argument == "--soak");
    let clock = category.clock(soak)?;
    let selected = flags::list(
        arguments,
        "--cases",
        "case selectors from --list-cases",
        |selector| category.case(selector).ok(),
    )
    .map_err(|message| {
        flags::value(arguments, "--cases")
            .ok()
            .flatten()
            .and_then(|list| {
                list.split(',')
                    .find_map(|selector| category.case(selector.trim()).err())
            })
            .unwrap_or(message)
    })?;
    if listing {
        if selected.is_some() || profile.is_some() || soak {
            return Err("--list-cases runs nothing and takes no other flag".to_owned());
        }
        return Ok(Request::List);
    }
    let mut forwarded = Vec::new();
    if arguments.iter().any(|argument| argument == "--allow-dirty") {
        forwarded.push("--allow-dirty".to_owned());
    }
    for flag in category.valued() {
        if let Some(value) = flags::value(arguments, flag)? {
            forwarded.extend([(*flag).to_owned(), value.to_owned()]);
        }
    }
    let explicit = selected.is_some();
    let cases = selected.unwrap_or_else(|| category.sweep(soak));
    Ok(Request::Sweep(Selection {
        category,
        cases: Case::units(&cases).concat(),
        explicit,
        clock,
        profile,
        forwarded,
    }))
}

#[cfg(test)]
mod tests {
    use super::{Category, Clock, Request, Selection, resolve};
    use wyrd_capacity::experiment::{Allowances, Level};
    use wyrd_capacity::profile::ProfileMode;

    /// A category command line of `rest` after the program name.
    fn line(rest: &[&str]) -> Vec<String> {
        std::iter::once("capacity")
            .chain(rest.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    /// The sweep `rest` resolves to.
    ///
    /// # Panics
    ///
    /// Panics when `rest` does not resolve to a sweep.
    fn sweep(category: Category, rest: &[&str]) -> Selection {
        match resolve(category, &line(rest)) {
            Ok(Request::Sweep(selection)) => selection,
            other => panic!("expected a sweep, got {other:?}"),
        }
    }

    /// The selectors of a sweep, in run order.
    fn selectors(selection: &Selection) -> Vec<String> {
        selection.cases.iter().map(super::Case::selector).collect()
    }

    /// Each category's default sweep is exactly the audit's routine
    /// selection in its declared order, and the registry holds the audit's
    /// full inventory.
    #[test]
    fn categories_resolve_their_routine_sweeps() {
        let verification = sweep(Category::Verification, &[]);
        assert!(!verification.explicit);
        assert_eq!(
            selectors(&verification),
            [
                "engine-verify-c1",
                "engine-verify-c64",
                "direct-verify-assert-r3000",
                "direct-verify-assert-python-r3000",
                "direct-verify-assert-typescript-r3000",
                "queued-verify-assert-d64",
                "mixed-verify-assert-r3000",
            ]
        );
        let soaked = sweep(Category::Verification, &["--soak"]);
        assert!(!soaked.explicit);
        assert_eq!(soaked.cases[..7], verification.cases);
        assert_eq!(
            selectors(&soaked)[7..],
            [
                "direct-verify-c1",
                "direct-verify-c64",
                "direct-verify-r3000",
                "direct-verify-python-r3000",
                "direct-verify-typescript-r3000",
                "queued-verify-d64",
            ]
        );
        assert_eq!(
            selectors(&sweep(Category::Gateway, &[])),
            [
                "buffered-1kib-capture-metadata.c1",
                "buffered-1kib-capture-metadata.c64",
                "streamed-1kib-capture-metadata.c64",
                "buffered-64kib-capture-metadata.c64",
                "buffered-64kib-capture-payload.c64",
            ]
        );
        assert_eq!(
            selectors(&sweep(Category::BifrostWrites, &[])),
            [
                "otlp-spans-c1",
                "otlp-spans-c64",
                "otlp-spans-1k-c1",
                "otlp-spans-1k-c64",
                "otlp-logs-c1",
                "otlp-logs-c64",
                "otlp-logs-tenants-c1",
                "otlp-logs-tenants-c64",
                "otlp-logs-skewed-c64",
                "native-write-c1",
                "native-write-c64",
                "native-write-tables-c64",
            ]
        );
        assert_eq!(
            selectors(&sweep(Category::BifrostReads, &[])),
            [
                "production/point-c1",
                "production/point-c64",
                "production/full-scan-c1",
                "production/span-trace-c64",
                "production/span-shredded-c1",
                "production/span-long-tail-c1",
                "ui-sql-c8",
            ]
        );
        let counts: Vec<(usize, usize)> = Category::ALL
            .map(|category| (category.sweep(false).len(), category.cases().len()))
            .to_vec();
        assert_eq!(counts, [(7, 33), (5, 8), (12, 14), (7, 42)]);
    }

    /// `--list-cases` names every exact selector once with its routine, soak
    /// or targeted status, family-qualifying recurring Bifrost ids.
    #[test]
    fn listing_names_every_selector_and_status() {
        assert_eq!(
            resolve(Category::BifrostReads, &line(&["--list-cases"])),
            Ok(Request::List)
        );
        let listed = Category::BifrostReads.list();
        assert!(listed.starts_with("bifrost-reads L1 cases (7 routine, 0 soak, 35 targeted)\n"));
        assert!(listed.contains("production/span-shredded-c1\tproduction\troutine\n"));
        assert!(listed.contains("ui-sql-c8\tproduction\troutine\n"));
        assert!(listed.contains("parquet/span-shredded-c1\tparquet\ttargeted\n"));
        assert!(
            !listed.contains("otlp-spans-c1"),
            "writes are their own category"
        );
        assert!(listed.contains("ui-sql/memtable-ui-c8\tui-sql\ttargeted\n"));
        assert!(listed.contains("ui-sql-10x/memtable-ui-c8\tui-sql-10x\ttargeted\n"));
        assert!(listed.contains("ui-sql-learned/published-ui-c1\tui-sql-learned\ttargeted\n"));
        assert!(listed.contains("small-aggregate-staged-c1\thot\ttargeted\n"));
        assert!(listed.contains("parquet/point-c1\tparquet\ttargeted\n"));
        for category in Category::ALL {
            let listed = category.list();
            for case in category.cases() {
                assert_eq!(
                    listed
                        .lines()
                        .filter(|line| line.split('\t').next() == Some(case.selector().as_str()))
                        .count(),
                    1,
                    "{}",
                    case.selector()
                );
            }
        }
        assert!(
            Category::Verification
                .list()
                .contains("direct-verify-c16\tdirect-verify\ttargeted\n")
        );
        assert!(
            Category::Verification
                .list()
                .contains("queued-verify-d64\tdirect-verify\tsoak\n")
        );
        assert!(
            resolve(
                Category::BifrostReads,
                &line(&["--list-cases", "--cases", "point-c1"])
            )
            .is_err()
        );
    }

    /// Explicit selection runs exactly the named cases in the given order,
    /// targeted ones included, and accepts family-qualified selectors.
    #[test]
    fn explicit_selection_keeps_request_order() {
        let selection = sweep(
            Category::BifrostReads,
            &[
                "--cases",
                "ui-sql-10x/staged-ui-c1,parquet/point-c64,hot/point-staged-c1",
            ],
        );
        assert!(selection.explicit);
        assert_eq!(
            selectors(&selection),
            [
                "ui-sql-10x/staged-ui-c1",
                "parquet/point-c64",
                "point-staged-c1"
            ]
        );
        let verification = sweep(
            Category::Verification,
            &[
                "--cases",
                "direct-verify-c16,direct-verify-model-c64,direct-verify-c1",
            ],
        );
        assert_eq!(
            selectors(&verification),
            [
                "direct-verify-c16",
                "direct-verify-model-c64",
                "direct-verify-c1"
            ]
        );
    }

    /// Unknown, ambiguous, repeated and empty selectors, unknown flags and
    /// a bad profile mode fail resolution, naming the problem.
    #[test]
    fn bad_selectors_fail_before_launch() {
        let refused = |category: Category, rest: &[&str]| {
            resolve(category, &line(rest)).expect_err("refused")
        };
        assert!(
            refused(Category::BifrostReads, &["--cases", "memtable-ui-c8"]).contains("ambiguous")
        );
        assert!(
            refused(Category::BifrostReads, &["--cases", "memtable-ui-c8"])
                .contains("`ui-sql-learned/memtable-ui-c8`")
        );
        assert!(
            refused(Category::Gateway, &["--cases", "point-c1"]).contains("not a gateway case")
        );
        assert!(
            refused(Category::BifrostReads, &["--cases", "otlp-logs-c1"])
                .contains("not a bifrost-reads case")
        );
        assert!(
            refused(Category::BifrostWrites, &["--cases", "point-c1"])
                .contains("not a bifrost-writes case")
        );
        assert!(
            refused(
                Category::Verification,
                &["--cases", "direct-verify-c1,direct-verify-c1"]
            )
            .contains("twice")
        );
        assert!(refused(Category::Verification, &["--cases"]).contains("needs a value"));
        assert!(
            refused(Category::Verification, &["--cases", "direct-verify-c1,"])
                .contains("not a verification case")
        );
        assert!(
            refused(Category::Verification, &["--steps", "direct-verify-c1"])
                .contains("unknown argument")
        );
        assert!(refused(Category::Verification, &["--smoke"]).contains("unknown argument"));
        assert!(
            refused(Category::Verification, &["--profile", "wall"]).contains("cpu, heap, or both")
        );
        assert!(refused(Category::Verification, &["--pace", "10"]).contains("unknown argument"));
    }

    /// `--soak` changes only the clock of Gateway's routine sweep and of any
    /// explicit Gateway or Verification selection, kept in its order: 10 s
    /// of warmup and 3 × 10 s by default, 30 s and 3 × 30 s with it, under
    /// the same deadlines. Bifrost keeps its one clock and refuses `--soak`.
    #[test]
    fn soak_changes_only_the_clock_of_a_selection() {
        let targeted = "streamed-1kib-capture-metadata.c1,buffered-1kib-capture-metadata.c64,buffered-64kib-capture-payload.c1,buffered-64kib-capture-metadata.c1";
        let probes = "queued-verify-assert-d128,mixed-verify-assert-r3000,engine-verify-c16,direct-verify-c1";
        for (category, rest, targeted) in [
            (Category::Gateway, &[][..], targeted),
            (Category::Gateway, &["--cases", targeted], targeted),
            (Category::Verification, &["--cases", probes], probes),
        ] {
            let fast = sweep(category, rest);
            let full = sweep(category, &[rest, &["--soak"]].concat());
            assert_eq!((fast.clock, full.clock), (Clock::Fast, Clock::Full));
            if !rest.is_empty() {
                assert_eq!(selectors(&fast).join(","), targeted);
            }
            assert_eq!(
                full,
                Selection {
                    clock: Clock::Full,
                    ..fast
                }
            );
        }
        let clock = |clock| {
            let timing = Level::case_timing(Category::Gateway.allowances(clock));
            (
                timing.warmup_seconds,
                timing.repetitions,
                timing.repetition_seconds,
            )
        };
        assert_eq!(clock(Clock::Fast), (10, 3, 10));
        assert_eq!(clock(Clock::Full), (30, 3, 30));
        assert_eq!(
            Allowances {
                warmup_seconds: 30,
                measurement_seconds: 90,
                ..Category::Gateway.allowances(Clock::Fast)
            },
            Category::Gateway.allowances(Clock::Full)
        );
        for category in [Category::BifrostWrites, Category::BifrostReads] {
            assert_eq!(sweep(category, &[]).clock, Clock::Full);
            let first = category.cases()[0].selector();
            assert_eq!(sweep(category, &["--cases", &first]).clock, Clock::Full);
            let refused = resolve(category, &line(&["--soak"])).expect_err("one clock");
            assert!(refused.contains("--soak is not a"), "{refused}");
        }
        assert!(resolve(Category::Gateway, &line(&["--list-cases", "--soak"])).is_err());
    }

    /// Every profile option applies through the same selection, with and
    /// without `--cases`, on either clock, and only changes the mode.
    #[test]
    fn profiles_apply_with_and_without_selection() {
        for (flag, mode) in [
            (Some("cpu"), ProfileMode::Cpu),
            (Some("heap"), ProfileMode::Heap),
            (Some("both"), ProfileMode::Both),
            (None, ProfileMode::Both),
        ] {
            let mut rest = vec!["--profile"];
            rest.extend(flag);
            let routine = sweep(Category::Gateway, &rest);
            assert_eq!(routine.profile, Some(mode));
            assert_eq!(routine.cases, Category::Gateway.sweep(false));
            rest.extend(["--soak"]);
            let soaked = sweep(Category::Gateway, &rest);
            assert_eq!((soaked.profile, soaked.clock), (Some(mode), Clock::Full));
            rest.extend(["--cases", "buffered-64kib-capture-payload.c1"]);
            let targeted = sweep(Category::Gateway, &rest);
            assert_eq!(targeted.profile, Some(mode));
            assert_eq!(selectors(&targeted), ["buffered-64kib-capture-payload.c1"]);
        }
        let paced = sweep(Category::Gateway, &["--pace", "4000", "--allow-dirty"]);
        assert_eq!(paced.forwarded, ["--allow-dirty", "--pace", "4000"]);
    }

    /// A case's plan arguments are the same whether it is selected alone,
    /// in a subset, reordered, or by the routine sweep.
    #[test]
    fn a_case_plans_identically_in_every_selection() {
        let plans = |rest: &[&str]| {
            sweep(Category::BifrostWrites, rest)
                .cases
                .into_iter()
                .map(|case| (case.selector(), super::Case::plan_arguments(&[case], &[])))
                .collect::<Vec<_>>()
        };
        let alone = plans(&["--cases", "otlp-logs-c64"]);
        let subset = plans(&["--cases", "otlp-logs-c1,otlp-logs-c64"]);
        let reversed = plans(&["--cases", "otlp-logs-c64,otlp-logs-c1"]);
        let routine = plans(&[]);
        let of = |plans: &[(String, Vec<String>)]| {
            plans
                .iter()
                .find(|(selector, _)| selector == "otlp-logs-c64")
                .map(|(_, arguments)| arguments.clone())
                .expect("selected")
        };
        assert_eq!(
            of(&alone),
            ["capacity", "writes-parquet", "--steps", "otlp-logs-c64"]
        );
        for other in [&subset, &reversed, &routine] {
            assert_eq!(of(other), of(&alone));
        }
    }

    /// Shared cases run together where the first of them was selected, in
    /// selection order, as one plan over their steps; every other case
    /// keeps its place and runs alone.
    #[test]
    fn shared_cases_run_as_one_unit() {
        let selection = sweep(
            Category::BifrostReads,
            &[
                "--cases",
                "production/point-c64,hot/point-staged-c1,ui-sql-c8",
            ],
        );
        assert_eq!(
            selectors(&selection),
            ["production/point-c64", "ui-sql-c8", "point-staged-c1"]
        );
        let units = super::Case::units(&selection.cases);
        assert_eq!(units.len(), 2);
        assert_eq!(
            super::Case::plan_arguments(&units[0], &[]),
            ["capacity", "production", "--steps", "point-c64,ui-sql-c8"]
        );
        assert_eq!(
            super::Case::plan_arguments(&units[1], &[]),
            ["capacity", "hot", "--steps", "point-staged-c1"]
        );
        assert_eq!(
            units[0][0].allowances(Clock::Full).setup_seconds,
            super::LOAD_SECONDS
        );
        assert_eq!(
            units[1][0].allowances(Clock::Full),
            Category::BifrostReads.allowances(Clock::Full)
        );
    }
}
