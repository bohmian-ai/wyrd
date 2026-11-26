//! Wyrd API keys presented directly to public gateway ingress.
//!
//! A stock provider SDK configured only with a base URL and a static key
//! sends that key where it would send its provider key. Ingress exchanges such
//! a key through the same API-key grant `POST /auth/token` runs, so the
//! exchange commits its use record and stages its authorization decision, and
//! then verifies the minted token like any presented access token.
//!
//! [`GatewayApiKeys`] reuses the minted token for the identical key for at
//! most [`TOKEN_REUSE`] after the exchange began, so retiring a key takes
//! effect within that window however late an in-flight exchange completes.
//! Entries are keyed by the SHA-256 of the complete key and its optional
//! workload root, never the key itself, so no key's authority, and no
//! release's context, is ever reused for another. Concurrent misses of one
//! entry share one exchange; each caller still verifies the minted token and
//! is authorized and audited on its own. A read never renews an entry, a
//! failed exchange is never cached, and the process keeps at most
//! [`CAPACITY`] entries.
//!
//! A committed authorization change ends reuse before that window closes:
//! the authorization listener evicts every entry of the tenant it names, a
//! Card change evicts the tenant's rooted entries, and a malformed
//! notification or listener reset evicts everything. An exchange that began
//! before such an eviction is neither cached nor served; its callers
//! exchange again.

use std::num::NonZeroUsize;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lru::LruCache;
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::SecretBearer;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;

use super::snapshots::Flights;
use crate::components::auth::AuthenticatedPrincipal;
use crate::components::auth::routes::TokenGrants;
use crate::components::auth::token_extract::verify_access_token;
use crate::http::error::WyrdErrorResponse;
use crate::state::AppState;

/// Longest a token exchanged for a presented key is reused, measured from the
/// start of the exchange; it bounds how long a retired key keeps working.
const TOKEN_REUSE: Duration = Duration::from_secs(60);

/// Most exchanged tokens one process keeps; the least recently used entry is
/// evicted beyond it.
const CAPACITY: NonZeroUsize = NonZeroUsize::new(4096).expect("capacity is non-zero");

/// One exchanged token and the instant it stops being reused.
struct CachedToken {
    /// The minted Wyrd access token.
    token: SecretString,
    /// The earlier of the exchange's start plus [`TOKEN_REUSE`] and the
    /// token's own expiry measured from that start; never moved by a read.
    deadline: Instant,
    /// The tenant the minted token belongs to.
    tenant: DataTenantId,
    /// Whether the exchange selected a workload root.
    rooted: bool,
}

/// One completed exchange, shared by every identical miss waiting on it.
#[derive(Clone)]
struct Exchanged {
    /// The minted Wyrd access token.
    token: SecretString,
    /// When the token stops being reusable: the earlier of the exchange's
    /// start plus [`TOKEN_REUSE`] and its own expiry from that start.
    deadline: Instant,
    /// When the token itself expires, measured from the exchange's start.
    expires: Instant,
    /// The eviction epoch the exchange began under.
    epoch: u64,
}

/// The cached tokens and the eviction fences, behind one lock.
struct Tokens {
    /// Tokens by [`GatewayApiKeys::entry`], least recently used evicted first.
    cached: LruCache<[u8; 32], CachedToken>,
    /// Advanced by every eviction.
    epoch: u64,
    /// The epoch of the last eviction of each recently evicted tenant; an
    /// exchange begun before it is stale for that tenant.
    tenants: LruCache<DataTenantId, u64>,
    /// An exchange begun before this epoch is stale for every tenant: the
    /// last global eviction, or a tenant fence the bounded map forgot.
    floor: u64,
}

impl Tokens {
    /// Whether an exchange for `tenant` that began under `epoch` raced an
    /// eviction that applies to it.
    fn stale(&mut self, tenant: DataTenantId, epoch: u64) -> bool {
        self.floor > epoch
            || self
                .tenants
                .get(&tenant)
                .is_some_and(|fence| *fence > epoch)
    }

    /// Advances the epoch and fences `tenant`'s in-flight exchanges.
    fn fence(&mut self, tenant: DataTenantId) {
        self.epoch += 1;
        if let Some((forgotten, fence)) = self.tenants.push(tenant, self.epoch)
            && forgotten != tenant
        {
            self.floor = self.floor.max(fence);
        }
    }
}

/// The process's short-lived reuse of tokens exchanged for API keys presented
/// to gateway ingress.
pub(crate) struct GatewayApiKeys {
    /// Tokens and eviction fences, behind one short synchronous lock; no
    /// await happens under it.
    tokens: Mutex<Tokens>,
    /// The exchange in flight for each entry.
    flights: Flights<[u8; 32], Exchanged>,
}

impl Default for GatewayApiKeys {
    /// An empty cache bounded at [`CAPACITY`] entries.
    fn default() -> Self {
        Self::with_capacity(CAPACITY)
    }
}

impl GatewayApiKeys {
    /// An empty cache holding at most `capacity` entries.
    fn with_capacity(capacity: NonZeroUsize) -> Self {
        Self {
            tokens: Mutex::new(Tokens {
                cached: LruCache::new(capacity),
                epoch: 0,
                tenants: LruCache::new(CAPACITY),
                floor: 0,
            }),
            flights: Flights::default(),
        }
    }

    /// Locks the tokens; a poisoned lock is recovered, because every holder
    /// leaves them consistent before anything under it could panic.
    fn tokens(&self) -> MutexGuard<'_, Tokens> {
        self.tokens.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Authenticates a request that presented `api_key` as the key's own
    /// principal, under the workload root `workload_uid` selects, if any.
    ///
    /// A reusable token for the identical key and root is verified and used;
    /// otherwise, or when that token no longer verifies, the key is exchanged
    /// through [`TokenGrants`] under `request_id`, the minted token verified
    /// for the Wyrd audience, and only then cached by
    /// [`Self::reuse_or_exchange`]. Concurrent misses of the identical key
    /// and root share that exchange. Either way gateway authorization still
    /// decides, and audits, every call.
    ///
    /// # Cancellation and retries
    /// Dropping the future of the call running the shared exchange passes
    /// the exchange to a remaining waiter, which runs its own. A dropped
    /// exchange can leave the grant's work partly done: its audit decision
    /// may already be staged and its use record committed, or the commit's
    /// outcome unknown, while no token is returned or cached. Nothing is
    /// rolled back; a later request exchanges, and is audited, again.
    ///
    /// # Errors
    /// Returns the exchange's refusal, [`WyrdError::ApiKeyInvalid`] for every
    /// unusable key, its store or issuance error, and the verifier's refusal
    /// of the minted token.
    pub(crate) async fn authenticate(
        &self,
        state: &AppState,
        api_key: &SecretString,
        workload_uid: Option<CardUid>,
        request_id: &str,
    ) -> Result<AuthenticatedPrincipal, WyrdError> {
        let entry = Self::entry(api_key, workload_uid.as_ref());
        let rooted = workload_uid.is_some();
        let exchange = || {
            let workload_uid = workload_uid.clone();
            async move {
                let exchanged = TokenGrants { state, request_id }
                    .api_key(
                        &SecretBearer::new(api_key.expose_secret().to_owned()),
                        workload_uid,
                    )
                    .await?;
                Ok((
                    exchanged.access_token.into_secret_string(),
                    Duration::from_secs(exchanged.expires_in),
                ))
            }
        };
        let verify = |token| {
            verify_access_token(
                state.auth.token_verifier.as_deref(),
                token,
                wyrd_auth_verify::TokenAudience::Wyrd,
            )
            .map(|bearer| {
                let tenant = bearer.tenant();
                (bearer, tenant)
            })
            .map_err(|WyrdErrorResponse(error)| error)
        };
        self.reuse_or_exchange(entry, rooted, Instant::now, verify, exchange)
            .await?
            .authorize(state)
            .await
    }

    /// Reuses the token cached under `entry` when it still verifies, and
    /// otherwise joins, or runs, `entry`'s one in-flight `exchange` and
    /// caches its verified token.
    ///
    /// `clock` is read on every lookup and once before `exchange` is polled.
    /// That pre-exchange instant is the reuse origin, so a slow exchange,
    /// or one that commits just before the key is retired, never pushes the
    /// entry past [`TOKEN_REUSE`] after the exchange began. A result whose
    /// window already closed is still returned to the callers that waited on
    /// it but is never reusable. `exchange` yields the minted token and its
    /// lifetime; `verify` yields the caller's bearer and the token's tenant.
    ///
    /// An exchange that began before an eviction applying to its tenant is
    /// not served: its callers exchange again under the current epoch, as
    /// they do for a shared token that expired before they verified it. The
    /// caller's deadline bounds those repeats.
    ///
    /// # Errors
    /// Returns the error of `exchange`, or of `verify` for the minted token.
    async fn reuse_or_exchange<T, F>(
        &self,
        entry: [u8; 32],
        rooted: bool,
        clock: impl Fn() -> Instant,
        verify: impl Fn(SecretString) -> Result<(T, DataTenantId), WyrdError>,
        exchange: impl Fn() -> F,
    ) -> Result<T, WyrdError>
    where
        F: Future<Output = Result<(SecretString, Duration), WyrdError>>,
    {
        loop {
            if let Some(token) = self.get(entry, clock())
                && let Ok((principal, _)) = verify(token)
            {
                return Ok(principal);
            }
            let exchanged = self
                .flights
                .share(entry, async {
                    let epoch = self.tokens().epoch;
                    let origin = clock();
                    let (token, lifetime) = exchange().await?;
                    Ok(Exchanged {
                        token,
                        deadline: origin + TOKEN_REUSE.min(lifetime),
                        expires: origin + lifetime,
                        epoch,
                    })
                })
                .await?;
            if clock() >= exchanged.expires {
                continue;
            }
            let (principal, tenant) = verify(exchanged.token.clone())?;
            if self.insert(entry, &exchanged, tenant, rooted, clock()) {
                return Ok(principal);
            }
        }
    }

    /// The SHA-256 of the complete `api_key` and its optional workload root,
    /// the only form a key is kept in. A rootless entry and each root's entry
    /// of one key are distinct.
    fn entry(api_key: &SecretString, workload_uid: Option<&CardUid>) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(api_key.expose_secret().as_bytes());
        if let Some(uid) = workload_uid {
            digest.update([0]);
            digest.update(uid.as_str().as_bytes());
        }
        digest.finalize().into()
    }

    /// The token cached under `entry` when it is still reusable at `now`.
    ///
    /// A hit does not move its deadline; an entry past it is removed.
    fn get(&self, entry: [u8; 32], now: Instant) -> Option<SecretString> {
        let mut tokens = self.tokens();
        match tokens.cached.get(&entry) {
            Some(cached) if now < cached.deadline => Some(cached.token.clone()),
            Some(_) => {
                tokens.cached.pop(&entry);
                None
            }
            None => None,
        }
    }

    /// Caches `exchanged` under `entry` for `tenant` while it is reusable at
    /// `now`, replacing any entry of the same key and evicting the least
    /// recently used entry beyond capacity.
    ///
    /// Returns whether the exchange may serve: `false` only when it began
    /// before an eviction that applies to `tenant`, which is then not cached.
    fn insert(
        &self,
        entry: [u8; 32],
        exchanged: &Exchanged,
        tenant: DataTenantId,
        rooted: bool,
        now: Instant,
    ) -> bool {
        let mut tokens = self.tokens();
        if tokens.stale(tenant, exchanged.epoch) {
            return false;
        }
        if now < exchanged.deadline {
            tokens.cached.put(
                entry,
                CachedToken {
                    token: exchanged.token.clone(),
                    deadline: exchanged.deadline,
                    tenant,
                    rooted,
                },
            );
        }
        true
    }

    /// Evicts `tenant`'s entries, only its rooted ones when `rooted_only`,
    /// and fences its in-flight exchanges, after a committed change to its
    /// authorization or, for rooted entries, its Cards.
    pub(crate) fn evict_tenant(&self, tenant: DataTenantId, rooted_only: bool) {
        let mut tokens = self.tokens();
        tokens.fence(tenant);
        let evicted: Vec<[u8; 32]> = tokens
            .cached
            .iter()
            .filter(|(_, cached)| cached.tenant == tenant && (cached.rooted || !rooted_only))
            .map(|(entry, _)| *entry)
            .collect();
        for entry in evicted {
            tokens.cached.pop(&entry);
        }
    }

    /// Evicts every entry and fences every in-flight exchange, after a
    /// notification naming no tenant or a listener reset.
    pub(crate) fn evict_all(&self) {
        let mut tokens = self.tokens();
        tokens.epoch += 1;
        tokens.floor = tokens.epoch;
        tokens.cached.clear();
    }
}

#[cfg(test)]
mod tests {
    //! Reuse, fixed expiry, per-key isolation, and bounds of exchanged tokens.

    use std::cell::Cell;
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use secrecy::{ExposeSecret, SecretString};
    use tokio::sync::Notify;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::ids::CardUid;

    use super::{Exchanged, GatewayApiKeys, TOKEN_REUSE};

    /// One fixed tenant every test token belongs to.
    fn tenant() -> DataTenantId {
        static TENANT: std::sync::LazyLock<DataTenantId> =
            std::sync::LazyLock::new(DataTenantId::new_v7);
        *TENANT
    }

    /// Caches `token` under `entry` as an exchange that began at `origin`
    /// under the current epoch and lives for `lifetime`.
    fn put(
        cache: &GatewayApiKeys,
        entry: [u8; 32],
        token: &str,
        lifetime: Duration,
        origin: Instant,
    ) {
        let epoch = cache.tokens().epoch;
        let exchanged = Exchanged {
            token: secret(token),
            deadline: origin + TOKEN_REUSE.min(lifetime),
            expires: origin + lifetime,
            epoch,
        };
        assert!(cache.insert(entry, &exchanged, tenant(), false, origin));
    }

    /// A secret holding `value`.
    fn secret(value: &str) -> SecretString {
        SecretString::from(value.to_owned())
    }

    /// The rootless cache entry of `key`.
    fn entry(key: &str) -> [u8; 32] {
        GatewayApiKeys::entry(&secret(key), None)
    }

    /// The token cached for `key` at `now`, exposed for comparison.
    fn cached(cache: &GatewayApiKeys, key: &str, now: Instant) -> Option<String> {
        cache
            .get(entry(key), now)
            .map(|token| token.expose_secret().to_owned())
    }

    /// A miss reuses its token only until [`TOKEN_REUSE`] after its exchange
    /// began, however late the exchange completes.
    ///
    /// # Panics
    /// Panics when a delayed exchange's token outlives that window.
    #[tokio::test]
    async fn delayed_exchange_keeps_its_original_reuse_deadline() {
        let cache = GatewayApiKeys::default();
        let start = Instant::now();
        let now = Cell::new(start);
        let hour = Duration::from_secs(3600);
        let exchange = |token: &'static str, completes: Duration| {
            let now = &now;
            move || async move {
                now.set(start + completes);
                Ok((secret(token), hour))
            }
        };
        let verify = |token: SecretString| Ok((token.expose_secret().to_owned(), tenant()));

        let first = cache
            .reuse_or_exchange(
                entry("wyrd_sk_slow"),
                false,
                || now.get(),
                verify,
                exchange("jwt-slow", Duration::from_secs(2)),
            )
            .await
            .expect("delayed exchange authenticates");
        assert_eq!(first, "jwt-slow");
        let before_deadline = start + Duration::from_millis(59_999);
        assert_eq!(
            cached(&cache, "wyrd_sk_slow", before_deadline).as_deref(),
            Some("jwt-slow")
        );
        assert_eq!(
            cached(&cache, "wyrd_sk_slow", start + TOKEN_REUSE),
            None,
            "reuse ends sixty seconds after the exchange began"
        );

        now.set(start);
        let late = cache
            .reuse_or_exchange(
                entry("wyrd_sk_late"),
                false,
                || now.get(),
                verify,
                exchange("jwt-late", Duration::from_secs(61)),
            )
            .await
            .expect("the late exchange still serves its own request");
        assert_eq!(late, "jwt-late");
        assert_eq!(
            cache.tokens().cached.len(),
            0,
            "the late completion took no cache slot"
        );
        assert_eq!(
            cached(&cache, "wyrd_sk_late", start + Duration::from_secs(61)),
            None,
            "a completion after its window admits no reusable token"
        );
    }

    /// A token is reused only for its identical key, until a deadline fixed at
    /// admission that repeated hits never extend; a token expiring sooner
    /// stops being reused at its own expiry; and the least recently used
    /// entry is evicted beyond capacity.
    ///
    /// # Panics
    /// Panics when the cache reuses a token differently than documented.
    #[test]
    fn gateway_api_key_cache_is_bounded_isolated_and_expires() {
        let cache = GatewayApiKeys::with_capacity(NonZeroUsize::new(2).expect("non-zero"));
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        put(&cache, entry("wyrd_sk_a"), "jwt-a", hour, start);
        assert_eq!(cached(&cache, "wyrd_sk_a", start).as_deref(), Some("jwt-a"));
        let root = CardUid::new("01890a5d-ac96-774b-bcce-b302099a8057").expect("static uid");
        assert!(
            cache
                .get(
                    GatewayApiKeys::entry(&secret("wyrd_sk_a"), Some(&root)),
                    start
                )
                .is_none(),
            "a root's entry is not the rootless entry of the same key"
        );
        assert_eq!(cached(&cache, "wyrd_sk_b", start), None);
        assert_eq!(cached(&cache, "wyrd_sk_a_", start), None);
        for elapsed in [1, 30, 59] {
            let now = start + Duration::from_secs(elapsed);
            assert_eq!(cached(&cache, "wyrd_sk_a", now).as_deref(), Some("jwt-a"));
        }
        let just_before = start + Duration::from_millis(59_999);
        assert_eq!(
            cached(&cache, "wyrd_sk_a", just_before).as_deref(),
            Some("jwt-a")
        );
        assert_eq!(cached(&cache, "wyrd_sk_a", start + TOKEN_REUSE), None);
        assert_eq!(
            cached(&cache, "wyrd_sk_a", start),
            None,
            "expired entry is removed"
        );

        put(
            &cache,
            entry("wyrd_sk_short"),
            "jwt-short",
            Duration::from_secs(10),
            start,
        );
        let ten = start + Duration::from_secs(10);
        assert_eq!(
            cached(
                &cache,
                "wyrd_sk_short",
                start + Duration::from_millis(9_999)
            )
            .as_deref(),
            Some("jwt-short")
        );
        assert_eq!(cached(&cache, "wyrd_sk_short", ten), None);

        for key in ["wyrd_sk_1", "wyrd_sk_2", "wyrd_sk_3"] {
            put(&cache, entry(key), key, hour, start);
        }
        assert_eq!(cached(&cache, "wyrd_sk_1", start), None, "evicted");
        assert_eq!(
            cached(&cache, "wyrd_sk_2", start).as_deref(),
            Some("wyrd_sk_2")
        );
        assert_eq!(
            cached(&cache, "wyrd_sk_3", start).as_deref(),
            Some("wyrd_sk_3")
        );
    }

    /// Yields until `ready` holds, letting spawned calls make progress.
    async fn until(ready: impl Fn() -> bool) {
        while !ready() {
            tokio::task::yield_now().await;
        }
    }

    /// Runs one authentication of `key` under `root` through `cache`, whose
    /// exchange counts itself in `exchanges` and completes once `release`
    /// is notified, minting `token`, or failing when `token` is empty.
    fn authenticate(
        cache: &Arc<GatewayApiKeys>,
        key: &'static str,
        root: Option<&CardUid>,
        exchanges: &Arc<AtomicUsize>,
        release: &Arc<Notify>,
        token: &'static str,
    ) -> tokio::task::JoinHandle<Result<String, WyrdError>> {
        let (cache, exchanges, release) = (
            Arc::clone(cache),
            Arc::clone(exchanges),
            Arc::clone(release),
        );
        let entry = GatewayApiKeys::entry(&secret(key), root);
        let rooted = root.is_some();
        tokio::spawn(async move {
            let exchange = || {
                let (exchanges, release) = (Arc::clone(&exchanges), Arc::clone(&release));
                async move {
                    exchanges.fetch_add(1, Ordering::SeqCst);
                    release.notified().await;
                    if token.is_empty() {
                        return Err(WyrdError::ServiceUnavailable {
                            message: "issuance store is down".to_owned(),
                            details: serde_json::json!({}),
                        });
                    }
                    Ok((secret(token), Duration::from_secs(3600)))
                }
            };
            let verify = |token: SecretString| Ok((token.expose_secret().to_owned(), tenant()));
            cache
                .reuse_or_exchange(entry, rooted, Instant::now, verify, exchange)
                .await
        })
    }

    /// Concurrent misses of one key and root share one exchange, while a
    /// different key, another root and the rootless entry each exchange on
    /// their own; a cancelled leader passes the exchange to a live waiter;
    /// a failed exchange is shared with its waiters and retired, so the next
    /// miss recovers; and every caller verifies the minted token itself.
    ///
    /// # Panics
    /// Panics when identical misses exchange more than once, distinct
    /// entries share an exchange, a cancellation or failure leaves a flight
    /// behind, or a waiter is not served the shared token.
    #[tokio::test]
    async fn gateway_cache_exchange_single_flight() {
        let cache = Arc::new(GatewayApiKeys::default());
        let exchanges = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let root = CardUid::new("01890a5d-ac96-774b-bcce-b302099a8057").expect("static uid");
        let shared = GatewayApiKeys::entry(&secret("wyrd_sk_same"), None);

        let leader = authenticate(
            &cache,
            "wyrd_sk_same",
            None,
            &exchanges,
            &release,
            "jwt-same",
        );
        until(|| exchanges.load(Ordering::SeqCst) == 1).await;
        let waiters: Vec<_> = (0..4)
            .map(|_| {
                authenticate(
                    &cache,
                    "wyrd_sk_same",
                    None,
                    &exchanges,
                    &release,
                    "jwt-other",
                )
            })
            .collect();
        until(|| cache.flights.participants(&shared) == 5).await;
        let other_key = authenticate(
            &cache,
            "wyrd_sk_else",
            None,
            &exchanges,
            &release,
            "jwt-else",
        );
        let rooted = authenticate(
            &cache,
            "wyrd_sk_same",
            Some(&root),
            &exchanges,
            &release,
            "jwt-root",
        );
        until(|| exchanges.load(Ordering::SeqCst) == 3).await;
        assert_eq!(
            cache.flights.in_flight(),
            3,
            "distinct entries exchange alone"
        );

        leader.abort();
        assert!(leader.await.is_err_and(|error| error.is_cancelled()));
        until(|| exchanges.load(Ordering::SeqCst) == 4).await;
        assert_eq!(
            cache.flights.participants(&shared),
            4,
            "waiters keep the flight"
        );
        release.notify_waiters();
        for waiter in waiters {
            assert_eq!(waiter.await.expect("joined").expect("served"), "jwt-other");
        }
        assert_eq!(
            other_key.await.expect("joined").expect("served"),
            "jwt-else"
        );
        assert_eq!(rooted.await.expect("joined").expect("served"), "jwt-root");
        assert_eq!(
            exchanges.load(Ordering::SeqCst),
            4,
            "the waiters ran one exchange"
        );
        assert_eq!(cache.flights.in_flight(), 0, "ended flights retire");
        let hit = authenticate(
            &cache,
            "wyrd_sk_same",
            None,
            &exchanges,
            &release,
            "jwt-unused",
        );
        assert_eq!(hit.await.expect("joined").expect("hit"), "jwt-other");
        assert_eq!(
            exchanges.load(Ordering::SeqCst),
            4,
            "a hit exchanges nothing"
        );

        let failing: Vec<_> = (0..3)
            .map(|_| authenticate(&cache, "wyrd_sk_failing", None, &exchanges, &release, ""))
            .collect();
        let failing_entry = GatewayApiKeys::entry(&secret("wyrd_sk_failing"), None);
        until(|| cache.flights.participants(&failing_entry) == 3).await;
        release.notify_waiters();
        for call in failing {
            assert!(
                call.await.expect("joined").is_err(),
                "the failure is shared"
            );
        }
        assert_eq!(exchanges.load(Ordering::SeqCst), 5, "one failed exchange");
        assert_eq!(cache.flights.in_flight(), 0, "a failed flight retires");
        let recovered = authenticate(
            &cache,
            "wyrd_sk_failing",
            None,
            &exchanges,
            &release,
            "jwt-ok",
        );
        until(|| exchanges.load(Ordering::SeqCst) == 6).await;
        release.notify_waiters();
        assert_eq!(
            recovered.await.expect("joined").expect("recovers"),
            "jwt-ok"
        );
    }

    /// An eviction racing an exchange keeps its result from being cached or
    /// served, and its callers exchange again; tenant evictions leave other
    /// tenants' entries, rooted evictions leave rootless entries, a global
    /// eviction clears everything, and no eviction ever extends an entry
    /// past its original reuse window.
    ///
    /// # Panics
    /// Panics when a raced exchange is reinstalled or served, an eviction
    /// misses or exceeds its scope, or an entry outlives its window.
    #[tokio::test]
    async fn gateway_cache_exchange_generation() {
        let cache = Arc::new(GatewayApiKeys::default());
        let exchanges = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());

        let raced = authenticate(
            &cache,
            "wyrd_sk_raced",
            None,
            &exchanges,
            &release,
            "jwt-raced",
        );
        until(|| exchanges.load(Ordering::SeqCst) == 1).await;
        cache.evict_tenant(tenant(), false);
        release.notify_waiters();
        until(|| exchanges.load(Ordering::SeqCst) == 2).await;
        assert_eq!(
            cache.tokens().cached.len(),
            0,
            "the raced exchange was not installed"
        );
        release.notify_waiters();
        assert_eq!(
            raced.await.expect("joined").expect("re-exchanged"),
            "jwt-raced"
        );
        assert_eq!(
            cache.tokens().cached.len(),
            1,
            "the fresh exchange is cached"
        );

        let global = authenticate(
            &cache,
            "wyrd_sk_global",
            None,
            &exchanges,
            &release,
            "jwt-g",
        );
        until(|| exchanges.load(Ordering::SeqCst) == 3).await;
        cache.evict_all();
        assert_eq!(
            cache.tokens().cached.len(),
            0,
            "a global eviction clears all"
        );
        release.notify_waiters();
        until(|| exchanges.load(Ordering::SeqCst) == 4).await;
        release.notify_waiters();
        assert_eq!(
            global.await.expect("joined").expect("re-exchanged"),
            "jwt-g"
        );

        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        let other = DataTenantId::new_v7();
        let epoch = cache.tokens().epoch;
        let exchanged = |token: &str| Exchanged {
            token: secret(token),
            deadline: start + TOKEN_REUSE,
            expires: start + hour,
            epoch,
        };
        let (rootless, rooted, foreign) =
            (entry("wyrd_sk_1"), entry("wyrd_sk_2"), entry("wyrd_sk_3"));
        assert!(cache.insert(rootless, &exchanged("a"), tenant(), false, start));
        assert!(cache.insert(rooted, &exchanged("b"), tenant(), true, start));
        assert!(cache.insert(foreign, &exchanged("c"), other, true, start));
        cache.evict_tenant(tenant(), true);
        assert!(cache.get(rooted, start).is_none(), "rooted entries evicted");
        assert!(
            cache.get(rootless, start).is_some(),
            "rootless entries stay"
        );
        assert!(cache.get(foreign, start).is_some(), "other tenants stay");
        assert!(
            !cache.insert(rooted, &exchanged("b"), tenant(), true, start),
            "a raced exchange is never reinstalled"
        );
        assert!(
            cache.insert(foreign, &exchanged("c"), other, true, start),
            "another tenant's exchange is not fenced"
        );
        assert!(
            cache.get(foreign, start + TOKEN_REUSE).is_none(),
            "reinstalling never extends the original window"
        );
        cache.evict_tenant(tenant(), false);
        assert!(
            cache.get(rootless, start).is_none(),
            "tenant eviction clears all of it"
        );
    }
}
