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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lru::LruCache;
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use wyrd_runtime::Flights;
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_outbox::ScribeOutbox;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::SecretBearer;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;

use crate::grants::TokenGrants;
use crate::principal::AuthenticatedPrincipal;
use crate::state::ServerAuth;
use crate::token::verify_access_token;

/// PostgreSQL channel carrying committed Card changes that invalidate
/// workload-root caches and rooted gateway API-key tokens.
pub const CARD_CHANNEL: &str = "wyrd_verification_target";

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

/// One completed exchange, as its initializer publishes it.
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
pub struct GatewayApiKeys {
    /// Tokens and eviction fences, behind one short synchronous lock; no
    /// await happens under it.
    tokens: Mutex<Tokens>,
    /// The exchange in flight for each entry, shared as the token it
    /// published, or `None` when it may not serve.
    flights: Flights<[u8; 32], Result<Option<SecretString>, WyrdError>>,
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
    pub async fn authenticate(
        &self,
        postgres: &ServerPostgres,
        auth: &ServerAuth,
        outbox: &Arc<ScribeOutbox>,
        api_key: &SecretString,
        workload_uid: Option<CardUid>,
        request_id: &str,
    ) -> Result<AuthenticatedPrincipal, WyrdError> {
        let entry = Self::entry(api_key, workload_uid.as_ref());
        let rooted = workload_uid.is_some();
        let exchange = || {
            let workload_uid = workload_uid.clone();
            async move {
                let exchanged = TokenGrants::new(postgres, auth, outbox, request_id)
                    .api_key(
                        &SecretBearer::new(api_key.expose_secret().to_owned()),
                        workload_uid,
                    )
                    .await?;
                let lifetime = Duration::from_secs(exchanged.expires_in());
                Ok((exchanged.access_token, lifetime))
            }
        };
        let verify = |token| {
            verify_access_token(
                auth.token_verifier.as_deref(),
                token,
                wyrd_auth_verify::TokenAudience::Wyrd,
            )
            .map(|bearer| {
                let tenant = bearer.tenant();
                (bearer, tenant)
            })
        };
        self.reuse_or_exchange(entry, rooted, Instant::now, verify, exchange)
            .await?
            .authorize(&auth.authority, postgres.wyrd())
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
    /// The exchange's initializer first rechecks memory, so a call that
    /// missed just as another exchange was cached reuses that token, and
    /// caches its own token before the flight ends, so no later miss can
    /// start a second exchange for a token already minted. An exchange that
    /// began before an eviction applying to its tenant, or whose token
    /// expired before it completed, is not served: its callers exchange
    /// again under the current epoch. The caller's deadline bounds those
    /// repeats.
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
            // Boxed: only a miss allocates, and the exchange is too large a
            // future to hold inline in every ingress request.
            let shared = Box::pin(self.flights.share(entry, async {
                if let Some(token) = self.get(entry, clock())
                    && verify(token.clone()).is_ok()
                {
                    return Ok(Some(token));
                }
                let epoch = self.tokens().epoch;
                let origin = clock();
                let (token, lifetime) = exchange().await?;
                let exchanged = Exchanged {
                    token,
                    deadline: origin + TOKEN_REUSE.min(lifetime),
                    expires: origin + lifetime,
                    epoch,
                };
                let now = clock();
                if now >= exchanged.expires {
                    return Ok(None);
                }
                let (_, tenant) = verify(exchanged.token.clone())?;
                Ok(self
                    .insert(entry, &exchanged, tenant, rooted, now)
                    .then_some(exchanged.token))
            }))
            .await?;
            if let Some(token) = shared {
                return verify(token).map(|(principal, _)| principal);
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
    pub fn evict_tenant(&self, tenant: DataTenantId, rooted_only: bool) {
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
    pub fn evict_all(&self) {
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
    /// is notified, minting `jwt-<n>` as the `n`th exchange.
    fn authenticate(
        cache: &Arc<GatewayApiKeys>,
        key: &'static str,
        root: Option<&CardUid>,
        exchanges: &Arc<AtomicUsize>,
        release: &Arc<Notify>,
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
                    let n = exchanges.fetch_add(1, Ordering::SeqCst) + 1;
                    release.notified().await;
                    Ok((secret(&format!("jwt-{n}")), Duration::from_secs(3600)))
                }
            };
            let verify = |token: SecretString| Ok((token.expose_secret().to_owned(), tenant()));
            cache
                .reuse_or_exchange(entry, rooted, Instant::now, verify, exchange)
                .await
        })
    }

    /// Concurrent misses of one key share one exchange, a different key or
    /// root exchanges on its own, and the next call is a hit that exchanges
    /// nothing; a call whose lookup missed just before another exchange
    /// cached its token reuses that token instead of exchanging again.
    ///
    /// # Panics
    /// Panics when identical misses exchange more than once, distinct
    /// entries share an exchange, or a hit exchanges.
    #[tokio::test]
    async fn gateway_cache_exchange_single_flight() {
        let cache = Arc::new(GatewayApiKeys::default());
        let exchanges = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let root = CardUid::new("01890a5d-ac96-774b-bcce-b302099a8057").expect("static uid");
        let run = |key, root| authenticate(&cache, key, root, &exchanges, &release);
        let served = |call: tokio::task::JoinHandle<Result<String, WyrdError>>| async {
            call.await.expect("joined").expect("served")
        };

        let same: Vec<_> = (0..4).map(|_| run("wyrd_sk_same", None)).collect();
        let (other, rooted) = (run("wyrd_sk_else", None), run("wyrd_sk_same", Some(&root)));
        until(|| exchanges.load(Ordering::SeqCst) == 3).await;
        release.notify_waiters();
        let mut tokens = Vec::new();
        for call in same {
            tokens.push(served(call).await);
        }
        tokens.dedup();
        assert_eq!(tokens.len(), 1, "identical misses share one token");
        let (other, rooted) = (served(other).await, served(rooted).await);
        assert!(other != tokens[0] && rooted != tokens[0] && other != rooted);
        assert_eq!(
            exchanges.load(Ordering::SeqCst),
            3,
            "one exchange per key and root"
        );

        let hit = served(run("wyrd_sk_same", None)).await;
        assert_eq!(hit, tokens[0]);
        assert_eq!(
            exchanges.load(Ordering::SeqCst),
            3,
            "a hit exchanges nothing"
        );

        let (late, now, reads) = (entry("wyrd_sk_late"), Instant::now(), Cell::new(0));
        let clock = || {
            reads.set(reads.get() + 1);
            if reads.get() == 2 {
                put(&cache, late, "jwt-filled", Duration::from_secs(3600), now);
            }
            now
        };
        let exchanged = Cell::new(false);
        let exchange = {
            let exchanged = &exchanged;
            move || async move {
                exchanged.set(true);
                Ok((secret("jwt-exchanged"), Duration::from_secs(3600)))
            }
        };
        let verify = |token: SecretString| Ok((token.expose_secret().to_owned(), tenant()));
        let joined = cache
            .reuse_or_exchange(late, false, clock, verify, exchange)
            .await
            .expect("served");
        assert_eq!(
            joined, "jwt-filled",
            "a call that missed just before a fill reuses it"
        );
        assert!(!exchanged.get(), "and exchanges nothing");
    }

    /// A committed credential or scope change of the tenant, delivered as
    /// its authorization notification, evicts its exchanged tokens, so the
    /// next call exchanges again. An eviction delivered while that exchange
    /// is still pending makes its token obsolete: it is neither served nor
    /// cached, and its waiters together with a caller arriving after the
    /// eviction share one successor exchange whose token later calls hit.
    ///
    /// # Panics
    /// Panics when an evicted or obsolete token serves, or the successor is
    /// not shared or cached.
    #[tokio::test]
    async fn gateway_cache_exchange_generation() {
        let cache = Arc::new(GatewayApiKeys::default());
        let exchanges = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let run = || authenticate(&cache, "wyrd_sk_key", None, &exchanges, &release);
        let first = run();
        until(|| exchanges.load(Ordering::SeqCst) == 1).await;
        release.notify_one();
        assert_eq!(first.await.expect("joined").expect("served"), "jwt-1");

        cache.evict_tenant(tenant(), false);
        let waiting = [run(), run()];
        until(|| exchanges.load(Ordering::SeqCst) == 2).await;
        cache.evict_tenant(tenant(), false);
        let current = run();
        release.notify_one();
        until(|| exchanges.load(Ordering::SeqCst) == 3).await;
        release.notify_one();
        for call in waiting.into_iter().chain([current]) {
            assert_eq!(
                call.await.expect("joined").expect("served"),
                "jwt-3",
                "the obsolete jwt-2 never serves"
            );
        }
        let hit = run().await.expect("joined").expect("hit");
        assert_eq!(hit, "jwt-3", "later calls hit the successor");
        assert_eq!(exchanges.load(Ordering::SeqCst), 3);
    }
}
