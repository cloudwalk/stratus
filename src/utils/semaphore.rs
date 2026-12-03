use std::sync::Arc;
use std::time::Duration;

use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::GlobalState;
use crate::eth::types::StateError;

/// Interval between shutdown checks while blocked waiting for a slot.
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Bounded counting semaphore. Blocking acquisition polls node shutdown and
/// fails instead of blocking forever when the application is shutting down.
pub trait Semaphore: Send + Sync {
    /// Blocks until a slot is available, returning an error on shutdown.
    fn acquire_slot(&self) -> Result<(), StateError>;

    /// Releases a slot taken by a previous [`Semaphore::acquire_slot`], waking one blocked acquirer.
    fn release_slot(&self);
}

/// Classic counting semaphore: counts free slots **down** from a fixed capacity to zero.
pub struct CountDownSemaphore {
    permits: Mutex<usize>,
    cvar: Condvar,
}

impl CountDownSemaphore {
    /// Creates a semaphore with `capacity` free slots.
    pub fn new(capacity: usize) -> Self {
        Self {
            permits: Mutex::new(capacity),
            cvar: Condvar::new(),
        }
    }
}

impl Semaphore for CountDownSemaphore {
    fn acquire_slot(&self) -> Result<(), StateError> {
        let mut permits = self.permits.lock();
        while *permits == 0 {
            if GlobalState::is_shutdown() {
                return Err(StateError::StratusShutdown);
            }
            self.cvar.wait_for(&mut permits, SHUTDOWN_POLL_INTERVAL);
        }
        *permits -= 1;
        Ok(())
    }

    fn release_slot(&self) {
        *self.permits.lock() += 1;
        self.cvar.notify_one();
    }
}

/// Admission gate: counts in-flight holders **up** to a fixed limit.
pub struct CountUpSemaphore {
    limit: usize,
    inflight: Mutex<usize>,
    cvar: Condvar,
}

impl CountUpSemaphore {
    /// Creates an empty gate that admits up to `limit` concurrent holders.
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            inflight: Mutex::new(0),
            cvar: Condvar::new(),
        }
    }

    /// Takes a slot immediately without checking the limit, for callers that deliberately admit
    /// above it while a higher-level condition holds (unified EVM pool relaxed path).
    pub fn admit_relaxed_slot(&self) {
        *self.inflight.lock() += 1;
    }
}

impl Semaphore for CountUpSemaphore {
    fn acquire_slot(&self) -> Result<(), StateError> {
        let mut inflight = self.inflight.lock();
        while *inflight >= self.limit {
            if GlobalState::is_shutdown() {
                return Err(StateError::StratusShutdown);
            }
            self.cvar.wait_for(&mut inflight, SHUTDOWN_POLL_INTERVAL);
        }
        *inflight += 1;
        Ok(())
    }

    fn release_slot(&self) {
        *self.inflight.lock() -= 1;
        self.cvar.notify_one();
    }
}

/// Slot of a semaphore taken by [`SemaphorePermit::acquire`], released on drop.
pub struct SemaphorePermit<S: Semaphore> {
    sem: Arc<S>,
}

impl<S: Semaphore> SemaphorePermit<S> {
    /// Acquires a slot from `sem` and returns a permit that releases it on drop.
    pub fn acquire(sem: Arc<S>) -> Result<Self, StateError> {
        sem.acquire_slot()?;
        Ok(Self { sem })
    }
}

impl<S: Semaphore> Drop for SemaphorePermit<S> {
    fn drop(&mut self) {
        self.sem.release_slot();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// Spawns a thread acquiring a slot; returns a channel the thread signals on completion.
    fn spawn_acquire_slot(sem: Arc<impl Semaphore + 'static>) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sem.acquire_slot();
            let _ = tx.send(());
        });
        rx
    }

    #[test]
    fn test_count_down_blocks_when_exhausted() {
        let sem = Arc::new(CountDownSemaphore::new(1));
        assert!(sem.acquire_slot().is_ok());

        let rx = spawn_acquire_slot(Arc::clone(&sem));
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "must block when the capacity is exhausted"
        );

        sem.release_slot();
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must proceed after a release");
    }

    #[test]
    fn test_count_up_blocks_at_limit() {
        let sem = Arc::new(CountUpSemaphore::new(1));
        assert!(sem.acquire_slot().is_ok());

        let rx = spawn_acquire_slot(Arc::clone(&sem));
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "must block at the limit");

        sem.release_slot();
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must proceed after a release");
    }

    #[test]
    fn test_count_up_relaxed_admission_exceeds_limit() {
        let sem = CountUpSemaphore::new(2);
        assert!(sem.acquire_slot().is_ok());
        assert!(sem.acquire_slot().is_ok());

        sem.admit_relaxed_slot();
        assert_eq!(*sem.inflight.lock(), 3);

        sem.release_slot();
        assert_eq!(*sem.inflight.lock(), 2);
    }

}
