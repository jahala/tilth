//! Per-request wall-clock timeout wrapper for synchronous tool calls.
//!
//! Each call runs on a fresh thread, and the caller waits for its outcome or
//! for the limit, whichever comes first. A thread cannot be stopped from
//! outside, so one past its limit is abandoned: it keeps running until its
//! work returns. The timeout sets the [`Cancel`] the work was handed, so its
//! walks stop at their next entry; work that is not a walk runs to its end.
//! A [`ThreadTracker`] counts the abandoned threads still running, and new
//! work is refused at [`MAX_ABANDONED_THREADS`], so that slow operations do
//! not pile up threads without bound.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tilth_core::Cancel;

/// Warn-once threshold: print a single stderr line the first time the
/// abandoned-thread count crosses this value. [`Call::wait`] checks for
/// `==`, deliberately not `>=`, so the operator gets one signal at the
/// threshold rather than a flood as each subsequent timeout piles on. The hard
/// cap at [`MAX_ABANDONED_THREADS`] stops accepting work entirely, so silence
/// past this point is bounded.
const ABANDONED_THREAD_WARN: usize = 3;
/// Hard cap: refuse new work when this many prior threads are still running
/// after timeout. Prevents unbounded thread accumulation on stuck operations.
pub(crate) const MAX_ABANDONED_THREADS: usize = 8;

/// Live count of threads that timed out and are still running in the background.
/// Owned by `Services`, so tests instantiate their own instance rather than
/// serializing on a global. The count guards no other memory, so its
/// operations are `Relaxed`.
pub(crate) struct ThreadTracker {
    count: AtomicUsize,
}

impl ThreadTracker {
    pub(crate) fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
        }
    }

    pub(crate) fn is_at_cap(&self) -> bool {
        self.count.load(Ordering::Relaxed) >= MAX_ABANDONED_THREADS
    }

    /// Count a thread as abandoned, and say how many are.
    fn record_timeout(&self) -> usize {
        self.count.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn record_finish_after_timeout(&self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn current(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// Pre-load the counter to the hard cap so callers can assert the
    /// `is_at_cap()` branch without launching real timeouts.
    #[cfg(test)]
    pub(crate) fn saturate(&self) {
        self.count.store(MAX_ABANDONED_THREADS, Ordering::Relaxed);
    }
}

/// One call, between the thread that waits for it and the thread that works.
/// One lock decides whether the work ended or was abandoned, so an outcome
/// that is there is never dropped, and a thread is counted as abandoned
/// before it can count itself ended.
struct Call<R> {
    slot: Mutex<Slot<R>>,
    ended: Condvar,
    /// Handed to the work, and set when the call is abandoned, so the work's
    /// walks stop and the thread ends.
    cancel: Cancel,
}

struct Slot<R> {
    /// What the work came to, once it has ended.
    outcome: Option<Result<R, SpawnFailure>>,
    /// The caller stopped waiting.
    abandoned: bool,
}

impl<R> Call<R> {
    fn new() -> Self {
        Self {
            slot: Mutex::new(Slot {
                outcome: None,
                abandoned: false,
            }),
            ended: Condvar::new(),
            cancel: Cancel::default(),
        }
    }

    fn slot(&self) -> MutexGuard<'_, Slot<R>> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The working thread's side: hand over what the work came to. An
    /// abandoned one is dropped, and its thread leaves the count.
    fn end(&self, outcome: Result<R, SpawnFailure>, tracker: &ThreadTracker) {
        let mut slot = self.slot();
        if slot.abandoned {
            tracker.record_finish_after_timeout();
        } else {
            slot.outcome = Some(outcome);
            self.ended.notify_one();
        }
    }

    /// The caller's side: what the work came to, waiting up to `timeout` for
    /// it. Work that has not ended by then is abandoned.
    fn wait(&self, timeout: Duration, tracker: &ThreadTracker) -> Result<R, SpawnFailure> {
        let (mut slot, _) = self
            .ended
            .wait_timeout_while(self.slot(), timeout, |slot| slot.outcome.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(outcome) = slot.outcome.take() {
            return outcome;
        }
        slot.abandoned = true;
        let abandoned = tracker.record_timeout();
        drop(slot);
        self.cancel.set();
        if abandoned == ABANDONED_THREAD_WARN {
            crate::diag::emit(format_args!(
                "tilth: warning: {abandoned} abandoned threads still running. \
                 Consider reducing scope or increasing TILTH_TIMEOUT."
            ));
        }
        Err(SpawnFailure::Timeout)
    }
}

/// Reasons a `spawn_with_timeout` call did not return a value.
#[derive(Debug, PartialEq)]
pub(crate) enum SpawnFailure {
    Timeout,
    Panic,
}

/// Run an arbitrary closure on a fresh thread with a wall-clock timeout.
/// Returns `Ok(result)` on success. On timeout, returns `Err(SpawnFailure::Timeout)`,
/// sets the [`Cancel`] the closure was handed, and detaches the worker; the
/// tracker is incremented and the worker will decrement it when it exits.
/// On worker panic, returns `Err(Panic)`.
pub(crate) fn spawn_with_timeout<F, R>(
    tracker: &Arc<ThreadTracker>,
    timeout: Duration,
    work: F,
) -> Result<R, SpawnFailure>
where
    F: FnOnce(&Cancel) -> R + Send + 'static,
    R: Send + 'static,
{
    let call = Arc::new(Call::new());
    let (worker, count) = (Arc::clone(&call), Arc::clone(tracker));
    std::thread::spawn(move || {
        // Caught, so that a panic too is an outcome, and an abandoned thread
        // leaves the count however its work ends.
        let outcome = catch_unwind(AssertUnwindSafe(|| work(&worker.cancel)));
        worker.end(outcome.map_err(|_| SpawnFailure::Panic), &count);
    });
    call.wait(timeout, tracker)
}

/// A call's time limit, counted from when the call started. Work run
/// within it gets what is left and is abandoned, like any timed-out worker,
/// when that runs out. A call that must finish whatever happens, such as a
/// write, runs outside it and bounds only the work it can do without.
pub(crate) struct TimeLimit {
    tracker: Arc<ThreadTracker>,
    started: Instant,
    limit: Duration,
}

impl TimeLimit {
    pub(crate) fn starting_now(tracker: Arc<ThreadTracker>, limit: Duration) -> Self {
        Self {
            tracker,
            started: Instant::now(),
            limit,
        }
    }

    /// The whole limit, for messages that name it.
    pub(crate) fn limit(&self) -> Duration {
        self.limit
    }

    /// Run `work` within what is left of the limit, handing it the flag
    /// that stops its walks when the limit runs out. Work with nothing left
    /// is never started, so a zero limit refuses it every time.
    pub(crate) fn run<F, R>(&self, work: F) -> Result<R, SpawnFailure>
    where
        F: FnOnce(&Cancel) -> R + Send + 'static,
        R: Send + 'static,
    {
        let left = self.limit.saturating_sub(self.started.elapsed());
        if left.is_zero() {
            return Err(SpawnFailure::Timeout);
        }
        spawn_with_timeout(&self.tracker, left, work)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::ops::ControlFlow;
    use std::path::Path;

    use std::sync::atomic::AtomicBool;

    use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
    use tilth_core::program::walk::walker;
    use tilth_core::{Walk, WalkConfig};

    /// Long enough only to catch a hang.
    const HANG: Duration = Duration::from_secs(30);

    /// A walk, abandoned at its time limit, that never ends by itself: at
    /// each file its visitor waits for the test to send `go`.
    pub(crate) struct StalledWalk {
        pub(crate) go: Sender<()>,
        /// Receives once the walk has ended.
        pub(crate) ended: Receiver<()>,
        _tree: tempfile::TempDir,
    }

    /// Start a [`StalledWalk`] under `tracker` and return once its call has
    /// timed out. The visitor holds the work until `go`, so the limit always
    /// runs out first, however fast the machine.
    pub(crate) fn time_out_stalled_walk(tracker: &Arc<ThreadTracker>) -> StalledWalk {
        let tree = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs"] {
            std::fs::write(tree.path().join(name), "fn f() {}\n").unwrap();
        }
        let root = tree.path().to_path_buf();
        let (go, go_rx) = unbounded::<()>();
        let (ended_tx, ended) = bounded(1);
        let result = spawn_with_timeout(tracker, Duration::from_millis(1), move |cancel| {
            // One thread, so one visitor at most waits when the limit runs out.
            let config = WalkConfig {
                threads: Some(std::num::NonZeroUsize::MIN),
                cancel,
                ..WalkConfig::default()
            };
            walker(Walk::new(&root, config)).unwrap().collect(|| {
                |_: &Path| {
                    // An error means the test is over and dropped `go`.
                    let _ = go_rx.recv();
                    ControlFlow::Continue(None::<()>)
                }
            });
            ended_tx.send(()).unwrap();
        });
        assert_eq!(result, Err(SpawnFailure::Timeout));
        StalledWalk {
            go,
            ended,
            _tree: tree,
        }
    }

    /// Wait until no abandoned thread is left in `tracker`. A thread leaves
    /// just after its work returns.
    pub(crate) fn wait_for_no_abandoned(tracker: &ThreadTracker) {
        let deadline = Instant::now() + HANG;
        while tracker.current() > 0 {
            assert!(Instant::now() < deadline, "abandoned threads never ended");
            std::thread::yield_now();
        }
    }

    /// #587: a call past its limit stops its walk, so its thread ends and
    /// gives back its slot, however long the walk would have run.
    #[test]
    fn a_timed_out_walk_stops_and_its_thread_ends() {
        let tracker = Arc::new(ThreadTracker::new());
        let walk = time_out_stalled_walk(&tracker);
        assert_eq!(tracker.current(), 1);
        // Let the visitor finish the file it may hold; it is handed no other.
        walk.go.send(()).unwrap();
        walk.ended
            .recv_timeout(HANG)
            .expect("the walk went on after its call timed out");
        wait_for_no_abandoned(&tracker);
    }

    /// A thread is counted from its timeout until its work returns, a panic
    /// included.
    #[test]
    fn an_abandoned_thread_is_counted_until_its_work_returns() {
        let tracker = Arc::new(ThreadTracker::new());
        for panics in [false, true] {
            let (go, go_rx) = bounded::<()>(0);
            let result: Result<(), SpawnFailure> =
                spawn_with_timeout(&tracker, Duration::from_millis(1), move |_| {
                    let _ = go_rx.recv();
                    assert!(!panics, "boom");
                });
            assert_eq!(result, Err(SpawnFailure::Timeout));
            assert_eq!(tracker.current(), 1);
            go.send(()).unwrap();
            wait_for_no_abandoned(&tracker);
        }
    }

    /// Work can end between the moment its limit runs out and the moment the
    /// caller looks. Its answer is there, so the caller gets it, and its
    /// thread was never abandoned.
    #[test]
    fn work_that_ended_gives_its_answer_with_no_time_left() {
        let tracker = ThreadTracker::new();
        let call = Call::new();
        call.end(Ok(42), &tracker);
        assert_eq!(call.wait(Duration::ZERO, &tracker), Ok(42));
        assert!(!call.cancel.is_set());
        assert_eq!(tracker.current(), 0);
    }

    /// The same race as it happens: work that ends about when its limit runs
    /// out was either stopped, or gives its answer.
    #[test]
    fn work_that_ends_at_its_limit_is_stopped_or_gives_its_answer() {
        const LIMIT: Duration = Duration::from_micros(100);
        let tracker = Arc::new(ThreadTracker::new());
        for turn in 0..2_000 {
            let work = LIMIT + Duration::from_nanos(turn % 400 * 100);
            let (tx, rx) = bounded(1);
            let started = Instant::now();
            let answer = spawn_with_timeout(&tracker, LIMIT, move |cancel| {
                let _ = tx.send(cancel.clone());
                while started.elapsed() < work {
                    std::hint::spin_loop();
                }
            });
            let stopped = rx.recv_timeout(HANG).unwrap().is_set();
            assert_eq!(answer.is_err(), stopped, "{answer:?}, stopped: {stopped}");
        }
        wait_for_no_abandoned(&tracker);
    }

    #[test]
    fn fast_work_returns_ok_without_counter_change() {
        let tracker = Arc::new(ThreadTracker::new());
        let result = spawn_with_timeout(&tracker, Duration::from_secs(5), |_| 42_i32);
        assert_eq!(result.expect("fast work should not timeout"), 42);
        assert_eq!(tracker.current(), 0);
    }

    #[test]
    fn worker_panic_surfaces_as_panic_failure() {
        let tracker = Arc::new(ThreadTracker::new());
        let result: Result<(), SpawnFailure> =
            spawn_with_timeout(&tracker, Duration::from_secs(5), |_| {
                panic!("boom");
            });
        assert_eq!(result, Err(SpawnFailure::Panic));
        assert_eq!(tracker.current(), 0, "panic must not leak a tracker slot");
    }

    #[test]
    fn a_zero_time_limit_never_starts_its_work() {
        let tracker = Arc::new(ThreadTracker::new());
        let started = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&started);
        let result = TimeLimit::starting_now(Arc::clone(&tracker), Duration::ZERO)
            .run(move |_| flag.store(true, Ordering::SeqCst));
        assert_eq!(result, Err(SpawnFailure::Timeout));
        assert!(
            !started.load(Ordering::SeqCst),
            "work ran with no time left"
        );
        assert_eq!(tracker.current(), 0, "nothing was abandoned");
    }

    #[test]
    fn saturated_tracker_reports_at_cap() {
        let tracker = Arc::new(ThreadTracker::new());
        assert!(!tracker.is_at_cap());
        tracker.saturate();
        assert!(tracker.is_at_cap());
    }
}
