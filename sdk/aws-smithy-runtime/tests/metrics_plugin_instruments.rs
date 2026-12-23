/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! `MetricsRuntimePlugin` is a client runtime plugin, so the orchestrator calls its `config` on
//! every request. Its instruments must be created once per telemetry provider, not once per
//! request, and a provider installed later must still be picked up.
//!
//! This is its own test binary because it replaces the process-wide telemetry provider.

#![cfg(feature = "client")]

use aws_smithy_observability::global::set_telemetry_provider;
use aws_smithy_observability::instruments::{
    AsyncInstrumentBuilder, AsyncMeasure, Histogram, InstrumentBuilder, MonotonicCounter,
    ProvideInstrument, UpDownCounter,
};
use aws_smithy_observability::meter::{Meter, ProvideMeter};
use aws_smithy_observability::{Attributes, Context, TelemetryProvider};
use aws_smithy_runtime::client::metrics::MetricsRuntimePlugin;
use aws_smithy_runtime_api::client::interceptors::Intercept;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponentsBuilder;
use aws_smithy_runtime_api::client::runtime_plugin::RuntimePlugin;
use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Tests that replace the process-wide provider take this so they do not interleave.
static GLOBAL_PROVIDER: Mutex<()> = Mutex::new(());

fn exclusive_global_provider() -> MutexGuard<'static, ()> {
    GLOBAL_PROVIDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Default)]
struct CountingMeterProvider {
    histograms: Arc<AtomicUsize>,
}

impl ProvideMeter for CountingMeterProvider {
    fn get_meter(&self, _scope: &'static str, _attributes: Option<&Attributes>) -> Meter {
        Meter::new(Arc::new(CountingMeter {
            histograms: self.histograms.clone(),
        }))
    }
}

#[derive(Debug)]
struct CountingMeter {
    histograms: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct Nothing;

impl Histogram for Nothing {
    fn record(
        &self,
        _value: f64,
        _attributes: Option<&Attributes>,
        _context: Option<&dyn Context>,
    ) {
    }
}

impl MonotonicCounter for Nothing {
    fn add(&self, _value: u64, _attributes: Option<&Attributes>, _context: Option<&dyn Context>) {}
}

impl UpDownCounter for Nothing {
    fn add(&self, _value: i64, _attributes: Option<&Attributes>, _context: Option<&dyn Context>) {}
}

#[derive(Debug)]
struct NothingAsync<T>(std::marker::PhantomData<T>);

impl<T: Send + Sync + std::fmt::Debug> AsyncMeasure for NothingAsync<T> {
    type Value = T;
    fn record(&self, _value: T, _attributes: Option<&Attributes>, _context: Option<&dyn Context>) {}
    fn stop(&self) {}
}

impl ProvideInstrument for CountingMeter {
    fn create_gauge(
        &self,
        _builder: AsyncInstrumentBuilder<'_, Arc<dyn AsyncMeasure<Value = f64>>, f64>,
    ) -> Arc<dyn AsyncMeasure<Value = f64>> {
        Arc::new(NothingAsync(std::marker::PhantomData))
    }

    fn create_up_down_counter(
        &self,
        _builder: InstrumentBuilder<'_, Arc<dyn UpDownCounter>>,
    ) -> Arc<dyn UpDownCounter> {
        Arc::new(Nothing)
    }

    fn create_async_up_down_counter(
        &self,
        _builder: AsyncInstrumentBuilder<'_, Arc<dyn AsyncMeasure<Value = i64>>, i64>,
    ) -> Arc<dyn AsyncMeasure<Value = i64>> {
        Arc::new(NothingAsync(std::marker::PhantomData))
    }

    fn create_monotonic_counter(
        &self,
        _builder: InstrumentBuilder<'_, Arc<dyn MonotonicCounter>>,
    ) -> Arc<dyn MonotonicCounter> {
        Arc::new(Nothing)
    }

    fn create_async_monotonic_counter(
        &self,
        _builder: AsyncInstrumentBuilder<'_, Arc<dyn AsyncMeasure<Value = u64>>, u64>,
    ) -> Arc<dyn AsyncMeasure<Value = u64>> {
        Arc::new(NothingAsync(std::marker::PhantomData))
    }

    fn create_histogram(
        &self,
        _builder: InstrumentBuilder<'_, Arc<dyn Histogram>>,
    ) -> Arc<dyn Histogram> {
        self.histograms.fetch_add(1, Ordering::SeqCst);
        Arc::new(Nothing)
    }
}

/// Installs a new global provider. Returns its histogram count and its meter provider, whose
/// strong count shows whether anything still holds the installed provider.
fn install_counting_provider() -> (Arc<AtomicUsize>, Arc<CountingMeterProvider>) {
    let histograms = Arc::new(AtomicUsize::new(0));
    let meter_provider = Arc::new(CountingMeterProvider {
        histograms: histograms.clone(),
    });
    let provider = TelemetryProvider::builder()
        .meter_provider(meter_provider.clone())
        .build();
    set_telemetry_provider(provider).expect("no other thread holds the provider lock");
    (histograms, meter_provider)
}

#[test]
fn instruments_are_created_once_per_provider() {
    let _global = exclusive_global_provider();
    let plugin = MetricsRuntimePlugin::builder()
        .with_scope("test")
        .build()
        .unwrap();

    let (first, first_provider) = install_counting_provider();
    for _ in 0..10 {
        assert!(plugin.config().is_some());
    }
    let per_provider = first.load(Ordering::SeqCst);
    assert!(per_provider > 0, "the plugin creates its histograms");
    // Ten requests on one provider create the instruments once, not ten times.
    for _ in 0..10 {
        let _ = plugin.config();
    }
    assert_eq!(first.load(Ordering::SeqCst), per_provider);

    // A provider installed later is picked up on the next request.
    let (second, _second_provider) = install_counting_provider();
    // The plugin does not keep the replaced provider alive.
    assert_eq!(Arc::strong_count(&first_provider), 1);
    for _ in 0..10 {
        let _ = plugin.config();
    }
    assert_eq!(second.load(Ordering::SeqCst), per_provider);
    assert_eq!(first.load(Ordering::SeqCst), per_provider);
}

#[test]
fn runtime_components_still_register_the_metrics_interceptors() {
    let plugin = MetricsRuntimePlugin::builder()
        .with_scope("test")
        .build()
        .unwrap();
    let empty = RuntimeComponentsBuilder::new("test");
    for _ in 0..2 {
        let components = plugin.runtime_components(&empty);
        // Built once with the plugin, not per request.
        assert!(matches!(components, Cow::Borrowed(_)));
        let names: Vec<&str> = components.interceptors().map(|i| i.name()).collect();
        assert!(names.contains(&"MetricsInterceptor"), "{names:?}");
        assert_eq!(names.len(), 2, "{names:?}");
    }
}

/// Requests on many threads race with repeated provider swaps, between counting providers and
/// the default no-op one. Once the swaps stop, the next request must build from the provider
/// that is current then, and later requests must reuse it. A stale cache hit would create no
/// instruments on the final provider.
#[test]
fn concurrent_requests_during_provider_swaps_settle_on_the_current_provider() {
    let _global = exclusive_global_provider();
    let plugin = MetricsRuntimePlugin::builder()
        .with_scope("test")
        .build()
        .unwrap();
    /// Stops the request threads even if the swapping thread panics.
    struct StopOnDrop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = StopOnDrop(&stop);
        for _ in 0..8 {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = plugin.config();
                }
            });
        }
        for i in 0..200 {
            // `set_telemetry_provider` fails while a request holds the provider's read lock.
            loop {
                let provider = if i % 3 == 0 {
                    TelemetryProvider::default()
                } else {
                    TelemetryProvider::builder()
                        .meter_provider(Arc::new(CountingMeterProvider::default()))
                        .build()
                };
                if set_telemetry_provider(provider).is_ok() {
                    break;
                }
            }
        }
    });

    let (last, _last_provider) = install_counting_provider();
    let _ = plugin.config();
    let per_provider = last.load(Ordering::SeqCst);
    assert!(per_provider > 0, "built from the current provider");
    for _ in 0..10 {
        let _ = plugin.config();
    }
    assert_eq!(last.load(Ordering::SeqCst), per_provider, "and reused");
}
