/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Test wakers whose callbacks run caller code.
//!
//! The pool must never clone, drop, or wake a waker while it holds a pool
//! lock, because an executor's waker callbacks may re-enter the pool. A waker
//! built from [`std::task::Wake`] runs code on wake and when its last handle
//! is dropped. It runs none on clone or when another handle is dropped: those
//! only adjust an `Arc` count. The clone and drop hooks therefore build their
//! wakers from a raw vtable, whose callbacks run for every handle.

use std::sync::Arc;
use std::task::{RawWaker, RawWakerVTable, Wake, Waker};

/// The hook a [`waker_with_wake_hook`] waker runs on every wake.
struct WakeHook(Box<dyn Fn() + Send + Sync>);

impl Wake for WakeHook {
    fn wake(self: Arc<Self>) {
        (self.0)();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        (self.0)();
    }
}

/// Returns a waker that runs `hook` each time it is woken.
///
/// Cloning and dropping the waker do not run the hook.
pub(super) fn waker_with_wake_hook(hook: impl Fn() + Send + Sync + 'static) -> Waker {
    Waker::from(Arc::new(WakeHook(Box::new(hook))))
}

/// The hook a [`waker_with_last_drop_hook`] waker runs from its destructor.
struct LastDropHook(Box<dyn Fn() + Send + Sync>);

impl Wake for LastDropHook {
    fn wake(self: Arc<Self>) {}

    fn wake_by_ref(self: &Arc<Self>) {}
}

impl Drop for LastDropHook {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Returns a waker that runs `hook` once, when its last handle is dropped.
///
/// The original waker and every clone are handles. Cloning the waker,
/// waking it by reference, and dropping any other handle do not run the
/// hook. Waking by value consumes a handle.
pub(super) fn waker_with_last_drop_hook(hook: impl Fn() + Send + Sync + 'static) -> Waker {
    Waker::from(Arc::new(LastDropHook(Box::new(hook))))
}

/// The hooks a raw-vtable test waker runs from its `clone` and `drop` callbacks.
struct RawHooks {
    on_clone: Option<Box<dyn Fn() + Send + Sync>>,
    on_drop: Option<Box<dyn Fn() + Send + Sync>>,
}

static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);

/// Returns a waker that runs `hook` each time it is cloned.
///
/// Waking and dropping the waker do not run the hook.
pub(super) fn waker_with_clone_hook(hook: impl Fn() + Send + Sync + 'static) -> Waker {
    raw_waker(RawHooks {
        on_clone: Some(Box::new(hook)),
        on_drop: None,
    })
}

/// Returns a waker that runs `hook` each time one of its handles is dropped.
///
/// The original waker and every clone are handles. Cloning the waker and
/// waking it, by reference or by value, do not run the hook.
pub(super) fn waker_with_drop_hook(hook: impl Fn() + Send + Sync + 'static) -> Waker {
    raw_waker(RawHooks {
        on_clone: None,
        on_drop: Some(Box::new(hook)),
    })
}

fn raw_waker(hooks: RawHooks) -> Waker {
    let data = Arc::into_raw(Arc::new(hooks)).cast::<()>();
    // SAFETY: `data` owns one strong reference to a `RawHooks`, and every
    // `VTABLE` callback preserves that ownership contract.
    unsafe { Waker::from_raw(RawWaker::new(data, &VTABLE)) }
}

/// Runs the clone hook, then takes a strong reference for the new waker.
///
/// # Safety
///
/// `data` must come from [`raw_waker`] and still own a reference.
unsafe fn clone(data: *const ()) -> RawWaker {
    let hooks = data.cast::<RawHooks>();
    // SAFETY: the waker being cloned owns a strong reference, so `hooks` is live.
    unsafe {
        if let Some(hook) = &(*hooks).on_clone {
            hook();
        }
        Arc::increment_strong_count(hooks);
    }
    RawWaker::new(data, &VTABLE)
}

/// Consumes the waker's strong reference without running a hook.
///
/// # Safety
///
/// As for [`clone`]; the waker is consumed.
unsafe fn wake(data: *const ()) {
    // SAFETY: waking by value transfers the waker's reference to this call.
    drop(unsafe { Arc::from_raw(data.cast::<RawHooks>()) });
}

/// Does nothing; waking by reference keeps the waker's reference.
unsafe fn wake_by_ref(_data: *const ()) {}

/// Runs the drop hook, then releases the waker's strong reference.
///
/// # Safety
///
/// As for [`clone`]; the waker is dropped.
unsafe fn drop_waker(data: *const ()) {
    // SAFETY: dropping the waker transfers the reference it owns to this
    // call, which keeps the hooks live until the hook returns.
    let hooks = unsafe { Arc::from_raw(data.cast::<RawHooks>()) };
    if let Some(hook) = &hooks.on_drop {
        hook();
    }
}
