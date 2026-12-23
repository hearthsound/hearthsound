//! The per-instance budgets the pipeline respects.
//!
//! An administrator configures, per provider instance, how much of that
//! backend's capacity the server may use: `maxConcurrentSearches` and
//! `searchesPerHour` for searches, and `maxConcurrent` for downloads. This
//! module turns those numbers into the objects that enforce them.
//!
//! The budgets are built lazily, on the first search or download that names an
//! instance, and follow the instance's configuration from then on, so a rebuild
//! of the provider registry - which is what an administrator's change causes -
//! is picked up without a restart. A search budget is rebuilt when its numbers
//! change; the download slots keep the permits they already handed out and only
//! change their limit, so raising or lowering `maxConcurrent` cannot let more
//! downloads run than the new limit allows. Each budget belongs to one instance
//! id and is shared by every clone of the orchestrator.
//!
//! The download side also carries the in-flight registry: the orchestrator
//! records which acquisition is downloading from which instance, at which
//! priority, so a `play` request that finds every download slot of an instance
//! busy can cancel the least urgent bulk download and take its place.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use hearthsound_core::Priority;
use hearthsound_plugin_host::RegistryInstance;
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

/// How many searches an instance may start back to back before its hourly
/// budget paces them.
///
/// The burst exists so an interactive search never queues behind a handful of
/// background ones; the design fixes it at ten.
pub const SEARCH_BURST: u32 = 10;

/// One instance's search budget.
///
/// The slots bound how many searches run at once and the limiter bounds how
/// many start per hour. Every search spends from the limiter, so the
/// configured `searchesPerHour` is what the backend sees, but not every search
/// waits for it:
///
/// - a `play` or `next` search, which a listener waits on, spends a token when
///   one is left and starts regardless, and is first in line for a search slot
///   (it queues as an interactive waiter, so a slot that frees up is its own);
/// - a prewarm search spends a token or is skipped when none is left, and
///   takes a slot only when no interactive search waits; at most one search
///   slot fewer than the instance allows runs prewarms;
/// - `queue`, `background` and `upgrade` searches wait for a token, then for
///   a slot no interactive search waits for.
#[derive(Clone)]
pub(crate) struct SearchBudget {
    /// How many searches may run at once; a waiting interactive search is
    /// served first.
    pub(crate) searches: Arc<InstanceSlots>,
    /// How many searches may start per hour, with a burst of [`SEARCH_BURST`].
    pub(crate) hourly: Arc<DefaultDirectRateLimiter>,
    /// How many prewarm searches may run at once: one fewer than `searches`
    /// allows, and at least one.
    pub(crate) prewarms: Arc<Semaphore>,
    /// How many searches run at once, as configured.
    max_concurrent_searches: u32,
    /// How many searches start per hour, as configured.
    searches_per_hour: u32,
}

impl SearchBudget {
    /// Builds the search budget of an instance.
    ///
    /// # Parameters
    ///
    /// - `max_concurrent_searches`: how many searches may run at once; zero is
    ///   treated as one, because a budget that admits nothing could never
    ///   recover.
    /// - `searches_per_hour`: how many searches may start per hour; zero is
    ///   treated as one.
    fn new(max_concurrent_searches: u32, searches_per_hour: u32) -> SearchBudget {
        let permits = max_concurrent_searches.max(1) as usize;
        let per_hour = NonZeroU32::new(searches_per_hour.max(1)).unwrap_or(NonZeroU32::MIN);
        let burst =
            NonZeroU32::new(SEARCH_BURST.min(searches_per_hour.max(1))).unwrap_or(NonZeroU32::MIN);
        SearchBudget {
            searches: InstanceSlots::new(max_concurrent_searches),
            prewarms: Arc::new(Semaphore::new(permits.saturating_sub(1).max(1))),
            hourly: Arc::new(RateLimiter::direct(
                Quota::per_hour(per_hour).allow_burst(burst),
            )),
            max_concurrent_searches,
            searches_per_hour,
        }
    }

    /// Returns whether the budget was built from these settings.
    fn matches(&self, max_concurrent_searches: u32, searches_per_hour: u32) -> bool {
        self.max_concurrent_searches == max_concurrent_searches
            && self.searches_per_hour == searches_per_hour
    }
}

/// One download that is in flight on an instance.
///
/// The record is what preemption reads: a `play` request that needs a slot
/// cancels the least urgent in-flight download whose priority is `background` or
/// `upgrade`, and the download's own task is woken through its
/// [`Notify`](tokio::sync::Notify) so it releases the slot immediately instead
/// of waiting for its next poll.
struct InFlightDownload {
    /// The acquisition whose download is in flight.
    acquisition_id: Uuid,
    /// The instance the download runs on.
    instance_id: Uuid,
    /// The acquisition's priority.
    priority: Priority,
    /// Whether a `play` request already preempted this attempt.
    ///
    /// A victim stays registered until its task notices the preemption and
    /// unregisters, so a second interactive request must be able to see that it
    /// is already paying for a slot and pick another download. The mark is
    /// cleared by registering the attempt again, which is what the retry does.
    preempted: AtomicBool,
    /// Wakes the download's task when a `play` request preempts it.
    preempted_signal: Arc<Notify>,
}

/// One instance's download slots.
///
/// The limit is read on every use rather than baked into a semaphore, so an
/// administrator raising or lowering `maxConcurrent` takes effect at once: a
/// raise wakes the waiters, and a lower limit simply stops handing out permits
/// until enough attempts have ended. A permit is a count of one download, so
/// the permits already taken keep counting against the new limit.
///
/// A slot that frees up while an interactive request waits belongs to that
/// request. The interactive request preempted a bulk download to get it, so
/// neither the preempted download's retry nor a newcomer may take it: a caller
/// that is not waiting yet takes a free slot only when no interactive request
/// waits, and a waiting bulk caller only under the same condition. Every
/// release wakes all waiters to look again, since a single wake-up could land
/// on a bulk waiter that must leave the slot alone.
pub(crate) struct InstanceSlots {
    /// The limit, the running downloads and the interactive waiters.
    state: Mutex<SlotState>,
    /// Wakes the waiters when a slot frees up or the limit rises.
    freed: Notify,
}

/// The counters of one instance's download slots.
struct SlotState {
    /// How many downloads may run at once, as configured.
    limit: u32,
    /// How many downloads are running.
    in_use: u32,
    /// How many interactive requests are waiting for a slot.
    interactive_waiting: u32,
}

impl InstanceSlots {
    /// Builds the slots of an instance.
    ///
    /// # Parameters
    ///
    /// - `limit`: how many downloads may run at once; zero is treated as one,
    ///   because a budget that admits nothing could never recover.
    fn new(limit: u32) -> Arc<InstanceSlots> {
        Arc::new(InstanceSlots {
            state: Mutex::new(SlotState {
                limit: limit.max(1),
                in_use: 0,
                interactive_waiting: 0,
            }),
            freed: Notify::new(),
        })
    }

    /// Records a new configured limit.
    ///
    /// A raise has spare capacity straight away, so every waiter is woken to
    /// look; a lower limit needs no wake-up, because the permits already taken
    /// stop new ones until they are given back.
    ///
    /// # Parameters
    ///
    /// - `limit`: the configured `maxConcurrent`.
    fn set_limit(&self, limit: u32) {
        let limit = limit.max(1);
        let previous = std::mem::replace(&mut lock(&self.state).limit, limit);
        if limit > previous {
            self.freed.notify_waiters();
        }
    }

    /// Takes a slot when one is free and no interactive request is waiting.
    ///
    /// # Returns
    ///
    /// The permit, which the caller holds for the whole attempt, or `None` when
    /// the instance is at its limit or a waiting interactive request is owed
    /// the next slot.
    pub(crate) fn try_acquire(self: &Arc<Self>) -> Option<SlotPermit> {
        self.take(false)
    }

    /// Counts an interactive request among the waiters.
    ///
    /// The request queues before it preempts a bulk download, so the slot the
    /// victim gives back cannot be taken by anyone else in between.
    ///
    /// # Returns
    ///
    /// The request's place, to pass to [`InstanceSlots::acquire`].
    pub(crate) fn queue_interactive(self: &Arc<Self>) -> InteractiveWaiter {
        lock(&self.state).interactive_waiting += 1;
        InteractiveWaiter {
            slots: Arc::clone(self),
        }
    }

    /// Waits for a free slot.
    ///
    /// An interactive caller stays counted as waiting until it holds a slot or
    /// its future is dropped, and while it does, no bulk caller takes a slot.
    ///
    /// # Parameters
    ///
    /// - `waiter`: the caller's place from [`InstanceSlots::queue_interactive`]
    ///   when it serves a listener waiting to play, or `None` for bulk work.
    ///
    /// # Returns
    ///
    /// The permit, once a slot was taken.
    pub(crate) async fn acquire(self: &Arc<Self>, waiter: Option<InteractiveWaiter>) -> SlotPermit {
        let interactive = waiter.is_some();
        let _waiter = waiter;
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            // Registering before the attempt is what closes the window in which
            // a release would be lost between the check and the wait.
            freed.as_mut().enable();
            if let Some(permit) = self.take(interactive) {
                return permit;
            }
            freed.await;
        }
    }

    /// Takes a slot when the caller may have one.
    ///
    /// # Parameters
    ///
    /// - `waiting_interactive`: whether the caller is an interactive request
    ///   counted among the waiters, which may take any free slot.
    fn take(self: &Arc<Self>, waiting_interactive: bool) -> Option<SlotPermit> {
        let mut state = lock(&self.state);
        if state.in_use >= state.limit || (!waiting_interactive && state.interactive_waiting > 0) {
            return None;
        }
        state.in_use += 1;
        Some(SlotPermit {
            slots: Arc::clone(self),
        })
    }
}

/// One interactive request's place among an instance's slot waiters.
///
/// Dropping it - when the request got its slot or gave up waiting - removes
/// the request from the count and wakes the bulk waiters it held back.
pub(crate) struct InteractiveWaiter {
    /// The slots the request waits for.
    slots: Arc<InstanceSlots>,
}

impl Drop for InteractiveWaiter {
    /// Removes the request from the count of interactive waiters.
    fn drop(&mut self) {
        let mut state = lock(&self.slots.state);
        state.interactive_waiting = state.interactive_waiting.saturating_sub(1);
        drop(state);
        self.slots.freed.notify_waiters();
    }
}

/// One download's hold on an instance's slots.
///
/// Dropping the permit gives the slot back and wakes the waiters, which is
/// what lets a preempted or finished attempt hand its place to the next one.
pub(crate) struct SlotPermit {
    /// The slots the permit was taken from.
    slots: Arc<InstanceSlots>,
}

impl Drop for SlotPermit {
    /// Gives the slot back.
    fn drop(&mut self) {
        let mut state = lock(&self.slots.state);
        state.in_use = state.in_use.saturating_sub(1);
        drop(state);
        self.slots.freed.notify_waiters();
    }
}

/// The download budget of every instance, with the in-flight registry.
#[derive(Default)]
pub(crate) struct DownloadBudgets {
    /// The download slots of each instance, keyed by instance id.
    slots: Mutex<HashMap<Uuid, Arc<InstanceSlots>>>,
    /// The downloads in flight, keyed by acquisition id.
    in_flight: Mutex<HashMap<Uuid, InFlightDownload>>,
}

impl DownloadBudgets {
    /// Builds an empty budget map.
    pub(crate) fn new() -> DownloadBudgets {
        DownloadBudgets::default()
    }

    /// Returns the download slots of an instance.
    ///
    /// The slots are built on first use and their limit is updated from the
    /// instance's `maxConcurrent` on every call, so a configuration change takes
    /// effect without a restart and without losing the permits already held.
    ///
    /// # Parameters
    ///
    /// - `instance`: the instance whose budget is wanted.
    pub(crate) fn slots(&self, instance: &RegistryInstance) -> Arc<InstanceSlots> {
        let mut slots = lock(&self.slots);
        let entry = slots
            .entry(instance.id())
            .or_insert_with(|| InstanceSlots::new(instance.host_config().max_concurrent));
        entry.set_limit(instance.host_config().max_concurrent);
        Arc::clone(entry)
    }

    /// Records a download that is starting.
    ///
    /// # Parameters
    ///
    /// - `acquisition_id`: the acquisition whose download is in flight.
    /// - `instance_id`: the instance serving it.
    /// - `priority`: the acquisition's priority.
    ///
    /// # Returns
    ///
    /// The notifier the download's task waits on to learn that a `play` request
    /// took its slot.
    pub(crate) fn register(
        &self,
        acquisition_id: Uuid,
        instance_id: Uuid,
        priority: Priority,
    ) -> Arc<Notify> {
        let preempted = Arc::new(Notify::new());
        lock(&self.in_flight).insert(
            acquisition_id,
            InFlightDownload {
                acquisition_id,
                instance_id,
                priority,
                preempted: AtomicBool::new(false),
                preempted_signal: Arc::clone(&preempted),
            },
        );
        preempted
    }

    /// Forgets a download that ended.
    ///
    /// # Parameters
    ///
    /// - `acquisition_id`: the acquisition whose download ended.
    pub(crate) fn unregister(&self, acquisition_id: Uuid) {
        lock(&self.in_flight).remove(&acquisition_id);
    }

    /// Preempts the least urgent bulk download of an instance.
    ///
    /// Only a `play` request preempts, and only a download whose priority is
    /// `background` or `upgrade` can be preempted: an interactive or queued
    /// download is never cancelled for another caller.
    ///
    /// Each in-flight download is preempted at most once per attempt. A victim
    /// keeps its registration until its task notices the preemption, so without
    /// the mark two interactive requests arriving together would both pick the
    /// same victim and the other bulk download would keep its slot. Registering
    /// the attempt again - which the retry does - clears the mark.
    ///
    /// # Parameters
    ///
    /// - `instance_id`: the instance whose downloads are in flight.
    /// - `requester_priority`: the priority of the request that needs the slot.
    ///
    /// # Returns
    ///
    /// The acquisition whose download was preempted, or `None` when nothing
    /// could be preempted.
    pub(crate) fn preempt(&self, instance_id: Uuid, requester_priority: Priority) -> Option<Uuid> {
        if requester_priority != Priority::Play {
            return None;
        }
        let in_flight = lock(&self.in_flight);
        let victim = in_flight
            .values()
            .filter(|download| {
                download.instance_id == instance_id
                    && download.priority >= Priority::Background
                    && !download.preempted.load(Ordering::Acquire)
            })
            .max_by_key(|download| download.priority)
            .map(|download| {
                download.preempted.store(true, Ordering::Release);
                (
                    download.acquisition_id,
                    Arc::clone(&download.preempted_signal),
                )
            })?;
        drop(in_flight);
        // `notify_one` stores a permit when nobody is waiting yet, so the wake-up
        // cannot be lost between the registration and the download's next poll.
        victim.1.notify_one();
        Some(victim.0)
    }
}

/// The budgets of every instance the pipeline has used.
#[derive(Default)]
pub(crate) struct InstanceBudgets {
    /// The search budget of each instance, keyed by instance id.
    searches: Mutex<HashMap<Uuid, SearchBudget>>,
}

impl InstanceBudgets {
    /// Builds an empty budget map.
    pub(crate) fn new() -> InstanceBudgets {
        InstanceBudgets::default()
    }

    /// Returns the search budget of an instance.
    ///
    /// The budget is built on first use and rebuilt when the instance's
    /// `maxConcurrentSearches` or `searchesPerHour` changed, so the budget
    /// always reflects the configuration the registry currently serves. A
    /// rebuild replaces the budget, which resets the hourly tokens of that
    /// instance; that is deliberate, because the limit the administrator just
    /// chose is the one that should take effect.
    ///
    /// # Parameters
    ///
    /// - `instance`: the instance whose budget is wanted.
    pub(crate) fn search_budget(&self, instance: &RegistryInstance) -> SearchBudget {
        let config = instance.host_config();
        let mut budgets = lock(&self.searches);
        if let Some(budget) = budgets.get(&instance.id())
            && budget.matches(config.max_concurrent_searches, config.searches_per_hour)
        {
            return budget.clone();
        }
        let budget = SearchBudget::new(config.max_concurrent_searches, config.searches_per_hour);
        budgets.insert(instance.id(), budget.clone());
        budget
    }
}

/// Locks a mutex, ignoring poisoning.
///
/// The state behind the lock is a map of budgets and in-flight downloads, which
/// stays consistent even if a task panicked while holding the lock, so poisoning
/// is not a reason to stop the server.
///
/// # Panics
///
/// Does not panic; the underlying lock's poisoning is ignored.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
