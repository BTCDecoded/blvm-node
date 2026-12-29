//! Live chain reads during a disconnect.
//!
//! A reorg writes restored coins before the mempool has taken the transactions
//! that spent them. `gettxout` waits out that window, then returns
//! [`CHAIN_VIEW_MOVED`] instead of a coin. A later read of the same odd
//! generation does not wait again. Clearing is explicit: a `?` after the
//! disconnect commit must leave the generation odd.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub const CHAIN_VIEW_MOVED: &str = "chain view moved";
pub const CHAIN_VIEW_WAIT: Duration = Duration::from_secs(5);

struct Gate {
    generation: AtomicU64,
    gave_up_on: AtomicU64,
    wait_max: Mutex<Duration>,
    wake: Mutex<()>,
    settled: Condvar,
}

static GATE: Gate = Gate {
    generation: AtomicU64::new(0),
    gave_up_on: AtomicU64::new(0),
    wait_max: Mutex::new(CHAIN_VIEW_WAIT),
    wake: Mutex::new(()),
    settled: Condvar::new(),
};

fn lock_wake() -> std::sync::MutexGuard<'static, ()> {
    GATE.wake.lock().unwrap_or_else(|err| err.into_inner())
}

// The gate is process-global. Lib tests run in parallel, and another test's
// `set_wait_for_test(1ms)` was cutting this wait from 40ms to under 30ms.
#[cfg(test)]
mod test_excl {
    use std::cell::Cell;
    use std::sync::{Mutex, MutexGuard};

    thread_local! {
        static HELD: Cell<bool> = const { Cell::new(false) };
    }
    static LOCK: Mutex<()> = Mutex::new(());

    pub struct Guard(Option<MutexGuard<'static, ()>>);

    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.take();
            HELD.with(|held| held.set(false));
        }
    }

    pub fn guard() -> Guard {
        let held = LOCK.lock().unwrap_or_else(|err| err.into_inner());
        HELD.with(|flag| flag.set(true));
        Guard(Some(held))
    }

    pub fn exclude() -> Option<MutexGuard<'static, ()>> {
        if HELD.with(|flag| flag.get()) {
            None
        } else {
            Some(LOCK.lock().unwrap_or_else(|err| err.into_inner()))
        }
    }
}

fn wait_max() -> Duration {
    *GATE.wait_max.lock().unwrap_or_else(|err| err.into_inner())
}

/// The generation is odd while a disconnect is visible and the mempool has not caught up.
pub fn is_odd() -> bool {
    #[cfg(test)]
    let _excl = test_excl::exclude();
    GATE.generation.load(Ordering::SeqCst) % 2 == 1
}

fn enter_gate() {
    #[cfg(test)]
    let _excl = test_excl::exclude();
    let _wake = lock_wake();
    let generation = GATE.generation.load(Ordering::SeqCst);
    if generation.is_multiple_of(2) {
        GATE.generation.fetch_add(1, Ordering::SeqCst);
    }
}

fn clear_gate() {
    #[cfg(test)]
    let _excl = test_excl::exclude();
    let _wake = lock_wake();
    let generation = GATE.generation.load(Ordering::SeqCst);
    if generation % 2 == 1 {
        GATE.generation.fetch_add(1, Ordering::SeqCst);
        GATE.settled.notify_all();
    }
}

/// Open the window. A second enter while it is already open does not move the generation.
pub fn enter() {
    #[cfg(test)]
    test_view_isolation::open_window(enter_gate);
    #[cfg(not(test))]
    enter_gate();
}

/// Close the window after the mempool has caught up, or after the coins were restored.
/// Even generations are left alone.
pub fn clear() {
    // Reorg tests share the process-global gate with the exclusive open-view
    // tests. `enter` already waits out that isolation; `clear` must too, or a
    // finishing reorg can even the generation under `is_odd()`.
    #[cfg(test)]
    test_view_isolation::close_window(clear_gate);
    #[cfg(not(test))]
    clear_gate();
}

/// Generation observed for this read. Waits at most [`CHAIN_VIEW_WAIT`] for an open window.
/// A read that already gave up on this generation returns at once.
pub fn wait_for_settle() -> u64 {
    #[cfg(test)]
    let _excl = test_excl::exclude();
    let generation = GATE.generation.load(Ordering::SeqCst);
    if generation.is_multiple_of(2) || GATE.gave_up_on.load(Ordering::SeqCst) == generation {
        return generation;
    }
    let started = Instant::now();
    let max = wait_max();
    let mut wake = lock_wake();
    let generation = loop {
        let generation = GATE.generation.load(Ordering::SeqCst);
        let left = max.saturating_sub(started.elapsed());
        if generation.is_multiple_of(2)
            || left.is_zero()
            || GATE.gave_up_on.load(Ordering::SeqCst) == generation
        {
            break generation;
        }
        let (guard, _) = GATE
            .settled
            .wait_timeout(wake, left)
            .unwrap_or_else(|err| err.into_inner());
        wake = guard;
    };
    drop(wake);
    if generation % 2 == 1 && GATE.gave_up_on.swap(generation, Ordering::SeqCst) != generation {
        let _wake = lock_wake();
        GATE.settled.notify_all();
    }
    GATE.generation.load(Ordering::SeqCst)
}

/// True when the window was open for `seen`, or the generation moved during the read.
pub fn refused(seen: u64) -> bool {
    #[cfg(test)]
    let _excl = test_excl::exclude();
    let now = GATE.generation.load(Ordering::SeqCst);
    seen % 2 == 1 || now != seen
}

/// Parallel lib tests share one chain-view gate. A reorg test that is not the
/// open-view test waits while that test holds the gate odd.
#[cfg(test)]
mod test_view_isolation {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, MutexGuard};

    struct State {
        readers: usize,
        exclusive: bool,
        window_open: bool,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        readers: 0,
        exclusive: false,
        window_open: false,
    });
    static MARKED: AtomicUsize = AtomicUsize::new(0);
    static CV: Condvar = Condvar::new();

    fn lock() -> MutexGuard<'static, State> {
        STATE.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn wait(state: MutexGuard<'static, State>) -> MutexGuard<'static, State> {
        CV.wait(state).unwrap_or_else(|err| err.into_inner())
    }

    fn lock_shared() -> MutexGuard<'static, State> {
        let mut state = lock();
        while state.exclusive {
            state = wait(state);
        }
        state
    }

    /// Change the gate outside exclusive isolation. The exclusive holder must
    /// not call this: tokio can resume that test on another thread.
    pub fn shared(change: impl FnOnce()) {
        let _state = lock_shared();
        change();
    }

    /// Open the gate and count as a user until it closes, so exclusive reset
    /// cannot land in the middle of the disconnect window.
    pub fn open_window(open: impl FnOnce()) {
        let mut state = lock_shared();
        open();
        if !state.window_open {
            state.window_open = true;
            state.readers += 1;
        }
    }

    pub fn close_window(close: impl FnOnce()) {
        let mut state = lock_shared();
        close();
        if state.window_open {
            state.window_open = false;
            state.readers -= 1;
            CV.notify_all();
        }
    }

    pub struct ShareGuard;

    impl Drop for ShareGuard {
        fn drop(&mut self) {
            lock().readers -= 1;
            CV.notify_all();
        }
    }

    pub struct ExclusiveGuard;

    impl Drop for ExclusiveGuard {
        fn drop(&mut self) {
            let mut state = lock();
            MARKED.store(0, Ordering::SeqCst);
            state.exclusive = false;
            CV.notify_all();
        }
    }

    pub fn marked(storage_ptr: usize) -> bool {
        storage_ptr != 0 && MARKED.load(Ordering::SeqCst) == storage_ptr
    }

    pub fn share(storage_ptr: usize) -> Option<ShareGuard> {
        if marked(storage_ptr) {
            return None;
        }
        // Unmarked gettxout ignores the process-global gate, so it must not
        // wait on exclusive isolation. The open-view test itself reads another
        // storage while holding exclusive.
        lock().readers += 1;
        Some(ShareGuard)
    }

    /// Isolation starts only once no user is left. Claiming it earlier would
    /// stop the reorg test that opened the window from closing it.
    pub fn exclusive(storage_ptr: usize) -> ExclusiveGuard {
        let mut state = lock();
        while state.exclusive || state.readers > 0 {
            state = wait(state);
        }
        state.exclusive = true;
        MARKED.store(storage_ptr, Ordering::SeqCst);
        ExclusiveGuard
    }
}

#[cfg(test)]
pub(crate) fn share_view_for_test(storage_ptr: usize) -> Option<test_view_isolation::ShareGuard> {
    test_view_isolation::share(storage_ptr)
}

/// Parallel lib tests share one gate. Only the storage marked by the open-view
/// test observes that gate; every other `gettxout` reads its own chain.
#[cfg(test)]
pub(crate) fn view_is_marked_for_test(storage_ptr: usize) -> bool {
    test_view_isolation::marked(storage_ptr)
}

#[cfg(test)]
pub(crate) fn exclusive_view_for_test(storage_ptr: usize) -> test_view_isolation::ExclusiveGuard {
    test_view_isolation::exclusive(storage_ptr)
}

#[cfg(test)]
fn set_wait_gate(wait: Duration) {
    let _excl = test_excl::exclude();
    *GATE.wait_max.lock().unwrap_or_else(|err| err.into_inner()) = wait;
}

#[cfg(test)]
fn reset_gate() {
    let _excl = test_excl::exclude();
    let _wake = lock_wake();
    GATE.generation.store(0, Ordering::SeqCst);
    GATE.gave_up_on.store(0, Ordering::SeqCst);
    *GATE.wait_max.lock().unwrap_or_else(|err| err.into_inner()) = CHAIN_VIEW_WAIT;
    GATE.settled.notify_all();
}

#[cfg(test)]
pub(crate) fn set_wait_for_test(wait: Duration) {
    test_view_isolation::shared(|| set_wait_gate(wait));
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    test_view_isolation::shared(reset_gate);
}

/// The exclusive open-view test already holds isolation. Tokio may resume it
/// on another thread, so these helpers skip the exclusive wait.
#[cfg(test)]
pub(crate) fn enter_for_exclusive_test() {
    enter_gate();
}

#[cfg(test)]
pub(crate) fn clear_for_exclusive_test() {
    clear_gate();
}

#[cfg(test)]
pub(crate) fn set_wait_for_exclusive_test(wait: Duration) {
    set_wait_gate(wait);
}

#[cfg(test)]
pub(crate) fn reset_for_exclusive_test() {
    reset_gate();
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            reset_for_exclusive_test();
        }
    }

    #[test]
    fn an_error_after_enter_leaves_the_generation_odd() {
        let _exclusive = exclusive_view_for_test(0);
        let _reset = Reset;
        reset_for_exclusive_test();
        enter_for_exclusive_test();
        let failed: Result<(), ()> = Err(());
        assert!(failed.is_err());
        assert!(is_odd());
        clear_for_exclusive_test();
        assert!(!is_odd());
    }

    #[test]
    fn a_second_wait_on_the_same_generation_does_not_block() {
        let _exclusive = exclusive_view_for_test(0);
        let _reset = Reset;
        reset_for_exclusive_test();
        set_wait_for_exclusive_test(Duration::from_millis(40));
        enter_for_exclusive_test();
        let started = Instant::now();
        let first = wait_for_settle();
        assert!(
            started.elapsed() >= Duration::from_millis(30),
            "{:?}",
            started.elapsed()
        );
        assert!(refused(first));
        let started = Instant::now();
        let second = wait_for_settle();
        assert!(
            started.elapsed() < Duration::from_millis(30),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(first, second);
        assert!(refused(second));
    }

    #[test]
    fn a_waiting_exclusive_test_lets_an_open_window_close() {
        // Another test's `clear` can close a shared window, so pin this one.
        let pinned = share_view_for_test(0);
        enter();
        let waiter = std::thread::spawn(|| {
            let _exclusive = exclusive_view_for_test(0);
            let _reset = Reset;
            assert!(!is_odd());
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished());
        enter();
        clear();
        drop(pinned);
        waiter.join().unwrap();
    }

    #[test]
    fn the_default_wait_is_five_seconds() {
        assert_eq!(CHAIN_VIEW_WAIT, Duration::from_secs(5));
    }
}
