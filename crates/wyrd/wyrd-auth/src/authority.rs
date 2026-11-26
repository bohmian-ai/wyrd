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
use wyrd_spec::ids::CardUid;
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
            loaded_at: chrono::Utc::now(),
            accounts,
            keys,
            corrupt,
            settled: Mutex::default(),
        })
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
    /// grants; actor identity alone is attribution, never authority.
    #[must_use]
    pub fn authorize(&self, verified: &VerifiedToken) -> Option<Principal> {
        let subject = &verified.principal;
        let account = self
            .account(subject.id)
            .filter(|a| a.kind == subject.kind.tag())?;
        let mut authority = EffectivePermissions::new(Arc::clone(&account.grants));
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
}

impl Entry {
    /// An entry holding only an observation of `revision`.
    fn observed(revision: i64) -> Self {
        Self {
            snapshot: None,
            confirmed_at: Instant::now(),
            generation: 0,
            observed: revision,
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
    root_loads: Flights<(DataTenantId, CardUid, u64), Result<Option<Arc<CardRefScope>>, WyrdError>>,
    /// Root graph resolutions this cache has run.
    root_reads: AtomicU64,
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
            .map(|(snapshot, _)| snapshot)
    }

    /// Joins, or starts, the tenant's one in-flight reload until one
    /// installs a snapshot usable at the current fence, and returns it with
    /// the instant its read began.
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
    ) -> Result<(Arc<TenantAuthority>, Option<Instant>), WyrdError> {
        self.fill(tenant, predated, || async {
            let mut conn = postgres
                .tenant_conn(tenant)
                .await
                .map_err(|_| WyrdError::authorization_unavailable("reload_failed"))?;
            let snapshot = TenantAuthority::load(&mut conn).await;
            drop(conn.commit().await);
            snapshot.map_err(|error| {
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
    ) -> Result<(Arc<TenantAuthority>, Option<Instant>), WyrdError>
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
            let filled = self
                .loads
                .share(tenant, async {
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
                })
                .await;
            if let Some((snapshot, started)) = filled?
                && self
                    .cached(tenant)
                    .is_some_and(|current| Arc::ptr_eq(&current, &snapshot))
                && satisfied(&snapshot, started)
            {
                return Ok((snapshot, started));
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
            let (reloaded, started) = self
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
        }
        entry.usable(current).map(Arc::clone)
    }

    /// Records that the tenant's committed revision is at least `revision`,
    /// so no older snapshot serves, including one whose first load is in
    /// flight, until a load reaches it.
    fn observe(&self, tenant: DataTenantId, revision: i64) {
        let mut entries = self.entries();
        let entry = entries
            .tenants
            .entry(tenant)
            .or_insert_with(|| Entry::observed(revision));
        entry.observed = entry.observed.max(revision);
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
    /// a descendant may belong to many roots, and a resolution begun before
    /// it is returned to its waiters but never kept.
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
    ) -> Result<Option<Arc<CardRefScope>>, WyrdError> {
        let fence = {
            let mut roots = self.roots();
            if roots.live
                && let Some(graph) = roots
                    .tenants
                    .get_mut(&tenant)
                    .and_then(|graphs| graphs.graphs.get(root))
            {
                return Ok(graph.clone());
            }
            roots.fence(tenant)
        };
        self.root_loads
            .share((tenant, root.clone(), fence), async {
                self.root_reads.fetch_add(1, Ordering::Relaxed);
                let mut conn = postgres
                    .tenant_conn(tenant)
                    .await
                    .map_err(crate::error::store_error)?;
                let graph =
                    match crate::card_scope::resolve_workload_scope(&mut conn, root, None).await {
                        Ok(graph) => Some(Arc::new(graph)),
                        Err(WyrdError::WorkloadUidRefused { .. }) => None,
                        Err(error) => return Err(error),
                    };
                drop(conn.commit().await);
                self.roots().keep(tenant, root, graph.as_ref(), fence);
                Ok(graph)
            })
            .await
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
        match tenant {
            Some(tenant) => {
                let graphs = roots.tenant(tenant);
                graphs.fence = epoch;
                graphs.graphs.clear();
            }
            None => {
                roots.floor = epoch;
                roots.tenants.clear();
            }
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
        let admitted = cache.acquire(&postgres, principal.tenant_id).await?;
        let current = admitted
            .account(principal.id)
            .is_some_and(|account| *account.grants == *principal.effective_permissions.grants());
        if !current {
            return Err(WyrdError::PermissionUnauthenticated {
                message: "the caller's account is not live in current authority".to_owned(),
                details: serde_json::json!({ "reason": "inactive" }),
            });
        }
        Ok(Self {
            cache,
            postgres,
            principal,
            chain,
            admitted,
        })
    }

    /// Confirms the stream may release its next output.
    ///
    /// # Errors
    ///
    /// [`WyrdError::AuthorizationUnavailable`] when no usable snapshot can be
    /// acquired, and [`WyrdError::PermissionUnauthenticated`] when the
    /// caller's authority changed since admission.
    pub async fn revalidate(&mut self) -> Result<(), WyrdError> {
        let current = self
            .cache
            .acquire(&self.postgres, self.principal.tenant_id)
            .await?;
        if Arc::ptr_eq(&current, &self.admitted) {
            return Ok(());
        }
        if !current.unchanged_for(&self.admitted, &self.principal, &self.chain) {
            return Err(authority_changed());
        }
        self.admitted = current;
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

    /// Concurrent cold acquisitions and authorizations of one tenant share
    /// one authority-state read, a later request is served from memory, and
    /// after a committed revision the confirmation and a request share one
    /// reload of the current revision.
    ///
    /// # Panics
    /// Panics when the fixture fails, concurrent misses read more than once,
    /// a warm request reads, or the reload is not current.
    #[tokio::test]
    async fn gateway_cache_authority_single_flight() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let token = seed_reader(&fixture, tenant).await;
        let (postgres, _vala) = fixture.fresh_runtime_handles().await.expect("handles");
        let cache = std::sync::Arc::new(AuthorityCache::default());

        let calls: Vec<_> = (0..8)
            .map(|index| {
                let (cache, postgres, token) = (
                    std::sync::Arc::clone(&cache),
                    postgres.clone(),
                    token.clone(),
                );
                tokio::spawn(async move {
                    if index % 2 == 0 {
                        cache.acquire(&postgres, tenant).await.map(|_| ())
                    } else {
                        cache.authorize(&postgres, &token).await.map(|_| ())
                    }
                })
            })
            .collect();
        for call in calls {
            call.await.expect("joined").expect("authorized");
        }
        assert_eq!(cache.reads(), 1, "eight cold requests shared one read");
        cache.authorize(&postgres, &token).await.expect("warm");
        assert_eq!(cache.reads(), 1, "a warm request reads nothing");

        let revision = advance(&fixture).await;
        cache.notify(&format!("{tenant}:{revision}"));
        let (confirmed, acquired) =
            tokio::join!(cache.confirm(&postgres), cache.acquire(&postgres, tenant));
        let () = confirmed;
        assert_eq!(acquired.expect("current").revision(), revision);
        assert_eq!(
            cache.reads(),
            2,
            "confirmation and request shared the reload"
        );
    }

    /// A load overtaken by a committed revision and its delivered
    /// notification is never served: its request joins a current reload and
    /// is authorized from current grants rather than refused as superseded,
    /// a malformed notification during the read does the same, and a
    /// revocation committed during the read denies the caller.
    ///
    /// # Panics
    /// Panics when the fixture fails, a superseded load serves or refuses
    /// as unavailable, or a revoked caller is authorized.
    #[tokio::test]
    async fn gateway_cache_authority_superseded() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let token = seed_reader(&fixture, tenant).await;
        let (postgres, _vala) = fixture.fresh_runtime_handles().await.expect("handles");
        let cache = AuthorityCache::default();
        let listening = tokio_util::sync::CancellationToken::new();
        let heard = std::sync::Arc::new(tokio::sync::Notify::new());
        let live = std::sync::Arc::new(tokio::sync::Notify::new());
        let listener = postgres.listener(wyrd_sql::queries::auth::AUTHORIZATION_CHANNEL);

        let run = async {
            // Each case holds the first read until a change committed by
            // another connection has been delivered by the real listener.
            for case in ["unrelated", "malformed", "revoked"] {
                let held = std::sync::Arc::new(tokio::sync::Notify::new());
                let done = std::sync::Arc::new(tokio::sync::Notify::new());
                let read = || {
                    let (held, done) = (std::sync::Arc::clone(&held), std::sync::Arc::clone(&done));
                    let postgres = postgres.clone();
                    async move {
                        let mut conn = postgres.tenant_conn(tenant).await.expect("conn");
                        let loaded = TenantAuthority::load(&mut conn).await.expect("loads");
                        conn.commit().await.expect("commits");
                        done.notify_one();
                        held.notified().await;
                        Ok(loaded)
                    }
                };
                cache.entries().tenants.remove(&tenant);
                let reads = cache.reads();
                let fill = cache.fill(tenant, None, read);
                let change = async {
                    done.notified().await;
                    let mut conn = fixture.tenant_conn().await.expect("conn");
                    if case == "revoked" {
                        wyrd_sql::queries::auth::suspend_user_principal(
                            &mut conn,
                            token.principal.id.as_uuid(),
                        )
                        .await
                        .expect("suspends");
                    }
                    let waited = heard.notified();
                    if case == "malformed" {
                        sqlx::query("SELECT pg_notify('wyrd_authorization', 'malformed')")
                            .execute(&mut **conn.transaction())
                            .await
                            .expect("notifies");
                    }
                    wyrd_sql::queries::auth::advance_authorization_revision(&mut conn)
                        .await
                        .expect("advances");
                    conn.commit().await.expect("commits");
                    waited.await;
                    held.notify_one();
                    done.notified().await;
                    held.notify_one();
                };
                let (filled, ()) = tokio::join!(fill, change);
                let (snapshot, _) = filled.expect("no supersession refusal");
                assert_eq!(cache.reads(), reads + 2, "{case}: one successor read");
                let authorized = snapshot.authorize(&token);
                if case == "revoked" {
                    assert!(authorized.is_none(), "{case}: the revoked caller is denied");
                    let denied = cache
                        .authorize(&postgres, &token)
                        .await
                        .expect_err("revoked");
                    assert!(matches!(
                        denied,
                        WyrdError::PermissionUnauthenticated { .. }
                    ));
                } else {
                    assert!(
                        authorized.is_some_and(|principal| principal
                            .effective_permissions
                            .contains(&wyrd_runtime::Permission::card_read())),
                        "{case}: current grants authorize"
                    );
                }
            }
        };
        let watch = listener.watch(
            listening.clone(),
            |up| {
                if up {
                    live.notify_one();
                }
            },
            |payload| {
                cache.notify(payload);
                heard.notify_waiters();
            },
        );
        tokio::select! {
            () = watch => panic!("the listener stopped"),
            () = async { live.notified().await; run.await } => {}
        }
        listening.cancel();
    }

    /// A `Service` Card `name`@`1.0.0` reference.
    fn service_ref(name: &str) -> wyrd_spec::reference::CardRef {
        wyrd_spec::reference::CardRef {
            kind: wyrd_spec::envelope::CardKind::Service,
            name: wyrd_spec::ids::CardName::new(name).expect("valid name"),
            version: wyrd_semver::VersionBlock::parse("1.0.0").expect("valid version"),
            uid: None,
        }
    }

    /// Seeds Service `name` whose components name `components`, returning
    /// its registry UID.
    async fn seed_service(
        conn: &mut wyrd_sql::TenantConn<'_>,
        name: &str,
        components: &[&str],
    ) -> wyrd_spec::ids::CardUid {
        let card = service_ref(name);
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

    /// A rootless verified token of `access` for `tenant`.
    fn rootless(
        tenant: wyrd_spec::DataTenantId,
        access: wyrd_spec::auth::CardAccess,
    ) -> wyrd_auth_verify::VerifiedToken {
        wyrd_auth_verify::VerifiedToken {
            principal: wyrd_runtime::Principal::new(
                wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7()),
                wyrd_runtime::PrincipalKind::Service,
                tenant,
                wyrd_runtime::permission::PermissionSet::new(),
            )
            .with_card_access(access, None),
            permission_ceiling: None,
            delegation_chain: Vec::new(),
            exp: chrono::Utc::now() + chrono::Duration::hours(1),
            iat: chrono::Utc::now(),
        }
    }

    /// Workload root graphs resolve once per tenant and root and then serve
    /// from memory; concurrent misses share one resolution; a cyclic graph
    /// resolves bounded; committed Card status and delete changes of
    /// a root or a descendant, and an insert that fills a cached absence,
    /// reach the next resolution through the real listener; a traversal
    /// error is never cached; another tenant's root is refused like an
    /// unknown one; and each principal's restriction is applied to the one
    /// shared graph, so no grant is reused across principals.
    ///
    /// # Panics
    /// Panics when the fixture fails, a warm resolution reads, concurrent
    /// misses read more than once, a committed change does not reach the
    /// next resolution, an error is cached, or a restriction leaks.
    #[tokio::test]
    async fn gateway_cache_root_notifications() {
        use wyrd_spec::auth::{CardAccess, FamilyRestriction, WorkloadFamily, WorkloadKind};
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let other = fixture
            .seed_additional_tenant("roots-other")
            .await
            .expect("tenant seeds");
        let mut conn = fixture.tenant_conn().await.expect("conn");
        let root = seed_service(&mut conn, "root-a", &["leaf-b"]).await;
        let leaf = seed_service(&mut conn, "leaf-b", &["root-a"]).await;
        let broken = seed_service(&mut conn, "root-c", &["missing-d"]).await;
        conn.commit().await.expect("seeds commit");
        let (postgres, _vala) = fixture.fresh_runtime_handles().await.expect("handles");
        let cache = std::sync::Arc::new(AuthorityCache::default());
        let heard = std::sync::Arc::new(tokio::sync::Notify::new());
        let live = std::sync::Arc::new(tokio::sync::Notify::new());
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
        let commit = |sql: String| {
            let (fixture, heard) = (&fixture, std::sync::Arc::clone(&heard));
            async move {
                let waited = heard.notified();
                let mut conn = fixture.tenant_conn().await.expect("conn");
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&mut **conn.transaction())
                    .await
                    .expect("change applies");
                conn.commit().await.expect("change commits");
                waited.await;
            }
        };
        let run = async {
            live.notified().await;
            let concurrent: Vec<_> = (0..6)
                .map(|_| {
                    let (cache, postgres, root) = (
                        std::sync::Arc::clone(&cache),
                        postgres.clone(),
                        root.clone(),
                    );
                    tokio::spawn(async move { cache.root_scope(&postgres, tenant, &root).await })
                })
                .collect();
            for call in concurrent {
                let graph = call
                    .await
                    .expect("joined")
                    .expect("resolves")
                    .expect("a root");
                assert_eq!(graph.len(), 2, "the cyclic graph is the root and its leaf");
            }
            assert_eq!(cache.root_reads(), 1, "concurrent misses resolved once");
            cache
                .root_scope(&postgres, tenant, &root)
                .await
                .expect("warm");
            assert_eq!(cache.root_reads(), 1, "a warm resolution reads nothing");

            let family = |name: &str| WorkloadFamily {
                kind: WorkloadKind::Service,
                name: wyrd_spec::ids::CardName::new(name).expect("valid name"),
            };
            let restricted = rootless(
                tenant,
                CardAccess::RootRequired {
                    restriction: FamilyRestriction::Family(family("root-a")),
                },
            );
            let elsewhere = rootless(
                tenant,
                CardAccess::RootRequired {
                    restriction: FamilyRestriction::Family(family("root-x")),
                },
            );
            let open = rootless(tenant, CardAccess::AnyRegistered);
            for token in [&restricted, &open] {
                let selected =
                    crate::issuance::select_request_root(&cache, &postgres, token, &root)
                        .await
                        .expect("allowed")
                        .expect("narrowed");
                assert_eq!(
                    selected.principal.card_access,
                    CardAccess::Scoped {
                        cards: vec![root.clone(), leaf.clone()]
                    }
                );
            }
            let refused =
                crate::issuance::select_request_root(&cache, &postgres, &elsewhere, &root).await;
            assert!(
                matches!(refused, Err(WyrdError::WorkloadUidRefused { .. })),
                "{refused:?}"
            );
            assert_eq!(cache.root_reads(), 1, "every principal used the one graph");

            let foreign = cache
                .root_scope(&postgres, other, &root)
                .await
                .expect("resolves");
            assert!(
                foreign.is_none(),
                "another tenant's root is not a root here"
            );

            commit(format!(
                "UPDATE wyrd.cards SET status = 'deprecated' WHERE card_uid = '{leaf}'"
            ))
            .await;
            cache
                .root_scope(&postgres, tenant, &root)
                .await
                .expect("reresolves");
            assert_eq!(
                cache.root_reads(),
                3,
                "a descendant change reresolved the root"
            );

            for _ in 0..2 {
                assert!(cache.root_scope(&postgres, tenant, &broken).await.is_err());
            }
            assert_eq!(cache.root_reads(), 5, "a traversal error is never cached");

            let unknown = wyrd_spec::ids::CardUid::from_uuid(uuid::Uuid::now_v7()).expect("v7");
            for _ in 0..2 {
                assert!(
                    cache
                        .root_scope(&postgres, tenant, &unknown)
                        .await
                        .expect("resolves")
                        .is_none()
                );
            }
            assert_eq!(cache.root_reads(), 6, "an absence is cached");
            commit(format!(
                "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, \
                 spec_hash, artifact_hash, labels, annotations, status, sub_principal_id, act_principal_id) \
                 SELECT '{unknown}', data_tenant_id, kind, 'late-root', version, '{{}}'::jsonb, spec_hash, \
                 NULL, labels, annotations, 'active', sub_principal_id, act_principal_id \
                 FROM wyrd.cards WHERE card_uid = '{leaf}'"
            ))
            .await;
            let late = cache
                .root_scope(&postgres, tenant, &unknown)
                .await
                .expect("resolves");
            assert!(
                late.is_some_and(|graph| graph.len() == 1),
                "an insert fills the absence"
            );

            commit(format!("DELETE FROM wyrd.cards WHERE card_uid = '{root}'")).await;
            let deleted = cache
                .root_scope(&postgres, tenant, &root)
                .await
                .expect("resolves");
            assert!(deleted.is_none(), "a deleted root is refused");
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

    /// Root graphs are bounded per tenant and across tenants by least
    /// recently used eviction; an eviction is a later miss, never a refusal;
    /// a tenant evicted from the bounded map still fences resolutions that
    /// began before its last Card change; and graphs serve only while the
    /// Card listener is live.
    ///
    /// # Panics
    /// Panics when a bound is exceeded, a recently used graph is evicted, or
    /// a fenced resolution could install.
    #[test]
    fn gateway_cache_root_bounds() {
        let cache = AuthorityCache::default();
        let tenant = DataTenantId::new_v7();
        let uid = || wyrd_spec::ids::CardUid::from_uuid(Uuid::now_v7()).expect("v7");
        let first = uid();
        let mut roots = cache.roots();
        assert!(
            !roots.keep(tenant, &first, None, 0),
            "nothing is kept before listening"
        );
        drop(roots);
        cache.cards_listening(true);
        let mut roots = cache.roots();
        let fence = roots.fence(tenant);
        assert!(roots.keep(tenant, &first, None, fence));
        for _ in 0..super::ROOTS_PER_TENANT + 10 {
            roots.tenant(tenant).graphs.get(&first);
            assert!(roots.keep(tenant, &uid(), None, fence));
        }
        let graphs = &roots.tenant(tenant).graphs;
        assert_eq!(
            graphs.len(),
            super::ROOTS_PER_TENANT,
            "one tenant is bounded"
        );
        assert!(graphs.contains(&first), "the recently used graph stays");
        drop(roots);

        cache.cards_changed(&format!("{tenant}|{first}"));
        let mut roots = cache.roots();
        assert!(
            roots.tenant(tenant).graphs.is_empty(),
            "a Card change drops the tenant"
        );
        assert!(
            !roots.keep(tenant, &first, None, fence),
            "a raced resolution is not kept"
        );
        let changed = roots.fence(tenant);
        for _ in 0..super::ROOT_TENANTS.get() {
            roots.tenant(DataTenantId::new_v7());
        }
        assert_eq!(
            roots.tenants.len(),
            super::ROOT_TENANTS.get(),
            "tenants are bounded"
        );
        assert!(
            roots.tenants.peek(&tenant).is_none(),
            "the tenant was evicted"
        );
        assert_eq!(roots.fence(tenant), changed, "its fence survives eviction");
        assert!(
            !roots.keep(tenant, &first, None, fence),
            "an older resolution stays fenced"
        );
        assert!(
            roots.keep(tenant, &first, None, changed),
            "a later one fills the miss"
        );
        drop(roots);

        cache.cards_listening(false);
        let mut roots = cache.roots();
        assert!(roots.tenants.is_empty(), "a reset forgets every graph");
        let current = roots.fence(tenant);
        assert!(
            !roots.keep(tenant, &first, None, current),
            "no serving without the listener"
        );
    }
}
