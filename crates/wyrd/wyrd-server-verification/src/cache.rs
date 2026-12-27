//! The one resolution of a verification target, shared by direct verify,
//! submission acceptance, and the queued runner.
//!
//! Every Verifier execution first resolves its target: the exact Verifier and
//! its spec, the exact subject, and the tenant's SYSTEM principal, or the
//! [`EnqueueRefusal`] that keeps it from running. [`VerifierCardCache::resolve`]
//! (queued work, or [`VerifierCardCache::resolve_all`] for a whole set of it)
//! and [`VerifierCardCache::resolve_direct`] are the only ways any path does
//! that. All read `wyrd.verification_target`,
//! whose `wyrd.verifier_readiness` is the one rule deciding whether a Verifier
//! can run, and the cache keeps each resolved target by tenant, Verifier, subject,
//! and [`Mode`]. A direct entry exists only for a target its caller admitted
//! on the miss that read it, so a direct hit needs no admission and a queued
//! entry never answers a direct lookup.
//! Concurrent direct misses of one target share one read.
//! Entries are never shared across tenants and are bounded by total bytes
//! with least-recently-used eviction, because every Wyrd-owned buffer is
//! bounded. Refusals are never cached, so a Card registered after one is seen
//! at once.
//!
//! A cached target is served only while this node hears every change to what
//! it was resolved from. Triggers on `wyrd.cards` (a status, version, or spec
//! hash change, or a delete), on `wyrd.drift_baselines` (a state change), and
//! on `wyrd.auth_service_accounts` (any SYSTEM row write) send a
//! [`TARGET_CHANNEL`] notification from inside the committing transaction, so
//! it is delivered only if the write commits. A Card or baseline notification
//! forgets every target naming that Card; a principal notification forgets
//! every target of the tenant, and its SYSTEM principal, which record reads
//! are made as and [`VerifierCardCache::system`] keeps beside the targets. The
//! listener's absence or any lost connection forgets everything, so every
//! resolution then reads Postgres. A notification is delivered after its commit, so a resolution
//! racing a Card deletion or deprecation can still serve the old target for
//! that delivery latency.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use lru::LruCache;
use sqlx::PgConnection;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::flights::Flights;
use wyrd_runtime::principal::PrincipalId;
use wyrd_server_foundation::registry_db_error;
use wyrd_spec::DataTenantId;
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::envelope::Spec;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::VerifierReadiness;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::verification_target::{VerificationTarget, VerificationTargets};
use wyrd_sql::queries::verifier_executions::EnqueueRefusal;
use wyrd_sql::{CardRow, ParsedCardRow, SqlError, WyrdPostgres};

/// Postgres channel the target triggers notify on.
pub(crate) const TARGET_CHANNEL: &str = "wyrd_verification_target";

/// Total bytes of cached targets one process keeps.
const CACHE_BYTES: usize = 64 * 1024 * 1024;

/// How many tenants' SYSTEM principals one process keeps.
const SYSTEMS: NonZeroUsize = NonZeroUsize::new(4096).expect("a nonzero bound");

/// Which execution path a cached target serves.
///
/// Part of the cache key, never of the registry read: a direct entry was
/// admitted for direct execution when it was read, and a queued entry was
/// not, so neither can satisfy the other's lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Mode {
    /// `verify`: entries hold only targets admitted for direct execution.
    Direct,
    /// Submission acceptance and the queued runner.
    Queued,
}

/// Cache key: tenant, Verifier Card UID, subject Card UID, and mode.
type TargetKey = (DataTenantId, Uuid, Uuid, Mode);

/// The exact Verifier and subject an execution resolved.
#[derive(Debug)]
pub(crate) struct Target {
    /// Exact Verifier reference.
    pub(crate) verifier: CardRef,
    /// The Verifier's building-block spec.
    pub(crate) spec: Arc<VerifierSpec>,
    /// Exact subject reference.
    pub(crate) subject: CardRef,
    /// The tenant's active SYSTEM principal, which executes the Verifier;
    /// `None` when the tenant has none, which each caller refuses its own way.
    pub(crate) system_principal: Option<PrincipalId>,
}

impl Target {
    /// Decide what one `wyrd.verification_target` read resolves to.
    ///
    /// The database decided readiness and which Cards are not deleted, and
    /// [`VerificationTarget::refusal`] applies that answer, so this only
    /// parses what it resolved. A stored Card that does not parse
    /// is a row Wyrd never writes; it is logged and refused as unavailable
    /// rather than failing every execution that names it. Pure: no IO.
    fn resolved(read: VerificationTarget) -> Result<Self, EnqueueRefusal> {
        let unavailable = EnqueueRefusal::NotReady(VerifierReadiness::VerifierUnavailable);
        if let Some(refusal) = read.refusal() {
            return Err(refusal);
        }
        let (Some(verifier), Some(subject)) = (read.verifier, read.subject) else {
            return Err(unavailable);
        };
        let verifier = Self::parse(verifier).ok_or(unavailable)?;
        let subject = Self::parse(subject).ok_or(EnqueueRefusal::SubjectUnavailable)?;
        let reference = exact_ref(&verifier);
        let Spec::Verifier(spec) = verifier.spec else {
            return Err(unavailable);
        };
        Ok(Self {
            verifier: reference,
            spec: Arc::new(spec),
            subject: exact_ref(&subject),
            system_principal: read.system_principal.map(PrincipalId::new),
        })
    }

    /// The Verifier's authored `limits.timeout_seconds`, which counts from
    /// admission and caps the runtime's execution ceiling; `None` when the
    /// Verifier authors none.
    pub(crate) fn authored_timeout(&self) -> Option<Duration> {
        self.spec
            .limits
            .as_ref()?
            .timeout_seconds
            .map(|seconds| Duration::from_secs(u64::from(seconds)))
    }

    /// Parse a stored Card row, logging and discarding one that does not.
    fn parse(row: CardRow) -> Option<ParsedCardRow> {
        let uid = row.card_uid;
        ParsedCardRow::try_from(row)
            .inspect_err(
                |error| tracing::warn!(card_uid = %uid, %error, "a stored Card does not parse"),
            )
            .ok()
    }
}

/// The exact reference of a stored Card row.
pub(crate) fn exact_ref(row: &ParsedCardRow) -> CardRef {
    CardRef {
        kind: row.kind.clone(),
        name: row.name.clone(),
        version: row.version.clone(),
        uid: Some(row.card_uid.clone()),
    }
}

/// Where a cache miss reads its target.
pub(crate) enum Db<'a> {
    /// A plain app-pool connection, acquired only on a miss; the read is one
    /// autocommit statement. Direct verify resolves this way.
    Pool(&'a WyrdPostgres),
    /// The caller's open transaction, bound to the same tenant, so the read
    /// sees what that transaction sees. Acceptance and the runner's claim
    /// resolve this way.
    Conn(&'a mut PgConnection),
}

/// One cached target and its charge against [`CACHE_BYTES`].
struct CachedTarget {
    /// The resolved target.
    target: Arc<Target>,
    /// The entry's charge: its spec's serialized size.
    bytes: usize,
}

/// The cache state guarded by one lock, so a fill and an invalidation are
/// ordered by it.
struct Entries {
    /// Cached targets, most recently used last.
    targets: LruCache<TargetKey, CachedTarget>,
    /// Sum of every held target's charge.
    bytes: usize,
    /// Each tenant's active SYSTEM principal, most recently used last. An
    /// absent one is never kept.
    systems: LruCache<DataTenantId, PrincipalId>,
    /// Bumped by every invalidation; a fill that began under an older value
    /// is not cached.
    generation: u64,
    /// Whether this node is currently listening for invalidations.
    live: bool,
}

/// Byte-bounded, tenant-keyed cache of resolved verification targets; see
/// the module docs for when it serves.
pub struct VerifierCardCache {
    /// Entries behind one short synchronous lock; no await happens under it.
    entries: Mutex<Entries>,
    /// Direct reads in flight, by key and the generation each began under,
    /// so a miss after an invalidation never joins a read from before it.
    loads: Flights<(TargetKey, Option<u64>), Result<Arc<Target>, WyrdError>>,
    /// SYSTEM principal reads in flight, keyed as `loads` is.
    system_loads: Flights<(DataTenantId, Option<u64>), Result<Option<PrincipalId>, WyrdError>>,
    /// Byte ceiling, [`CACHE_BYTES`] in production.
    capacity: usize,
}

impl Default for VerifierCardCache {
    /// An empty, not yet listening cache bounded at 64 MiB.
    fn default() -> Self {
        Self::with_capacity(CACHE_BYTES)
    }
}

impl VerifierCardCache {
    /// An empty, not yet listening cache holding at most `capacity` bytes.
    fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(Entries {
                targets: LruCache::unbounded(),
                bytes: 0,
                systems: LruCache::new(SYSTEMS),
                generation: 0,
                live: false,
            }),
            loads: Flights::default(),
            system_loads: Flights::default(),
            capacity,
        }
    }

    /// Locks the entries; a poisoned lock is recovered, because every holder
    /// leaves them consistent before anything under it could panic.
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Resolve `verifier` on `subject` in `tenant` for queued work:
    /// submission acceptance and the runner's claim.
    ///
    /// A target cached for queued work while listening is returned with no
    /// IO. Otherwise `wyrd.verification_target` reads it from `db` in one
    /// statement and [`Target::resolved`] applies the database's answer; a
    /// resolved target is cached unless an invalidation or lost listener
    /// raced the read.
    ///
    /// # Errors
    /// Returns [`SqlError::Connect`] when a [`Db::Pool`] miss cannot get a
    /// connection and [`SqlError::Query`] when the read fails or its
    /// readiness does not decode. A refusal is `Ok(Err(_))`.
    pub(crate) async fn resolve(
        &self,
        db: Db<'_>,
        tenant: DataTenantId,
        verifier: &CardUid,
        subject: &CardUid,
    ) -> Result<Result<Arc<Target>, EnqueueRefusal>, SqlError> {
        self.load(db, tenant, verifier, subject, Mode::Queued, |resolved| {
            resolved
        })
        .await
    }

    /// Resolve every (Verifier, subject) pair of `pairs` in `tenant` for
    /// queued work, in their order.
    ///
    /// Each is what [`Self::resolve`] answers for it. Those not cached are
    /// read together, each once, in one statement on one connection of
    /// `postgres`, so the cost does not grow with their number.
    ///
    /// # Errors
    /// Returns [`SqlError::Connect`] when a miss cannot get a connection and
    /// [`SqlError::Query`] when the read fails. A refusal is an `Err` in its
    /// pair's place.
    pub(crate) async fn resolve_all(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
        pairs: &[(CardUid, CardUid)],
    ) -> Result<Vec<Result<Arc<Target>, EnqueueRefusal>>, SqlError> {
        let key = |(verifier, subject): &(CardUid, CardUid)| {
            (tenant, verifier.as_uuid(), subject.as_uuid(), Mode::Queued)
        };
        let generation = self.fill_generation();
        let mut resolved = HashMap::with_capacity(pairs.len());
        let mut missed = Vec::new();
        for pair in pairs {
            if let Entry::Vacant(vacant) = resolved.entry(key(pair)) {
                let cached = self.cached(vacant.key());
                if cached.is_none() {
                    missed.push(pair.clone());
                }
                // A miss keeps the refusal of an absent Verifier until read.
                vacant.insert(cached.ok_or(EnqueueRefusal::NotReady(
                    VerifierReadiness::VerifierUnavailable,
                )));
            }
        }
        if !missed.is_empty() {
            tracing::debug!(count = missed.len(), "verification target cache misses");
            let mut conn = postgres.conn().await?;
            let read = VerificationTargets::new(&mut conn, tenant)
                .read_many(&missed)
                .await
                .map_err(SqlError::Query)?;
            for (pair, target) in missed.iter().zip(read) {
                let key = key(pair);
                let target =
                    Target::resolved(target).map(|target| self.insert(key, generation, target));
                resolved.insert(key, target);
            }
        }
        Ok(pairs
            .iter()
            .map(|pair| resolved[&key(pair)].clone())
            .collect())
    }

    /// Resolve `verifier` on `subject` in `tenant` for direct verification.
    ///
    /// A direct hit is returned with no IO and no admission: it was admitted
    /// when it was read. Concurrent misses share one read, which reads the
    /// target as [`Self::resolve`] does and passes the database's answer to
    /// `admit`, which returns the target it admits for direct execution or
    /// the refusal; only an admitted target is cached, under
    /// [`Mode::Direct`].
    ///
    /// A read's failure or refusal answers every call that shared it and is
    /// never kept: the next call after it reads again.
    ///
    /// # Errors
    /// Returns the retryable registry unavailability when no connection is
    /// available, the read fails, or its readiness does not decode, and
    /// `admit`'s refusal.
    pub(crate) async fn resolve_direct(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
        verifier: &CardUid,
        subject: &CardUid,
        admit: impl FnOnce(Result<Target, EnqueueRefusal>) -> Result<Target, WyrdError> + Send,
    ) -> Result<Arc<Target>, WyrdError> {
        let key = (tenant, verifier.as_uuid(), subject.as_uuid(), Mode::Direct);
        if let Some(target) = self.cached(&key) {
            return Ok(target);
        }
        // Boxed: only a miss allocates, and the read is too large a future
        // to hold inline in every caller. The read checks the cache again,
        // which an ended flight filled.
        Box::pin(self.loads.share((key, self.fill_generation()), async {
            let db = Db::Pool(postgres);
            self.load(db, tenant, verifier, subject, Mode::Direct, admit)
                .await
                .map_err(registry_db_error)?
        }))
        .await
    }

    /// The active SYSTEM principal of `tenant`; `None` when it has none.
    ///
    /// A cached one is returned with no IO while listening. Concurrent misses
    /// share one read, whose principal is cached unless an invalidation or
    /// lost listener raced it.
    ///
    /// # Errors
    /// Returns the retryable registry unavailability when the read fails.
    pub(crate) async fn system(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
    ) -> Result<Option<PrincipalId>, WyrdError> {
        if let Some(system) = self.cached_system(tenant) {
            return Ok(Some(system));
        }
        let generation = self.fill_generation();
        let read = async {
            let mut conn = postgres
                .tenant_conn(tenant)
                .await
                .map_err(registry_db_error)?;
            let system = system_principal_id(&mut conn)
                .await
                .map_err(registry_db_error)?
                .map(PrincipalId::new);
            conn.commit().await.map_err(registry_db_error)?;
            if let Some(system) = system {
                self.keep_system(tenant, generation, system);
            }
            Ok(system)
        };
        Box::pin(self.system_loads.share((tenant, generation), read)).await
    }

    /// The target cached for `mode`, or the one `db` reads and `admit`
    /// admits, cached under `mode` unless an invalidation or lost listener
    /// raced the read.
    ///
    /// # Errors
    /// Returns [`SqlError::Connect`] when a [`Db::Pool`] miss cannot get a
    /// connection and [`SqlError::Query`] when the read fails. A refusal
    /// from `admit` is `Ok(Err(_))` and is not cached.
    async fn load<E>(
        &self,
        db: Db<'_>,
        tenant: DataTenantId,
        verifier: &CardUid,
        subject: &CardUid,
        mode: Mode,
        admit: impl FnOnce(Result<Target, EnqueueRefusal>) -> Result<Target, E>,
    ) -> Result<Result<Arc<Target>, E>, SqlError> {
        let key = (tenant, verifier.as_uuid(), subject.as_uuid(), mode);
        if let Some(target) = self.cached(&key) {
            return Ok(Ok(target));
        }
        tracing::debug!(?mode, "verification target cache miss");
        let generation = self.fill_generation();
        let read = match db {
            Db::Pool(postgres) => {
                let mut conn = postgres.conn().await?;
                VerificationTargets::new(&mut conn, tenant)
                    .read(verifier, subject)
                    .await
            }
            Db::Conn(conn) => {
                VerificationTargets::new(conn, tenant)
                    .read(verifier, subject)
                    .await
            }
        }
        .map_err(SqlError::Query)?;
        Ok(admit(Target::resolved(read)).map(|target| self.insert(key, generation, target)))
    }

    /// The SYSTEM principal cached for `tenant`, served only while listening.
    fn cached_system(&self, tenant: DataTenantId) -> Option<PrincipalId> {
        let mut entries = self.entries();
        if !entries.live {
            return None;
        }
        entries.systems.get(&tenant).copied()
    }

    /// Caches `system` for `tenant` unless an invalidation or lost listener
    /// followed `generation`, which its read began under.
    fn keep_system(&self, tenant: DataTenantId, generation: Option<u64>, system: PrincipalId) {
        let mut entries = self.entries();
        if entries.live && generation == Some(entries.generation) {
            entries.systems.put(tenant, system);
        }
    }

    /// The target cached for `key`, marked most recently used, served only
    /// while listening.
    fn cached(&self, key: &TargetKey) -> Option<Arc<Target>> {
        let mut entries = self.entries();
        if !entries.live {
            return None;
        }
        entries
            .targets
            .get(key)
            .map(|cached| Arc::clone(&cached.target))
    }

    /// The generation a read must start under for its target to be cached,
    /// or `None` when the node is not listening.
    fn fill_generation(&self) -> Option<u64> {
        let entries = self.entries();
        entries.live.then_some(entries.generation)
    }

    /// Caches `target` for `key` when `generation` is the current one while
    /// listening, and returns it either way.
    ///
    /// A read that raced an invalidation is returned but not cached. Evicts
    /// least-recently-used targets until the total fits the byte ceiling; a
    /// target larger than the whole ceiling is not kept.
    fn insert(&self, key: TargetKey, generation: Option<u64>, target: Target) -> Arc<Target> {
        let target = Arc::new(target);
        let bytes = serde_json::to_vec(&*target.spec).map_or(0, |json| json.len());
        let mut entries = self.entries();
        if !entries.live || generation != Some(entries.generation) {
            return target;
        }
        entries.bytes += bytes;
        let cached = CachedTarget {
            target: Arc::clone(&target),
            bytes,
        };
        if let Some((_, replaced)) = entries.targets.push(key, cached) {
            entries.bytes -= replaced.bytes;
        }
        while entries.bytes > self.capacity {
            let Some((_, evicted)) = entries.targets.pop_lru() else {
                break;
            };
            entries.bytes -= evicted.bytes;
        }
        target
    }

    /// Forgets what a notification names: every target naming the Card for
    /// `tenant|card_uid`, every target and the SYSTEM principal of the tenant
    /// for `tenant`, or everything for any other payload.
    fn invalidate(&self, payload: &str) {
        tracing::debug!(payload, "verification target invalidated");
        let mut entries = self.entries();
        entries.generation = entries.generation.wrapping_add(1);
        let mut parts = payload.splitn(2, '|');
        let tenant = parts
            .next()
            .and_then(|tenant| Uuid::parse_str(tenant).ok())
            .and_then(|tenant| DataTenantId::new(tenant).ok());
        let card = match (tenant, parts.next().map(Uuid::parse_str)) {
            (Some(tenant), None) => {
                entries.systems.pop(&tenant);
                None
            }
            (Some(_), Some(Ok(card))) => Some(card),
            _ => {
                entries.targets.clear();
                entries.systems.clear();
                entries.bytes = 0;
                return;
            }
        };
        // ponytail: scans every cached target per notification; Card writes are
        // rare next to resolutions. Index targets by Card if invalidation shows up in profiles.
        let stale: Vec<TargetKey> = entries
            .targets
            .iter()
            .map(|(key, _)| *key)
            .filter(|(owner, verifier, subject, _)| {
                Some(*owner) == tenant
                    && card.is_none_or(|card| *verifier == card || *subject == card)
            })
            .collect();
        for key in stale {
            if let Some(evicted) = entries.targets.pop(&key) {
                entries.bytes -= evicted.bytes;
            }
        }
    }

    /// How many invalidations and listener resets this cache has applied, so
    /// a test can wait until a committed write's notification has arrived
    /// instead of sleeping.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn invalidations(&self) -> u64 {
        self.entries().generation
    }

    /// Forgets everything and records whether the node is now listening.
    fn reset(&self, live: bool) {
        let mut entries = self.entries();
        entries.generation = entries.generation.wrapping_add(1);
        entries.targets.clear();
        entries.systems.clear();
        entries.bytes = 0;
        entries.live = live;
    }

    /// Listens for target invalidations from `postgres` until `shutdown`.
    ///
    /// Targets serve only while the listener is subscribed and its heartbeat
    /// answers, so a lost or silently stalled listener stops serving within
    /// the heartbeat bound; see [`wyrd_sql::NotificationListener::watch`].
    pub async fn watch(&self, postgres: &wyrd_sql::WyrdPostgres, shutdown: CancellationToken) {
        postgres
            .listener(TARGET_CHANNEL)
            .watch(
                shutdown,
                |live| self.reset(live),
                |payload| self.invalidate(payload),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use uuid::Uuid;
    use wyrd_runtime::principal::PrincipalId;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::card::verifier::VerifierSpec;
    use wyrd_spec::reference::CardRef;

    use super::{Mode, Target, TargetKey, VerifierCardCache};

    /// A static Card reference of `kind`.
    ///
    /// # Panics
    /// Panics when the static reference is invalid.
    fn reference(kind: &str) -> CardRef {
        serde_json::from_value(serde_json::json!({
            "kind": kind, "name": "drift", "version": "1.0.0",
        }))
        .expect("static Card reference")
    }

    /// A one-assertion target.
    ///
    /// # Panics
    /// Panics when the static spec or reference is invalid.
    fn target() -> Target {
        Target {
            verifier: reference("Verifier"),
            spec: Arc::new(
                serde_json::from_value::<VerifierSpec>(serde_json::json!({
                    "requirements": [{
                        "id": "valid",
                        "statement": "The input is true.",
                        "check": {"kind": "assert", "path": "inputs.x", "operator": "equals", "expected": true}
                    }]
                }))
                .expect("static Verifier spec"),
            ),
            subject: reference("Service"),
            system_principal: None,
        }
    }

    /// A fresh queued key in `tenant`.
    fn key(tenant: DataTenantId) -> TargetKey {
        (tenant, Uuid::now_v7(), Uuid::now_v7(), Mode::Queued)
    }

    /// The direct key of the same tenant, Verifier, and subject as `key`.
    fn direct(key: TargetKey) -> TargetKey {
        (key.0, key.1, key.2, Mode::Direct)
    }

    /// Caches a target for `key` as one read under the current generation
    /// would.
    fn fill(cache: &VerifierCardCache, key: TargetKey) {
        cache.insert(key, cache.fill_generation(), target());
    }

    /// Targets serve only while listening and within their key; a raced fill
    /// is not cached; a Card notification forgets targets naming that Card
    /// as Verifier or subject, a tenant notification every target of the
    /// tenant, a malformed one and a lost listener everything.
    #[test]
    fn targets_serve_only_while_listening_and_until_invalidated() {
        let cache = VerifierCardCache::default();
        let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        let (a, b) = (key(tenant), key(tenant));

        fill(&cache, a);
        assert!(cache.cached(&a).is_none(), "not listening");

        cache.reset(true);
        fill(&cache, a);
        fill(&cache, b);
        assert!(cache.cached(&a).is_some());
        assert!(
            cache.cached(&(other, a.1, a.2, a.3)).is_none(),
            "never across tenants"
        );

        cache.invalidate(&format!("{}|{}", tenant.as_uuid(), a.2));
        assert!(cache.cached(&a).is_none(), "a's subject changed");
        assert!(cache.cached(&b).is_some(), "b names neither Card");
        cache.invalidate(&format!("{}|{}", other.as_uuid(), b.1));
        assert!(cache.cached(&b).is_some(), "another tenant's Card");
        cache.invalidate(&format!("{}|{}", tenant.as_uuid(), b.1));
        assert!(cache.cached(&b).is_none(), "b's Verifier changed");

        fill(&cache, a);
        cache.invalidate(&tenant.as_uuid().to_string());
        assert!(cache.cached(&a).is_none(), "the tenant's principal changed");

        let stale = cache.fill_generation();
        cache.invalidate("malformed");
        cache.insert(a, stale, target());
        assert!(cache.cached(&a).is_none(), "a raced fill is not cached");

        fill(&cache, a);
        cache.reset(false);
        cache.reset(true);
        assert!(cache.cached(&a).is_none(), "a lost listener forgets");
    }

    /// A tenant's SYSTEM principal is served until that tenant's own
    /// principals change or the listener is lost, and a read that raced
    /// either is not kept.
    #[test]
    fn a_system_principal_is_kept_until_its_tenants_principals_change() {
        let cache = VerifierCardCache::default();
        let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        let system = PrincipalId::new(Uuid::now_v7());
        cache.keep_system(tenant, cache.fill_generation(), system);
        assert_eq!(cache.cached_system(tenant), None, "not listening");

        cache.reset(true);
        let stale = cache.fill_generation();
        cache.keep_system(tenant, stale, system);
        assert_eq!(cache.cached_system(tenant), Some(system));
        assert_eq!(cache.cached_system(other), None, "never across tenants");
        cache.invalidate(&other.as_uuid().to_string());
        assert_eq!(cache.cached_system(tenant), Some(system));
        cache.invalidate(&tenant.as_uuid().to_string());
        assert_eq!(cache.cached_system(tenant), None, "it changed");
        cache.keep_system(tenant, stale, system);
        assert_eq!(cache.cached_system(tenant), None, "a raced read");

        cache.keep_system(tenant, cache.fill_generation(), system);
        cache.reset(true);
        assert_eq!(cache.cached_system(tenant), None, "a lost listener");
    }

    /// A queued entry never answers a direct lookup, so queued-first
    /// population cannot skip direct admission; a direct entry stays in its
    /// tenant, and a Card notification forgets both modes.
    #[test]
    fn direct_entries_are_separate_from_queued_and_invalidated_with_them() {
        let cache = VerifierCardCache::default();
        cache.reset(true);
        let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        let queued = key(tenant);

        fill(&cache, queued);
        assert!(cache.cached(&queued).is_some());
        assert!(
            cache.cached(&direct(queued)).is_none(),
            "queued is not admitted"
        );

        fill(&cache, direct(queued));
        assert!(cache.cached(&direct(queued)).is_some());
        let foreign = (other, queued.1, queued.2, Mode::Direct);
        assert!(cache.cached(&foreign).is_none(), "never across tenants");

        cache.invalidate(&format!("{}|{}", tenant.as_uuid(), queued.1));
        assert!(cache.cached(&queued).is_none(), "queued entry forgotten");
        assert!(
            cache.cached(&direct(queued)).is_none(),
            "direct entry forgotten"
        );

        let (queued, foreign) = (key(tenant), (other, queued.1, queued.2, Mode::Direct));
        for entry in [queued, direct(queued), foreign] {
            fill(&cache, entry);
        }
        cache.invalidate(&format!("{}", tenant.as_uuid()));
        assert!(cache.cached(&queued).is_none(), "tenant-wide: queued");
        assert!(
            cache.cached(&direct(queued)).is_none(),
            "tenant-wide: direct"
        );
        assert!(cache.cached(&foreign).is_some(), "another tenant is kept");
    }

    /// The byte ceiling evicts the least recently used target first, and a
    /// target larger than the whole ceiling is returned but not kept.
    #[test]
    fn targets_are_evicted_least_recently_used_by_bytes() {
        let tenant = DataTenantId::new_v7();
        let size = serde_json::to_vec(&*target().spec)
            .expect("the spec serializes")
            .len();
        let cache = VerifierCardCache::with_capacity(2 * size);
        cache.reset(true);
        let (a, b, c) = (key(tenant), key(tenant), key(tenant));
        fill(&cache, a);
        fill(&cache, b);
        assert!(cache.cached(&a).is_some(), "a is now most recent");
        fill(&cache, c);
        assert!(cache.cached(&b).is_none(), "b was least recently used");
        assert!(cache.cached(&a).is_some() && cache.cached(&c).is_some());

        let tiny = VerifierCardCache::with_capacity(size - 1);
        tiny.reset(true);
        tiny.insert(a, tiny.fill_generation(), target());
        assert!(tiny.cached(&a).is_none(), "an oversized target is not kept");
    }
}
