use std::{
    fmt::Debug,
    mem::take,
    ops::Deref,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::atomic::{AtomicU32, Ordering},
};

use auto_hash_map::AutoSet;
use bincode::{Decode, Encode};
use parking_lot::{Mutex, MutexGuard};
use tracing::trace_span;

use crate::{
    Invalidator, OperationValue, SerializationInvalidator, get_invalidator,
    get_serialization_invalidator,
    manager::{
        invalidate_serialization_on_completion, mark_dirty_before_publishing, mark_state_created,
        with_turbo_tasks,
    },
};

#[derive(Encode, Decode)]
struct StateInner<T> {
    value: T,
    invalidators: AutoSet<Invalidator>,
}

impl<T> StateInner<T> {
    pub fn new(value: T) -> Self {
        Self {
            value,
            invalidators: AutoSet::new(),
        }
    }

    /// Returns `true` when the invalidator was not registered before.
    #[must_use]
    fn add_invalidator(&mut self, invalidator: Invalidator) -> bool {
        self.invalidators.insert(invalidator)
    }
}

/// Counts a change of a [`State`] as unfinished until it's dropped, also when the change panics.
struct UnfinishedChange<'a>(&'a AtomicU32);

impl<'a> UnfinishedChange<'a> {
    fn new(unfinished_changes: &'a AtomicU32) -> Self {
        // Readers load the counter while holding the mutex that the change takes after this, so
        // they can't see the new value without this increment.
        unfinished_changes.fetch_add(1, Ordering::Relaxed);
        Self(unfinished_changes)
    }
}

impl Drop for UnfinishedChange<'_> {
    fn drop(&mut self) {
        // Pairs with the `Acquire` load in `State::get`: a reader that doesn't see this change as
        // unfinished anymore sees the invalidations it made.
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// A reference to the value of a [`State`]. It locks the `State` until it's dropped.
pub struct StateRef<'a, T> {
    inner: MutexGuard<'a, StateInner<T>>,
}

impl<T> Deref for StateRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.inner.value
    }
}

pub mod parking_lot_mutex_bincode {
    use bincode::{
        BorrowDecode,
        de::{BorrowDecoder, Decoder},
        enc::Encoder,
        error::{DecodeError, EncodeError},
    };

    use super::*;

    pub fn encode<T: Encode, E: Encoder>(
        mutex: &Mutex<T>,
        encoder: &mut E,
    ) -> Result<(), EncodeError> {
        mutex.lock().encode(encoder)
    }

    pub fn decode<Context, T: Decode<Context>, D: Decoder<Context = Context>>(
        decoder: &mut D,
    ) -> Result<Mutex<T>, DecodeError> {
        Ok(Mutex::new(T::decode(decoder)?))
    }

    pub fn borrow_decode<
        'de,
        Context,
        T: BorrowDecode<'de, Context>,
        D: BorrowDecoder<'de, Context = Context>,
    >(
        decoder: &mut D,
    ) -> Result<Mutex<T>, DecodeError> {
        Ok(Mutex::new(T::borrow_decode(decoder)?))
    }
}

/// **This API violates core assumption of turbo-tasks, is believed to be unsound, and there's no
/// plan fix it.** You should prefer to use [collectibles][crate::CollectiblesSource] instead of
/// state where at all possible. This API may be removed in the future.
///
/// An [internally-mutable] type, similar to [`RefCell`][std::cell::RefCell] or [`Mutex`] that can
/// be stored inside a [`VcValueType`].
///
/// **[`State`] should only be used with [`OperationVc`] and types that implement
/// [`OperationValue`]**.
///
/// Setting values inside a [`State`] bypasses the normal argument and return value tracking
/// that's tracks child function calls and re-runs tasks until their values settled. That system is
/// needed for [strong consistency]. [`OperationVc`] ensures that function calls are reconnected
/// with the parent/child call graph.
///
/// The value type that contains the `State` must use `#[turbo_tasks::value(evict = "never")]`.
/// Otherwise a task that still holds a reference to an evicted `State` would register itself as
/// dependent in the old copy, and later changes would not invalidate it. A successful persistent
/// task execution fails its completion check when it creates a `State`, but no cell with such a
/// value type. The check is task-level, so it can't detect an evictable `State` alongside an
/// unrelated non-evictable cell.
///
/// When reading a `State` with [`State::get`], the state itself (though not any values inside of
/// it) is marked as a dependency of the current task.
///
/// [internally-mutable]: https://doc.rust-lang.org/book/ch15-05-interior-mutability.html
/// [`VcValueType`]: crate::VcValueType
/// [strong consistency]: crate::OperationVc::read_strongly_consistent
/// [`OperationVc`]: crate::OperationVc
/// [`OperationValue`]: crate::OperationValue
#[derive(Encode, Decode)]
pub struct State<T> {
    serialization_invalidator: SerializationInvalidator,
    /// The number of changes that might have changed the value, but have not invalidated all
    /// dependent tasks yet.
    #[bincode(skip)]
    unfinished_changes: AtomicU32,
    #[bincode(with = "parking_lot_mutex_bincode")]
    inner: Mutex<StateInner<T>>,
}

impl<T: Debug> Debug for State<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("value", &self.inner.lock().value)
            .finish()
    }
}

impl<T: Default + OperationValue> Default for State<T> {
    fn default() -> Self {
        // Need to be explicit to ensure marking as stateful.
        Self::new(Default::default())
    }
}

impl<T> PartialEq for State<T> {
    fn eq(&self, _other: &Self) -> bool {
        false
    }
}
impl<T> Eq for State<T> {}

impl<T> State<T> {
    pub fn new(value: T) -> Self
    where
        T: OperationValue,
    {
        mark_state_created();
        Self {
            serialization_invalidator: get_serialization_invalidator(),
            unfinished_changes: AtomicU32::new(0),
            inner: Mutex::new(StateInner::new(value)),
        }
    }

    /// Gets the current value of the state. The current task will be registered
    /// as dependency of the state and will be invalidated when the state
    /// changes.
    pub fn get(&self) -> StateRef<'_, T> {
        let invalidator = get_invalidator();
        let mut inner = self.inner.lock();
        if let Some(invalidator) = invalidator
            && inner.add_invalidator(invalidator)
        {
            // The invalidators are serialized with the state. A snapshot might already have
            // persisted the state without this one.
            invalidate_serialization_on_completion(self.serialization_invalidator.task());
        }
        if self.unfinished_changes.load(Ordering::Acquire) > 0 {
            // This might be a new value that has not invalidated the current task yet. If the task
            // is clean, its cells and output would be assumed to be unchanged. Don't wait for the
            // change to finish: the caller can hold another `State`, which a snapshot might need
            // before the change can continue.
            mark_dirty_before_publishing();
        }
        StateRef { inner }
    }

    /// Gets the current value of the state. Untracked.
    pub fn get_untracked(&self) -> StateRef<'_, T> {
        StateRef {
            inner: self.inner.lock(),
        }
    }

    /// Runs `update` on the value and invalidates the dependent tasks when it returns `true`. When
    /// it panics, the value might have changed too, so they are invalidated before the panic
    /// continues.
    ///
    /// This is a single backend operation, so a snapshot contains either the old value with its
    /// invalidators, or the new value with invalidated dependent tasks.
    ///
    /// `before_invalidation` is a hook for tests, see [`State::set_with_hook_for_testing`].
    fn change(&self, update: impl FnOnce(&mut T) -> bool, before_invalidation: impl FnOnce()) {
        let mut change = Some((update, before_invalidation));
        with_turbo_tasks(|tt| {
            tt.run_as_operation(&mut || {
                let (update, before_invalidation) =
                    change.take().expect("the operation must run only once");
                let _span = trace_span!("change state value").entered();
                // This must happen before the value changes: a snapshot might have captured the
                // task, but not encoded it yet. This encodes the old value for it.
                tt.invalidate_serialization(self.serialization_invalidator.task());
                let _unfinished_change = UnfinishedChange::new(&self.unfinished_changes);
                let (result, invalidators) = {
                    let mut inner = self.inner.lock();
                    let result = catch_unwind(AssertUnwindSafe(|| update(&mut inner.value)));
                    if matches!(result, Ok(false)) {
                        return;
                    }
                    (result, take(&mut inner.invalidators))
                };
                before_invalidation();
                // The mutex must not be held here. This takes storage locks, and encoding a task
                // takes the mutex while holding a storage lock.
                Invalidator::invalidate_all(invalidators, &**tt);
                if let Err(panic) = result {
                    resume_unwind(panic);
                }
            })
        });
    }

    /// Sets the current state without comparing it with the old value. This
    /// should only be used if one is sure that the value has changed.
    pub fn set_unconditionally(&self, value: T) {
        self.set_with_hook_for_testing(value, || {});
    }

    /// Like [`State::set_unconditionally`], but calls `before_invalidation` when the value has
    /// changed, but the dependent tasks have not been invalidated yet.
    #[doc(hidden)]
    pub fn set_with_hook_for_testing(&self, value: T, before_invalidation: impl FnOnce()) {
        self.change(
            |current| {
                *current = value;
                true
            },
            before_invalidation,
        );
    }

    /// Whether a change has not finished invalidating the dependent tasks yet.
    #[doc(hidden)]
    pub fn has_unfinished_changes_for_testing(&self) -> bool {
        self.unfinished_changes.load(Ordering::Acquire) > 0
    }

    /// Updates the current state with the `update` function. The `update`
    /// function need to return `true` when the value was modified. Exposing
    /// the current value from the `update` function is not allowed and will
    /// result in incorrect cache invalidation.
    pub fn update_conditionally(&self, update: impl FnOnce(&mut T) -> bool) {
        self.change(update, || {});
    }
}

impl<T: PartialEq> State<T> {
    /// Update the current state when the `value` is different from the current
    /// value. `T` must implement [PartialEq] for this to work.
    pub fn set(&self, value: T) {
        // Checked first, so that setting an equal value doesn't persist the task again.
        if self.inner.lock().value == value {
            return;
        }
        self.change(
            |current| {
                // Another change might have set an equal value in the meantime.
                if *current == value {
                    return false;
                }
                *current = value;
                true
            },
            || {},
        );
    }
}
