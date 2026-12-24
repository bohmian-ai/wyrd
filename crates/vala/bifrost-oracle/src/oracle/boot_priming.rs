//! Bounded loading of catalog and footer metadata before readiness.
//!
//! A restarted node's first query would otherwise read every cut from Postgres
//! and every metadata document, manifest, and footer from object storage. Boot
//! priming loads those same entries through the owners a query reads, so the
//! first query hits them. It loads nothing else: no query result, SQL plan,
//! dictionary, data page, or optional column index.
//!
//! Priming is optional work inside startup. It ends at a fixed deadline, drops
//! whatever is in flight there, and any failure costs only the entry it hit.
//! Every entry is published under a [`PrimingLease`], so a publication, a
//! definition change, or a lost listener during priming discards what was built
//! from the older cut.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use wyrd_spec::DataTenantId;
use wyrd_sql::queries::platform::tenants::list_active_tenant_page;
use wyrd_sql::{OperatorPool, SqlError};

use super::Oracle;
use super::vortex_scan::prime_vortex_file;
use crate::catalog::{BifrostCatalog, PinnedSealedTable, PrimingBudget, PrimingLease};

/// Most tenants one run considers, from a start that differs per boot.
const TENANTS_PER_RUN: usize = 256;

/// Most tables one tenant primes, its most recently written ones.
const TABLES_PER_TENANT: u32 = 256;

/// How long boot priming may run and how much it may retain.
#[derive(Debug, Clone)]
pub struct BootPrimingLimits {
    /// Longest priming may run.
    pub window: Duration,
    /// Total startup time priming must fit inside, from process entry.
    pub startup_target: Duration,
    /// Most metadata bytes priming may retain, further clipped to the free
    /// capacity of the metadata cache.
    pub max_bytes: usize,
}

impl Default for BootPrimingLimits {
    /// 150 ms, inside a 220 ms startup, retaining at most 32 MiB.
    fn default() -> Self {
        Self {
            window: Duration::from_millis(150),
            startup_target: Duration::from_millis(220),
            max_bytes: 32 * 1024 * 1024,
        }
    }
}

impl BootPrimingLimits {
    /// Returns when priming that starts at `now` must stop: the end of its own
    /// window or of the startup target, whichever comes first.
    ///
    /// A bound too distant to represent does not bound. When neither can be
    /// represented the deadline is `now`, so priming is skipped rather than
    /// left to hold startup without a limit.
    #[must_use]
    pub fn deadline(&self, boot_started: Instant, now: Instant) -> Instant {
        [
            now.checked_add(self.window),
            boot_started.checked_add(self.startup_target),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(now)
    }
}

/// Why boot priming ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootPrimingOutcome {
    /// Every discovered table and file was considered.
    Completed,
    /// This node may retain no metadata, so nothing was read.
    Disabled,
    /// The byte budget was spent before every file was opened.
    BudgetSpent,
    /// The deadline arrived first.
    DeadlineReached,
    /// The deadline arrived before the cut listener subscribed, so nothing
    /// could be cached safely.
    ListenerUnavailable,
    /// Shutdown was requested.
    Cancelled,
    /// The tenant directory could not be read.
    DiscoveryFailed,
}

/// What one boot priming run did.
#[derive(Debug, Clone)]
pub struct BootPrimingReport {
    /// Why it ended.
    pub outcome: BootPrimingOutcome,
    /// Tables whose snapshot this node retained from a still-current cut.
    pub tables: usize,
    /// Files whose validated footer this node retained.
    pub files: usize,
    /// Entries read but not retained, because their cut was superseded or
    /// they exceeded a memory limit.
    pub discarded: usize,
    /// Tenants, tables, and files that could not be loaded.
    pub skipped: usize,
    /// Bytes the Oracle memory ledger gained while priming ran.
    pub retained_bytes: usize,
    /// Metadata bytes priming was allowed to retain.
    pub budget_bytes: usize,
    /// How long priming ran, including draining its in-flight work.
    pub elapsed: Duration,
    /// When it returned to startup.
    pub finished_at: Instant,
}

/// One live file of a leased table.
struct LeasedFile {
    /// Lease its footer is published under.
    lease: PrimingLease,
    /// Object location as the table's cut records it.
    location: String,
    /// Exact object size.
    size: u64,
}

/// One table's live files, produced as they are taken.
type LeasedFiles = Box<dyn Iterator<Item = LeasedFile> + Send>;

/// Sources of work per tenant, taken one item per tenant in turn, so no
/// tenant's volume delays another's first items.
struct Turns<I>(VecDeque<(DataTenantId, VecDeque<I>)>);

impl<I: Iterator> Turns<I> {
    /// Queues `items` behind what `tenant` already has.
    fn push(&mut self, tenant: DataTenantId, items: I) {
        match self.0.iter_mut().find(|(queued, _)| *queued == tenant) {
            Some((_, sources)) => sources.push_back(items),
            None => self.0.push_back((tenant, VecDeque::from([items]))),
        }
    }

    /// Takes the next tenant's next item and sends that tenant to the back.
    fn next(&mut self) -> Option<I::Item> {
        while let Some((tenant, mut sources)) = self.0.pop_front() {
            while let Some(source) = sources.front_mut() {
                if let Some(item) = source.next() {
                    self.0.push_back((tenant, sources));
                    return Some(item);
                }
                sources.pop_front();
            }
        }
        None
    }
}

/// One piece of priming, each run as its own task.
enum Unit {
    /// Read a tenant's cuts.
    Tenant(DataTenantId),
    /// Pin a table's snapshot.
    Table(PrimingLease),
    /// Open a file on its footer and seal.
    File(LeasedFile),
}

/// What a finished [`Unit`] leaves to do or count.
enum Done {
    /// Leases on a tenant's cuts, newest table first, and how many cuts were
    /// not retained.
    Tenant(DataTenantId, Vec<PrimingLease>, usize),
    /// A retained table's files.
    Table(DataTenantId, LeasedFiles),
    /// A retained footer.
    File,
    /// Read but not retained.
    Discarded,
    /// Could not be loaded.
    Skipped,
}

impl Unit {
    /// Loads this unit's metadata, publishing it under its lease.
    async fn run(self, catalog: Arc<BifrostCatalog>, budget: Arc<PrimingBudget>) -> Done {
        match self {
            Self::Tenant(tenant) => {
                match catalog.prime_cuts(tenant, TABLES_PER_TENANT, &budget).await {
                    Ok((leases, refused)) => Done::Tenant(tenant, leases, refused),
                    Err(error) => {
                        tracing::warn!(%tenant, %error, "boot priming skipped a tenant");
                        Done::Skipped
                    }
                }
            }
            Self::Table(lease) => Self::snapshot(&catalog, lease).await,
            Self::File(file) => Self::footer(&catalog, &file).await,
        }
    }

    /// Pins a leased table's snapshot and returns its live files.
    async fn snapshot(catalog: &Arc<BifrostCatalog>, lease: PrimingLease) -> Done {
        if !lease.is_current() {
            return Done::Discarded;
        }
        match catalog.prime_snapshot(&lease).await {
            Ok(Some(pinned)) if lease.is_current() => Done::Table(
                lease.binding().tenant,
                Self::files(Arc::clone(catalog), lease, pinned),
            ),
            Ok(_) => Done::Discarded,
            Err(error) => {
                tracing::warn!(
                    tenant = %lease.binding().tenant,
                    table = %lease.binding().table_name,
                    %error,
                    "boot priming skipped a table; queries will load it on demand"
                );
                Done::Skipped
            }
        }
    }

    /// `pinned`'s files newest first: a hot file is always newer than the
    /// snapshot.
    fn files(
        catalog: Arc<BifrostCatalog>,
        lease: PrimingLease,
        pinned: PinnedSealedTable,
    ) -> LeasedFiles {
        let hot = pinned.hot_files.len();
        let all = hot + pinned.cached_snapshot.data_files.len();
        Box::new((0..all).filter_map(move |index| {
            let (location, size) = if index < hot {
                let file = &pinned.hot_files[hot - 1 - index];
                let location = catalog.object_location(&pinned.binding, &file.file_path);
                (location.ok()?, u64::try_from(file.file_size).ok()?)
            } else {
                let file = &pinned.cached_snapshot.data_files[index - hot];
                (file.data_file_path.clone(), file.file_size_in_bytes)
            };
            Some(LeasedFile {
                lease: lease.clone(),
                location,
                size,
            })
        }))
    }

    /// Opens one file on its footer and seal, as a query's planning does.
    async fn footer(catalog: &BifrostCatalog, file: &LeasedFile) -> Done {
        let LeasedFile {
            lease,
            location,
            size,
        } = file;
        let opened = match catalog.objects().relativize_str(location) {
            Ok(path) => prime_vortex_file(catalog.storage(), lease, path, *size)
                .await
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        match opened {
            Ok(true) => Done::File,
            Ok(false) => Done::Discarded,
            Err(error) => {
                tracing::warn!(
                    tenant = %lease.binding().tenant,
                    table = %lease.binding().table_name,
                    path = %location,
                    error,
                    "boot priming skipped a file; queries will open it on demand"
                );
                Done::Skipped
            }
        }
    }
}

/// Work found and not yet started, and when it may no longer start.
struct Backlog {
    /// Tenants whose cuts are unread.
    tenants: VecDeque<DataTenantId>,
    /// Leased tables whose snapshot is not pinned.
    tables: Turns<std::vec::IntoIter<PrimingLease>>,
    /// Files of pinned tables.
    files: Turns<LeasedFiles>,
    /// Until when unread tenants go ahead of tables already found.
    discover_until: Instant,
    /// When admission ends.
    deadline: Instant,
    /// Bytes this run may retain; once spent, admission ends.
    budget: Arc<PrimingBudget>,
    /// Shutdown request, which also ends admission.
    shutdown: CancellationToken,
}

impl Backlog {
    /// Whether nothing more may start at `now`: past the deadline, over the
    /// budget, or shutting down.
    fn is_closed(&self, now: Instant) -> bool {
        now >= self.deadline || self.budget.is_exhausted() || self.shutdown.is_cancelled()
    }

    /// Takes the unit to start now, as `clock` reads it: every tenant's cuts
    /// for the first half of the window, then snapshots, then footers, then any
    /// tenant left. `None` when there is none or admission ended.
    ///
    /// Admission is checked again once the unit is found, since producing it
    /// may pass over any number of finished sources and unusable files.
    fn next(&mut self, clock: impl Fn() -> Instant) -> Option<Unit> {
        let now = clock();
        if self.is_closed(now) {
            return None;
        }
        let discovering = now < self.discover_until;
        let unread = |tenants: &mut VecDeque<_>| tenants.pop_front().map(Unit::Tenant);
        let unit = discovering
            .then(|| unread(&mut self.tenants))
            .flatten()
            .or_else(|| self.tables.next().map(Unit::Table))
            .or_else(|| self.files.next().map(Unit::File))
            .or_else(|| unread(&mut self.tenants))?;
        (!self.is_closed(clock())).then_some(unit)
    }
}

/// One boot priming run over this node's catalog.
struct BootPriming {
    /// Catalog whose caches are filled.
    catalog: Arc<BifrostCatalog>,
    /// Work not yet started.
    backlog: Backlog,
    /// Units that may run at once.
    width: usize,
    /// Whether the cut listener was seen subscribed.
    listening: bool,
    /// See [`BootPrimingReport::tables`].
    tables: usize,
    /// See [`BootPrimingReport::files`].
    files: usize,
    /// See [`BootPrimingReport::discarded`].
    discarded: usize,
    /// See [`BootPrimingReport::skipped`].
    skipped: usize,
}

impl BootPriming {
    /// Reads the tenant directory, then runs units on `tasks` until none is
    /// left or the backlog admits no more. A unit is built only when it starts.
    async fn drive(
        &mut self,
        tasks: &mut JoinSet<Done>,
        directory: &OperatorPool,
    ) -> BootPrimingOutcome {
        self.catalog.cut_listener_ready().await;
        self.listening = true;
        match Self::tenants(directory).await {
            Ok(tenants) => self.backlog.tenants = tenants.into(),
            Err(error) => {
                tracing::warn!(%error, "boot priming could not list tenants");
                return BootPrimingOutcome::DiscoveryFailed;
            }
        }
        loop {
            while tasks.len() < self.width
                && let Some(unit) = self.backlog.next(Instant::now)
            {
                let budget = Arc::clone(&self.backlog.budget);
                tasks.spawn(unit.run(Arc::clone(&self.catalog), budget));
            }
            match tasks.join_next().await {
                Some(done) => self.absorb(done),
                None if self.backlog.shutdown.is_cancelled() => {
                    return BootPrimingOutcome::Cancelled;
                }
                None if self.backlog.budget.is_exhausted() => {
                    return BootPrimingOutcome::BudgetSpent;
                }
                None if Instant::now() >= self.backlog.deadline => {
                    return BootPrimingOutcome::DeadlineReached;
                }
                None => return BootPrimingOutcome::Completed,
            }
        }
    }

    /// Lists up to [`TENANTS_PER_RUN`] active tenants: all of a directory that
    /// fits, otherwise the page after a random place in it, wrapping to its
    /// start, so no tenant's id keeps it from ever being primed.
    ///
    /// Reads the directory's first page, which also serves the wrap, and at
    /// most one more.
    ///
    /// # Errors
    /// Returns the SQL error of either page.
    async fn tenants(directory: &OperatorPool) -> Result<Vec<DataTenantId>, SqlError> {
        let limit = i64::try_from(TENANTS_PER_RUN).unwrap_or(i64::MAX);
        let first = list_active_tenant_page(directory, DataTenantId::SYSTEM_OWNER, limit).await?;
        // The system tenant's id carries no creation time, so it bounds nothing.
        let oldest = first.iter().find(|id| **id != DataTenantId::SYSTEM_OWNER);
        let Some(oldest) = oldest.filter(|_| first.len() == TENANTS_PER_RUN) else {
            return Ok(first);
        };
        let newest = Self::max_in_millisecond(DataTenantId::new_v7());
        let start = Self::place_with(*oldest, newest, Self::draw_uniform_u128);
        let mut tenants = list_active_tenant_page(directory, start, limit).await?;
        let rest = TENANTS_PER_RUN.saturating_sub(tenants.len());
        tenants.extend(first.into_iter().take_while(|id| *id < start).take(rest));
        Ok(tenants)
    }

    /// Extracts 64 unbiased random bits from one UUIDv4 (skipping the 4 fixed
    /// version bits in byte 6 and 2 fixed variant bits in byte 8).
    fn v4_random_u64(id: uuid::Uuid) -> u64 {
        let b = id.as_bytes();
        u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[7], b[9]])
    }

    /// Draws a uniformly distributed 128-bit integer with zero fixed bits by
    /// combining 64 unbiased random bits from each of two UUIDv4 values.
    fn draw_uniform_u128() -> u128 {
        let hi = u128::from(Self::v4_random_u64(uuid::Uuid::new_v4()));
        let lo = u128::from(Self::v4_random_u64(uuid::Uuid::new_v4()));
        (hi << 64) | lo
    }

    /// Maps a UUIDv7 monotonically onto its 122 variable bits
    /// (`timestamp_ms << 74 | rand_a << 62 | rand_b`), preserving big-endian
    /// UUID ordering across both millisecond boundaries and intra-millisecond
    /// random bits.
    fn v7_ordinal(id: DataTenantId) -> u128 {
        let raw = id.as_uuid().as_u128();
        let ts = raw >> 80;
        let rand_a = (raw >> 64) & 0x0FFF;
        let rand_b = raw & ((1_u128 << 62) - 1);
        (ts << 74) | (rand_a << 62) | rand_b
    }

    /// Inverse of [`Self::v7_ordinal`], assembling a valid RFC 4122 UUIDv7.
    fn from_v7_ordinal(ord: u128) -> uuid::Uuid {
        let ts = ord >> 74;
        let rand_a = (ord >> 62) & 0x0FFF;
        let rand_b = ord & ((1_u128 << 62) - 1);
        let raw = (ts << 80) | (0x7_u128 << 76) | (rand_a << 64) | (0b10_u128 << 62) | rand_b;
        uuid::Uuid::from_u128(raw)
    }

    /// Returns the largest valid UUIDv7 sharing `id`'s millisecond timestamp, so
    /// every tenant created within that millisecond lies at or below it.
    fn max_in_millisecond(id: DataTenantId) -> DataTenantId {
        let ts = id.as_uuid().as_u128() >> 80;
        let max_ord = (ts << 74) | ((1_u128 << 74) - 1);
        DataTenantId::new(Self::from_v7_ordinal(max_ord)).unwrap_or(id)
    }

    /// Samples uniformly without modulo bias across the full 122-bit UUIDv7
    /// keyspace `[oldest, newest]` using rejection sampling over `draw`.
    fn place_with(
        oldest: DataTenantId,
        newest: DataTenantId,
        mut draw: impl FnMut() -> u128,
    ) -> DataTenantId {
        let (from, to) = (Self::v7_ordinal(oldest), Self::v7_ordinal(newest));
        let span = to.saturating_sub(from);
        let offset = if span == 0 {
            0
        } else {
            // `span < 2^122`, so `width = span + 1` never overflows `u128`.
            let width = span + 1;
            let zone = u128::MAX - (u128::MAX % width);
            loop {
                let sample = draw();
                if sample < zone {
                    break sample % width;
                }
            }
        };
        DataTenantId::new(Self::from_v7_ordinal(from + offset)).unwrap_or(oldest)
    }

    /// Counts a finished unit and queues what it found.
    fn absorb(&mut self, done: Result<Done, tokio::task::JoinError>) {
        match done {
            Ok(Done::Tenant(tenant, leases, refused)) => {
                self.discarded += refused;
                self.backlog.tables.push(tenant, leases.into_iter());
            }
            Ok(Done::Table(tenant, files)) => {
                self.tables += 1;
                self.backlog.files.push(tenant, files);
            }
            Ok(Done::File) => self.files += 1,
            Ok(Done::Discarded) => self.discarded += 1,
            Ok(Done::Skipped) => self.skipped += 1,
            Err(error) if error.is_cancelled() => {}
            Err(error) => {
                self.skipped += 1;
                tracing::warn!(%error, "a boot priming unit failed");
            }
        }
    }
}

impl Oracle {
    /// Fills this node's catalog and footer caches with recently written
    /// tables, within `limits`, before startup advertises readiness.
    ///
    /// Waits for the cut listener to subscribe before reading anything, so the
    /// caller must already be running [`BifrostCatalog::watch_cuts`]. Runs as
    /// many units at once as the pod has CPUs. It never fails: whatever is not
    /// loaded is loaded by the first query that needs it. No task it started
    /// is running once it returns, and dropping it aborts them all.
    pub async fn prime_boot_metadata(
        &self,
        limits: &BootPrimingLimits,
        boot_started: Instant,
        directory: &OperatorPool,
        shutdown: &CancellationToken,
    ) -> BootPrimingReport {
        let started = Instant::now();
        let deadline = limits.deadline(boot_started, started);
        let budget = Arc::new(self.catalog.priming_budget(limits.max_bytes));
        let ledger = || {
            self.resources
                .snapshot()
                .map_or(0, |snapshot| snapshot.oracle_memory_used_bytes)
        };
        let charged_before = ledger();
        let mut run = BootPriming {
            catalog: Arc::clone(&self.catalog),
            backlog: Backlog {
                tenants: VecDeque::new(),
                tables: Turns(VecDeque::new()),
                files: Turns(VecDeque::new()),
                discover_until: started + deadline.saturating_duration_since(started) / 2,
                deadline,
                budget: Arc::clone(&budget),
                shutdown: shutdown.clone(),
            },
            width: self
                .resources
                .snapshot()
                .map_or(1, |snapshot| snapshot.plan.effective_cpu.max(1)),
            listening: false,
            tables: 0,
            files: 0,
            discarded: 0,
            skipped: 0,
        };
        let mut tasks = JoinSet::new();
        let outcome = if budget.limit() == 0 {
            BootPrimingOutcome::Disabled
        } else if deadline <= started {
            // The timer below may still wait out a tick for a passed instant.
            BootPrimingOutcome::DeadlineReached
        } else {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => BootPrimingOutcome::Cancelled,
                () = tokio::time::sleep_until(deadline.into()) => if run.listening {
                    BootPrimingOutcome::DeadlineReached
                } else {
                    BootPrimingOutcome::ListenerUnavailable
                },
                outcome = run.drive(&mut tasks, directory) => outcome,
            }
        };
        tasks.abort_all();
        while let Some(done) = tasks.join_next().await {
            run.absorb(done);
        }
        let finished_at = Instant::now();
        let report = BootPrimingReport {
            outcome,
            tables: run.tables,
            files: run.files,
            discarded: run.discarded,
            skipped: run.skipped,
            retained_bytes: ledger().saturating_sub(charged_before),
            budget_bytes: budget.limit(),
            elapsed: finished_at.duration_since(started),
            finished_at,
        };
        tracing::info!(
            outcome = ?report.outcome,
            tables = report.tables,
            files = report.files,
            discarded = report.discarded,
            skipped = report.skipped,
            retained_bytes = report.retained_bytes,
            budget_bytes = report.budget_bytes,
            elapsed_ms = report.elapsed.as_secs_f64() * 1_000.0,
            since_boot_ms = finished_at.duration_since(boot_started).as_secs_f64() * 1_000.0,
            "boot priming finished"
        );
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Priming ends at the earlier of its own window and what is left of the
    /// startup target, and not at all later than now once startup overran.
    ///
    /// # Panics
    /// Panics when either bound is ignored.
    #[test]
    fn the_deadline_is_the_earlier_bound() {
        let limits = BootPrimingLimits::default();
        let boot = Instant::now();
        let at = |ms| boot + Duration::from_millis(ms);
        assert_eq!(limits.deadline(boot, at(20)), at(170));
        assert_eq!(limits.deadline(boot, at(100)), at(220));
        assert!(limits.deadline(boot, at(300)) < at(300));

        let unbounded = BootPrimingLimits {
            window: Duration::MAX,
            ..limits
        };
        assert_eq!(unbounded.deadline(boot, at(100)), at(220));
        let unbounded = BootPrimingLimits {
            startup_target: Duration::MAX,
            ..unbounded
        };
        assert_eq!(unbounded.deadline(boot, at(100)), at(100));
    }

    /// Every place drawn lies between the oldest tenant and newest, reaches
    /// both ends, is a valid directory key, and reaches tenants past the first
    /// 256 even when all tenants share a single UUIDv7 millisecond.
    ///
    /// # Panics
    /// Panics when a draw leaves the range, fails to distinguish intra-millisecond
    /// ids, or cannot reach an end of the range.
    #[test]
    fn a_directory_start_reaches_every_tenant() {
        let id_at = |ms: u64, seq: u16| {
            let mut tail = [0_u8; 10];
            tail[0..2].copy_from_slice(&seq.to_be_bytes());
            let id = uuid::Builder::from_unix_timestamp_millis(ms, &tail).into_uuid();
            DataTenantId::new(id).expect("a version 7 id")
        };
        let (oldest, newest) = (id_at(1_000, 0), id_at(1_009, 0x0FFF));
        let span = BootPriming::v7_ordinal(newest) - BootPriming::v7_ordinal(oldest);
        assert_eq!(BootPriming::place_with(oldest, newest, || 0), oldest);
        assert_eq!(BootPriming::place_with(oldest, newest, || span), newest);
        // Rejection sampling skips biased tail values (`u128::MAX`) and accepts
        // the next unbiased draw.
        let mut seq = [u128::MAX, 0].into_iter();
        assert_eq!(
            BootPriming::place_with(oldest, newest, || seq.next().expect("draw")),
            oldest
        );
        assert_eq!(
            BootPriming::place_with(newest, oldest, || u128::MAX),
            newest,
            "inverted bounds clamp to oldest"
        );

        // Production `draw_uniform_u128` must have zero fixed UUIDv4 bits:
        // raw `Uuid::new_v4().as_u128()` freezes bits 62..=63 to `0b10` and
        // bits 76..=79 to `0x4`.
        let mut variant_bits_seen = 0_u8;
        let mut version_nibble_non_four = false;
        for _ in 0..128 {
            let sample = BootPriming::draw_uniform_u128();
            let bits_62_63 = ((sample >> 62) & 0b11) as u8;
            variant_bits_seen |= 1_u8 << bits_62_63;
            if ((sample >> 76) & 0xF) != 0x4 {
                version_nibble_non_four = true;
            }
        }
        assert_eq!(
            variant_bits_seen, 0b1111,
            "bits 62..=63 must vary across all four values (not fixed to UUIDv4 0b10)"
        );
        assert!(
            version_nibble_non_four,
            "bits 76..=79 must vary (not fixed to UUIDv4 0x4)"
        );

        // 512 tenants created in the exact same millisecond: real production
        // `draw_uniform_u128` draws must reach strictly past the 256th tenant
        // and cover both halves without fixed-bit holes.
        let mut burst: Vec<DataTenantId> = (0_u16..512).map(|i| id_at(2_000, i << 3)).collect();
        burst.sort();
        let burst_max = BootPriming::max_in_millisecond(burst[0]);
        let mut saw_lower = false;
        let mut saw_upper = false;
        for _ in 0..128 {
            let picked =
                BootPriming::place_with(burst[0], burst_max, BootPriming::draw_uniform_u128);
            assert!(picked >= burst[0] && picked <= burst_max, "picked={picked}");
            if picked <= burst[255] {
                saw_lower = true;
            } else {
                saw_upper = true;
            }
        }
        assert!(
            saw_lower && saw_upper,
            "production uniform draw must sample both halves of a single-millisecond burst"
        );
    }

    /// Every tenant's first item comes before any tenant's second, a tenant's
    /// own order is kept, work that arrives later joins the rotation, and
    /// nothing is produced before it is taken.
    ///
    /// # Panics
    /// Panics when the order differs or an item is produced early.
    #[test]
    fn tenants_take_turns_and_items_are_produced_on_demand() {
        let (first, second) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = |items: std::ops::Range<u32>| {
            let produced = Arc::clone(&produced);
            items.inspect(move |_| {
                produced.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let mut turns = Turns(VecDeque::new());
        turns.push(first, source(0..3));
        turns.push(second, source(10..12));
        assert_eq!((turns.next(), turns.next()), (Some(0), Some(10)));
        assert_eq!(produced.load(std::sync::atomic::Ordering::SeqCst), 2);
        turns.push(second, source(20..21));
        let rest: Vec<_> = std::iter::from_fn(|| turns.next()).collect();
        assert_eq!(rest, [1, 11, 2, 20]);
    }

    /// A backlog of one unread tenant, one leased table, and one file, whose
    /// half window is 1 s and deadline 2 s after `start`.
    fn backlog(start: Instant, budget: &Arc<PrimingBudget>) -> Backlog {
        let tenant = DataTenantId::new_v7();
        let table =
            crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Datasets, "primed");
        let lease = PrimingLease::for_test(tenant, table, Arc::clone(budget));
        let mut backlog = Backlog {
            tenants: VecDeque::from([tenant]),
            tables: Turns(VecDeque::new()),
            files: Turns(VecDeque::new()),
            discover_until: start + Duration::from_secs(1),
            deadline: start + Duration::from_secs(2),
            budget: Arc::clone(budget),
            shutdown: CancellationToken::new(),
        };
        let file = LeasedFile {
            lease: lease.clone(),
            location: String::new(),
            size: 0,
        };
        backlog.tables.push(tenant, vec![lease].into_iter());
        backlog
            .files
            .push(tenant, Box::new(std::iter::once(file)) as LeasedFiles);
        backlog
    }

    /// Tenants come first only for half the window, so a large directory cannot
    /// starve the tables already found, and are still visited if time is left.
    ///
    /// # Panics
    /// Panics when units start in another order.
    #[test]
    fn discovery_leads_for_half_the_window() {
        let start = Instant::now();
        let budget = Arc::new(PrimingBudget::new(1, None));
        let order = |now: Instant| {
            let mut backlog = backlog(start, &budget);
            std::iter::from_fn(move || backlog.next(|| now))
                .map(|unit| match unit {
                    Unit::Tenant(_) => "tenant",
                    Unit::Table(_) => "table",
                    Unit::File(_) => "file",
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(order(start), ["tenant", "table", "file"]);
        assert_eq!(
            order(start + Duration::from_secs(1)),
            ["table", "file", "tenant"]
        );
    }

    /// Nothing starts once the deadline passed, the budget is spent, or shutdown
    /// is requested, though work is left. That includes a unit whose search
    /// outlasted the deadline.
    ///
    /// # Panics
    /// Panics when a unit starts past either limit.
    #[test]
    fn a_passed_deadline_or_spent_budget_starts_nothing() {
        let start = Instant::now();
        let budget = Arc::new(PrimingBudget::new(1, None));
        let mut late = backlog(start, &budget);
        let at = |secs| move || start + Duration::from_secs(secs);
        assert!(late.next(at(2)).is_none());
        let Some(Unit::Table(lease)) = late.next(at(1)) else {
            panic!("the table is still queued");
        };
        assert!(lease.publish(2, || Some(())).is_none());
        assert!(budget.is_exhausted());
        assert!(late.next(at(1)).is_none());

        let roomy = Arc::new(PrimingBudget::new(1, None));
        let mut slow = backlog(start, &roomy);
        let looks = std::cell::Cell::new(0);
        let clock = || at(looks.replace(looks.get() + 2))();
        assert!(slow.next(clock).is_none(), "found, but too late");
        assert_eq!(looks.get(), 4, "the clock is read after the search");
        let mut stopping = backlog(start, &roomy);
        stopping.shutdown.cancel();
        assert!(stopping.next(at(1)).is_none());
    }
}
