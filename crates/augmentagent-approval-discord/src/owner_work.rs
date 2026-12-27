//! Owner requests in flight, so a deploy never cuts one off.
//!
//! Every request the owner makes (a Discord message, a button, a web turn)
//! holds a [`WorkGuard`] from the moment it is taken until its answer is
//! posted. A stop calls [`OwnerWork::close_when_idle`]: the daemon keeps
//! serving until nothing is running, and in the same instant stops taking
//! more. A message that arrives after that is deliberately left untouched for
//! the next process, which finds it (see `catch_up`).
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How often work tracked outside this process's guards is re-checked.
const POLL: Duration = Duration::from_millis(250);

#[derive(Default)]
struct State {
    active: usize,
    closed: bool,
}

#[derive(Clone, Default)]
pub struct OwnerWork {
    state: Arc<Mutex<State>>,
}

/// How [`OwnerWork::close_when_idle`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    /// Nothing was running when the door closed.
    Idle,
    /// The budgets ran out with this many guarded requests still running (0
    /// when only work tracked elsewhere was left).
    StillRunning(usize),
}

/// One request being worked on. Dropping it, also by a panic, ends it.
pub struct WorkGuard {
    state: Arc<Mutex<State>>,
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        lock(&self.state).active -= 1;
    }
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl OwnerWork {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take a new request, or `None` once the daemon is stopping: the caller
    /// must then leave the request where the next process finds it.
    pub fn admit(&self) -> Option<WorkGuard> {
        let mut state = lock(&self.state);
        if state.closed {
            return None;
        }
        state.active += 1;
        Some(WorkGuard { state: Arc::clone(&self.state) })
    }

    /// Count work that cannot be handed over (a button click exists only on
    /// this gateway connection), so it is done even while stopping.
    pub fn track(&self) -> WorkGuard {
        lock(&self.state).active += 1;
        WorkGuard { state: Arc::clone(&self.state) }
    }

    /// Spawn part of a request; it is counted until the task ends.
    pub fn spawn<F>(&self, task: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let guard = self.track();
        tokio::spawn(async move {
            let _guard = guard;
            task.await
        })
    }

    fn close_if(&self, idle_elsewhere: bool) -> bool {
        let mut state = lock(&self.state);
        if idle_elsewhere && state.active == 0 {
            state.closed = true;
        }
        state.closed && state.active == 0 && idle_elsewhere
    }

    /// Keep serving until nothing is running, then stop taking requests.
    /// `busy_elsewhere` reports work that holds no guard (a phone call). After
    /// `soft` new requests are no longer taken; what is running gets `hard`
    /// more, so one stuck request cannot block deploys for good.
    pub async fn close_when_idle(
        &self,
        busy_elsewhere: impl Fn() -> bool,
        soft: Duration,
        hard: Duration,
    ) -> Closed {
        let start = tokio::time::Instant::now();
        loop {
            if self.close_if(!busy_elsewhere()) {
                return Closed::Idle;
            }
            let waited = start.elapsed();
            if waited >= soft {
                lock(&self.state).closed = true;
            }
            if waited >= soft + hard {
                return Closed::StillRunning(lock(&self.state).active);
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Wait, still taking requests, for a moment with nothing running;
    /// `false` when `budget` ran out first.
    pub async fn wait_quiet(&self, busy_elsewhere: impl Fn() -> bool, budget: Duration) -> bool {
        let start = tokio::time::Instant::now();
        while lock(&self.state).active > 0 || busy_elsewhere() {
            if start.elapsed() >= budget {
                return false;
            }
            tokio::time::sleep(POLL).await;
        }
        true
    }

    /// Wait for the counted work to end; `false` when `budget` ran out first.
    pub async fn wait_idle(&self, budget: Duration) -> bool {
        let start = tokio::time::Instant::now();
        while lock(&self.state).active > 0 {
            if start.elapsed() >= budget {
                return false;
            }
            tokio::time::sleep(POLL).await;
        }
        true
    }
}

/// The daemon's one counter, shared by every owner surface.
pub fn owner_work() -> &'static OwnerWork {
    static WORK: OnceLock<OwnerWork> = OnceLock::new();
    WORK.get_or_init(OwnerWork::new)
}
