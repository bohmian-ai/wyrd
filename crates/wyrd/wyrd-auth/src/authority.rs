//! Current tenant authority: compiled grants shared by issuance and every
//! request.
//!
//! [`TenantAuthority`] compiles one tenant's bindings, groups, live accounts
//! and credentials at one authorization revision into per-account grant sets.
//! [`AuthorityCache`] keeps one per tenant in process memory, so a warm
//! request authorizes with a map lookup and no statement. A miss, a known
//! newer revision, or expired freshness triggers the sanctioned one-statement
//! reload, which every request missing the same tenant at once shares; when
//! that fails the request is refused as unavailable, never allowed from token
//! claims. A reload overtaken by a newer revision or an unknown invalidation
//! is never installed: its waiters join a load begun under the current fence,
//! bounded only by their own deadline.
//!
//! Freshness is renewed only by background confirmation that reads the
//! committed revision. An unchanged revision renews the snapshot without
//! recompiling it; a changed one recompiles. Without confirmation a snapshot
//! serves for at most [`FRESHNESS_BOUND`] after its last successful
//! confirmation. Requests never renew it.
//!
//! Beside each tenant's authority the cache keeps the tenant's route key, the
//! slug its `/v1/tenants/{tenantKey}` paths name. Only a caller that needs the
//! key resolves it, through [`AuthorityCache::route`]: one shared directory
//! read per tenant, after which it survives later reloads, since a tenant's
//! slug never changes. Loading authority never reads the directory, so a
//! caller with no route to check (a provider gateway call, native ingest
//! without a selected workspace) waits on the grant load alone. The key only
//! ever refuses a request naming another workspace: every grant still comes
//! from the verified tenant id, never from a name.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lru::LruCache;
use uuid::Uuid;
use wyrd_auth_verify::VerifiedToken;
use wyrd_runtime::{
    DelegationStep, EffectivePermissions, Flights, Permission, PermissionSet, Principal,
    PrincipalId, RoleRef,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{
    Operation, PermissionScope, PrincipalKindTag, WorkloadFamily, compile_binding,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, TenantSlug};
use wyrd_spec::reference::CardRefScope;
use wyrd_sql::queries::auth::{
    AuthorityState, authority_state, current_authorization_revision, workload_family,
};
use wyrd_sql::{TenantConn, WyrdPostgres};

/// How long a snapshot may keep serving after its last successful database
/// confirmation when no newer revision is known.
pub const FRESHNESS_BOUND: Duration = Duration::from_secs(300);

/// How often background confirmation reads each cached tenant's committed
/// revision; bounds propagation when a notification is missed.
pub const CONFIRM_INTERVAL: Duration = Duration::from_secs(2);

/// One live account's current authority.
#[derive(Clone, Debug)]
pub struct AccountAuthority {
    /// Account kind.
    pub kind: PrincipalKindTag,
    /// Union of every applicable direct, provider and group binding.
    pub grants: Arc<PermissionSet>,
    /// Names of every role bound to the account directly or through a group.
    pub roles: Arc<[RoleRef]>,
    /// Durable runtime-family restriction of a Service account.
    pub restriction: Option<WorkloadFamily>,
}

/// What one stored credential, revoked or not, bounds.
///
/// Revocation ends renewal; it does not withdraw a bearer the key already
/// minted, which stays bounded by the key's ceiling.
#[derive(Clone, Debug, PartialEq, Eq)]
enum KeyState {
    /// Its restrictive ceiling, when it carries one.
    Bounded(Option<Arc<PermissionSet>>),
    /// Its stored ceiling does not decode, so nothing it minted is usable.
    Corrupt,
}

/// A tenant's compiled authority at one authorization revision.
#[derive(Debug, Default)]
pub struct TenantAuthority {
    revision: i64,
    /// Whether tokens the tenant already holds still work: false only while it
    /// is being deleted; see [`Self::fenced`].
    admitted: bool,
    /// When this snapshot was compiled. A token issued in or after this
    /// second may name an account or credential committed after the load.
    loaded_at: chrono::DateTime<chrono::Utc>,
    accounts: HashMap<Uuid, AccountAuthority>,
    keys: HashMap<Uuid, KeyState>,
    /// Accounts whose stored authority does not decode, with the row naming
    /// it. They hold no authority and are absent from `accounts`, so one
    /// corrupt row fails only its own subjects, never the tenant.
    corrupt: HashMap<Uuid, String>,
    /// Account and credential ids a token named and this snapshot, loaded
    /// after that token reached this process, does not hold. Such an id is
    /// not committed state the load missed, so it never forces another
    /// reload; a consumed refresh row is the usual one.
    settled: Mutex<HashSet<Uuid>>,
}

/// Why a stored authorization row cannot be compiled.
#[derive(Debug, thiserror::Error)]
pub enum AuthorityError {
    /// The load statement failed.
    #[error("authority load failed: {0}")]
    Database(#[from] sqlx::Error),
    /// A stored role, scope, or ceiling does not decode.
    #[error("stored authorization for role {role:?} is corrupt")]
    Corrupt {
        /// Role or credential naming the corrupt row.
        role: String,
    },
}

impl From<AuthorityError> for WyrdError {
    fn from(error: AuthorityError) -> Self {
        match error {
            AuthorityError::Database(error) => crate::error::store_error(error),
            AuthorityError::Corrupt { role } => Self::RoleCorrupt {
                message: format!("stored authorization for {role} is corrupt"),
                details: serde_json::json!({ "role": role }),
            },
        }
    }
}

impl TenantAuthority {
    /// Loads and compiles the tenant's current authority in one statement on
    /// the caller's transaction.
    ///
    /// # Errors
    ///
    /// [`AuthorityError`] when the load fails or a stored row is corrupt.
    pub async fn load(conn: &mut TenantConn<'_>) -> Result<Self, AuthorityError> {
        Self::compile(authority_state(conn).await?)
    }

    /// Compiles one loaded state. Bindings of inactive or unknown subjects
    /// contribute nothing.
    ///
    /// A stored role, scope, or account kind that does not decode marks only
    /// the accounts it binds corrupt: they hold no authority and
    /// [`Self::check`] names the row, while every other account compiles. A
    /// binding naming no single subject and a credential ceiling that does
    /// not decode grant nothing.
    ///
    /// # Errors
    ///
    /// Infallible today; the `Result` keeps [`Self::load`]'s error type.
    pub fn compile(state: AuthorityState) -> Result<Self, AuthorityError> {
        let mut corrupt: HashMap<Uuid, String> = HashMap::new();
        let mut corrupt_groups: HashMap<Uuid, String> = HashMap::new();
        let mut direct: HashMap<Uuid, Vec<Permission>> = HashMap::new();
        let mut groups: HashMap<Uuid, Vec<Permission>> = HashMap::new();
        let mut direct_roles: HashMap<Uuid, Vec<RoleRef>> = HashMap::new();
        let mut group_roles: HashMap<Uuid, Vec<RoleRef>> = HashMap::new();
        for binding in state.bindings.0 {
            let subject = match (
                binding.user_id,
                binding.service_account_id,
                binding.group_id,
            ) {
                (Some(id), None, None) | (None, Some(id), None) => Some((id, false)),
                (None, None, Some(group)) => Some((group, true)),
                _ => None,
            };
            let decoded = serde_json::from_value::<Vec<Operation>>(binding.operations.clone())
                .ok()
                .zip(serde_json::from_value::<PermissionScope>(binding.scope.clone()).ok())
                .zip(RoleRef::new(&binding.role).ok());
            let (Some((id, group)), Some(((operations, scope), role))) = (subject, decoded) else {
                tracing::error!(role = %binding.role, "a stored role binding is corrupt; its subjects hold no authority");
                if let Some((id, group)) = subject {
                    let marked = if group {
                        &mut corrupt_groups
                    } else {
                        &mut corrupt
                    };
                    marked.insert(id, binding.role.clone());
                }
                continue;
            };
            let Ok(permissions) = compile_binding(&operations, &scope) else {
                continue;
            };
            let (target, names) = if group {
                (groups.entry(id), group_roles.entry(id))
            } else {
                (direct.entry(id), direct_roles.entry(id))
            };
            target.or_default().extend(permissions);
            names.or_default().push(role);
        }
        for membership in state.memberships.0 {
            let Some(member) = membership.user_id.or(membership.service_account_id) else {
                continue;
            };
            if let Some(role) = corrupt_groups.get(&membership.group_id) {
                corrupt.insert(member, role.clone());
            }
            if let Some(granted) = groups.get(&membership.group_id) {
                direct
                    .entry(member)
                    .or_default()
                    .extend(granted.iter().cloned());
            }
            if let Some(names) = group_roles.get(&membership.group_id) {
                direct_roles
                    .entry(member)
                    .or_default()
                    .extend(names.iter().cloned());
            }
        }
        let mut accounts = HashMap::new();
        for user in state.users.0 {
            if corrupt.contains_key(&user) {
                continue;
            }
            let mut grants: PermissionSet = direct
                .remove(&user)
                .unwrap_or_default()
                .into_iter()
                .collect();
            // Every real User may read and manage its own credentials;
            // ownership is enforced where the capability is checked.
            grants.insert(Permission::personal_credentials_read());
            grants.insert(Permission::personal_credentials_write());
            accounts.insert(
                user,
                AccountAuthority {
                    kind: PrincipalKindTag::User,
                    grants: Arc::new(grants),
                    roles: role_names(direct_roles.remove(&user)),
                    restriction: None,
                },
            );
        }
        for account in state.service_accounts.0 {
            if corrupt.contains_key(&account.id) {
                continue;
            }
            let kind = match account.principal_kind.as_str() {
                "service" => Some(PrincipalKindTag::Service),
                "tenant_admin" => Some(PrincipalKindTag::TenantAdmin),
                _ => None,
            };
            let restriction = workload_family(
                account.restriction_kind.as_deref(),
                account.restriction_name.as_deref(),
            );
            let (Some(kind), Ok(restriction)) = (kind, restriction) else {
                tracing::error!(account = %account.id, "a stored service account is corrupt; it holds no authority");
                corrupt.insert(account.id, format!("account {}", account.id));
                continue;
            };
            let grants = direct
                .remove(&account.id)
                .unwrap_or_default()
                .into_iter()
                .collect();
            accounts.insert(
                account.id,
                AccountAuthority {
                    kind,
                    grants: Arc::new(grants),
                    roles: role_names(direct_roles.remove(&account.id)),
                    restriction,
                },
            );
        }
        let mut keys = HashMap::new();
        for key in state.api_keys.0 {
            let ceiling = key
                .permission_ceiling
                .map(|expressions| {
                    expressions
                        .iter()
                        .map(|expression| expression.parse::<Permission>())
                        .collect::<Result<PermissionSet, _>>()
                        .map(Arc::new)
                })
                .transpose();
            let stateful = ceiling.map_or_else(
                |_| {
                    tracing::error!(credential = %key.id, "a stored credential ceiling is corrupt; the credential is unusable");
                    KeyState::Corrupt
                },
                KeyState::Bounded,
            );
            keys.insert(key.id, stateful);
        }
        Ok(Self {
            revision: state.revision,
            admitted: state.admitted,
            loaded_at: chrono::Utc::now(),
            accounts,
            keys,
            corrupt,
            settled: Mutex::default(),
        })
    }

    /// This snapshot as a token may be authorized against it: unchanged for a
    /// tenant in use, and naming no account or credential for one being
    /// deleted, so a token minted before that is refused from memory like one
    /// of a removed account. A finished removal left no account to name.
    ///
    /// Suspension does not fence: it refuses every new exchange, and a token
    /// minted before it stays valid until it expires.
    fn fenced(self) -> Self {
        if self.admitted {
            return self;
        }
        Self {
            accounts: HashMap::new(),
            keys: HashMap::new(),
            corrupt: HashMap::new(),
            ..self
        }
    }

    /// Refuses account `id` when its stored authority is corrupt.
    ///
    /// # Errors
    ///
    /// [`AuthorityError::Corrupt`] naming the row that does not decode.
    pub fn check(&self, id: PrincipalId) -> Result<(), AuthorityError> {
        match self.corrupt.get(&id.as_uuid()) {
            Some(role) => Err(AuthorityError::Corrupt { role: role.clone() }),
            None => Ok(()),
        }
    }

    /// The current grants of live account `id` of `kind`, loaded on the
    /// caller's transaction; `None` when it is missing, inactive or of another
    /// kind.
    ///
    /// # Errors
    ///
    /// [`WyrdError`] when the load fails or a stored row is corrupt.
    pub async fn current_grants(
        conn: &mut TenantConn<'_>,
        id: PrincipalId,
        kind: PrincipalKindTag,
    ) -> Result<Option<Arc<PermissionSet>>, WyrdError> {
        let authority = Self::load(conn).await?;
        authority.check(id)?;
        Ok(authority
            .account(id)
            .filter(|account| account.kind == kind)
            .map(|account| Arc::clone(&account.grants)))
    }

    /// The authorization revision this snapshot was compiled at.
    #[must_use]
    pub const fn revision(&self) -> i64 {
        self.revision
    }

    /// The live account `id`, or `None` when it is missing or inactive.
    #[must_use]
    pub fn account(&self, id: PrincipalId) -> Option<&AccountAuthority> {
        self.accounts.get(&id.as_uuid())
    }

    /// The current authority of the verified token's caller, or `None` when
    /// its subject, any delegation actor, or its API-key credential is no
    /// longer live.
    ///
    /// The subject's current grants are bounded by the signed ceiling, the
    /// presented key's current ceiling, and every delegation actor's current
    /// grants; actor identity alone is attribution, never authority. The
    /// authority names the revision it was compiled at.
    #[must_use]
    pub fn authorize(&self, verified: &VerifiedToken) -> Option<Principal> {
        let subject = &verified.principal;
        let account = self
            .account(subject.id)
            .filter(|a| a.kind == subject.kind.tag())?;
        let mut authority =
            EffectivePermissions::new(Arc::clone(&account.grants)).at_revision(self.revision);
        if let Some(ceiling) = &verified.permission_ceiling {
            authority = authority.restricted_by(Arc::new(ceiling.clone()));
        }
        if let Some(credential) = subject.credential_id {
            // A credential that is not a stored key, such as a consumed
            // refresh row, adds no key ceiling.
            match self.keys.get(&credential) {
                Some(KeyState::Corrupt) => return None,
                Some(KeyState::Bounded(Some(ceiling))) => {
                    authority = authority.restricted_by(Arc::clone(ceiling));
                }
                Some(KeyState::Bounded(None)) | None => {}
            }
        }
        for step in &verified.delegation_chain {
            let actor = self
                .account(step.principal.id)
                .filter(|a| a.kind == step.principal.kind.tag())?;
            authority = authority.restricted_by(Arc::clone(&actor.grants));
        }
        let mut principal = subject.clone();
        principal.effective_permissions = authority;
        principal.roles = account.roles.to_vec();
        Some(principal)
    }

    /// Whether `principal`, acting through `chain`, holds here exactly the
    /// authority it held in `admitted`: the same live subject and actor
    /// grants and the same state of its credential. Any difference, including
    /// a widening, is a change, so an open stream never gains authority.
    #[must_use]
    pub fn unchanged_for(
        &self,
        admitted: &Self,
        principal: &Principal,
        chain: &[DelegationStep],
    ) -> bool {
        let same_account = |id: PrincipalId| {
            !self.corrupt.contains_key(&id.as_uuid())
                && match (self.account(id), admitted.account(id)) {
                    (Some(now), Some(then)) => now.kind == then.kind && now.grants == then.grants,
                    _ => false,
                }
        };
        same_account(principal.id)
            && chain.iter().all(|step| same_account(step.principal.id))
            && principal.credential_id.is_none_or(|credential| {
                self.keys.get(&credential) == admitted.keys.get(&credential)
            })
    }

    /// Whether `verified` may name state committed after this snapshot
    /// loaded: it was issued no earlier than the load second, and its
    /// account, an actor in its chain, or its credential is neither held
    /// here nor [settled](Self::settle).
    ///
    /// The snapshot holds every stored key, revoked ones included, so an
    /// unknown credential of a token older than the load is not a key.
    #[must_use]
    pub fn predates(&self, verified: &VerifiedToken) -> bool {
        if verified.iat.timestamp() < self.loaded_at.timestamp() {
            return false;
        }
        let settled = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unknown_account =
            |id: PrincipalId| self.account(id).is_none() && !settled.contains(&id.as_uuid());
        unknown_account(verified.principal.id)
            || verified
                .delegation_chain
                .iter()
                .any(|step| unknown_account(step.principal.id))
            || verified.principal.credential_id.is_some_and(|credential| {
                !self.keys.contains_key(&credential) && !settled.contains(&credential)
            })
    }

    /// Records that this snapshot, loaded after `verified` reached the
    /// process, already answers for every id it names, so later requests
    /// carrying the same token authorize from memory instead of reloading
    /// in its issuance second.
    ///
    /// Only call this with a snapshot loaded after the request carrying
    /// `verified` arrived: any key or account that token names was committed
    /// before it was issued, so one absent here does not exist.
    fn settle(&self, verified: &VerifiedToken) {
        let mut settled = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let accounts = std::iter::once(verified.principal.id)
            .chain(
                verified
                    .delegation_chain
                    .iter()
                    .map(|step| step.principal.id),
            )
            .filter(|id| self.account(*id).is_none())
            .map(|id| id.as_uuid());
        settled.extend(accounts);
        if let Some(credential) = verified.principal.credential_id
            && !self.keys.contains_key(&credential)
        {
            settled.insert(credential);
        }
    }
}

/// An account's distinct bound role names, in name order.
fn role_names(names: Option<Vec<RoleRef>>) -> Arc<[RoleRef]> {
    let mut names = names.unwrap_or_default();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    names.dedup();
    names.into()
}

/// One tenant's cached snapshot and its freshness.
struct Entry {
    /// The installed snapshot, or `None` while this process has only
    /// observed a revision for a tenant it has not yet loaded.
    snapshot: Option<Arc<TenantAuthority>>,
    /// The snapshot's last successful confirmation.
    confirmed_at: Instant,
    /// The invalidation generation that confirmation began under.
    generation: u64,
    /// The highest revision this process has observed for the tenant, by
    /// notification, confirmation or load. The snapshot serves only while it
    /// is at least this current; an older load never lowers it.
    observed: i64,
    /// The tenant's directory route key once resolved; see
    /// [`AuthorityCache::route`]. Kept across reloads: a slug never changes.
    route: Option<TenantSlug>,
}

impl Entry {
    /// An entry holding only an observation of `revision`.
    fn observed(revision: i64) -> Self {
        Self {
            snapshot: None,
            confirmed_at: Instant::now(),
            generation: 0,
            observed: revision,
            route: None,
        }
    }

    /// The snapshot when it may serve under the cache's current
    /// `generation`: current with every observed revision, confirmed by a
    /// read begun after the last unknown invalidation, and within
    /// [`FRESHNESS_BOUND`] of that confirmation. This is the one validity
    /// rule for cold, warm and confirmed tenants.
    fn usable(&self, generation: u64) -> Option<&Arc<TenantAuthority>> {
        self.snapshot.as_ref().filter(|snapshot| {
            snapshot.revision >= self.observed
                && self.generation == generation
                && self.confirmed_at.elapsed() <= FRESHNESS_BOUND
        })
    }
}

/// The cache's tenants and its invalidation generation, behind one lock.
#[derive(Default)]
struct Entries {
    tenants: HashMap<DataTenantId, Entry>,
    /// Advanced by every notification whose revision is unknown. A load or
    /// confirmation begun under an earlier generation may predate the
    /// change it announced, so it cannot make a snapshot serve.
    generation: u64,
}

/// Most tenants whose workload root graphs one process retains.
const ROOT_TENANTS: NonZeroUsize = NonZeroUsize::new(4_096).expect("4096 is non-zero");

/// Most workload root graphs one process retains per tenant.
const ROOTS_PER_TENANT: usize = 4_096;

/// One tenant's resolved workload root graphs.
struct TenantRoots {
    /// Root UID to its unrestricted graph, or `None` for a UID that is not
    /// a usable root; least recently used evicted beyond
    /// [`ROOTS_PER_TENANT`].
    graphs: LruCache<CardUid, Option<Arc<CardRefScope>>>,
    /// The epoch of the tenant's last Card change.
    fence: u64,
}

/// Cached workload root graphs and their Card-change fences, behind one lock.
struct Roots {
    /// Graphs by tenant, least recently used evicted beyond [`ROOT_TENANTS`].
    tenants: LruCache<DataTenantId, TenantRoots>,
    /// Advanced by every Card change.
    epoch: u64,
    /// A resolution begun before this epoch is stale for every tenant: the
    /// last reset, or a tenant fence the bounded map forgot.
    floor: u64,
    /// Whether this process hears every Card change; graphs serve only
    /// while it does.
    live: bool,
}

impl Default for Roots {
    /// No graphs, not yet listening.
    fn default() -> Self {
        Self {
            tenants: LruCache::new(ROOT_TENANTS),
            epoch: 0,
            floor: 0,
            live: false,
        }
    }
}

impl Roots {
    /// `tenant`'s cached `root` graph, served only while this process hears
    /// every Card change; on a miss, the fence a resolution must match to be
    /// kept.
    ///
    /// # Errors
    /// Returns the fence when no graph serves.
    fn lookup(
        &mut self,
        tenant: DataTenantId,
        root: &CardUid,
    ) -> Result<Option<Arc<CardRefScope>>, u64> {
        let live = self.live;
        match self
            .tenants
            .get_mut(&tenant)
            .and_then(|graphs| graphs.graphs.get(root))
        {
            Some(graph) if live => Ok(graph.clone()),
            _ => Err(self.fence(tenant)),
        }
    }

    /// The fence a resolution for `tenant` must still match to be kept.
    fn fence(&self, tenant: DataTenantId) -> u64 {
        self.tenants
            .peek(&tenant)
            .map_or(self.floor, |roots| roots.fence.max(self.floor))
    }

    /// The tenant's graphs, created empty when absent; an evicted tenant
    /// raises the floor to its fence.
    fn tenant(&mut self, tenant: DataTenantId) -> &mut TenantRoots {
        if !self.tenants.contains(&tenant)
            && let Some((_, evicted)) = self.tenants.push(
                tenant,
                TenantRoots {
                    graphs: LruCache::unbounded(),
                    fence: 0,
                },
            )
        {
            self.floor = self.floor.max(evicted.fence);
        }
        self.tenants
            .get_mut(&tenant)
            .expect("the tenant's graphs were just ensured")
    }

    /// Keeps `tenant`'s resolved `root` graph when this process hears every
    /// Card change and no change reached the tenant since the resolution
    /// began at `fence`, evicting the tenant's least recently used graph
    /// beyond [`ROOTS_PER_TENANT`]; returns whether it was kept.
    fn keep(
        &mut self,
        tenant: DataTenantId,
        root: &CardUid,
        graph: Option<&Arc<CardRefScope>>,
        fence: u64,
    ) -> bool {
        if !self.live || self.fence(tenant) != fence {
            return false;
        }
        let graphs = &mut self.tenant(tenant).graphs;
        graphs.put(root.clone(), graph.cloned());
        while graphs.len() > ROOTS_PER_TENANT {
            graphs.pop_lru();
        }
        true
    }
}

/// One tenant's in-flight authority load: the snapshot it installed and,
/// when it read storage rather than finding a usable snapshot, the instant
/// its read began; `None` when the load was superseded before installing.
type Fill = Option<(Arc<TenantAuthority>, Option<Instant>)>;

/// One resolved unrestricted root graph: `None` when the root is not a
/// registered Card of the tenant.
type RootGraph = Result<Option<Arc<CardRefScope>>, WyrdError>;

/// One root resolution as its waiters share it: the graph, and whether it
/// is current, so kept or resolved while not listening; a resolution
/// superseded by a Card change is not current, and its waiters join the
/// successor.
type RootFill = Result<(Option<Arc<CardRefScope>>, bool), WyrdError>;

/// Process-local current authority, one snapshot per tenant.
// ponytail: an observed-only entry is kept for every notifying tenant, so
// memory grows with tenant count; drop observed-only entries once no load
// can be in flight if tenant counts make that matter.
#[derive(Default)]
pub struct AuthorityCache {
    entries: Mutex<Entries>,
    compiles: AtomicU64,
    /// The authority load in flight for each tenant, held only to join or
    /// leave a load, never across one.
    loads: Flights<DataTenantId, Result<Fill, WyrdError>>,
    /// Authority-state reads this cache has issued.
    reads: AtomicU64,
    /// Unrestricted workload root graphs; see [`Self::root_scope`].
    roots: Mutex<Roots>,
    /// The root resolution in flight for each tenant, root and fence.
    root_loads: Flights<(DataTenantId, CardUid, u64), RootFill>,
    /// Root graph resolutions this cache has run.
    root_reads: AtomicU64,
    /// The tenant directory read in flight for each tenant's route key.
    route_loads: Flights<DataTenantId, Result<TenantSlug, WyrdError>>,
    /// Monotonic epoch bumped on every mutation to `entries` so warm
    /// [`StreamAuthority::revalidate_fast`] checks stay completely lock-free.
    mutation_epoch: AtomicU64,
}

impl std::fmt::Debug for AuthorityCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorityCache")
            .field("compiles", &self.compiles())
            .finish_non_exhaustive()
    }
}

impl AuthorityCache {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How many authority-state reads this cache has issued, so tests can
    /// prove concurrent misses share one read.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// How many snapshots this cache has compiled, so tests can prove warm
    /// requests and unchanged confirmations never recompile.
    pub fn compiles(&self) -> u64 {
        self.compiles.load(Ordering::Relaxed)
    }

    /// The invalidation generation a load must read under: take it before
    /// the load's statement begins and pass it to [`Self::install`].
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.entries().generation
    }

    /// The tenant's usable snapshot from memory, or `None` when it must be
    /// reloaded: absent, a newer revision or an unknown invalidation is
    /// known, or freshness expired.
    #[must_use]
    pub fn cached(&self, tenant: DataTenantId) -> Option<Arc<TenantAuthority>> {
        let entries = self.entries();
        entries
            .tenants
            .get(&tenant)?
            .usable(entries.generation)
            .map(Arc::clone)
    }

    /// Returns the stored confirmation timestamp of `tenant`'s cached authority
    /// entry, regardless of whether an invalidation or freshness expiry has
    /// marked it stale.
    #[must_use]
    pub fn confirmed_at(&self, tenant: DataTenantId) -> Option<Instant> {
        self.entries()
            .tenants
            .get(&tenant)
            .map(|entry| entry.confirmed_at)
    }

    /// Returns the tenant's usable snapshot together with the cache's current
    /// `mutation_epoch` and the entry's `confirmed_at` timestamp.
    fn cached_with_epoch(
        &self,
        tenant: DataTenantId,
    ) -> Option<(Arc<TenantAuthority>, u64, Instant)> {
        let entries = self.entries();
        let epoch = self.mutation_epoch.load(Ordering::Acquire);
        let entry = entries.tenants.get(&tenant)?;
        let snapshot = entry.usable(entries.generation)?;
        Some((Arc::clone(snapshot), epoch, entry.confirmed_at))
    }

    /// Verifies that `principal` (and every delegation actor in `chain` and any
    /// credential bound to `principal`) is still live with matching authority in
    /// the tenant's cached authority snapshot without touching the database.
    ///
    /// Returns `Ok(None)` when no usable cached snapshot exists (cold tenant,
    /// known newer revision, unknown invalidation, or expired
    /// [`FRESHNESS_BOUND`]), signalling the caller to reload via
    /// [`Self::verify_current`]. Uses O(1) pointer equality on the shared grant
    /// set when `principal` was authorized from the same snapshot, falling back
    /// to set equality after a reload.
    ///
    /// # Errors
    ///
    /// [`WyrdError::PermissionUnauthenticated`] when a usable snapshot exists
    /// and the caller's subject, any delegation actor, or bound credential is
    /// inactive or has different authority.
    pub fn verify_cached_current(
        &self,
        principal: &Principal,
        chain: &[DelegationStep],
    ) -> Result<Option<(Arc<TenantAuthority>, u64, Instant)>, WyrdError> {
        let Some((admitted, admitted_epoch, confirmed_at)) =
            self.cached_with_epoch(principal.tenant_id)
        else {
            return Ok(None);
        };
        Self::check_principal_current(&admitted, principal, chain)?;
        Ok(Some((admitted, admitted_epoch, confirmed_at)))
    }

    /// Verifies that `principal` (including every delegation actor in `chain`
    /// and any bound credential) is still live with matching authority in the
    /// tenant's current authority snapshot, reloading on a cache miss, and
    /// returns the coherent admitted snapshot, cache mutation epoch, and
    /// database confirmation instant for [`StreamAuthority::from_admitted`].
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthorizationUnavailable`] when no usable snapshot can be
    /// acquired, and [`WyrdError::PermissionUnauthenticated`] when the subject,
    /// any delegation actor, or bound credential is not live with matching
    /// authority in the current snapshot.
    pub async fn verify_current(
        &self,
        postgres: &WyrdPostgres,
        principal: &Principal,
        chain: &[DelegationStep],
    ) -> Result<(Arc<TenantAuthority>, u64, Instant), WyrdError> {
        let (admitted, admitted_epoch, confirmed_at) = self
            .acquire_with_epoch(postgres, principal.tenant_id)
            .await?;
        Self::check_principal_current(&admitted, principal, chain)?;
        Ok((admitted, admitted_epoch, confirmed_at))
    }

    /// Checks that `principal`, every delegation actor in `chain`, and any
    /// bound credential are live in `admitted` with authority matching
    /// `principal.effective_permissions`.
    ///
    /// # Errors
    ///
    /// [`WyrdError::PermissionUnauthenticated`] when the subject, an actor, or
    /// the credential is inactive, corrupt, or holds different grants/ceilings.
    fn check_principal_current(
        admitted: &TenantAuthority,
        principal: &Principal,
        chain: &[DelegationStep],
    ) -> Result<(), WyrdError> {
        let subject_current = !admitted.corrupt.contains_key(&principal.id.as_uuid())
            && admitted.account(principal.id).is_some_and(|account| {
                account.kind == principal.kind.tag()
                    && (std::ptr::eq(
                        Arc::as_ptr(&account.grants),
                        principal.effective_permissions.grants(),
                    ) || *account.grants == *principal.effective_permissions.grants())
            });
        if !subject_current {
            return Err(WyrdError::PermissionUnauthenticated {
                message: "the caller's account is not live in current authority".to_owned(),
                details: serde_json::json!({ "reason": "inactive" }),
            });
        }
        let ceilings = principal.effective_permissions.ceilings();
        if !chain.is_empty() {
            if ceilings.len() < chain.len() {
                return Err(WyrdError::PermissionUnauthenticated {
                    message: "the caller's delegation authority is not live in current authority"
                        .to_owned(),
                    details: serde_json::json!({ "reason": "authority_changed" }),
                });
            }
            let actor_ceilings = &ceilings[ceilings.len() - chain.len()..];
            for (step, ceiling) in chain.iter().zip(actor_ceilings) {
                let actor_current = !admitted.corrupt.contains_key(&step.principal.id.as_uuid())
                    && admitted.account(step.principal.id).is_some_and(|actor| {
                        actor.kind == step.principal.kind.tag()
                            && (Arc::ptr_eq(&actor.grants, ceiling) || *actor.grants == **ceiling)
                    });
                if !actor_current {
                    return Err(WyrdError::PermissionUnauthenticated {
                        message: "a delegation actor's authority is not live in current authority"
                            .to_owned(),
                        details: serde_json::json!({ "reason": "authority_changed" }),
                    });
                }
            }
        }
        if let Some(credential) = principal.credential_id {
            let prefix_ceilings = &ceilings[..ceilings.len().saturating_sub(chain.len())];
            match admitted.keys.get(&credential) {
                Some(KeyState::Corrupt) => {
                    return Err(WyrdError::PermissionUnauthenticated {
                        message: "the caller's credential is no longer usable".to_owned(),
                        details: serde_json::json!({ "reason": "inactive" }),
                    });
                }
                Some(KeyState::Bounded(Some(key_ceiling))) => {
                    let matched = prefix_ceilings
                        .iter()
                        .any(|c| Arc::ptr_eq(c, key_ceiling) || **c == **key_ceiling);
                    if !matched {
                        return Err(WyrdError::PermissionUnauthenticated {
                            message: "the caller's credential ceiling changed in current authority"
                                .to_owned(),
                            details: serde_json::json!({ "reason": "authority_changed" }),
                        });
                    }
                }
                Some(KeyState::Bounded(None)) | None => {}
            }
        }
        Ok(())
    }

    /// The tenant's usable snapshot together with its coherent cache mutation
    /// epoch and confirmation instant, reloading with one statement when
    /// [`Self::cached_with_epoch`] has none.
    ///
    /// Never substitutes a superseded snapshot or fabricated timestamp if an
    /// invalidation overtakes a reload: [`Self::reload`] retries under the new
    /// fence and fails closed when no usable snapshot can be acquired.
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthorizationUnavailable`] when the reload fails.
    pub async fn acquire_with_epoch(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
    ) -> Result<(Arc<TenantAuthority>, u64, Instant), WyrdError> {
        if let Some(hit) = self.cached_with_epoch(tenant) {
            return Ok(hit);
        }
        self.reload(postgres, tenant, None)
            .await
            .map(|(snapshot, epoch, confirmed_at, _)| (snapshot, epoch, confirmed_at))
    }

    /// The tenant's usable snapshot, reloading it with one statement when
    /// [`Self::cached`] has none.
    ///
    /// Concurrent misses of the tenant share one reload; see [`Self::reload`].
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthorizationUnavailable`] when the reload fails.
    pub async fn acquire(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
    ) -> Result<Arc<TenantAuthority>, WyrdError> {
        if let Some(snapshot) = self.cached(tenant) {
            return Ok(snapshot);
        }
        self.reload(postgres, tenant, None)
            .await
            .map(|(snapshot, _, _, _)| snapshot)
    }

    /// Joins, or starts, the tenant's one in-flight reload until one
    /// installs a snapshot usable at the current fence, and returns it with
    /// its coherent cache mutation epoch, confirmation instant, and the
    /// instant its read began.
    ///
    /// A request carrying `predated` needs a snapshot that read storage
    /// after `predated`'s instant; any other request takes a usable snapshot
    /// as it finds it, so a reload that starts once another installed reads
    /// nothing. A load superseded by a newer observed revision or an unknown
    /// invalidation is never installed; its waiters join a successor begun
    /// under the current fence. The caller's own deadline bounds the wait,
    /// and dropping it leaves its peers' load running.
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthorizationUnavailable`] when a reload fails, shared
    /// with every request waiting on it and never kept.
    async fn reload(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
        predated: Option<(Instant, &VerifiedToken)>,
    ) -> Result<(Arc<TenantAuthority>, u64, Instant, Option<Instant>), WyrdError> {
        self.fill(tenant, predated, || async {
            let mut conn = postgres
                .tenant_conn(tenant)
                .await
                .map_err(|_| WyrdError::authorization_unavailable("reload_failed"))?;
            let snapshot = TenantAuthority::load(&mut conn).await;
            drop(conn.commit().await);
            snapshot.map(TenantAuthority::fenced).map_err(|error| {
                tracing::warn!(%tenant, %error, "authority reload failed");
                WyrdError::authorization_unavailable("reload_failed")
            })
        })
        .await
    }

    /// [`Self::reload`] over `read`, the one authority-state read a load
    /// issues.
    ///
    /// # Errors
    ///
    /// The error of the shared `read`.
    async fn fill<F>(
        &self,
        tenant: DataTenantId,
        predated: Option<(Instant, &VerifiedToken)>,
        read: impl Fn() -> F,
    ) -> Result<(Arc<TenantAuthority>, u64, Instant, Option<Instant>), WyrdError>
    where
        F: Future<Output = Result<TenantAuthority, WyrdError>>,
    {
        let satisfied = |snapshot: &TenantAuthority, started: Option<Instant>| match predated {
            None => true,
            Some((arrived, verified)) => {
                started.is_some_and(|started| started >= arrived) || !snapshot.predates(verified)
            }
        };
        loop {
            // Boxed: only a fill allocates, and the read is too large a
            // future to hold inline in every authorizing caller.
            let filled = Box::pin(self.loads.share(tenant, async {
                if let Some(snapshot) = self.cached(tenant)
                    && satisfied(&snapshot, None)
                {
                    return Ok(Some((snapshot, None)));
                }
                let generation = self.generation();
                let started = Instant::now();
                self.reads.fetch_add(1, Ordering::Relaxed);
                let loaded = read().await?;
                Ok(self
                    .install(tenant, generation, loaded)
                    .map(|snapshot| (snapshot, Some(started))))
            }))
            .await;
            if let Some((snapshot, started)) = filled?
                && let Some((current, epoch, confirmed_at)) = self.cached_with_epoch(tenant)
                && Arc::ptr_eq(&current, &snapshot)
                && satisfied(&snapshot, started)
            {
                return Ok((current, epoch, confirmed_at, started));
            }
        }
    }

    /// Authorizes a verified token against the tenant's current authority.
    ///
    /// A token issued no earlier than the snapshot's load second may name an
    /// account, actor or key committed after the load, before this process
    /// has applied its notification; such a miss reloads once, the
    /// sanctioned cache-miss statement, sharing a reload begun after this
    /// request arrived. The reloaded snapshot then answers for that token, so
    /// its later requests in the same second stay in memory. An older token
    /// refused by the snapshot is refused without a reload, so a removed
    /// account's tokens never cost a statement per request.
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthorizationUnavailable`] when no usable snapshot can be
    /// acquired, and [`WyrdError::PermissionUnauthenticated`] when the
    /// caller, an actor or its credential is no longer live.
    pub async fn authorize(
        &self,
        postgres: &WyrdPostgres,
        verified: &VerifiedToken,
    ) -> Result<Principal, WyrdError> {
        let arrived = Instant::now();
        let tenant = verified.principal.tenant_id;
        let mut snapshot = self.acquire(postgres, tenant).await?;
        if snapshot.predates(verified) {
            let (reloaded, _, _, started) = self
                .reload(postgres, tenant, Some((arrived, verified)))
                .await?;
            if started.is_some_and(|started| started >= arrived) {
                reloaded.settle(verified);
            }
            snapshot = reloaded;
        }
        snapshot
            .authorize(verified)
            .ok_or_else(|| WyrdError::PermissionUnauthenticated {
                message: "the token's account or credential is no longer active".to_owned(),
                details: serde_json::json!({ "reason": "inactive" }),
            })
    }

    /// The route key bound to `tenant` in memory, if this process resolved
    /// it.
    #[must_use]
    pub fn bound_route(&self, tenant: DataTenantId) -> Option<TenantSlug> {
        self.entries().tenants.get(&tenant)?.route.clone()
    }

    /// The route key of `tenant`, a verified tenant id: memory once bound,
    /// otherwise one directory read through [`Self::resolve_route`].
    ///
    /// The first call for a tenant reads the directory once, shared with
    /// concurrent callers; every later call costs no statement. Authority
    /// loads never bind it, so only a caller that needs the key waits for it.
    /// The key selects nothing: a caller compares it with the route a request
    /// names and refuses a mismatch.
    ///
    /// # Errors
    /// The errors of [`Self::resolve_route`].
    pub async fn route(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
    ) -> Result<TenantSlug, WyrdError> {
        match self.bound_route(tenant) {
            Some(route) => Ok(route),
            None => self.resolve_route(postgres, tenant).await,
        }
    }

    /// Resolve `tenant`'s route key through [`Self::route`] and require it to
    /// match `selected`.
    ///
    /// A warm cache hit reads nothing; a cold cache reads the tenant directory
    /// once, shared with concurrent callers. The presented key selects nothing:
    /// a missing or mismatched key fails closed with the canonical `404`
    /// `tenant_mismatch` refusal so callers cannot probe other tenants.
    ///
    /// # Errors
    /// Returns [`WyrdError::NotFound`] with `reason: "tenant_mismatch"` when
    /// `selected` is `None` or differs from the verified tenant's route key, or
    /// the errors of [`Self::route`] when the tenant is inactive or the
    /// directory read fails.
    pub async fn require_route(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
        selected: Option<&str>,
    ) -> Result<(), WyrdError> {
        let route = self.route(postgres, tenant).await?;
        if selected == Some(route.as_str()) {
            Ok(())
        } else {
            Err(WyrdError::NotFound {
                message: "Wyrd route not found".to_owned(),
                details: serde_json::json!({ "reason": "tenant_mismatch" }),
            })
        }
    }

    /// Reads `tenant`'s route key from the tenant directory through the
    /// operator pool, never a tenant connection, and binds it.
    ///
    /// One indexed statement on the directory's tenant id; concurrent reads
    /// of the same tenant share it. A failed read binds nothing, so the next
    /// call reads again.
    ///
    /// # Errors
    /// [`WyrdError::PermissionUnauthenticated`] when the tenant is not in the
    /// live directory, and [`WyrdError::AuthorizationUnavailable`] when the
    /// read fails.
    pub async fn resolve_route(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
    ) -> Result<TenantSlug, WyrdError> {
        Box::pin(self.route_loads.share(tenant, async {
            let (route, _) = postgres
                .tenant_directory_entry(tenant)
                .await
                .map_err(|error| {
                    tracing::warn!(%tenant, %error, "tenant directory read failed");
                    WyrdError::authorization_unavailable("route_unavailable")
                })?
                .ok_or_else(|| WyrdError::PermissionUnauthenticated {
                    message: "the token's workspace is no longer active".to_owned(),
                    details: serde_json::json!({ "reason": "tenant_inactive" }),
                })?;
            self.entries()
                .tenants
                .entry(tenant)
                .or_insert_with(|| Entry::observed(0))
                .route = Some(route.clone());
            Ok(route)
        }))
        .await
    }

    /// Installs a snapshot loaded under `generation`, confirmed now, unless
    /// a newer one is already cached; returns the snapshot now serving.
    ///
    /// Returns `None` when the load is older than a revision this process
    /// has observed, cold tenant included, or an unknown invalidation
    /// arrived after `generation` was taken: a load that started before a
    /// change can never make the obsolete state usable.
    pub fn install(
        &self,
        tenant: DataTenantId,
        generation: u64,
        loaded: TenantAuthority,
    ) -> Option<Arc<TenantAuthority>> {
        self.compiles.fetch_add(1, Ordering::Relaxed);
        let mut entries = self.entries();
        let current = entries.generation;
        let entry = entries
            .tenants
            .entry(tenant)
            .or_insert_with(|| Entry::observed(loaded.revision));
        entry.observed = entry.observed.max(loaded.revision);
        let replaces = entry.snapshot.as_ref().is_none_or(|snapshot| {
            entry.generation != current || snapshot.revision <= loaded.revision
        });
        if generation == current && replaces {
            entry.snapshot = Some(Arc::new(loaded));
            entry.confirmed_at = Instant::now();
            entry.generation = current;
            self.mutation_epoch.fetch_add(1, Ordering::Release);
        }
        entry.usable(current).map(Arc::clone)
    }

    /// Records that the tenant's committed revision is at least `revision`,
    /// so no older snapshot serves, including one whose first load is in
    /// flight, until a load reaches it.
    ///
    /// An access write calls this with the revision it advanced, after its
    /// commit, so this process's next request reloads rather than serving
    /// the pre-write snapshot until its own notification is heard. Other
    /// processes still learn the revision from that notification.
    pub fn observe(&self, tenant: DataTenantId, revision: i64) {
        let mut entries = self.entries();
        let entry = entries
            .tenants
            .entry(tenant)
            .or_insert_with(|| Entry::observed(revision));
        entry.observed = entry.observed.max(revision);
        self.mutation_epoch.fetch_add(1, Ordering::Release);
    }

    /// Applies a committed-revision notification `<tenant>:<revision>`: a
    /// newer revision stops the cached snapshot from serving until reloaded.
    /// A malformed one names no revision, so it advances the generation and
    /// no snapshot serves until a read begun after it confirms that tenant;
    /// observed revisions still fence older loads.
    ///
    /// Returns the tenant a well-formed notification names, `None` for a
    /// malformed one.
    pub fn notify(&self, payload: &str) -> Option<DataTenantId> {
        let parsed = payload.split_once(':').and_then(|(tenant, revision)| {
            Some((
                DataTenantId::new(tenant.parse().ok()?).ok()?,
                revision.parse::<i64>().ok()?,
            ))
        });
        if let Some((tenant, revision)) = parsed {
            self.observe(tenant, revision);
            Some(tenant)
        } else {
            tracing::warn!(payload, "malformed authorization notification");
            self.entries().generation += 1;
            self.mutation_epoch.fetch_add(1, Ordering::Release);
            None
        }
    }

    /// The unrestricted graph of `tenant`'s workload root `root`, `None` when
    /// it is not a usable root: memory while this process hears every Card
    /// change, otherwise one resolution through `postgres` that concurrent
    /// misses of the same root share and that fills the cache.
    ///
    /// The graph is tenant metadata resolved with no principal restriction;
    /// each request applies its own family restriction, signed ceiling and
    /// delegation to it. A Card change of the tenant drops its graphs, since
    /// a descendant may belong to many roots. A resolution begun before such
    /// a change is never kept or returned: its waiters join the successor
    /// resolution under the new fence, bounded by the caller's deadline.
    /// A resolution rechecks memory first and keeps its graph before its
    /// flight ends, so a miss that joins late finds the kept graph.
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthVerifyUnavailable`] when storage is unavailable, and
    /// every traversal error of [`crate::card_scope::resolve_workload_scope`]
    /// other than the root refusal, shared only with the requests waiting on
    /// that resolution.
    pub async fn root_scope(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
        root: &CardUid,
    ) -> RootGraph {
        self.root_graph(tenant, root, || Self::resolve_root(postgres, tenant, root))
            .await
    }

    /// Reads `tenant`'s `root` graph from `postgres`, `None` when it is not
    /// a usable root.
    ///
    /// # Errors
    /// The errors of [`Self::root_scope`].
    async fn resolve_root(
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
        root: &CardUid,
    ) -> RootGraph {
        let mut conn = postgres
            .tenant_conn(tenant)
            .await
            .map_err(crate::error::store_error)?;
        let graph = match crate::card_scope::resolve_workload_scope(&mut conn, root, None).await {
            Ok(graph) => Some(Arc::new(graph)),
            Err(WyrdError::WorkloadUidRefused { .. }) => None,
            Err(error) => return Err(error),
        };
        drop(conn.commit().await);
        Ok(graph)
    }

    /// `tenant`'s cached `root` graph, else the one `resolve` reads, shared
    /// by concurrent misses of the same root and fence and kept unless a
    /// Card change fenced it; see [`Self::root_scope`].
    ///
    /// # Errors
    /// Returns the error of `resolve`, shared only with the requests
    /// waiting on it.
    async fn root_graph<F>(
        &self,
        tenant: DataTenantId,
        root: &CardUid,
        resolve: impl Fn() -> F,
    ) -> RootGraph
    where
        F: Future<Output = RootGraph>,
    {
        loop {
            let fence = match self.roots().lookup(tenant, root) {
                Ok(graph) => return Ok(graph),
                Err(fence) => fence,
            };
            // Boxed: only a miss allocates, and the traversal is too large a
            // future to hold inline in every caller.
            let (graph, current) =
                Box::pin(self.root_loads.share((tenant, root.clone(), fence), async {
                    if let Ok(graph) = self.roots().lookup(tenant, root) {
                        return Ok((graph, true));
                    }
                    self.root_reads.fetch_add(1, Ordering::Relaxed);
                    let graph = resolve().await?;
                    let mut roots = self.roots();
                    let current = roots.keep(tenant, root, graph.as_ref(), fence) || !roots.live;
                    Ok((graph, current))
                }))
                .await?;
            if current {
                return Ok(graph);
            }
        }
    }

    /// Locks the root graphs; a poisoned lock is recovered, because every
    /// holder leaves them consistent before anything under it could panic.
    fn roots(&self) -> MutexGuard<'_, Roots> {
        self.roots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many root graph resolutions this cache has run, so tests can
    /// prove warm requests and concurrent misses resolve once.
    pub fn root_reads(&self) -> u64 {
        self.root_reads.load(Ordering::Relaxed)
    }

    /// Applies a Card notification `<tenant>|<card uid>`, or `<tenant>`, by
    /// dropping that tenant's root graphs, or every tenant's for a payload
    /// naming none, and fencing resolutions in flight for them.
    pub fn cards_changed(&self, payload: &str) {
        let tenant = payload
            .split('|')
            .next()
            .and_then(|tenant| Uuid::parse_str(tenant).ok())
            .and_then(|tenant| DataTenantId::new(tenant).ok());
        let mut roots = self.roots();
        roots.epoch += 1;
        let epoch = roots.epoch;
        if let Some(tenant) = tenant {
            let graphs = roots.tenant(tenant);
            graphs.fence = epoch;
            graphs.graphs.clear();
        } else {
            roots.floor = epoch;
            roots.tenants.clear();
        }
    }

    /// Forgets every root graph and records whether this process now hears
    /// every Card change.
    pub fn cards_listening(&self, live: bool) {
        let mut roots = self.roots();
        roots.epoch += 1;
        roots.floor = roots.epoch;
        roots.tenants.clear();
        roots.live = live;
    }

    /// Confirms every cached tenant against its committed revision: an
    /// unchanged revision renews freshness without recompiling, a changed one
    /// stops the old snapshot serving at once and reloads. A read begun
    /// before an unknown invalidation confirms nothing. A failed read leaves
    /// the entry to age toward [`FRESHNESS_BOUND`]; a failed reload after a
    /// changed revision leaves it unusable.
    pub async fn confirm(&self, postgres: &WyrdPostgres) {
        let tenants: Vec<(DataTenantId, i64)> = self
            .entries()
            .tenants
            .iter()
            .filter_map(|(tenant, entry)| Some((*tenant, entry.snapshot.as_ref()?.revision)))
            .collect();
        for (tenant, cached) in tenants {
            let generation = self.generation();
            let Ok(mut conn) = postgres.tenant_conn(tenant).await else {
                continue;
            };
            let committed = current_authorization_revision(&mut conn).await;
            match committed {
                Ok(revision) if revision == cached => {
                    drop(conn.commit().await);
                    let mut entries = self.entries();
                    let current = entries.generation;
                    if let Some(entry) = entries.tenants.get_mut(&tenant)
                        && generation == current
                        && entry
                            .snapshot
                            .as_ref()
                            .is_some_and(|snapshot| snapshot.revision == revision)
                    {
                        entry.confirmed_at = Instant::now();
                        entry.generation = current;
                    }
                }
                Ok(revision) => {
                    drop(conn.commit().await);
                    self.observe(tenant, revision);
                    if let Err(error) = self.reload(postgres, tenant, None).await {
                        tracing::warn!(%tenant, %error, "authority reload failed");
                    }
                }
                Err(error) => {
                    tracing::warn!(%tenant, %error, "authority confirmation failed");
                }
            }
        }
    }

    /// Ages a tenant's confirmation by `age`, so a test can observe the
    /// freshness bound without waiting it out.
    #[cfg(test)]
    fn age(&self, tenant: DataTenantId, age: Duration) {
        if let Some(entry) = self.entries().tenants.get_mut(&tenant) {
            entry.confirmed_at -= age;
            self.mutation_epoch.fetch_add(1, Ordering::Release);
        }
    }
}

/// The authority an open stream was admitted under, revalidated before each
/// later output.
///
/// Reacquiring through [`AuthorityCache::acquire`] answers from memory while
/// the snapshot is warm; a known newer revision or expired freshness costs
/// the sanctioned reload, and holding the admitted snapshot never extends its
/// freshness. The stream stops when authority is unavailable or the caller's
/// authority changed.
pub struct StreamAuthority {
    cache: Arc<AuthorityCache>,
    postgres: WyrdPostgres,
    principal: Principal,
    chain: Vec<DelegationStep>,
    admitted: Arc<TenantAuthority>,
    admitted_epoch: u64,
    confirmed_at: Instant,
}

impl StreamAuthority {
    /// Binds a stream to `principal`'s current authority, as the request
    /// that opened it was authorized.
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthorizationUnavailable`] when no usable snapshot can be
    /// acquired, and [`WyrdError::PermissionUnauthenticated`] when the
    /// caller is not a live account holding the snapshot's grants.
    pub async fn admit(
        cache: Arc<AuthorityCache>,
        postgres: WyrdPostgres,
        principal: Principal,
        chain: Vec<DelegationStep>,
    ) -> Result<Self, WyrdError> {
        let (admitted, admitted_epoch, confirmed_at) =
            cache.verify_current(&postgres, &principal, &chain).await?;
        Ok(Self::from_admitted(
            cache,
            postgres,
            principal,
            chain,
            admitted,
            admitted_epoch,
            confirmed_at,
        ))
    }

    /// Constructs a [`StreamAuthority`] from a snapshot and cache epoch
    /// already verified by [`AuthorityCache::verify_current`], avoiding a
    /// duplicate cache lookup and grant comparison.
    #[must_use]
    pub fn from_admitted(
        cache: Arc<AuthorityCache>,
        postgres: WyrdPostgres,
        principal: Principal,
        chain: Vec<DelegationStep>,
        admitted: Arc<TenantAuthority>,
        admitted_epoch: u64,
        confirmed_at: Instant,
    ) -> Self {
        Self {
            cache,
            postgres,
            principal,
            chain,
            admitted,
            admitted_epoch,
            confirmed_at,
        }
    }

    /// Lock-free O(1) check proving that the admitted snapshot is still the
    /// exact active pointer and within [`FRESHNESS_BOUND`] without acquiring
    /// the [`AuthorityCache`] mutex.
    #[inline]
    #[must_use]
    pub fn revalidate_fast(&self) -> bool {
        self.admitted_epoch != 0
            && self.cache.mutation_epoch.load(Ordering::Acquire) == self.admitted_epoch
            && self.confirmed_at.elapsed() <= FRESHNESS_BOUND
    }

    /// Confirms the stream may release its next output.
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthorizationUnavailable`] when no usable snapshot can be
    /// acquired, and [`WyrdError::PermissionUnauthenticated`] when the
    /// caller's authority changed since admission.
    pub async fn revalidate(&mut self) -> Result<(), WyrdError> {
        if self.revalidate_fast() {
            return Ok(());
        }
        let (current, epoch, confirmed_at) = self
            .cache
            .acquire_with_epoch(&self.postgres, self.principal.tenant_id)
            .await?;
        if Arc::ptr_eq(&current, &self.admitted) {
            self.admitted_epoch = epoch;
            self.confirmed_at = confirmed_at;
            return Ok(());
        }
        if !current.unchanged_for(&self.admitted, &self.principal, &self.chain) {
            return Err(authority_changed());
        }
        self.admitted = current;
        self.admitted_epoch = epoch;
        self.confirmed_at = confirmed_at;
        Ok(())
    }
}

/// The refusal for a stream whose caller's authority changed.
fn authority_changed() -> WyrdError {
    WyrdError::PermissionUnauthenticated {
        message: "the caller's authority changed while the stream was open".to_owned(),
        details: serde_json::json!({ "reason": "authority_changed" }),
    }
}

#[cfg(test)]
mod pg_tests {
    use std::time::Duration;

    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::error::WyrdError;

    use super::{AuthorityCache, FRESHNESS_BOUND, TenantAuthority};

    /// With PostgreSQL unreachable, a confirmed snapshot keeps serving until
    /// the freshness bound and is then refused as unavailable authority, as
    /// is a tenant this process never loaded; neither reads as a missing
    /// permission.
    ///
    /// # Panics
    /// Panics when the fixture fails, the snapshot stops serving inside the
    /// bound, or a refusal is anything but `AuthorizationUnavailable`.
    #[tokio::test]
    async fn an_outage_serves_only_within_the_bound_then_refuses_as_unavailable() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let other = fixture
            .seed_additional_tenant("authority-outage-other")
            .await
            .expect("tenant seeds");
        let (postgres, _vala) = fixture.fresh_runtime_handles().await.expect("handles");
        let cache = AuthorityCache::default();
        cache.acquire(&postgres, tenant).await.expect("first load");

        postgres.app_pool().close().await;
        cache.age(
            tenant,
            FRESHNESS_BOUND.saturating_sub(Duration::from_secs(1)),
        );
        cache
            .acquire(&postgres, tenant)
            .await
            .expect("inside the bound the confirmed snapshot serves");

        cache.age(tenant, Duration::from_secs(2));
        for (tenant, case) in [(tenant, "expired"), (other, "cold")] {
            let refused = cache.acquire(&postgres, tenant).await.expect_err(case);
            assert!(
                matches!(refused, WyrdError::AuthorizationUnavailable { .. }),
                "{case}: {refused:?}"
            );
        }
    }
    /// A token whose reload already settled what it names keeps answering
    /// from memory in its issuance second, so a later PostgreSQL outage does
    /// not refuse it as unavailable and no request recompiles authority.
    ///
    /// # Panics
    /// Panics when the fixture fails, a settled request reloads, or it is
    /// refused as unavailable.
    #[tokio::test]
    async fn a_settled_token_needs_no_reload_during_an_outage() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (postgres, _vala) = fixture.fresh_runtime_handles().await.expect("handles");
        let cache = AuthorityCache::default();
        let token = wyrd_auth_verify::VerifiedToken {
            principal: wyrd_runtime::Principal::new(
                wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7()),
                wyrd_runtime::PrincipalKind::User,
                tenant,
                wyrd_runtime::permission::PermissionSet::new(),
            )
            .with_credential_id(Some(uuid::Uuid::now_v7())),
            permission_ceiling: None,
            delegation_chain: Vec::new(),
            exp: chrono::Utc::now(),
            iat: chrono::Utc::now(),
        };
        let first = cache
            .authorize(&postgres, &token)
            .await
            .expect_err("unknown");
        assert!(matches!(first, WyrdError::PermissionUnauthenticated { .. }));
        let compiled = cache.compiles();

        postgres.app_pool().close().await;
        for _ in 0..3 {
            let again = cache
                .authorize(&postgres, &token)
                .await
                .expect_err("unknown");
            assert!(
                matches!(again, WyrdError::PermissionUnauthenticated { .. }),
                "answered from memory: {again:?}"
            );
        }
        assert_eq!(cache.compiles(), compiled, "no request recompiled");
    }

    /// A live user bound to `card:read`, committed with its revision
    /// advanced, and a token it could present.
    async fn seed_reader(
        fixture: &PgFixture,
        tenant: wyrd_spec::DataTenantId,
    ) -> wyrd_auth_verify::VerifiedToken {
        let user = uuid::Uuid::now_v7();
        let mut conn = fixture.tenant_conn().await.expect("conn");
        wyrd_sql::queries::auth::insert_user(
            &mut conn,
            user,
            Some(&format!("{user}@test.com")),
            "oidc",
            None,
        )
        .await
        .expect("user inserts");
        wyrd_dev_fixtures::pg::bind_test_permissions(
            &mut conn,
            wyrd_sql::queries::auth::SubjectColumns {
                user_id: Some(user),
                ..Default::default()
            },
            &[wyrd_runtime::Permission::card_read()],
        )
        .await
        .expect("binds");
        conn.commit().await.expect("commits");
        wyrd_auth_verify::VerifiedToken {
            principal: wyrd_runtime::Principal::new(
                wyrd_runtime::PrincipalId::new(user),
                wyrd_runtime::PrincipalKind::User,
                tenant,
                wyrd_runtime::permission::PermissionSet::new(),
            ),
            permission_ceiling: None,
            delegation_chain: Vec::new(),
            exp: chrono::Utc::now() + chrono::Duration::hours(1),
            iat: chrono::Utc::now() - chrono::Duration::hours(1),
        }
    }

    /// Commits one more authorization revision for `tenant` and returns it.
    async fn advance(fixture: &PgFixture) -> i64 {
        let mut conn = fixture.tenant_conn().await.expect("conn");
        let revision = wyrd_sql::queries::auth::advance_authorization_revision(&mut conn)
            .await
            .expect("advances");
        conn.commit().await.expect("commits");
        revision
    }

    /// Concurrent cold authorizations of one tenant share one
    /// authority-state read, a warm one reads nothing, and a committed
    /// revision's notification makes the next request read current grants.
    ///
    /// # Panics
    /// Panics when the fixture fails, concurrent misses read more than once,
    /// a warm request reads, or the next request after a change is stale.
    #[tokio::test]
    async fn gateway_cache_authority_single_flight() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let token = seed_reader(&fixture, tenant).await;
        let (postgres, _vala) = fixture.fresh_runtime_handles().await.expect("handles");
        let cache = AuthorityCache::default();

        let cold = (0..8).map(|_| cache.authorize(&postgres, &token));
        for authorized in futures_util::future::join_all(cold).await {
            authorized.expect("authorized");
        }
        assert_eq!(cache.reads(), 1, "eight cold requests shared one read");
        cache.authorize(&postgres, &token).await.expect("warm");
        assert_eq!(cache.reads(), 1, "a warm request reads nothing");

        let revision = advance(&fixture).await;
        cache.notify(&format!("{tenant}:{revision}"));
        let current = cache.acquire(&postgres, tenant).await.expect("current");
        assert_eq!(current.revision(), revision);
        assert_eq!(cache.reads(), 2, "the change caused one successor read");
    }

    /// A load overtaken by a committed revision's notification is never
    /// served: its request joins a current reload and is authorized from
    /// current grants rather than refused as superseded.
    ///
    /// # Panics
    /// Panics when the fixture fails, the superseded load is served, or the
    /// request is refused.
    #[tokio::test]
    async fn gateway_cache_authority_superseded() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let token = seed_reader(&fixture, tenant).await;
        let (postgres, _vala) = fixture.fresh_runtime_handles().await.expect("handles");
        let cache = AuthorityCache::default();
        let (read, held) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());
        let first = std::sync::atomic::AtomicBool::new(true);
        let load = || async {
            let mut conn = postgres.tenant_conn(tenant).await.expect("conn");
            let loaded = TenantAuthority::load(&mut conn).await.expect("loads");
            conn.commit().await.expect("commits");
            if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                read.notify_one();
                held.notified().await;
            }
            Ok(loaded)
        };
        let change = async {
            read.notified().await;
            let revision = advance(&fixture).await;
            cache.notify(&format!("{tenant}:{revision}"));
            held.notify_one();
            revision
        };
        let (filled, revision) = tokio::join!(cache.fill(tenant, None, load), change);
        let (snapshot, epoch, _confirmed_at, _) = filled.expect("no supersession refusal");
        assert_ne!(
            epoch, 0,
            "installed successor carries a real mutation epoch"
        );
        assert_eq!(snapshot.revision(), revision, "the successor is current");
        assert_eq!(cache.reads(), 2, "one successor read");
        assert!(
            snapshot.authorize(&token).is_some(),
            "current grants authorize"
        );
    }

    /// Seeds Service `name` whose components name `components`, returning
    /// its registry UID.
    async fn seed_service(
        conn: &mut wyrd_sql::TenantConn<'_>,
        name: &str,
        components: &[&str],
    ) -> wyrd_spec::ids::CardUid {
        let card = wyrd_spec::reference::CardRef {
            kind: wyrd_spec::envelope::CardKind::Service,
            name: wyrd_spec::ids::CardName::new(name).expect("valid name"),
            version: wyrd_semver::VersionBlock::parse("1.0.0").expect("valid version"),
            uid: None,
        };
        let components: Vec<serde_json::Value> = components
            .iter()
            .map(|component| {
                serde_json::json!({
                    "alias": component,
                    "ref": {"kind": "Service", "name": component, "version": "1.0.0"},
                })
            })
            .collect();
        let spec = wyrd_spec::envelope::Spec::from_kind_and_value(
            &wyrd_spec::envelope::CardKind::Service,
            serde_json::json!({ "components": components }),
        )
        .expect("service spec decodes");
        wyrd_dev_fixtures::cards::seed_card_with_spec(conn, &card, &spec, uuid::Uuid::now_v7())
            .await;
        wyrd_sql::queries::cards::get_card_by_ref(
            conn,
            card.kind.clone(),
            &card.name,
            &card.version,
        )
        .await
        .expect("seeded card loads")
        .card_uid
    }

    /// Concurrent misses of one workload root resolve its graph once, a warm
    /// resolution reads nothing, a genuine absence resolves to none, and a
    /// committed insert of a Card delivered while a cold resolution of its
    /// absence is held supersedes that resolution: the original request
    /// joins the successor and resolves the new root without retrying.
    ///
    /// # Panics
    /// Panics when the fixture fails, concurrent misses read more than once,
    /// a warm resolution reads, or the insert does not reach the next one.
    #[tokio::test]
    async fn gateway_cache_root_notifications() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let mut conn = fixture.tenant_conn().await.expect("conn");
        let root = seed_service(&mut conn, "root-a", &["leaf-b"]).await;
        let leaf = seed_service(&mut conn, "leaf-b", &[]).await;
        conn.commit().await.expect("seeds commit");
        let (postgres, _vala) = fixture.fresh_runtime_handles().await.expect("handles");
        let cache = AuthorityCache::default();
        let (live, heard) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());
        let listening = tokio_util::sync::CancellationToken::new();
        let listener = postgres.listener("wyrd_verification_target");
        let watch = listener.watch(
            listening.clone(),
            |up| {
                cache.cards_listening(up);
                if up {
                    live.notify_one();
                }
            },
            |payload| {
                cache.cards_changed(payload);
                heard.notify_waiters();
            },
        );
        let run = async {
            live.notified().await;
            let cold = (0..6).map(|_| cache.root_scope(&postgres, tenant, &root));
            for graph in futures_util::future::join_all(cold).await {
                let graph = graph.expect("resolves").expect("a root");
                assert_eq!(graph.len(), 2, "the root and its leaf");
            }
            assert_eq!(cache.root_reads(), 1, "concurrent misses resolved once");
            cache
                .root_scope(&postgres, tenant, &root)
                .await
                .expect("warm");
            assert_eq!(cache.root_reads(), 1, "a warm resolution reads nothing");

            let gone = wyrd_spec::ids::CardUid::from_uuid(uuid::Uuid::now_v7()).expect("v7");
            let absent = cache.root_scope(&postgres, tenant, &gone).await;
            assert!(absent.expect("resolves").is_none(), "an unknown root");

            let late = wyrd_spec::ids::CardUid::from_uuid(uuid::Uuid::now_v7()).expect("v7");
            let (read, held) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());
            let first = std::sync::atomic::AtomicBool::new(true);
            let resolve = || async {
                let graph = AuthorityCache::resolve_root(&postgres, tenant, &late).await;
                if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    read.notify_one();
                    held.notified().await;
                }
                graph
            };
            let insert = async {
                read.notified().await;
                let delivered = heard.notified();
                let mut conn = fixture.tenant_conn().await.expect("conn");
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, \
                     spec_hash, artifact_hash, labels, annotations, status, sub_principal_id, act_principal_id) \
                     SELECT '{late}', data_tenant_id, kind, 'late-root', version, '{{}}'::jsonb, spec_hash, \
                     NULL, labels, annotations, 'active', sub_principal_id, act_principal_id \
                     FROM wyrd.cards WHERE card_uid = '{leaf}'"
                )))
                .execute(&mut **conn.transaction())
                .await
                .expect("insert applies");
                conn.commit().await.expect("insert commits");
                delivered.await;
                held.notify_one();
            };
            let reads = cache.root_reads();
            let (filled, ()) = tokio::join!(cache.root_graph(tenant, &late, resolve), insert);
            assert!(
                filled
                    .expect("resolves")
                    .is_some_and(|graph| graph.len() == 1),
                "the held absence is superseded by the committed insert"
            );
            assert_eq!(cache.root_reads() - reads, 2, "one obsolete, one successor");
        };
        tokio::select! {
            () = watch => panic!("the listener stopped"),
            () = run => {}
        }
        listening.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use sqlx::types::Json;
    use uuid::Uuid;
    use wyrd_spec::DataTenantId;
    use wyrd_sql::queries::auth::{AuthorityBinding, AuthorityState};

    use super::{AuthorityCache, AuthorityError, FRESHNESS_BOUND, TenantAuthority};

    fn state(revision: i64, user: Uuid) -> AuthorityState {
        AuthorityState {
            admitted: true,
            revision,
            bindings: Json(vec![AuthorityBinding {
                role: "viewer".to_owned(),
                operations: json!([{"resource": "cards", "action": "read"}]),
                scope: json!({"card": {"family": {"kind": "Repository", "name": "payments"}}}),
                user_id: Some(user),
                service_account_id: None,
                group_id: None,
            }]),
            memberships: Json(Vec::new()),
            users: Json(vec![user]),
            service_accounts: Json(Vec::new()),
            api_keys: Json(Vec::new()),
        }
    }

    /// Proves a snapshot stops serving on a known newer revision and after
    /// the freshness bound, and serves again only when reinstalled.
    ///
    /// # Panics
    /// Panics when stale or invalidated state keeps serving.
    #[test]
    fn snapshots_serve_only_while_fresh_and_current() {
        let tenant = DataTenantId::new_v7();
        let user = Uuid::now_v7();
        let cache = AuthorityCache::default();
        assert!(cache.cached(tenant).is_none(), "cold state is unavailable");

        cache.install(
            tenant,
            cache.generation(),
            TenantAuthority::compile(state(3, user)).expect("compiles"),
        );
        assert!(cache.cached(tenant).is_some());
        assert_eq!(cache.compiles(), 1);

        cache.notify(&format!("{tenant}:3"));
        assert!(
            cache.cached(tenant).is_some(),
            "an equal revision changes nothing"
        );
        cache.notify(&format!("{tenant}:4"));
        assert!(
            cache.cached(tenant).is_none(),
            "a known newer revision refuses"
        );

        cache.install(
            tenant,
            cache.generation(),
            TenantAuthority::compile(state(4, user)).expect("compiles"),
        );
        assert!(cache.cached(tenant).is_some());
        cache.age(tenant, FRESHNESS_BOUND + Duration::from_secs(1));
        assert!(cache.cached(tenant).is_none(), "expired freshness refuses");
    }

    /// While confirmation is interrupted, a snapshot serves only until the
    /// freshness bound since its last confirmation: serving requests never
    /// extends it, and only an installed reload confirms it again.
    ///
    /// # Panics
    /// Panics when a request extends the bound or a reload does not renew it.
    #[test]
    fn requests_never_extend_an_unconfirmed_snapshot() {
        let (tenant, user) = (DataTenantId::new_v7(), Uuid::now_v7());
        let cache = AuthorityCache::default();
        cache.install(
            tenant,
            cache.generation(),
            TenantAuthority::compile(state(1, user)).expect("compiles"),
        );
        cache.age(
            tenant,
            FRESHNESS_BOUND.saturating_sub(Duration::from_secs(1)),
        );
        for _ in 0..3 {
            assert!(cache.cached(tenant).is_some(), "inside the bound it serves");
        }
        cache.age(tenant, Duration::from_secs(2));
        assert!(
            cache.cached(tenant).is_none(),
            "serving requests did not renew the confirmation"
        );
        cache.install(
            tenant,
            cache.generation(),
            TenantAuthority::compile(state(1, user)).expect("compiles"),
        );
        assert!(cache.cached(tenant).is_some(), "a reload confirms it again");
    }

    /// A token naming a credential the snapshot does not hold predates it
    /// only when issued no earlier than its load, so the cache reloads once
    /// for a key committed after the load; an older token's unknown
    /// credential, such as a consumed refresh row, is not a key and is
    /// authorized with no key ceiling.
    ///
    /// # Panics
    /// Panics when a new unknown credential does not predate the snapshot, or
    /// an older one predates it or is refused.
    #[test]
    fn an_unknown_credential_reloads_only_for_a_newer_token() {
        let (tenant, user) = (DataTenantId::new_v7(), Uuid::now_v7());
        let authority = TenantAuthority::compile(state(1, user)).expect("compiles");
        let token = |credential: Option<Uuid>, iat| wyrd_auth_verify::VerifiedToken {
            principal: wyrd_runtime::Principal::new(
                wyrd_runtime::PrincipalId::new(user),
                wyrd_runtime::PrincipalKind::User,
                tenant,
                wyrd_runtime::permission::PermissionSet::new(),
            )
            .with_credential_id(credential),
            permission_ceiling: None,
            delegation_chain: Vec::new(),
            exp: chrono::Utc::now(),
            iat,
        };
        let earlier = authority.loaded_at - chrono::Duration::seconds(5);
        let unknown = Some(Uuid::now_v7());
        assert!(!authority.predates(&token(None, chrono::Utc::now())));
        assert!(authority.predates(&token(unknown, chrono::Utc::now())));
        assert!(!authority.predates(&token(unknown, earlier)));
        assert!(authority.authorize(&token(unknown, earlier)).is_some());
    }

    /// A load that read revision N before this process observed N+1, by
    /// notification or by confirmation, can never make N usable again: it
    /// installs as unusable until a load reaches N+1. A malformed
    /// notification stops every snapshot serving without losing that fence.
    ///
    /// # Panics
    /// Panics when an older load serves after a newer revision was observed.
    #[test]
    fn an_older_load_never_serves_after_a_newer_revision_is_observed() {
        let (tenant, user) = (DataTenantId::new_v7(), Uuid::now_v7());
        let cache = AuthorityCache::default();
        let load = |revision| TenantAuthority::compile(state(revision, user)).expect("compiles");
        assert!(cache.install(tenant, cache.generation(), load(3)).is_some());

        cache.notify(&format!("{tenant}:4"));
        assert!(
            cache.install(tenant, cache.generation(), load(3)).is_none(),
            "an in-flight load of 3 does not serve once 4 is observed"
        );
        assert!(cache.cached(tenant).is_none());

        // Confirmation read 5 and then failed to load it.
        cache.observe(tenant, 5);
        assert!(cache.install(tenant, cache.generation(), load(4)).is_none());
        assert!(cache.cached(tenant).is_none(), "no obsolete grants serve");

        assert!(cache.install(tenant, cache.generation(), load(5)).is_some());
        assert_eq!(cache.cached(tenant).map(|s| s.revision()), Some(5));
        assert!(
            cache
                .install(tenant, cache.generation(), load(4))
                .is_some_and(|s| s.revision() == 5),
            "a late older load leaves the current snapshot serving"
        );

        cache.notify(&format!("{tenant}:6"));
        cache.notify("malformed");
        assert!(cache.cached(tenant).is_none(), "malformed: nothing serves");
        assert!(
            cache.install(tenant, cache.generation(), load(5)).is_none(),
            "a malformed notification keeps the observed fence"
        );
        assert!(cache.install(tenant, cache.generation(), load(6)).is_some());
    }

    /// A replica's first load of a tenant reads revision N; N+1 is observed
    /// before that load installs. The N snapshot refuses, and a load that
    /// reached N+1 serves.
    ///
    /// # Panics
    /// Panics when the first load serves after a newer revision was observed.
    #[test]
    fn a_first_load_never_serves_after_a_newer_revision_is_observed() {
        let (tenant, user) = (DataTenantId::new_v7(), Uuid::now_v7());
        let cache = AuthorityCache::default();
        let load = |revision| TenantAuthority::compile(state(revision, user)).expect("compiles");

        let pending = cache.generation();
        cache.notify(&format!("{tenant}:4"));
        assert!(
            cache.install(tenant, pending, load(3)).is_none(),
            "the cold load of 3 does not serve once 4 is observed"
        );
        assert!(cache.cached(tenant).is_none());
        assert_eq!(
            cache
                .install(tenant, cache.generation(), load(4))
                .map(|s| s.revision()),
            Some(4)
        );
    }

    /// A malformed notification arriving while a load is in flight stops
    /// that load's snapshot from serving, cold or warm, with no numeric fence
    /// to mask it; a load begun after the invalidation serves.
    ///
    /// # Panics
    /// Panics when a load begun before the invalidation serves.
    #[test]
    fn an_unknown_invalidation_refuses_a_load_begun_before_it() {
        let (cold, warm, user) = (
            DataTenantId::new_v7(),
            DataTenantId::new_v7(),
            Uuid::now_v7(),
        );
        let cache = AuthorityCache::default();
        let load = |revision| TenantAuthority::compile(state(revision, user)).expect("compiles");
        assert!(cache.install(warm, cache.generation(), load(1)).is_some());

        let pending = cache.generation();
        cache.notify("malformed");
        assert!(cache.cached(warm).is_none(), "nothing serves once unknown");
        for tenant in [cold, warm] {
            assert!(
                cache.install(tenant, pending, load(1)).is_none(),
                "a load begun before the invalidation does not serve"
            );
            assert!(cache.cached(tenant).is_none());
            assert!(
                cache.install(tenant, cache.generation(), load(1)).is_some(),
                "a load begun after it serves"
            );
        }
    }

    /// A refreshed human token names its consumed refresh row, which is
    /// never a stored key. Once a reload for it has settled that, later
    /// requests in the same issuance second answer from memory, while a
    /// different unknown credential, possibly a key committed after the
    /// load, still predates the snapshot.
    ///
    /// # Panics
    /// Panics when a settled token still predates the snapshot or an
    /// unsettled credential stops predating it.
    #[test]
    fn a_settled_token_stops_reloading_in_its_issuance_second() {
        let (tenant, user) = (DataTenantId::new_v7(), Uuid::now_v7());
        let authority = TenantAuthority::compile(state(1, user)).expect("compiles");
        let token = |credential| wyrd_auth_verify::VerifiedToken {
            principal: wyrd_runtime::Principal::new(
                wyrd_runtime::PrincipalId::new(user),
                wyrd_runtime::PrincipalKind::User,
                tenant,
                wyrd_runtime::permission::PermissionSet::new(),
            )
            .with_credential_id(Some(credential)),
            permission_ceiling: None,
            delegation_chain: Vec::new(),
            exp: chrono::Utc::now(),
            iat: authority.loaded_at,
        };
        let refreshed = token(Uuid::now_v7());
        assert!(authority.predates(&refreshed), "first sight reloads once");
        authority.settle(&refreshed);
        for _ in 0..3 {
            assert!(!authority.predates(&refreshed), "settled: no reload");
        }
        assert!(authority.authorize(&refreshed).is_some());
        assert!(
            authority.predates(&token(Uuid::now_v7())),
            "a new key still reloads before it is trusted"
        );
    }

    /// A stream's caller keeps its authority across an unrelated revision,
    /// and loses it when its grants narrow, widen, or its account goes.
    ///
    /// # Panics
    /// Panics when a change is missed or an unrelated revision stops it.
    #[test]
    fn a_stream_keeps_only_unchanged_authority() {
        let (tenant, user) = (DataTenantId::new_v7(), Uuid::now_v7());
        let admitted = TenantAuthority::compile(state(1, user)).expect("compiles");
        let principal = wyrd_runtime::Principal::new(
            wyrd_runtime::PrincipalId::new(user),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            wyrd_runtime::permission::PermissionSet::new(),
        );
        let unrelated = TenantAuthority::compile(state(2, user)).expect("compiles");
        assert!(unrelated.unchanged_for(&admitted, &principal, &[]));

        let mut widened = state(3, user);
        widened.bindings.0[0].operations = json!([
            {"resource": "cards", "action": "read"},
            {"resource": "cards", "action": "write"}
        ]);
        let widened = TenantAuthority::compile(widened).expect("compiles");
        assert!(!widened.unchanged_for(&admitted, &principal, &[]));

        let gone = TenantAuthority::compile(state(4, Uuid::now_v7())).expect("compiles");
        assert!(!gone.unchanged_for(&admitted, &principal, &[]));
    }

    /// A binding whose role operations or scope do not decode makes only its
    /// own subject corrupt, naming the role and holding no authority, while
    /// every other account in the tenant still compiles and holds its grants.
    ///
    /// # Panics
    /// Panics when a corrupt row grants anything, names another role, or
    /// fails another account.
    #[test]
    fn corrupt_bindings_name_their_role() {
        let (user, other) = (Uuid::now_v7(), Uuid::now_v7());
        for (operations, scope) in [
            (
                json!([{"resource": "cards", "action": "unknown"}]),
                json!("all"),
            ),
            (
                json!([{"resource": "cards", "action": "read"}]),
                json!({"nowhere": {}}),
            ),
        ] {
            let mut loaded = state(1, user);
            loaded.bindings.0[0].role = "bad_role".to_owned();
            loaded.bindings.0[0].operations = operations;
            loaded.bindings.0[0].scope = scope;
            loaded.bindings.0.extend(state(1, other).bindings.0);
            loaded.users.0.push(other);
            let authority = TenantAuthority::compile(loaded).expect("compiles");
            match authority.check(wyrd_runtime::PrincipalId::new(user)) {
                Err(AuthorityError::Corrupt { role }) => assert_eq!(role, "bad_role"),
                other => panic!("expected a corrupt role, got {other:?}"),
            }
            assert!(
                authority
                    .account(wyrd_runtime::PrincipalId::new(user))
                    .is_none()
            );
            authority
                .check(wyrd_runtime::PrincipalId::new(other))
                .expect("another account is not corrupt");
            assert!(
                authority
                    .account(wyrd_runtime::PrincipalId::new(other))
                    .is_some_and(|account| !account.grants.is_empty()),
                "another account keeps its grants"
            );
        }
    }

    /// Proves `verify_cached_current` accepts shared-pointer and equal-set
    /// grants, rejects revoked or modified accounts, and returns `None` when
    /// a newer revision is observed or `FRESHNESS_BOUND` elapses.
    ///
    /// # Panics
    /// Panics when any cache-verification invariant fails.
    #[test]
    fn verify_cached_current_preserves_revocation_and_freshness_bound() {
        let tenant = DataTenantId::new_v7();
        let user = Uuid::now_v7();
        let cache = AuthorityCache::default();
        let snapshot = cache
            .install(
                tenant,
                cache.generation(),
                TenantAuthority::compile(state(1, user)).expect("compiles"),
            )
            .expect("snapshot installs");
        let account = snapshot
            .account(wyrd_runtime::PrincipalId::new(user))
            .expect("user exists");

        // Shared Arc<PermissionSet> hits the O(1) pointer-equality path.
        let mut principal = wyrd_runtime::Principal::new(
            wyrd_runtime::PrincipalId::new(user),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            wyrd_runtime::PermissionSet::default(),
        );
        principal.effective_permissions =
            wyrd_runtime::EffectivePermissions::new(std::sync::Arc::clone(&account.grants));
        let (admitted, epoch, _confirmed_at) = cache
            .verify_cached_current(&principal, &[])
            .expect("live user verifies")
            .expect("warm cache hits");
        assert!(std::sync::Arc::ptr_eq(&admitted, &snapshot));
        assert_ne!(epoch, 0);

        // Cloned equal PermissionSet (distinct Arc) still succeeds.
        let cloned_principal = wyrd_runtime::Principal::new(
            wyrd_runtime::PrincipalId::new(user),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            (*account.grants).clone(),
        );
        assert!(
            cache
                .verify_cached_current(&cloned_principal, &[])
                .expect("equal grants verify")
                .is_some()
        );

        // Changed grants are refused as unauthenticated.
        let mismatched = wyrd_runtime::Principal::new(
            wyrd_runtime::PrincipalId::new(user),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            wyrd_runtime::PermissionSet::default(),
        );
        assert!(matches!(
            cache.verify_cached_current(&mismatched, &[]),
            Err(wyrd_spec::error::WyrdError::PermissionUnauthenticated { .. })
        ));

        // Revoked account is refused once the newer snapshot installs.
        cache.install(
            tenant,
            cache.generation(),
            TenantAuthority::compile(state(2, Uuid::now_v7())).expect("compiles"),
        );
        assert!(matches!(
            cache.verify_cached_current(&principal, &[]),
            Err(wyrd_spec::error::WyrdError::PermissionUnauthenticated { .. })
        ));

        // Reinstall live user, then confirm newer-revision notify and
        // FRESHNESS_BOUND expiry both force a cache miss (Ok(None)).
        let live_snapshot = cache
            .install(
                tenant,
                cache.generation(),
                TenantAuthority::compile(state(3, user)).expect("compiles"),
            )
            .expect("reinstalls");
        principal.effective_permissions =
            wyrd_runtime::EffectivePermissions::new(std::sync::Arc::clone(
                &live_snapshot
                    .account(wyrd_runtime::PrincipalId::new(user))
                    .expect("user exists")
                    .grants,
            ));
        cache.age(tenant, FRESHNESS_BOUND + Duration::from_secs(1));
        assert!(
            cache
                .verify_cached_current(&principal, &[])
                .expect("expired freshness misses cleanly")
                .is_none()
        );

        cache.install(
            tenant,
            cache.generation(),
            TenantAuthority::compile(state(4, user)).expect("compiles"),
        );
        cache.notify(&format!("{tenant}:5"));
        assert!(
            cache
                .verify_cached_current(&principal, &[])
                .expect("newer observed revision misses cleanly")
                .is_none()
        );
    }

    /// Proves `verify_cached_current` validates delegation actors and
    /// credential ceilings, and that `fill` retries instead of returning an
    /// invalidated snapshot or fabricated `epoch == 0`.
    ///
    /// # Panics
    /// Panics if actor/credential drift is admitted or a superseded snapshot is
    /// returned by `fill`.
    #[test]
    fn verify_cached_current_checks_actors_and_credentials_and_fill_refuses_stale_snapshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wyrd_auth_verify::VerifiedToken;
        use wyrd_runtime::{DelegationStep, PrincipalId, PrincipalKind, PrincipalRef};
        use wyrd_sql::queries::auth::{AuthorityApiKey, AuthorityServiceAccount};

        let tenant = DataTenantId::new_v7();
        let subject = Uuid::now_v7();
        let actor = Uuid::now_v7();
        let key_id = Uuid::now_v7();

        let make_state = |revision: i64, actor_resource: &str, key_ceiling: Option<&str>| {
            let mut st = state(revision, subject);
            st.service_accounts.0.push(AuthorityServiceAccount {
                id: actor,
                principal_kind: "service".to_owned(),
                restriction_kind: None,
                restriction_name: None,
            });
            st.bindings.0.push(AuthorityBinding {
                role: "actor".to_owned(),
                operations: json!([{"resource": actor_resource, "action": "read"}]),
                scope: serde_json::to_value(wyrd_runtime::PermissionScope::All)
                    .expect("scope serializes"),
                user_id: None,
                service_account_id: Some(actor),
                group_id: None,
            });
            st.api_keys.0.push(AuthorityApiKey {
                id: key_id,
                permission_ceiling: key_ceiling.map(|p| vec![p.to_owned()]),
            });
            st
        };

        let query_perm = wyrd_runtime::Permission::bifrost_query_read().to_string();
        let card_perm = wyrd_runtime::Permission::card_read().to_string();

        let cache = AuthorityCache::default();
        let s1 = cache
            .install(
                tenant,
                cache.generation(),
                TenantAuthority::compile(make_state(1, "bifrost_query", Some(&query_perm)))
                    .expect("compiles"),
            )
            .expect("installs s1");

        let chain = vec![DelegationStep {
            principal: PrincipalRef {
                id: PrincipalId::new(actor),
                kind: PrincipalKind::Service,
                workload_uid: None,
                credential_id: None,
            },
        }];
        let mut verified = VerifiedToken {
            principal: wyrd_runtime::Principal::new(
                PrincipalId::new(subject),
                PrincipalKind::User,
                tenant,
                wyrd_runtime::PermissionSet::default(),
            )
            .with_credential_id(Some(key_id)),
            permission_ceiling: None,
            delegation_chain: chain.clone(),
            exp: chrono::Utc::now() + chrono::Duration::minutes(5),
            iat: chrono::Utc::now(),
        };
        verified.principal = s1.authorize(&verified).expect("authorizes against s1");
        let revision = verified.principal.effective_permissions.revision();
        assert_eq!(revision, Some(1), "authority names the snapshot it is from");

        // Matching subject, actor, and credential ceiling verify in memory.
        assert!(
            cache
                .verify_cached_current(&verified.principal, &chain)
                .expect("delegated caller verifies")
                .is_some()
        );

        // Changing ONLY the actor's grant is refused even though the subject is unchanged.
        cache.install(
            tenant,
            cache.generation(),
            TenantAuthority::compile(make_state(2, "cards", Some(&query_perm))).expect("compiles"),
        );
        assert!(matches!(
            cache.verify_cached_current(&verified.principal, &chain),
            Err(wyrd_spec::error::WyrdError::PermissionUnauthenticated { .. })
        ));

        // Changing ONLY the credential ceiling is refused even though subject and actor match.
        cache.install(
            tenant,
            cache.generation(),
            TenantAuthority::compile(make_state(3, "bifrost_query", Some(&card_perm)))
                .expect("compiles"),
        );
        assert!(matches!(
            cache.verify_cached_current(&verified.principal, &chain),
            Err(wyrd_spec::error::WyrdError::PermissionUnauthenticated { .. })
        ));

        // An unknown invalidation overtaking a load forces `fill` to reload
        // rather than returning the invalidated snapshot with epoch 0.
        let fill_cache = AuthorityCache::default();
        let fill_tenant = DataTenantId::new_v7();
        let attempts = AtomicUsize::new(0);
        let (loaded, epoch, _confirmed_at, _) = wyrd_runtime::runtime()
            .block_on(fill_cache.fill(fill_tenant, None, || {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let fill_cache = &fill_cache;
                async move {
                    if attempt == 0 {
                        // Unknown invalidation arrives while read 0 is in flight.
                        fill_cache.notify("malformed-unknown-invalidation");
                        Ok(TenantAuthority::compile(state(10, subject)).expect("compiles"))
                    } else {
                        Ok(TenantAuthority::compile(state(11, subject)).expect("compiles"))
                    }
                }
            }))
            .expect("fill succeeds on coherent successor");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(loaded.revision(), 11);
        assert_ne!(epoch, 0);
    }
}
