/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Utilities for interacting with the currently set `GlobalTelemetryProvider`

use std::{
    mem, ptr,
    sync::{
        atomic::{AtomicPtr, Ordering},
        Arc, LazyLock, RwLock, Weak,
    },
};

use crate::{
    error::{ErrorKind, GlobalTelemetryProviderError},
    provider::{GlobalTelemetryProvider, TelemetryProvider},
    ObservabilityError,
};

// Statically store the global provider
static GLOBAL_TELEMETRY_PROVIDER: LazyLock<RwLock<GlobalTelemetryProvider>> = LazyLock::new(|| {
    let provider = GlobalTelemetryProvider::new(TelemetryProvider::default());
    publish_current(&provider);
    RwLock::new(provider)
});

// The address of the current global provider, for `is_current_telemetry_provider`. Only ever
// compared, never dereferenced. Updated while the write lock is held.
static CURRENT_TELEMETRY_PROVIDER: AtomicPtr<TelemetryProvider> = AtomicPtr::new(ptr::null_mut());

fn publish_current(provider: &GlobalTelemetryProvider) {
    CURRENT_TELEMETRY_PROVIDER.store(
        Arc::as_ptr(provider.telemetry_provider()).cast_mut(),
        Ordering::Release,
    );
}

/// Set the current global [TelemetryProvider].
///
/// This is meant to be run once at the beginning of an application. Will return an [Err] if the
/// [RwLock] holding the global [TelemetryProvider] is locked or poisoned.
pub fn set_telemetry_provider(new_provider: TelemetryProvider) -> Result<(), ObservabilityError> {
    if let Ok(mut old_provider) = GLOBAL_TELEMETRY_PROVIDER.try_write() {
        let new_global_provider = GlobalTelemetryProvider::new(new_provider);

        publish_current(&new_global_provider);
        let _ = mem::replace(&mut *old_provider, new_global_provider);

        Ok(())
    } else {
        Err(ObservabilityError::new(
            ErrorKind::Other,
            GlobalTelemetryProviderError::new("Failed to set global TelemetryProvider."),
        ))
    }
}

/// Get an [Arc] reference to the current global [TelemetryProvider]. Will return an [Err] if the
/// [RwLock] holding the global [TelemetryProvider] is locked or poisoned.
pub fn get_telemetry_provider() -> Result<Arc<TelemetryProvider>, ObservabilityError> {
    if let Ok(tp) = GLOBAL_TELEMETRY_PROVIDER.try_read() {
        Ok(tp.telemetry_provider().clone())
    } else {
        Err(ObservabilityError::new(
            ErrorKind::Other,
            GlobalTelemetryProviderError::new("Failed to get global TelemetryProvider"),
        ))
    }
}

/// Returns `true` if `provider` points to the current global [TelemetryProvider].
///
/// This takes no lock, and it does not upgrade `provider` or otherwise touch a reference count,
/// so it is cheap to call on every request. Use it to cache values derived from the global
/// provider, such as instruments, without keeping the provider alive: hold a [Weak] to the
/// provider they were built from, and rebuild them when this returns `false`.
///
/// The answer reflects the moment of the call. A concurrent [set_telemetry_provider] can make
/// it out of date immediately.
pub fn is_current_telemetry_provider(provider: &Weak<TelemetryProvider>) -> bool {
    // A live `Weak` keeps its allocation, so no other provider can have this address.
    ptr::eq(
        provider.as_ptr(),
        CURRENT_TELEMETRY_PROVIDER.load(Ordering::Acquire),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::TelemetryProvider;
    use serial_test::serial;

    // Note: the tests in this module are run serially to prevent them from stepping on each other and poisoning the
    // RwLock holding the GlobalTelemetryProvider
    #[test]
    #[serial]
    fn can_set_global_telemetry_provider() {
        let my_provider = TelemetryProvider::default();

        // Set the new counter and get a reference to the old one
        set_telemetry_provider(my_provider).unwrap();
    }

    #[test]
    #[serial]
    fn can_get_global_telemetry_provider() {
        let curr_provider = get_telemetry_provider().unwrap();

        // Use the global provider to create an instrument and record a value with it
        let curr_mp = curr_provider.meter_provider();
        let curr_meter = curr_mp.get_meter("TestMeter", None);
        let instrument = curr_meter
            .create_monotonic_counter("TestMonoCounter")
            .build();
        instrument.add(4, None, None);
    }

    #[test]
    #[serial]
    fn is_current_telemetry_provider_tracks_the_global_provider() {
        let first = Arc::downgrade(&get_telemetry_provider().unwrap());
        assert!(is_current_telemetry_provider(&first));

        set_telemetry_provider(TelemetryProvider::default()).unwrap();
        assert!(!is_current_telemetry_provider(&first));
        let second = Arc::downgrade(&get_telemetry_provider().unwrap());
        assert!(is_current_telemetry_provider(&second));

        // The replaced provider is gone, but its `Weak` still answers correctly.
        assert!(first.upgrade().is_none());
        assert!(!is_current_telemetry_provider(&first));
        assert!(!is_current_telemetry_provider(&Weak::new()));
    }
}
