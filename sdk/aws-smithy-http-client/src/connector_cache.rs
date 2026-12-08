/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use aws_smithy_runtime_api::client::http::{HttpConnectorSettings, SharedHttpConnector};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::Duration;

/// The most connectors a [`ConnectorCache`] keeps. Each connector has its own connection pool.
pub(crate) const MAX_CACHED_CONNECTORS: usize = 32;

// TODO(https://github.com/awslabs/aws-sdk-rust/issues/1090): CacheKey must also include ptr equality to any
// runtime components that are used—sleep_impl as a base (unless we prohibit overriding sleep impl)
// If we decide to put a DnsResolver in RuntimeComponents, then we'll need to handle that as well.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct CacheKey {
    connect_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
}

impl From<&HttpConnectorSettings> for CacheKey {
    fn from(value: &HttpConnectorSettings) -> Self {
        Self {
            connect_timeout: value.connect_timeout(),
            read_timeout: value.read_timeout(),
        }
    }
}

/// The connectors an HTTP client has built, one per distinct set of connector settings.
///
/// Holds at most [`MAX_CACHED_CONNECTORS`]. When it is full, adding a connector removes one of the
/// connectors used least recently. Recency is counted in insertions, so connectors last used
/// between the same two insertions are equally recent.
#[derive(Debug, Default)]
pub(crate) struct ConnectorCache {
    inner: RwLock<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    connectors: HashMap<CacheKey, CachedConnector>,
    /// Counts insertions. Each entry records the count at its last use.
    clock: usize,
}

#[derive(Debug)]
struct CachedConnector {
    connector: SharedHttpConnector,
    last_used: AtomicUsize,
}

impl ConnectorCache {
    /// Returns the connector for `settings`, calling `new_connector` to build it if none is cached.
    pub(crate) fn get_or_insert_with(
        &self,
        settings: &HttpConnectorSettings,
        new_connector: impl FnOnce() -> SharedHttpConnector,
    ) -> SharedHttpConnector {
        let key = CacheKey::from(settings);
        let cached = self.inner.read().unwrap().get(&key);
        cached.unwrap_or_else(|| {
            self.inner
                .write()
                .unwrap()
                .get_or_insert_with(key, new_connector)
        })
    }
}

impl Inner {
    fn get(&self, key: &CacheKey) -> Option<SharedHttpConnector> {
        let cached = self.connectors.get(key)?;
        // Only write when the clock has moved, so that repeated hits only read
        if cached.last_used.load(Ordering::Relaxed) != self.clock {
            cached.last_used.store(self.clock, Ordering::Relaxed);
        }
        Some(cached.connector.clone())
    }

    fn get_or_insert_with(
        &mut self,
        key: CacheKey,
        new_connector: impl FnOnce() -> SharedHttpConnector,
    ) -> SharedHttpConnector {
        // Short-circuit if another thread already wrote a connector to the cache for this key
        if let Some(connector) = self.get(&key) {
            return connector;
        }
        let connector = new_connector();
        self.insert(key, connector.clone());
        connector
    }

    fn insert(&mut self, key: CacheKey, connector: SharedHttpConnector) {
        if self.connectors.len() >= MAX_CACHED_CONNECTORS {
            let clock = self.clock;
            // `wrapping_sub` keeps the age right when the clock wraps around
            let least_recently_used = self
                .connectors
                .iter()
                .max_by_key(|(_, cached)| {
                    clock.wrapping_sub(cached.last_used.load(Ordering::Relaxed))
                })
                .map(|(key, _)| key.clone());
            if let Some(key) = least_recently_used {
                self.connectors.remove(&key);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let cached = CachedConnector {
            connector,
            last_used: AtomicUsize::new(self.clock),
        };
        self.connectors.insert(key, cached);
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use aws_smithy_runtime_api::client::http::{HttpConnector, HttpConnectorFuture};
    use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
    use std::cell::Cell;

    #[derive(Debug)]
    struct UnusedConnector;

    impl HttpConnector for UnusedConnector {
        fn call(&self, _request: HttpRequest) -> HttpConnectorFuture {
            unreachable!()
        }
    }

    fn settings(read_timeout_millis: u64) -> HttpConnectorSettings {
        HttpConnectorSettings::builder()
            .read_timeout(Duration::from_millis(read_timeout_millis))
            .build()
    }

    /// Looks up `settings` and returns whether that built a new connector
    fn builds(cache: &ConnectorCache, settings: &HttpConnectorSettings) -> bool {
        let built = Cell::new(false);
        cache.get_or_insert_with(settings, || {
            built.set(true);
            SharedHttpConnector::new(UnusedConnector)
        });
        built.get()
    }

    fn assert_evicts_the_least_recently_used(cache: &ConnectorCache) {
        let full = MAX_CACHED_CONNECTORS as u64;
        for millis in 0..full {
            assert!(builds(cache, &settings(millis)));
        }

        // Using the oldest connector again makes the second oldest the one to evict
        assert!(!builds(cache, &settings(0)));
        assert!(builds(cache, &settings(full)));
        assert!(!builds(cache, &settings(0)));
        assert!(!builds(cache, &settings(full)));
        assert!(builds(cache, &settings(1)));
    }

    #[test]
    fn evicts_the_least_recently_used_connector() {
        assert_evicts_the_least_recently_used(&ConnectorCache::default());
    }

    #[test]
    fn evicts_the_least_recently_used_connector_after_the_count_wraps() {
        let cache = ConnectorCache::default();
        // Start near the end of the count, so it wraps while the cache fills
        cache.inner.write().unwrap().clock = usize::MAX - 2;
        assert_evicts_the_least_recently_used(&cache);
    }

    #[test]
    fn uses_a_connector_cached_between_the_read_and_write_locks() {
        let cache = ConnectorCache::default();
        assert!(builds(&cache, &settings(0)));
        // Another thread can cache the connector after this one misses on the read lock
        let mut inner = cache.inner.write().unwrap();
        inner.get_or_insert_with(CacheKey::from(&settings(0)), || unreachable!("rebuilt"));
        assert_eq!(1, inner.connectors.len());
    }

    #[test]
    fn keeps_a_connector_in_regular_use() {
        let cache = ConnectorCache::default();
        assert!(builds(&cache, &settings(0)));
        for millis in 1..=(MAX_CACHED_CONNECTORS as u64 * 4) {
            assert!(builds(&cache, &settings(millis)));
            assert!(!builds(&cache, &settings(0)));
        }
    }
}
