/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Static-stability credentials caching for AWS clients.
//!
//! `StaticStabilityCache` is the default identity cache for AWS clients (installed by codegen and
//! `aws-config`). It is a retain-always, partition-keyed cache that provides *static stability*: on
//! a failed credential refresh it keeps serving the previously-resolved identity past expiration
//! (subject to backoff), so applications continue signing requests through a credential-source
//! outage. It caches any `Identity` — credentials and bearer tokens alike — and reads its
//! static-stability eligibility from a generic identity property.
//!
//! The `invalidation` submodule carries the auth-failure detection half of invalidation;
//! the cache's `ResolveCachedIdentity::invalidate` is the action half.

pub mod invalidation;

use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::{Credentials, StaticStabilityEligible};
use aws_smithy_async::future::timeout::Timeout;
use aws_smithy_async::rt::sleep::AsyncSleep;
use aws_smithy_runtime_api::box_error::BoxError;
use aws_smithy_runtime_api::client::identity::{
    Identity, IdentityCachePartition, IdentityFuture, ResolveCachedIdentity, ResolveIdentity,
    SharedIdentityCache, SharedIdentityResolver,
};
use aws_smithy_runtime_api::client::runtime_components::{
    RuntimeComponents, RuntimeComponentsBuilder,
};
use aws_smithy_runtime_api::shared::IntoShared;
use aws_smithy_types::config_bag::ConfigBag;
use aws_smithy_types::error::display::DisplayErrorContext;
use aws_smithy_types::retry::RetryConfig;
use aws_smithy_types::timeout::TimeoutConfig;
use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use tracing::Instrument;

// Blocking refresh point before expiration
const DEFAULT_MANDATORY_WINDOW: Duration = Duration::from_secs(60);
// Refresh point before expiry for caching-only (ineligible) identities
const CACHING_ONLY_BUFFER_TIME: Duration = Duration::from_secs(10);
// Credentials without an expiration are refreshed this long after the cache loads them. This
// matches the default of the lazy identity cache.
const NO_EXPIRATION_LIFETIME: Duration = Duration::from_secs(15 * 60);
// Shortest backoff after a failed refresh.
const BACKOFF_MIN_SECS: u64 = 60;
// The longest backoff is half the remaining credential lifetime, kept between these two bounds.
const BACKOFF_UPPER_MIN_SECS: u64 = 90;
const BACKOFF_UPPER_MAX_SECS: u64 = 600;
// Non-recoverable error cache floor + jitter span (1..=5s total).
const ERROR_CACHE_MIN_SECS: u64 = 1;
const ERROR_CACHE_JITTER_SECS: u64 = 4;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(3100);

// NOTE: `pessimistic_load_timeout` below is deliberately duplicated from
// `aws_smithy_runtime::client::identity::cache::lazy::pessimistic_load_timeout` rather than
// imported, to avoid the one-way `pub` API exposure.
//
// Derive a pessimistic load timeout from the configured retry/timeout so the source's own retries
// can finish before the cache kills the future.
fn pessimistic_load_timeout(config_bag: &ConfigBag) -> Duration {
    let retry_config = config_bag
        .load::<RetryConfig>()
        .cloned()
        .unwrap_or_else(RetryConfig::standard);
    let timeout_config = config_bag
        .load::<TimeoutConfig>()
        .cloned()
        .unwrap_or_else(TimeoutConfig::disabled);

    let attempts = retry_config.max_attempts();
    let initial_backoff = retry_config.initial_backoff().as_secs_f64();
    let max_backoff = retry_config.max_backoff().as_secs_f64();

    // Worst-case total backoff: sum of min(initial * 2^i, max_backoff) for each retry.
    let total_backoff: f64 = (0..attempts.saturating_sub(1))
        .map(|i| (initial_backoff * 2.0_f64.powi(i as i32)).min(max_backoff))
        .sum();

    // Per-attempt ceiling: connect_timeout (floored at the default, doubled to approximate a full
    // attempt) or operation_attempt_timeout when larger.
    let connect = timeout_config
        .connect_timeout()
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT)
        .max(DEFAULT_CONNECT_TIMEOUT)
        .as_secs_f64();
    let attempt_ceiling = timeout_config
        .operation_attempt_timeout()
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let per_attempt = (connect * 2.0).max(attempt_ceiling);
    let total_attempts = attempts as f64 * per_attempt;

    // Floor: at least one attempt's worth of budget even if max_attempts is 0.
    let computed = total_backoff + total_attempts;
    Duration::from_secs_f64(computed.max(per_attempt))
}

type NonRecoverablePredicate = Arc<dyn Fn(&BoxError) -> bool + Send + Sync>;

/// The default identity cache for AWS clients: retain-always, partition-keyed, static-stability.
///
/// See the [module docs](self). Build one with [`StaticStabilityCache::builder`].
pub struct StaticStabilityCache {
    partitions: RwLock<HashMap<IdentityCachePartition, Arc<Partition>>>,
    load_timeout: Option<Duration>,
    non_recoverable: Option<NonRecoverablePredicate>,
    // Tests only, `None` in production (jittered backoff scaled by remaining lifetime).
    backoff_override: Option<Duration>,
    // Tests only, `None` in production (advisory window from the lifetime table).
    advisory_window_override: Option<Duration>,
}

impl fmt::Debug for StaticStabilityCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticStabilityCache")
            .field("load_timeout", &self.load_timeout)
            .field(
                "non_recoverable",
                &self.non_recoverable.as_ref().map(|_| "<predicate>"),
            )
            .finish()
    }
}

impl StaticStabilityCache {
    /// Returns a builder for [`StaticStabilityCache`].
    pub fn builder() -> StaticStabilityCacheBuilder {
        StaticStabilityCacheBuilder::default()
    }

    fn new(load_timeout: Option<Duration>) -> Self {
        Self {
            partitions: RwLock::new(HashMap::new()),
            load_timeout,
            non_recoverable: Some(Arc::new(aws_non_recoverable)),
            backoff_override: None,
            advisory_window_override: None,
        }
    }

    // Test-only overrides for the otherwise non-configurable refresh backoff and advisory window.
    #[cfg(test)]
    fn with_overrides(
        mut self,
        backoff_override: Option<Duration>,
        advisory_window_override: Option<Duration>,
    ) -> Self {
        self.backoff_override = backoff_override;
        self.advisory_window_override = advisory_window_override;
        self
    }

    // Get-or-create the per-source partition.
    // Read-mostly: the hit path takes only a shared read lock.
    fn partition(&self, key: IdentityCachePartition) -> Arc<Partition> {
        if let Some(p) = self.partitions.read().unwrap().get(&key).cloned() {
            return p;
        }
        // Unbounded: a client-level cache sees only its configured resolvers (a small, static set),
        // and per-operation `config_override` uses its own cache — so partitions don't grow with
        // request volume. `entry` also collapses the check-then-insert race with another writer.
        self.partitions
            .write()
            .unwrap()
            .entry(key)
            .or_insert_with(|| Arc::new(Partition::default()))
            .clone()
    }

    fn snapshot_partitions(&self) -> Vec<Arc<Partition>> {
        self.partitions.read().unwrap().values().cloned().collect()
    }

    // Refresh a partition from the source, then commit (success) or serve-cached/back-off/raise
    // (failure). The source `.await` is held under the async `refresh_gate` only (acquired by the
    // caller); the sync `state` lock is taken only for the brief snapshot/commit sections.
    async fn refresh(
        &self,
        part: &Partition,
        resolver: &SharedIdentityResolver,
        runtime_components: &RuntimeComponents,
        config_bag: &ConfigBag,
    ) -> Result<Identity, BoxError> {
        // Non-recoverable error cache: if a terminal failure is still cached, re-raise it without
        // contacting the source, so a caller looping on the error cannot hammer the source. Checked
        // here — the caller already holds the refresh gate — before any source call.
        {
            let st = part.state.lock().unwrap();
            if let (Some(err), Some(expires_at)) = (&st.cached_error, st.cached_error_expires_at) {
                if runtime_components.time_source().expect("validated").now() < expires_at {
                    return Err(err.clone().into());
                }
            }
        }

        let prev = part.state.lock().unwrap().cached.clone();

        let sleep_impl = runtime_components.sleep_impl().expect("validated");
        let load_timeout = self
            .load_timeout
            .unwrap_or_else(|| pessimistic_load_timeout(config_bag));
        let timeout_future = sleep_impl.sleep(load_timeout);
        let resolved: Result<Identity, BoxError> = async move {
            match Timeout::new(
                resolver.resolve_identity(runtime_components, config_bag),
                timeout_future,
            )
            .await
            {
                Ok(result) => result,
                // Timeout: converts a *hung* source into a serve-cached decision (recoverable).
                Err(_elapsed) => {
                    Err(format!("credential resolution timed out after {:?}", load_timeout).into())
                }
            }
        }
        .instrument(tracing::debug_span!("load_identity"))
        .await;

        // The source call may have taken a while (up to the load timeout), so read `now` fresh from
        // the (validated) runtime time source rather than a pre-await value.
        let now = runtime_components.time_source().expect("validated").now();

        // A response that `refresh_failure` rejects is a failed refresh. The cache keeps the cached
        // credentials and applies the refresh backoff.
        //
        // The cache reads the state after the source call returns. If `invalidate` records a
        // rejection during the call, the rejection applies to this refresh.
        let refreshed =
            resolved.and_then(
                |id| match part.state.lock().unwrap().refresh_failure(&id, now) {
                    Some(reason) => Err(reason.into()),
                    None => Ok(id),
                },
            );

        match refreshed {
            Ok(id) => {
                let mut st = part.state.lock().unwrap();
                st.cached = Some(id.clone());
                match id.expiration() {
                    Some(expiry) => {
                        st.expiration = Some(expiry);
                        if eligible(&id) {
                            // Static-stability overlay: advisory + mandatory windows.
                            let advisory_window = self
                                .advisory_window_override
                                .unwrap_or_else(|| advisory_window_for(lifetime(expiry, now)));
                            st.advisory_at = Some(sub(expiry, advisory_window));
                            st.mandatory_at = Some(sub(expiry, DEFAULT_MANDATORY_WINDOW));
                        } else {
                            // Ineligible (custom/process): a single caching-only window at expiry.
                            let at = sub(expiry, CACHING_ONLY_BUFFER_TIME);
                            st.advisory_at = Some(at);
                            st.mandatory_at = Some(at);
                        }
                    }
                    // Credentials without an expiration keep the lazy identity cache's behavior. A
                    // blocking refresh runs `NO_EXPIRATION_LIFETIME` after the cache loads them.
                    None => {
                        let at = now + NO_EXPIRATION_LIFETIME;
                        st.expiration = None;
                        st.advisory_at = Some(at);
                        st.mandatory_at = Some(at);
                    }
                }
                st.next_refresh_allowed_at = None; // clear backoff
                st.cached_error = None; // a success clears any cached terminal error
                st.cached_error_expires_at = None;
                st.rejected = None;
                Ok(id)
            }
            Err(err) => {
                // A rejection recorded during the source call expires the cached credentials, so
                // the backoff is the one for credentials with no lifetime left.
                part.state.lock().unwrap().expire_if_rejected(now);
                // A non-recoverable error raises immediately — before backoff and before
                // serve-cached. A source-expired error is non-recoverable unless the cache serves
                // valid credentials.
                let non_recoverable = self.non_recoverable.as_ref().is_some_and(|p| p(&err))
                    || (aws_source_expired(&err)
                        && !part.state.lock().unwrap().serves_valid(prev.as_ref(), now));
                if non_recoverable {
                    // Cache the terminal error for a short, jittered window so repeat callers are
                    // served it without another source call; still raise it to this caller now.
                    let cached = CachedNonRecoverableError(Arc::from(err));
                    {
                        let mut st = part.state.lock().unwrap();
                        st.cached_error = Some(cached.clone());
                        st.cached_error_expires_at = Some(now + jittered_error_cache());
                    }
                    return Err(cached.into());
                }
                let mut st = part.state.lock().unwrap();
                // Backoff AND serve-stale are BOTH static stability — gated on eligibility.
                match prev {
                    // Credentials without an expiration keep the lazy identity cache's behavior,
                    // which returns the error of a failed refresh.
                    Some(c) if c.expiration().is_none() => Err(err),
                    Some(c) if eligible(&c) => {
                        let remaining = st
                            .expiration
                            .map(|exp| lifetime(exp, now))
                            .unwrap_or_default();
                        let backoff = self
                            .backoff_override
                            .unwrap_or_else(|| jittered_backoff(remaining));
                        st.next_refresh_allowed_at = Some(now + backoff);
                        tracing::warn!(
                            "Credential refresh failed: {}. The SDK will continue using cached \
                             credentials. A refresh of these credentials will be attempted again \
                             after {} seconds.",
                            DisplayErrorContext(&*err),
                            backoff.as_secs()
                        );
                        Ok(c)
                    }
                    // Ineligible: serve only if still valid, else raise.
                    Some(c) if !expired(st.expiration, now) => Ok(c),
                    _ => Err(err),
                }
            }
        }
    }
}

impl ResolveCachedIdentity for StaticStabilityCache {
    fn validate_base_client_config(
        &self,
        runtime_components: &RuntimeComponentsBuilder,
        _cfg: &ConfigBag,
    ) -> Result<(), BoxError> {
        validate(
            runtime_components.time_source().is_some(),
            runtime_components.sleep_impl().is_some(),
        )
    }

    fn validate_final_config(
        &self,
        runtime_components: &RuntimeComponents,
        _cfg: &ConfigBag,
    ) -> Result<(), BoxError> {
        validate(
            runtime_components.time_source().is_some(),
            runtime_components.sleep_impl().is_some(),
        )
    }

    fn resolve_cached_identity<'a>(
        &'a self,
        resolver: SharedIdentityResolver,
        runtime_components: &'a RuntimeComponents,
        config_bag: &'a ConfigBag,
    ) -> IdentityFuture<'a> {
        IdentityFuture::new(async move {
            let now = runtime_components.time_source().expect("validated").now();
            let part = self.partition(resolver.cache_partition());

            // 1) snapshot + classify under the SYNC lock — no `.await` held
            let decision = { classify(&part.state.lock().unwrap(), now) };

            match decision {
                // Valid or backed-off: serve cached, no source contact.
                Decision::Valid(id) | Decision::RateLimited(id) => Ok(id),
                // Advisory: refresh only if we win the gate, else serve cached now.
                Decision::Advisory(cached) => match part.refresh_gate.try_lock() {
                    Ok(_permit) => {
                        self.refresh(&part, &resolver, runtime_components, config_bag)
                            .await
                    }
                    Err(_) => Ok(cached),
                },
                // Mandatory (incl. expired): block on the gate, then reuse an in-flight result
                // if another task refreshed while we waited.
                Decision::Mandatory => {
                    let _permit = part.refresh_gate.lock().await;
                    // Apply a rejection recorded while another task held the gate.
                    part.state.lock().unwrap().expire_if_rejected(now);
                    if let Some(id) = part.recheck(now) {
                        return Ok(id);
                    }
                    self.refresh(&part, &resolver, runtime_components, config_bag)
                        .await
                }
                // Initial fetch: block on the gate, then reuse whatever another task cached during
                // the wait, even when it is already expired. The source then sees one call.
                Decision::Initial => {
                    let _permit = part.refresh_gate.lock().await;
                    // Apply a rejection recorded while another task held the gate.
                    let reuse = {
                        let mut st = part.state.lock().unwrap();
                        st.expire_if_rejected(now);
                        st.initial_fetch_result()
                    };
                    if let Some(id) = reuse {
                        return Ok(id);
                    }
                    // A service rejected the fetched identity while this task waited. Take the
                    // mandatory path, so a refresh backoff still applies.
                    if let Some(id) = part.recheck(now) {
                        return Ok(id);
                    }
                    self.refresh(&part, &resolver, runtime_components, config_bag)
                        .await
                }
            }
        })
    }

    fn invalidate(
        &self,
        rejected: &Identity,
        runtime_components: &RuntimeComponents,
        _cfg: &ConfigBag,
    ) {
        for part in self.snapshot_partitions() {
            let mut st = part.state.lock().unwrap();
            // A rejection of an identity that the cache no longer holds is stale and is ignored.
            if !st
                .cached
                .as_ref()
                .is_some_and(|c| same_stable_id(c, rejected))
            {
                continue;
            }
            st.rejected = Some(rejected.clone());
            // While a refresh holds the gate, the cache only records the rejection, and callers
            // keep getting the cached credentials. That refresh, or the next task to get the
            // gate, applies the record.
            if let Ok(_permit) = part.refresh_gate.try_lock() {
                let now = runtime_components.time_source().expect("validated").now();
                st.expire_if_rejected(now);
            }
            drop(st);
            // A token-backed provider such as Login returns its cached token until that token
            // nears expiry. The hook tells it which identity was rejected, so its next call
            // obtains a new one.
            if let Some(eligible) = rejected.property::<StaticStabilityEligible>() {
                eligible.notify_invalidated(rejected);
            }
            break; // an identity is cached in exactly one partition
        }
    }
}

// One cache slot per credential source (per `IdentityCachePartition`).
#[derive(Debug, Default)]
struct Partition {
    // Guards the synchronous snapshot/commit sections. NEVER held across `.await`.
    state: Mutex<CachedState>,
    // Async single-flight gate for the source call. Held across `.await`.
    refresh_gate: tokio::sync::Mutex<()>,
}

impl Partition {
    // Re-classify after acquiring the gate: another task may have refreshed while we waited.
    fn recheck(&self, now: SystemTime) -> Option<Identity> {
        let st = self.state.lock().unwrap();
        match classify(&st, now) {
            Decision::Valid(id) | Decision::RateLimited(id) => Some(id),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct CachedState {
    // Retain-always; only ever *replaced* on success, never cleared.
    cached: Option<Identity>,
    expiration: Option<SystemTime>,
    // Non-blocking refresh point.
    advisory_at: Option<SystemTime>,
    // Blocking refresh point (<= expiration).
    mandatory_at: Option<SystemTime>,
    // Backoff gate after a failed refresh.
    next_refresh_allowed_at: Option<SystemTime>,
    // Short-lived, jittered cache of a non-recoverable error, re-raised to repeat callers.
    cached_error: Option<CachedNonRecoverableError>,
    cached_error_expires_at: Option<SystemTime>,
    // Holds the cached identity that a service rejected. A refresh that returns an identity with
    // the same stable identifier is a failed refresh. A successful refresh clears this field.
    rejected: Option<Identity>,
}

impl CachedState {
    // Applies a recorded rejection when it matches the cached identity. The caller holds the
    // refresh gate.
    fn expire_if_rejected(&mut self, now: SystemTime) {
        let (Some(cached), Some(rejected)) = (&self.cached, &self.rejected) else {
            return;
        };
        if !same_stable_id(cached, rejected) {
            return;
        }
        // Send the next resolution through the mandatory path. classify() reads advisory_at and
        // mandatory_at, so set them to the epoch, a time that has passed. `cached` stays in place
        // for static stability.
        self.expiration = Some(SystemTime::UNIX_EPOCH);
        self.advisory_at = Some(SystemTime::UNIX_EPOCH);
        self.mandatory_at = Some(SystemTime::UNIX_EPOCH);
        // A backoff that the cache set while the credentials had lifetime left can last up to 10
        // minutes. After the rejection, the credentials have no lifetime left. The cache shortens a
        // backoff with more than 90 seconds left to 60 to 90 seconds.
        let cap = now + Duration::from_secs(BACKOFF_UPPER_MIN_SECS);
        if self.next_refresh_allowed_at.is_some_and(|t| t > cap) {
            self.next_refresh_allowed_at = Some(now + jittered_backoff(Duration::ZERO));
        }
    }

    // Returns whether `prev`, the identity cached before a refresh, is eligible and has not
    // expired. `expire_if_rejected` expires a rejected identity, so a rejected identity is not
    // valid.
    fn serves_valid(&self, prev: Option<&Identity>, now: SystemTime) -> bool {
        prev.is_some_and(eligible) && !expired(self.expiration, now)
    }

    // Returns the reason that a refresh response is a failed refresh, or `None` when the cache
    // accepts the response.
    fn refresh_failure(&self, id: &Identity, now: SystemTime) -> Option<&'static str> {
        const EXPIRED: &str = "credential source returned already-expired credentials";
        let returned_expired = expired(id.expiration(), now);

        // Custom and process providers keep their existing behavior. Only an expired response
        // fails.
        if !eligible(id) {
            return returned_expired.then_some(EXPIRED);
        }
        // On the initial fetch, the cache has no other credentials to serve. The cache stores the
        // response, even an expired one, and the next resolution refreshes expired credentials
        // through the mandatory refresh path.
        let Some(cached) = &self.cached else {
            return None;
        };
        if returned_expired {
            return Some(EXPIRED);
        }
        // After an invalidation, a source such as IMDS can keep returning the credentials that
        // the service rejected until they rotate.
        if self
            .rejected
            .as_ref()
            .is_some_and(|r| same_stable_id(r, id))
        {
            return Some("credential source returned the credentials a service rejected");
        }
        // The refresh windows and the refresh backoff come from the expiration. Credentials
        // obtained without an expiration keep that behavior for their whole lifetime. A response
        // that drops the expiration of cached credentials that had one is a failed refresh.
        if id.expiration().is_none() && cached.expiration().is_some() {
            return Some("credential source returned credentials without an expiration");
        }
        None
    }

    // Returns the identity that a caller waiting on the initial fetch can reuse, even if it is
    // already expired. `refresh` stores the identity's own expiration and `invalidate` replaces
    // it, so a mismatch means a service rejected the identity after the fetch.
    fn initial_fetch_result(&self) -> Option<Identity> {
        let id = self.cached.as_ref()?;
        if self.expiration != id.expiration() {
            return None;
        }
        Some(id.clone())
    }
}

enum Decision {
    Valid(Identity),
    RateLimited(Identity),
    Advisory(Identity),
    Mandatory,
    Initial,
}

fn classify(st: &CachedState, now: SystemTime) -> Decision {
    let Some(id) = st.cached.clone() else {
        return Decision::Initial;
    };
    if matches!(st.advisory_at, Some(a) if now < a) {
        return Decision::Valid(id);
    }
    // Backoff gate sits AFTER Valid, BEFORE the advisory/mandatory split so an
    // expired-but-backed-off credential is served without contacting the source.
    if matches!(st.next_refresh_allowed_at, Some(t) if now < t) {
        return Decision::RateLimited(id);
    }
    match st.mandatory_at {
        Some(m) if now < m => Decision::Advisory(id),
        _ => Decision::Mandatory, // at/after mandatory_at, includes past-expiry
    }
}

fn eligible(id: &Identity) -> bool {
    id.property::<StaticStabilityEligible>().is_some()
}

// Returns true when two identities share a stable identifier. For AWS credentials that is the
// access key ID. Other identity types, such as bearer tokens, have no stable identifier. Such an
// identity matches only itself.
fn same_stable_id(a: &Identity, b: &Identity) -> bool {
    match (a.data::<Credentials>(), b.data::<Credentials>()) {
        (Some(ca), Some(cb)) => ca.access_key_id() == cb.access_key_id(),
        _ => a.ptr_eq(b),
    }
}

fn expired(expiration: Option<SystemTime>, now: SystemTime) -> bool {
    matches!(expiration, Some(exp) if exp <= now)
}

fn sub(t: SystemTime, d: Duration) -> SystemTime {
    t.checked_sub(d).unwrap_or(t)
}

fn lifetime(expiry: SystemTime, now: SystemTime) -> Duration {
    expiry.duration_since(now).unwrap_or_default()
}

// Advisory window tiers, selected by remaining credential lifetime:
// `<= 20min -> 5min`, `> 20min && < 90min -> 15min`, `>= 90min -> 60min`.
fn advisory_window_for(lifetime: Duration) -> Duration {
    if lifetime <= Duration::from_secs(20 * 60) {
        Duration::from_secs(5 * 60)
    } else if lifetime < Duration::from_secs(90 * 60) {
        Duration::from_secs(15 * 60)
    } else {
        Duration::from_secs(60 * 60)
    }
}

// Uniformly random backoff from `BACKOFF_MIN_SECS` up to `backoff_upper_secs(remaining)`.
fn jittered_backoff(remaining: Duration) -> Duration {
    Duration::from_secs(fastrand::u64(
        BACKOFF_MIN_SECS..=backoff_upper_secs(remaining),
    ))
}

// Half the remaining credential lifetime, kept between 90 and 600 seconds. Credentials close to
// expiring, or already expired, get a short backoff so the cache retries them sooner.
fn backoff_upper_secs(remaining: Duration) -> u64 {
    (remaining.as_secs() / 2).clamp(BACKOFF_UPPER_MIN_SECS, BACKOFF_UPPER_MAX_SECS)
}

fn jittered_error_cache() -> Duration {
    Duration::from_secs(ERROR_CACHE_MIN_SECS + fastrand::u64(0..=ERROR_CACHE_JITTER_SECS))
}

#[derive(Clone, Debug)]
struct CachedNonRecoverableError(Arc<dyn Error + Send + Sync>);

impl fmt::Display for CachedNonRecoverableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "non-recoverable identity resolution error")
    }
}

impl Error for CachedNonRecoverableError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.0.as_ref())
    }
}

// Default non-recoverable predicate injected into the cache by the AWS layer: a terminal
// `CredentialsError::NonRecoverable` anywhere in the source chain bypasses backoff and static
// stability. Providers such as `ChainProvider` wrap the base-provider error, so walk the chain
// rather than inspecting only the outermost error.
// Returns whether a `CredentialsError::SourceExpired` is anywhere in the source chain. The error is
// recoverable while the cache serves valid credentials, and non-recoverable otherwise.
fn aws_source_expired(err: &BoxError) -> bool {
    let mut source: Option<&(dyn Error + 'static)> = Some(&**err);
    while let Some(e) = source {
        if matches!(
            e.downcast_ref::<CredentialsError>(),
            Some(CredentialsError::SourceExpired(_))
        ) {
            return true;
        }
        source = e.source();
    }
    false
}

fn aws_non_recoverable(err: &BoxError) -> bool {
    let mut source: Option<&(dyn Error + 'static)> = Some(&**err);
    while let Some(e) = source {
        if e.downcast_ref::<CredentialsError>()
            .is_some_and(CredentialsError::is_non_recoverable)
        {
            return true;
        }
        source = e.source();
    }
    false
}

fn validate(has_time_source: bool, has_sleep_impl: bool) -> Result<(), BoxError> {
    if !has_time_source {
        return Err("StaticStabilityCache requires a time source to be configured".into());
    }
    if !has_sleep_impl {
        return Err(
            "StaticStabilityCache requires an async sleep implementation to be configured".into(),
        );
    }
    Ok(())
}

/// Builder for [`StaticStabilityCache`].
#[derive(Clone, Debug, Default)]
pub struct StaticStabilityCacheBuilder {
    load_timeout: Option<Duration>,
}

impl StaticStabilityCacheBuilder {
    /// Sets the timeout bounding a single credential-source resolution. When unset, a default
    /// timeout is derived from the configured retry/timeout.
    pub fn load_timeout(mut self, load_timeout: Duration) -> Self {
        self.load_timeout = Some(load_timeout);
        self
    }

    /// Builds a [`SharedIdentityCache`] wrapping the configured [`StaticStabilityCache`].
    pub fn build(self) -> SharedIdentityCache {
        StaticStabilityCache::new(self.load_timeout).into_shared()
    }
}

#[cfg(test)]
impl StaticStabilityCache {
    // Advisory window (expiration - advisory_at) of the sole partition, for suite assertions.
    fn advisory_window(&self) -> Option<Duration> {
        let parts = self.partitions.read().unwrap();
        let part = parts.values().next()?;
        let st = part.state.lock().unwrap();
        match (st.expiration, st.advisory_at) {
            (Some(exp), Some(adv)) => exp.duration_since(adv).ok(),
            _ => None,
        }
    }

    // Whether the refresh backoff of the sole partition is still active, the same gate classify()
    // reads to return Decision::RateLimited.
    fn rate_limited(&self, now: SystemTime) -> bool {
        let parts = self.partitions.read().unwrap();
        let Some(part) = parts.values().next() else {
            return false;
        };
        let st = part.state.lock().unwrap();
        matches!(st.next_refresh_allowed_at, Some(t) if now < t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_smithy_async::test_util::tick_advance_sleep::{
        tick_advance_time_and_sleep, TickAdvanceTime,
    };
    use aws_smithy_async::time::TimeSource;
    use serde::Deserialize;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing_test::traced_test;

    // Data-driven execution of the modeled credential-refresh test suite (test-data/). Our
    // implementation diverges from the suite in two spots, handled inline: invalidation matches by
    // pointer identity rather than access key id, and the refresh backoff uses a fixed test value
    // (production jitters it). The configured advisory window is applied via a test-only builder
    // knob. Every struct here denies unknown fields, so a field added to the suite fails to parse
    // and gets asserted.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Scenario {
        id: String,
        documentation: String,
        given: Given,
        steps: Vec<Step>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Given {
        cached_credentials: String,
        access_key_id: Option<String>,
        configured_advisory_window_seconds: Option<u64>,
        refresh_backoff_seconds: Option<u64>,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
    enum Step {
        #[serde(rename_all = "camelCase")]
        GetCredentials {
            response: Option<String>,
            lifetime_seconds: Option<u64>,
            documentation: Option<String>,
            expected: Expected,
        },
        #[serde(rename_all = "camelCase")]
        Invalidate {
            rejected_access_key_id: String,
        },
        AdvanceTime {
            seconds: u64,
        },
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Expected {
        result: String,
        source_contacted: bool,
        rate_limited: bool,
        advisory_window_seconds: Option<u64>,
    }

    const SUITE: &str = include_str!("../test-data/credential-refresh-tests.json");
    // Seed lifetime 60min -> advisory_at=2700, mandatory_at=3540, expiry=3600.
    const SEED_LIFE: u64 = 3600;

    async fn source_get(
        cache: &StaticStabilityCache,
        resolver: &SharedIdentityResolver,
        rc: &RuntimeComponents,
        cfg: &ConfigBag,
        contacts: &AtomicUsize,
    ) -> (Result<Identity, BoxError>, bool) {
        let before = contacts.load(Ordering::SeqCst);
        let r = cache
            .resolve_cached_identity(resolver.clone(), rc, cfg)
            .await;
        (r, contacts.load(Ordering::SeqCst) > before)
    }

    async fn run_scenario(s: &Scenario) {
        let doc = format!("{} ({})", s.id, s.documentation);
        let doc = doc.as_str();
        let seeded = s.given.cached_credentials != "none";
        // Place the seeded credential in the requested window (seed lifetime 3600).
        let start = match s.given.cached_credentials.as_str() {
            "valid" => 1000,
            "advisory" => 3000,
            "mandatory" => 3550,
            "expired" => 3700,
            "none" => 0,
            other => panic!("{doc}: unknown cachedCredentials {other:?}"),
        };

        // Pre-walk the steps to build the source queue in order and assign ids, computing each
        // response's expiry against the clock at that step. `step_ids` holds the id of the
        // credentials each step's response returns.
        let mut queue: Vec<Result<Identity, BoxError>> = Vec::new();
        if seeded {
            queue.push(Ok(identity(1, SEED_LIFE, true)));
        }
        let mut next_id = 1u32;
        // Holds the id of the last fresh response. A `sameCredentials` step returns that id again.
        let mut last_fresh_id = 1u32;
        let mut step_ids: Vec<Option<u32>> = Vec::new();
        let mut clk = start;
        for step in &s.steps {
            let mut step_id = None;
            match step {
                Step::AdvanceTime { seconds } => clk += seconds,
                Step::GetCredentials {
                    response,
                    lifetime_seconds,
                    ..
                } => match response.as_deref() {
                    Some("freshCredentials") => {
                        next_id += 1;
                        step_id = Some(next_id);
                        last_fresh_id = next_id;
                        let life = lifetime_seconds.unwrap_or(SEED_LIFE);
                        queue.push(Ok(identity(next_id, clk + life, true)));
                    }
                    Some("sameCredentials") => {
                        // Returns a new identity that has the cached access key ID and has not
                        // expired.
                        let life = lifetime_seconds.unwrap_or(SEED_LIFE);
                        queue.push(Ok(identity(last_fresh_id, clk + life, true)));
                    }
                    Some("staleCredentials") => {
                        next_id += 1;
                        step_id = Some(next_id);
                        queue.push(Ok(identity(next_id, clk, true))); // expiry <= now
                    }
                    Some("error") => queue.push(Err("recoverable".into())),
                    Some("nonRecoverableError") => {
                        queue.push(Err(CredentialsError::non_recoverable("terminal").into()))
                    }
                    Some(other) => panic!("{doc}: unknown response {other:?}"),
                    None => {}
                },
                Step::Invalidate { .. } => {}
            }
            step_ids.push(step_id);
        }

        // Build an isolated harness: a concrete cache (for internal accessors) with a
        // fixed backoff.
        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let contacts = Arc::new(AtomicUsize::new(0));
        let resolver = SharedIdentityResolver::new(MockSource {
            results: Mutex::new(queue),
            contacts: contacts.clone(),
        });
        let cache = StaticStabilityCache::new(None).with_overrides(
            s.given.refresh_backoff_seconds.map(Duration::from_secs),
            s.given
                .configured_advisory_window_seconds
                .map(Duration::from_secs),
        );
        let cfg = ConfigBag::base();

        // Establish the given-state: fetch once to cache the seed, then move into the window.
        let mut cached_id = 1u32;
        let mut served: Option<Identity> = None;
        if seeded {
            let (r, _) = source_get(&cache, &resolver, &components, &cfg, &contacts).await;
            served = Some(r.expect("seed fetch"));
            time.tick(Duration::from_secs(start)).await;
        }

        // Execute the steps.
        for (step, step_id) in s.steps.iter().zip(&step_ids) {
            match step {
                Step::AdvanceTime { seconds } => {
                    time.tick(Duration::from_secs(*seconds)).await;
                }
                Step::Invalidate {
                    rejected_access_key_id,
                } => {
                    // The harness caches AKID-1 for any `given` key. A rejection of the given key
                    // invalidates the served identity. A rejection of any other key uses AKID-999.
                    // The cache does not hold AKID-999, so that call changes nothing.
                    if s.given.access_key_id.as_deref() == Some(rejected_access_key_id.as_str()) {
                        cache.invalidate(
                            served.as_ref().expect("a served identity"),
                            &components,
                            &cfg,
                        );
                    } else {
                        cache.invalidate(&identity(999, SEED_LIFE, true), &components, &cfg);
                    }
                }
                Step::GetCredentials {
                    expected,
                    documentation,
                    ..
                } => {
                    // A step carries its own documentation once a scenario has several of them.
                    let doc = match documentation {
                        Some(d) => format!("{doc} / {d}"),
                        None => doc.to_string(),
                    };
                    let doc = doc.as_str();
                    // rateLimited describes this call, so read the gate before it runs: a refresh
                    // that fails during the call sets the backoff on the way out.
                    let limited = cache.rate_limited(time.now());
                    let (r, contacted) =
                        source_get(&cache, &resolver, &components, &cfg, &contacts).await;
                    assert_eq!(
                        contacted, expected.source_contacted,
                        "{doc}: sourceContacted"
                    );
                    // sourceContacted alone says no call went out. rateLimited says the backoff is
                    // why, so this assertion tells a backed-off credential from a fresh one.
                    assert_eq!(limited, expected.rate_limited, "{doc}: rateLimited");
                    match expected.result.as_str() {
                        "cachedCredentials" => {
                            let got = r.expect("cachedCredentials");
                            assert_eq!(id_of(&got), cached_id, "{doc}: cached id");
                            served = Some(got);
                        }
                        "newCredentials" => {
                            let got = r.expect("newCredentials");
                            cached_id = step_id.unwrap_or_else(|| {
                                panic!("{doc}: newCredentials needs a response")
                            });
                            assert_eq!(id_of(&got), cached_id, "{doc}: new id");
                            served = Some(got);
                        }
                        "noCredentialsError" => assert!(r.is_err(), "{doc}: noCredentialsError"),
                        "nonRecoverableError" => {
                            let Err(e) = r else {
                                panic!("{doc}: expected nonRecoverableError");
                            };
                            // The error may be the cache's `CachedNonRecoverableError` wrapper, so
                            // check the source chain (the same detection the cache uses).
                            assert!(aws_non_recoverable(&e), "{doc}: nonRecoverableError");
                        }
                        other => panic!("{doc}: unknown result {other:?}"),
                    }
                    if let Some(w) = expected.advisory_window_seconds {
                        assert_eq!(
                            cache.advisory_window(),
                            Some(Duration::from_secs(w)),
                            "{doc}: advisoryWindowSeconds"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn test_suite() {
        let scenarios: Vec<Scenario> = serde_json::from_str(SUITE).expect("valid suite json");
        assert_eq!(scenarios.len(), 26, "expected the full modeled suite");
        for s in &scenarios {
            run_scenario(s).await;
        }
    }

    fn epoch(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    // Build an identity with a distinguishing id, an absolute expiration, and (optionally) the
    // static-stability eligibility marker.
    fn identity(id: u32, expiry_secs: u64, eligible: bool) -> Identity {
        identity_expiring_at(id, Some(epoch(expiry_secs)), eligible)
    }

    // The access key ID is `AKID-<id>`, so two identities with the same id share a key.
    fn identity_expiring_at(id: u32, expiry: Option<SystemTime>, eligible: bool) -> Identity {
        let mut creds = Credentials::new(format!("AKID-{id}"), "secret", None, expiry, "test");
        if eligible {
            creds.set_property(StaticStabilityEligible::default());
        }
        Identity::from(creds)
    }

    fn id_of(identity: &Identity) -> u32 {
        identity
            .data::<Credentials>()
            .and_then(|creds| creds.access_key_id().strip_prefix("AKID-"))
            .and_then(|id| id.parse().ok())
            .expect("a test identity")
    }

    // Mock credential source: returns queued results in order and counts how many times it is
    // actually contacted (so tests can assert `sourceContacted`).
    #[derive(Debug)]
    struct MockSource {
        results: Mutex<Vec<Result<Identity, BoxError>>>,
        contacts: Arc<AtomicUsize>,
    }

    impl ResolveIdentity for MockSource {
        fn resolve_identity<'a>(
            &'a self,
            _rc: &'a RuntimeComponents,
            _cfg: &'a ConfigBag,
        ) -> IdentityFuture<'a> {
            self.contacts.fetch_add(1, Ordering::SeqCst);
            let mut list = self.results.lock().unwrap();
            let next = if list.is_empty() {
                Err("mock source: no more results".into())
            } else {
                list.remove(0)
            };
            IdentityFuture::ready(next)
        }
    }

    struct Harness {
        cache: SharedIdentityCache,
        resolver: SharedIdentityResolver,
        components: RuntimeComponents,
        config_bag: ConfigBag,
        time: TickAdvanceTime,
        contacts: Arc<AtomicUsize>,
    }

    impl Harness {
        fn new(results: Vec<Result<Identity, BoxError>>) -> Self {
            let (time, sleep) = tick_advance_time_and_sleep();
            let components = RuntimeComponentsBuilder::for_tests()
                .with_time_source(Some(time.clone()))
                .with_sleep_impl(Some(sleep))
                .build()
                .unwrap();
            let contacts = Arc::new(AtomicUsize::new(0));
            let resolver = SharedIdentityResolver::new(MockSource {
                results: Mutex::new(results),
                contacts: contacts.clone(),
            });
            Self {
                cache: StaticStabilityCache::builder().build(),
                resolver,
                components,
                config_bag: ConfigBag::base(),
                time,
                contacts,
            }
        }

        // One `getCredentials` step: returns the result and whether the source was contacted.
        async fn get(&self) -> (Result<Identity, BoxError>, bool) {
            let before = self.contacts.load(Ordering::SeqCst);
            let result = self
                .cache
                .resolve_cached_identity(self.resolver.clone(), &self.components, &self.config_bag)
                .await;
            let contacted = self.contacts.load(Ordering::SeqCst) > before;
            (result, contacted)
        }

        async fn advance_to(&self, secs: u64) {
            let delta = epoch(secs)
                .duration_since(self.time.now())
                .expect("advance_to only moves the clock forward");
            self.time.tick(delta).await;
        }
    }

    // Window selection (advisoryWindowSeconds) by remaining lifetime:
    // <=20min -> 5min, >20 && <90 -> 15min, >=90 -> 60min.
    #[test]
    fn advisory_window_selection() {
        let m = |mins: u64| Duration::from_secs(mins * 60);
        assert_eq!(advisory_window_for(m(10)), m(5));
        assert_eq!(advisory_window_for(m(20)), m(5)); // boundary, inclusive
        assert_eq!(advisory_window_for(m(21)), m(15));
        assert_eq!(advisory_window_for(m(60)), m(15));
        assert_eq!(advisory_window_for(m(89)), m(15));
        assert_eq!(advisory_window_for(m(90)), m(60)); // boundary
        assert_eq!(advisory_window_for(m(6 * 60)), m(60));
    }

    // The JSON suite's determinism relies on this window staying strictly within (0s, 6s): an
    // immediate retry (0s elapsed) must still be cached, and a 6s advance must always clear it.
    #[test]
    fn jittered_error_cache_bounds() {
        for _ in 0..1000 {
            let d = jittered_error_cache();
            assert!(
                (Duration::from_secs(1)..=Duration::from_secs(5)).contains(&d),
                "error-cache window {d:?} out of 1..=5s"
            );
        }
    }

    // A non-recoverable error wrapped by an outer provider error (as `ChainProvider` produces) is
    // still detected by walking the source chain, not just the outermost error.
    #[test]
    fn non_recoverable_walks_source_chain() {
        let wrapped: BoxError = CredentialsError::provider_error(
            CredentialsError::non_recoverable("expired SSO token"),
        )
        .into();
        assert!(
            aws_non_recoverable(&wrapped),
            "a nested NonRecoverable must be detected"
        );

        let recoverable: BoxError = CredentialsError::provider_error("STS 503").into();
        assert!(
            !aws_non_recoverable(&recoverable),
            "no NonRecoverable anywhere in the chain"
        );
    }

    #[test]
    fn cached_non_recoverable_error_is_not_double_printed() {
        use aws_smithy_types::error::display::DisplayErrorContext;

        let err: BoxError = CredentialsError::non_recoverable("terminal").into();
        let rendered = DisplayErrorContext(CachedNonRecoverableError(Arc::from(err))).to_string();

        let inner_msg = "a non-recoverable error occurred while loading credentials";
        assert_eq!(
            rendered.matches(inner_msg).count(),
            1,
            "inner error message should appear exactly once: {rendered}"
        );
        assert!(
            rendered.starts_with("non-recoverable identity resolution error:"),
            "label should prefix the chain: {rendered}"
        );
        assert!(
            rendered.contains("terminal"),
            "underlying cause should be preserved: {rendered}"
        );
    }

    // Ineligible (custom/process) identity: no serve-stale.
    // expected: a failed refresh after expiry raises rather than serving stale.
    #[tokio::test]
    async fn ineligible_error_after_expiry_is_raised() {
        let h = Harness::new(vec![Ok(identity(1, 3600, false)), Err("transient".into())]);
        assert_eq!(id_of(&h.get().await.0.unwrap()), 1);

        h.advance_to(3700).await; // expired
        let (r, _contacted) = h.get().await;
        assert!(
            r.is_err(),
            "ineligible creds must not be served past expiry on failure"
        );
    }

    // A failed refresh applies the real (jittered) backoff: within it the source is not contacted
    // (rate-limited); once it elapses the refresh is retried and succeeds. The JSON suite injects a
    // fixed backoff, so this test exercises `jittered_backoff()`. The credentials are expired at
    // the failed refresh, so the backoff is 60 to 90 seconds.
    #[tokio::test]
    async fn backoff_rate_limits_then_recovers() {
        let h = Harness::new(vec![
            Ok(identity(1, 3600, true)),
            Err("transient".into()),
            Ok(identity(2, 7200, true)),
        ]);
        assert_eq!(id_of(&h.get().await.0.unwrap()), 1);

        h.advance_to(3700).await; // expired -> failed refresh -> serve cached + backoff
        let (r, contacted) = h.get().await;
        assert_eq!(id_of(&r.unwrap()), 1, "failed refresh serves cached");
        assert!(contacted, "a refresh was attempted");

        h.advance_to(3700 + 59).await; // < 60s later: strictly inside the backoff -> rate-limited
        let (r, contacted) = h.get().await;
        assert_eq!(id_of(&r.unwrap()), 1);
        assert!(!contacted, "within backoff: source not contacted");

        h.advance_to(3700 + 91).await; // past the max backoff (90s) -> refresh retried
        let (r, contacted) = h.get().await;
        assert_eq!(
            id_of(&r.unwrap()),
            2,
            "refresh retried once backoff elapsed"
        );
        assert!(contacted);
    }

    // Each row of the backoff table: remaining lifetime -> longest backoff.
    #[test]
    fn backoff_upper_bound_scales_with_remaining_lifetime() {
        for (remaining_secs, upper_secs) in [
            (40 * 60, 600), // 20 minutes or more: 1 to 10 minutes
            (20 * 60, 600),
            (10 * 60, 300), // 10 minutes: 1 to 5 minutes
            (5 * 60, 150),  // 5 minutes: 1 to 2.5 minutes
            (3 * 60, 90),   // 3 minutes or less, including expired: 1 to 1.5 minutes
            (0, 90),
        ] {
            assert_eq!(
                backoff_upper_secs(Duration::from_secs(remaining_secs)),
                upper_secs,
                "remaining {remaining_secs}s"
            );
        }
        for _ in 0..1000 {
            let backoff = jittered_backoff(Duration::ZERO).as_secs();
            assert!((60..=90).contains(&backoff), "backoff {backoff}s");
        }
    }

    // An expired first response is cached and returned. The next call takes the mandatory path
    // and replaces it with fresh credentials.
    #[tokio::test]
    async fn expired_initial_fetch_is_cached_then_refreshed() {
        let h = Harness::new(vec![
            Ok(identity(1, 0, true)), // expiry == now
            Ok(identity(2, 3600, true)),
        ]);
        let (r, contacted) = h.get().await;
        assert_eq!(
            id_of(&r.unwrap()),
            1,
            "expired initial credentials are returned"
        );
        assert!(contacted);

        let (r, contacted) = h.get().await;
        assert_eq!(id_of(&r.unwrap()), 2, "next call refreshes");
        assert!(contacted);
    }

    // Out-of-scope (ineligible) identities keep failing when the first response is expired.
    #[tokio::test]
    async fn expired_initial_fetch_of_ineligible_identity_fails() {
        let h = Harness::new(vec![Ok(identity(1, 0, false))]);
        let (r, contacted) = h.get().await;
        assert!(
            r.is_err(),
            "ineligible expired initial credentials are rejected"
        );
        assert!(contacted);
    }

    #[tokio::test]
    #[traced_test]
    async fn failed_refresh_logs_next_attempt_timing() {
        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let cfg = ConfigBag::base();
        let resolver = SharedIdentityResolver::new(MockSource {
            results: Mutex::new(vec![Ok(identity(1, 3600, true)), Err("transient".into())]),
            contacts: Arc::new(AtomicUsize::new(0)),
        });
        // Pin the backoff so the logged duration is deterministic.
        let cache =
            StaticStabilityCache::new(None).with_overrides(Some(Duration::from_secs(420)), None);

        let seed = cache
            .resolve_cached_identity(resolver.clone(), &components, &cfg)
            .await
            .unwrap();
        assert_eq!(id_of(&seed), 1);

        // Expire the credential so the next resolve triggers a (failing) refresh.
        time.tick(Duration::from_secs(3700)).await;
        let served = cache
            .resolve_cached_identity(resolver.clone(), &components, &cfg)
            .await
            .unwrap();
        assert_eq!(id_of(&served), 1, "failed refresh serves cached");

        assert!(
            logs_contain("Credential refresh failed: transient"),
            "log must include the failure"
        );
        assert!(
            logs_contain("The SDK will continue using cached credentials"),
            "log must say that the cached credentials are used"
        );
        assert!(
            logs_contain("attempted again after 420 seconds"),
            "log must state when the next refresh will be attempted"
        );
    }

    // Credentials without an expiration are refreshed 15 minutes after the cache loads them, as
    // the lazy identity cache does.
    #[tokio::test]
    async fn no_expiry_refreshes_after_15_minutes() {
        let h = Harness::new(vec![
            Ok(identity_expiring_at(1, None, true)),
            Ok(identity_expiring_at(2, None, true)),
        ]);
        assert_eq!(id_of(&h.get().await.0.unwrap()), 1);

        h.advance_to(899).await;
        let (r, contacted) = h.get().await;
        assert!(!contacted);
        assert_eq!(id_of(&r.unwrap()), 1);

        h.advance_to(900).await;
        let (r, contacted) = h.get().await;
        assert!(contacted);
        assert_eq!(id_of(&r.unwrap()), 2);
    }

    // A failed refresh of credentials without an expiration returns the error, as the lazy
    // identity cache does.
    #[tokio::test]
    async fn no_expiry_failed_refresh_raises() {
        let h = Harness::new(vec![
            Ok(identity_expiring_at(1, None, true)),
            Err("transient".into()),
        ]);
        assert_eq!(id_of(&h.get().await.0.unwrap()), 1);

        h.advance_to(900).await;
        let (r, contacted) = h.get().await;
        assert!(contacted);
        assert!(r.is_err());
    }

    // A non-expiring identity still refreshes when invalidated (auth failure) —
    // invalidation is the only refresh trigger for creds without an expiration.
    #[tokio::test]
    async fn no_expiry_refreshes_on_invalidation() {
        let no_expiry = identity_expiring_at(1, None, true);
        let h = Harness::new(vec![Ok(no_expiry), Ok(identity(2, 3600, true))]);

        let served = h.get().await.0.unwrap();
        assert_eq!(id_of(&served), 1);

        // Without invalidation it would never refresh; invalidating the served identity forces it.
        h.cache.invalidate(&served, &h.components, &h.config_bag);

        let (r, contacted) = h.get().await;
        assert_eq!(
            id_of(&r.unwrap()),
            2,
            "invalidation forces a refresh even for a no-expiration identity"
        );
        assert!(contacted);
    }

    // Builds a cache whose refresh fails 3000 seconds into a credential that lasts 3600 seconds.
    // The failed refresh sets a backoff of `backoff_secs`. Returns the cache, the resolver, the
    // runtime components, the clock, the source call counter and the served credentials.
    async fn cache_in_backoff(
        backoff_secs: u64,
    ) -> (
        StaticStabilityCache,
        SharedIdentityResolver,
        RuntimeComponents,
        TickAdvanceTime,
        Arc<AtomicUsize>,
        Identity,
    ) {
        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let contacts = Arc::new(AtomicUsize::new(0));
        let resolver = SharedIdentityResolver::new(MockSource {
            results: Mutex::new(vec![
                Ok(identity(1, 3600, true)),
                Err("transient".into()),
                Ok(identity(2, 7200, true)),
            ]),
            contacts: contacts.clone(),
        });
        let cache = StaticStabilityCache::new(None)
            .with_overrides(Some(Duration::from_secs(backoff_secs)), None);
        let cfg = ConfigBag::base();
        let served = cache
            .resolve_cached_identity(resolver.clone(), &components, &cfg)
            .await
            .unwrap();
        time.tick(Duration::from_secs(3000)).await; // advisory window
        let (r, contacted) = source_get(&cache, &resolver, &components, &cfg, &contacts).await;
        assert!(contacted && r.is_ok(), "failed refresh serves cached");
        assert!(cache.rate_limited(time.now()));
        (cache, resolver, components, time, contacts, served)
    }

    // An invalidation during a backoff with 500 seconds left shortens the backoff to 60 to 90
    // seconds.
    #[tokio::test]
    async fn invalidate_shortens_a_long_backoff() {
        let (cache, resolver, components, time, contacts, served) = cache_in_backoff(500).await;
        let cfg = ConfigBag::base();
        cache.invalidate(&served, &components, &cfg);

        time.tick(Duration::from_secs(59)).await;
        let (_, contacted) = source_get(&cache, &resolver, &components, &cfg, &contacts).await;
        assert!(!contacted, "the shortened backoff still applies");

        time.tick(Duration::from_secs(32)).await; // 91 seconds after the invalidation
        let (r, contacted) = source_get(&cache, &resolver, &components, &cfg, &contacts).await;
        assert!(contacted, "the shortened backoff has ended");
        assert_eq!(id_of(&r.unwrap()), 2);
    }

    // An invalidation keeps a backoff that has 90 seconds or less left.
    #[tokio::test]
    async fn invalidate_keeps_a_short_backoff() {
        let (cache, resolver, components, time, contacts, served) = cache_in_backoff(75).await;
        let cfg = ConfigBag::base();
        cache.invalidate(&served, &components, &cfg);

        time.tick(Duration::from_secs(74)).await;
        let (_, contacted) = source_get(&cache, &resolver, &components, &cfg, &contacts).await;
        assert!(!contacted, "the 75-second backoff is unchanged");
    }

    // An invalidation with no active backoff does not add a backoff.
    #[tokio::test]
    async fn invalidate_adds_no_backoff() {
        let h = Harness::new(vec![
            Ok(identity(1, 3600, true)),
            Ok(identity(2, 7200, true)),
        ]);
        let served = h.get().await.0.unwrap();
        h.cache.invalidate(&served, &h.components, &h.config_bag);

        let (r, contacted) = h.get().await;
        assert!(contacted, "the refresh runs at once");
        assert_eq!(id_of(&r.unwrap()), 2);
    }

    // A refresh that drops the expiration of cached credentials that had one is a failed refresh.
    // The cache keeps the cached credentials and applies the refresh backoff.
    #[tokio::test]
    async fn refresh_without_expiration_fails_when_cached_has_one() {
        let h = Harness::new(vec![
            Ok(identity(1, 3600, true)),
            Ok(identity_expiring_at(2, None, true)),
            Ok(identity(3, 7200, true)),
        ]);
        assert_eq!(id_of(&h.get().await.0.unwrap()), 1);

        h.advance_to(3700).await; // expired, so the next call refreshes
        let (r, contacted) = h.get().await;
        assert!(contacted);
        assert_eq!(id_of(&r.unwrap()), 1, "the cached credentials are kept");

        h.advance_to(3700 + 59).await;
        let (_, contacted) = h.get().await;
        assert!(!contacted, "the refresh backoff applies");

        h.advance_to(3700 + 91).await;
        let (r, contacted) = h.get().await;
        assert!(contacted);
        assert_eq!(id_of(&r.unwrap()), 3);
    }

    // Credentials obtained without an expiration keep that behavior for their whole lifetime. A
    // refresh after an invalidation that also has no expiration succeeds.
    #[tokio::test]
    async fn refresh_without_expiration_succeeds_when_cached_has_none() {
        let h = Harness::new(vec![
            Ok(identity_expiring_at(1, None, true)),
            Ok(identity_expiring_at(2, None, true)),
        ]);
        let served = h.get().await.0.unwrap();
        h.cache.invalidate(&served, &h.components, &h.config_bag);

        let (r, contacted) = h.get().await;
        assert!(contacted);
        assert_eq!(id_of(&r.unwrap()), 2);
    }

    // Custom and process providers keep their existing behavior. A refresh without an expiration
    // succeeds.
    #[tokio::test]
    async fn ineligible_refresh_without_expiration_is_accepted() {
        let h = Harness::new(vec![
            Ok(identity(1, 3600, false)),
            Ok(identity_expiring_at(2, None, false)),
        ]);
        assert_eq!(id_of(&h.get().await.0.unwrap()), 1);

        h.advance_to(3700).await;
        let (r, contacted) = h.get().await;
        assert!(contacted);
        assert_eq!(id_of(&r.unwrap()), 2);
    }

    // Custom and process providers keep their existing behavior. The cache accepts a refresh that
    // returns the rejected access key ID.
    #[tokio::test]
    async fn ineligible_refresh_returning_rejected_key_is_accepted() {
        let h = Harness::new(vec![
            Ok(identity(1, 3600, false)),
            Ok(identity(1, 3600, false)),
        ]);
        let served = h.get().await.0.unwrap();
        h.cache.invalidate(&served, &h.components, &h.config_bag);

        let (r, contacted) = h.get().await;
        let refreshed = r.expect("the refresh is accepted");
        assert!(contacted);
        assert!(!refreshed.ptr_eq(&served), "the new response is cached");
    }

    // After an invalidation, a refresh with a different access key ID succeeds and clears the
    // rejected identity. The cache then accepts a later refresh with the old key.
    #[tokio::test]
    async fn refresh_with_new_key_clears_rejected_identity() {
        let h = Harness::new(vec![
            Ok(identity(1, 3600, true)),
            Ok(identity(2, 3600, true)),
            Ok(identity(1, 7200, true)),
        ]);
        let served = h.get().await.0.unwrap();
        h.cache.invalidate(&served, &h.components, &h.config_bag);

        let (r, contacted) = h.get().await;
        assert_eq!(id_of(&r.unwrap()), 2);
        assert!(contacted);

        // AKID-2 expires, and the routine refresh returns AKID-1. Nothing is rejected now, so the
        // cache accepts it.
        h.advance_to(3700).await;
        let (r, contacted) = h.get().await;
        assert_eq!(id_of(&r.unwrap()), 1, "AKID-1 is no longer rejected");
        assert!(contacted);
    }

    // Invalidating the cached credentials calls their hook with the rejected access key ID. A
    // stale rejection, for credentials the cache no longer holds, calls no hook.
    #[tokio::test]
    async fn invalidate_notifies_the_hook_of_the_cached_credentials() {
        let notified = Arc::new(Mutex::new(Vec::<String>::new()));
        let creds = |akid: &str| {
            let notified = notified.clone();
            let mut creds = Credentials::new(akid, "secret", None, Some(epoch(3600)), "test");
            creds.set_property(StaticStabilityEligible::with_invalidation_hook(
                move |rejected| {
                    let creds = rejected.data::<Credentials>().unwrap();
                    notified
                        .lock()
                        .unwrap()
                        .push(creds.access_key_id().to_string())
                },
            ));
            Identity::from(creds)
        };
        let h = Harness::new(vec![Ok(creds("ABCD"))]);
        let served = h.get().await.0.unwrap();

        h.cache
            .invalidate(&creds("EFGH"), &h.components, &h.config_bag);
        assert!(notified.lock().unwrap().is_empty(), "stale rejection");

        h.cache.invalidate(&served, &h.components, &h.config_bag);
        assert_eq!(*notified.lock().unwrap(), ["ABCD"]);
    }

    // A refresh returns AKID-1 again as a new identity. A service then rejects a request signed
    // with the earlier AKID-1. The cache still holds that access key ID, so it invalidates the
    // cached identity.
    #[tokio::test]
    async fn invalidate_matches_a_refreshed_identity_with_the_same_key() {
        let h = Harness::new(vec![
            Ok(identity(1, 3600, true)),
            Ok(identity(1, 7200, true)),
            Ok(identity(2, 7200, true)),
        ]);
        let signed = h.get().await.0.unwrap();

        h.advance_to(3000).await; // advisory window
        let (r, contacted) = h.get().await;
        let refreshed = r.unwrap();
        assert!(contacted);
        assert_eq!(id_of(&refreshed), 1);
        assert!(
            !refreshed.ptr_eq(&signed),
            "the refresh cached a new identity"
        );

        h.cache.invalidate(&signed, &h.components, &h.config_bag);
        let (r, contacted) = h.get().await;
        assert!(contacted, "the rejection invalidates the cached AKID-1");
        assert_eq!(id_of(&r.unwrap()), 2);
    }

    // A bearer token has no access key ID. A rejection of a token matches only the token identity
    // that the cache holds.
    #[tokio::test]
    async fn invalidate_matches_a_non_aws_identity_by_pointer() {
        let token = |expiry| Identity::new("token", Some(epoch(expiry)));
        let h = Harness::new(vec![Ok(token(3600)), Ok(token(7200))]);
        let served = h.get().await.0.unwrap();

        h.cache
            .invalidate(&token(3600), &h.components, &h.config_bag);
        let (_, contacted) = h.get().await;
        assert!(!contacted, "a different token identity does not match");

        h.cache.invalidate(&served, &h.components, &h.config_bag);
        let (_, contacted) = h.get().await;
        assert!(contacted, "the cached token identity matches");
    }
    // The cache has two partitions, and the rejected identity is in one of them. `invalidate`
    // finds that partition by access key ID and expires only its identity. The other partition
    // keeps its identity.
    // Partition iteration order is unspecified (HashMap), so this covers the walk-past-a-
    // non-match path regardless of order.
    #[tokio::test]
    async fn invalidate_targets_only_the_matching_partition() {
        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let cfg = ConfigBag::base();
        let cache = StaticStabilityCache::new(None);

        // Two sources -> two distinct cache partitions.
        let contacts_a = Arc::new(AtomicUsize::new(0));
        let resolver_a = SharedIdentityResolver::new(MockSource {
            results: Mutex::new(vec![Ok(identity(1, 3600, true))]),
            contacts: contacts_a.clone(),
        });
        let contacts_b = Arc::new(AtomicUsize::new(0));
        let resolver_b = SharedIdentityResolver::new(MockSource {
            results: Mutex::new(vec![
                Ok(identity(2, 3600, true)),
                Ok(identity(3, 3600, true)),
            ]),
            contacts: contacts_b.clone(),
        });

        // Seed both partitions.
        let (a1, _) = source_get(&cache, &resolver_a, &components, &cfg, &contacts_a).await;
        assert_eq!(id_of(&a1.unwrap()), 1);
        let (b1, _) = source_get(&cache, &resolver_b, &components, &cfg, &contacts_b).await;
        let served_b = b1.unwrap();
        assert_eq!(id_of(&served_b), 2);

        // Reject the identity living in the second source's partition.
        cache.invalidate(&served_b, &components, &cfg);

        // That partition refreshes on the next resolve (mandatory path; source contacted).
        let (b2, contacted_b) =
            source_get(&cache, &resolver_b, &components, &cfg, &contacts_b).await;
        assert_eq!(id_of(&b2.unwrap()), 3, "rejected partition must refresh");
        assert!(contacted_b, "invalidated partition must contact the source");

        // The other partition is untouched: still served from cache, no source contact.
        let (a2, contacted_a) =
            source_get(&cache, &resolver_a, &components, &cfg, &contacts_a).await;
        assert_eq!(
            id_of(&a2.unwrap()),
            1,
            "non-matching partition must be unaffected"
        );
        assert!(
            !contacted_a,
            "invalidate must not touch a non-matching partition"
        );
    }

    // A source whose resolution blocks on a gate until released — for concurrency tests.
    #[derive(Debug)]
    struct GatedSource {
        gate: Arc<tokio::sync::Notify>,
        contacts: Arc<AtomicUsize>,
        results: Mutex<Vec<Result<Identity, BoxError>>>,
    }

    impl ResolveIdentity for GatedSource {
        fn resolve_identity<'a>(
            &'a self,
            _rc: &'a RuntimeComponents,
            _cfg: &'a ConfigBag,
        ) -> IdentityFuture<'a> {
            let next = self.results.lock().unwrap().remove(0);
            let (gate, contacts) = (self.gate.clone(), self.contacts.clone());
            IdentityFuture::new(async move {
                contacts.fetch_add(1, Ordering::SeqCst);
                gate.notified().await; // block until released
                next
            })
        }
    }

    // Holds a cache that is waiting on the source for an advisory refresh when a service rejects
    // the cached credentials.
    struct InFlightInvalidation {
        cache: StaticStabilityCache,
        resolver: SharedIdentityResolver,
        components: RuntimeComponents,
        cfg: ConfigBag,
        time: TickAdvanceTime,
        gate: Arc<tokio::sync::Notify>,
        contacts: Arc<AtomicUsize>,
        // Holds AKID-1. The service rejects these credentials.
        served: Identity,
    }

    impl InFlightInvalidation {
        // Caches AKID-1, which lasts 3600 seconds, and moves the clock to the advisory window at
        // 3000 seconds. The next refresh returns `response`, and the one after returns AKID-3.
        async fn new(response: Result<Identity, BoxError>) -> Self {
            let (time, sleep) = tick_advance_time_and_sleep();
            let components = RuntimeComponentsBuilder::for_tests()
                .with_time_source(Some(time.clone()))
                .with_sleep_impl(Some(sleep))
                .build()
                .unwrap();
            let gate = Arc::new(tokio::sync::Notify::new());
            let contacts = Arc::new(AtomicUsize::new(0));
            let resolver = SharedIdentityResolver::new(GatedSource {
                gate: gate.clone(),
                contacts: contacts.clone(),
                results: Mutex::new(vec![
                    Ok(identity(1, 3600, true)),
                    response,
                    Ok(identity(3, 10_000, true)),
                ]),
            });
            let cache = StaticStabilityCache::new(None);
            let cfg = ConfigBag::base();
            gate.notify_one();
            let served = cache
                .resolve_cached_identity(resolver.clone(), &components, &cfg)
                .await
                .unwrap();
            assert_eq!(id_of(&served), 1);
            time.tick(Duration::from_secs(3000)).await;
            Self {
                cache,
                resolver,
                components,
                cfg,
                time,
                gate,
                contacts,
                served,
            }
        }

        async fn get(&self) -> (Result<Identity, BoxError>, bool) {
            let before = self.contacts.load(Ordering::SeqCst);
            let r = self
                .cache
                .resolve_cached_identity(self.resolver.clone(), &self.components, &self.cfg)
                .await;
            (r, self.contacts.load(Ordering::SeqCst) > before)
        }

        // Starts the advisory refresh and calls `invalidate` while the refresh waits on the
        // source. Then the source answers. Returns the credentials that the refreshing caller
        // receives.
        async fn refresh_with_invalidation(&self) -> Identity {
            let refresh = self.get();
            let driver = async {
                tokio::task::yield_now().await;
                self.cache
                    .invalidate(&self.served, &self.components, &self.cfg);
                self.gate.notify_one();
            };
            let ((r, contacted), ()) = tokio::join!(refresh, driver);
            assert!(contacted, "the advisory refresh called the source");
            r.unwrap()
        }

        // Checks that the backoff after the failed refresh lasts 60 to 90 seconds.
        async fn assert_short_backoff(&self) {
            self.time.tick(Duration::from_secs(59)).await;
            let (_, contacted) = self.get().await;
            assert!(!contacted, "the backoff still applies at 59 seconds");

            self.time.tick(Duration::from_secs(32)).await;
            self.gate.notify_one();
            let (r, contacted) = self.get().await;
            assert!(contacted, "the backoff has ended at 91 seconds");
            assert_eq!(id_of(&r.unwrap()), 3);
        }
    }

    // `invalidate` runs while a refresh waits on the source. The source returns the rejected
    // access key ID, so the refresh fails.
    #[tokio::test]
    async fn invalidate_during_refresh_rejects_same_key() {
        let f = InFlightInvalidation::new(Ok(identity(1, 3600, true))).await;
        assert_eq!(id_of(&f.refresh_with_invalidation().await), 1);
        f.assert_short_backoff().await;
    }

    // `invalidate` runs while a refresh waits on the source. The source returns a different access
    // key ID, so the refresh succeeds and the cache ignores the rejection.
    #[tokio::test]
    async fn invalidate_during_refresh_accepts_new_key() {
        let f = InFlightInvalidation::new(Ok(identity(2, 7200, true))).await;
        assert_eq!(id_of(&f.refresh_with_invalidation().await), 2);
        assert!(
            !f.cache.rate_limited(f.time.now()),
            "no backoff after a success"
        );
        let (r, contacted) = f.get().await;
        assert!(!contacted, "AKID-2 is valid and cached");
        assert_eq!(id_of(&r.unwrap()), 2);
    }

    // `invalidate` runs while a refresh waits on the source. The source returns an error. The
    // cache sets the 60 to 90 second backoff for credentials with no lifetime left.
    #[tokio::test]
    async fn invalidate_during_failed_refresh_uses_short_backoff() {
        let f = InFlightInvalidation::new(Err("transient".into())).await;
        assert_eq!(id_of(&f.refresh_with_invalidation().await), 1);
        f.assert_short_backoff().await;
    }

    // `invalidate` runs while an advisory refresh waits on the source. The cache only records the
    // rejection, so a new caller gets the cached AKID-1 at once and does not wait for the refresh.
    #[tokio::test]
    async fn invalidate_during_refresh_keeps_serving_cached_credentials() {
        let f = InFlightInvalidation::new(Err("transient".into())).await;
        let refresh = f.get();
        let driver = async {
            tokio::task::yield_now().await;
            f.cache.invalidate(&f.served, &f.components, &f.cfg);
            let (r, contacted) = futures_util::FutureExt::now_or_never(f.get())
                .expect("the new caller does not wait");
            assert!(!contacted);
            assert_eq!(id_of(&r.unwrap()), 1);
            f.gate.notify_one();
        };
        let ((r, contacted), ()) = tokio::join!(refresh, driver);
        assert!(contacted);
        assert_eq!(id_of(&r.unwrap()), 1);
        f.assert_short_backoff().await;
    }

    fn source_expired() -> Result<Identity, BoxError> {
        Err(CredentialsError::source_expired("the SSO token has expired").into())
    }

    fn raised_non_recoverable(r: &Result<Identity, BoxError>) -> bool {
        r.as_ref()
            .err()
            .is_some_and(|e| e.downcast_ref::<CachedNonRecoverableError>().is_some())
    }

    // A source-expired error is recoverable while the cached credentials are valid. The cache
    // serves them and applies the refresh backoff.
    #[tokio::test]
    async fn source_expired_serves_valid_cached_credentials() {
        let h = Harness::new(vec![Ok(identity(1, 3600, true)), source_expired()]);
        assert_eq!(id_of(&h.get().await.0.unwrap()), 1);

        h.advance_to(3000).await; // advisory window
        let (r, contacted) = h.get().await;
        assert!(contacted);
        assert_eq!(id_of(&r.unwrap()), 1);

        let (r, contacted) = h.get().await;
        assert!(!contacted, "the refresh backoff applies");
        assert_eq!(id_of(&r.unwrap()), 1);
    }

    // A source-expired error is non-recoverable when the cache has no credentials, when the cached
    // credentials have expired, or after a service rejected them.
    #[tokio::test]
    async fn source_expired_without_valid_cached_credentials_is_non_recoverable() {
        let h = Harness::new(vec![source_expired()]);
        assert!(raised_non_recoverable(&h.get().await.0), "initial fetch");

        let h = Harness::new(vec![Ok(identity(1, 3600, true)), source_expired()]);
        h.get().await.0.unwrap();
        h.advance_to(3700).await;
        assert!(raised_non_recoverable(&h.get().await.0), "expired");

        let h = Harness::new(vec![Ok(identity(1, 3600, true)), source_expired()]);
        let served = h.get().await.0.unwrap();
        h.cache.invalidate(&served, &h.components, &h.config_bag);
        assert!(raised_non_recoverable(&h.get().await.0), "invalidated");
    }

    // `invalidate` runs while a refresh waits on the source, and the source returns a
    // source-expired error. The rejection applies, so the error is non-recoverable.
    #[tokio::test]
    async fn invalidate_during_source_expired_refresh_is_non_recoverable() {
        let f = InFlightInvalidation::new(source_expired()).await;
        let refresh = f.get();
        let driver = async {
            tokio::task::yield_now().await;
            f.cache.invalidate(&f.served, &f.components, &f.cfg);
            f.gate.notify_one();
        };
        let ((r, contacted), ()) = tokio::join!(refresh, driver);
        assert!(contacted);
        assert!(raised_non_recoverable(&r), "{r:?}");
    }

    // A caller waiting on the initial fetch must not reuse an identity that a service rejected
    // while the caller waited on the refresh gate. It refreshes instead.
    #[tokio::test]
    async fn initial_waiter_does_not_reuse_credentials_invalidated_while_waiting() {
        use std::future::Future;
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        fn poll_once<F: Future>(f: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            f.poll(&mut Context::from_waker(Waker::noop()))
        }

        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let cfg = ConfigBag::base();
        let gate = Arc::new(tokio::sync::Notify::new());
        let contacts = Arc::new(AtomicUsize::new(0));
        let resolver = SharedIdentityResolver::new(GatedSource {
            gate: gate.clone(),
            contacts: contacts.clone(),
            results: Mutex::new(vec![
                Ok(identity(1, 3600, true)),
                Ok(identity(2, 3600, true)),
            ]),
        });
        let cache = StaticStabilityCache::builder().build();

        // The first caller takes the gate and blocks in the source.
        let mut first = pin!(cache.resolve_cached_identity(resolver.clone(), &components, &cfg));
        assert!(poll_once(first.as_mut()).is_pending());
        // A second caller finds nothing cached and waits on the gate.
        let mut waiter = pin!(cache.resolve_cached_identity(resolver.clone(), &components, &cfg));
        assert!(poll_once(waiter.as_mut()).is_pending());

        // The initial fetch completes, and a service rejects its identity before the waiter runs.
        gate.notify_one();
        let served = first.await.unwrap();
        assert_eq!(id_of(&served), 1);
        cache.invalidate(&served, &components, &cfg);

        // Let a second source call, if any, complete immediately.
        gate.notify_one();
        let got = waiter.await.unwrap();
        assert_eq!(
            id_of(&got),
            2,
            "the waiter must refresh instead of returning the invalidated identity"
        );
        assert_eq!(contacts.load(Ordering::SeqCst), 2);
    }

    // Within the advisory window, only ONE caller refreshes; the others return cached
    // immediately without waiting or contacting the source (non-blocking single-flight).
    #[tokio::test]
    async fn advisory_concurrent_single_flight() {
        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let cfg = ConfigBag::base();
        let gate = Arc::new(tokio::sync::Notify::new());
        let contacts = Arc::new(AtomicUsize::new(0));
        let resolver = SharedIdentityResolver::new(GatedSource {
            gate: gate.clone(),
            contacts: contacts.clone(),
            results: Mutex::new(vec![
                Ok(identity(1, 3600, true)),
                Ok(identity(2, 7200, true)),
            ]),
        });
        let cache = StaticStabilityCache::builder().build();

        // Seed the initial fetch: permit exactly one source resolution.
        gate.notify_one();
        let seed = cache
            .resolve_cached_identity(resolver.clone(), &components, &cfg)
            .await
            .unwrap();
        assert_eq!(id_of(&seed), 1);
        assert_eq!(contacts.load(Ordering::SeqCst), 1);

        time.tick(Duration::from_secs(3000)).await; // advisory window (2700 <= now < 3540)

        // Two concurrent advisory callers + a driver that releases the single in-flight refresh.
        let get1 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let get2 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let driver = async {
            tokio::task::yield_now().await;
            gate.notify_one();
        };
        let (r1, r2, ()) = tokio::join!(get1, get2, driver);

        let mut ids = [id_of(&r1.unwrap()), id_of(&r2.unwrap())];
        ids.sort();
        assert_eq!(
            ids,
            [1, 2],
            "one caller refreshed (id=2), the other served cached (id=1)"
        );
        assert_eq!(
            contacts.load(Ordering::SeqCst),
            2,
            "single-flight: only one refresh contacted the source"
        );
    }

    // Concurrency test 2: within the mandatory window / expired, one caller refreshes and all
    // others WAIT for it and reuse the result (no additional source contacts).
    #[tokio::test]
    async fn mandatory_concurrent_single_flight_all_reuse() {
        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let cfg = ConfigBag::base();
        let gate = Arc::new(tokio::sync::Notify::new());
        let contacts = Arc::new(AtomicUsize::new(0));
        let resolver = SharedIdentityResolver::new(GatedSource {
            gate: gate.clone(),
            contacts: contacts.clone(),
            results: Mutex::new(vec![
                Ok(identity(1, 3600, true)),
                Ok(identity(2, 10_000, true)),
            ]),
        });
        let cache = StaticStabilityCache::builder().build();

        gate.notify_one();
        let seed = cache
            .resolve_cached_identity(resolver.clone(), &components, &cfg)
            .await
            .unwrap();
        assert_eq!(id_of(&seed), 1);
        assert_eq!(contacts.load(Ordering::SeqCst), 1);

        time.tick(Duration::from_secs(3700)).await; // expired -> mandatory path (blocking lock + recheck)

        // Three concurrent callers + a driver that releases the single in-flight refresh.
        let get1 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let get2 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let get3 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let driver = async {
            tokio::task::yield_now().await;
            gate.notify_one();
        };
        let (r1, r2, r3, ()) = tokio::join!(get1, get2, get3, driver);

        // Every caller receives the one refreshed identity; only one refresh contacted the source.
        assert_eq!(id_of(&r1.unwrap()), 2);
        assert_eq!(id_of(&r2.unwrap()), 2);
        assert_eq!(id_of(&r3.unwrap()), 2);
        assert_eq!(
            contacts.load(Ordering::SeqCst),
            2,
            "one refresh shared by all waiters"
        );
    }

    // Concurrent initial callers all wait for the one initial fetch and reuse its result, even
    // when the source returned already-expired credentials.
    #[tokio::test]
    async fn initial_concurrent_callers_reuse_expired_fetch() {
        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let cfg = ConfigBag::base();
        let gate = Arc::new(tokio::sync::Notify::new());
        let contacts = Arc::new(AtomicUsize::new(0));
        let resolver = SharedIdentityResolver::new(GatedSource {
            gate: gate.clone(),
            contacts: contacts.clone(),
            results: Mutex::new(vec![Ok(identity(1, 0, true))]), // expiry == now
        });
        let cache = StaticStabilityCache::builder().build();

        let get1 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let get2 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let get3 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let driver = async {
            tokio::task::yield_now().await;
            gate.notify_one();
        };
        let (r1, r2, r3, ()) = tokio::join!(get1, get2, get3, driver);

        assert_eq!(id_of(&r1.unwrap()), 1);
        assert_eq!(id_of(&r2.unwrap()), 1);
        assert_eq!(id_of(&r3.unwrap()), 1);
        assert_eq!(
            contacts.load(Ordering::SeqCst),
            1,
            "one initial fetch shared by all waiters"
        );
    }

    // Concurrency + non-recoverable: the one caller that refreshes fails non-recoverably and
    // caches the error; the waiters reuse the cached error instead of each re-contacting the
    // source.
    #[tokio::test]
    async fn mandatory_concurrent_non_recoverable_reuses_cached_error() {
        let (time, sleep) = tick_advance_time_and_sleep();
        let components = RuntimeComponentsBuilder::for_tests()
            .with_time_source(Some(time.clone()))
            .with_sleep_impl(Some(sleep))
            .build()
            .unwrap();
        let cfg = ConfigBag::base();
        let gate = Arc::new(tokio::sync::Notify::new());
        let contacts = Arc::new(AtomicUsize::new(0));
        let resolver = SharedIdentityResolver::new(GatedSource {
            gate: gate.clone(),
            contacts: contacts.clone(),
            results: Mutex::new(vec![
                Ok(identity(1, 3600, true)),
                Err(CredentialsError::non_recoverable("terminal").into()),
            ]),
        });
        let cache = StaticStabilityCache::builder().build();

        gate.notify_one();
        let seed = cache
            .resolve_cached_identity(resolver.clone(), &components, &cfg)
            .await
            .unwrap();
        assert_eq!(id_of(&seed), 1);
        assert_eq!(contacts.load(Ordering::SeqCst), 1);

        time.tick(Duration::from_secs(3700)).await; // expired -> mandatory path

        // Three concurrent callers + a driver that releases the single in-flight refresh.
        let get1 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let get2 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let get3 = cache.resolve_cached_identity(resolver.clone(), &components, &cfg);
        let driver = async {
            tokio::task::yield_now().await;
            gate.notify_one();
        };
        let (r1, r2, r3, ()) = tokio::join!(get1, get2, get3, driver);

        // Every caller receives the non-recoverable error; only one contacted the source.
        for r in [r1, r2, r3] {
            let Err(e) = r else {
                panic!("expected a non-recoverable error");
            };
            assert!(
                aws_non_recoverable(&e),
                "each waiter gets the non-recoverable error"
            );
        }
        assert_eq!(
            contacts.load(Ordering::SeqCst),
            2,
            "one refresh failed for all callers; the cache suppressed re-contacts"
        );
    }
}
