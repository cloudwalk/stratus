use std::sync::Arc;
use std::time::Duration;

use derive_more::Deref;
use parking_lot::Condvar;
use parking_lot::Mutex;
use tokio::time::Instant;

use crate::GlobalState;
use crate::eth::types::StateError;

/// Amount of bytes in one GB (technically, GiB).
pub const GIGABYTE: usize = 1024 * 1024 * 1024;

pub struct DropTimer {
    instant: Instant,
    scope_name: &'static str,
}

impl DropTimer {
    pub fn start(scope_name: &'static str) -> Self {
        Self {
            instant: Instant::now(),
            scope_name,
        }
    }
}

impl Drop for DropTimer {
    fn drop(&mut self) {
        tracing::info!(ran_for = ?self.instant.elapsed(), "Timer: '{}' finished", self.scope_name);
    }
}

/// Interval between shutdown checks while blocked waiting for a slot.
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Bounded admission gate counting in-flight holders up to a limit, shutdown-aware.
///
/// Slots can also be taken past the limit through the relaxed admission path.
#[derive(Deref)]
pub struct Semaphore {
    #[deref]
    sem: Arc<SemaphoreInner>,
}

pub struct SemaphoreInner {
    limit: usize,
    inflight: Mutex<usize>,
    cvar: Condvar,
}

/// Admission slot released on drop.
pub struct Permit {
    sem: Arc<SemaphoreInner>,
}

impl Semaphore {
    pub fn new(limit: usize) -> Self {
        Self {
            sem: Arc::new(SemaphoreInner {
                limit,
                inflight: Mutex::new(0),
                cvar: Condvar::new(),
            }),
        }
    }

    /// Acquires a slot, blocking while in-flight holders reach the limit and returning a permit
    /// released on drop. Returns an error when the application starts shutting down.
    pub fn acquire(&self) -> Result<Permit, StateError> {
        self.acquire_slot()?;
        Ok(Permit { sem: Arc::clone(&self.sem) })
    }
}

impl SemaphoreInner {
    /// Acquires a slot, blocking while in-flight holders reach the limit.
    /// Returns an error when the application starts shutting down.
    pub fn acquire_slot(&self) -> Result<(), StateError> {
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

    /// Relaxed admission: takes a slot bypassing the limit.
    pub fn admit_relaxed(&self) {
        *self.inflight.lock() += 1;
    }

    /// Releases a slot taken by acquire_slot or admit_relaxed.
    pub fn release_slot(&self) {
        *self.inflight.lock() -= 1;
        self.cvar.notify_one();
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.sem.release_slot();
    }
}

#[cfg(test)]
pub mod test_utils {
    use alloy_primitives::Uint;
    use anyhow::Context;
    use fake::Dummy;
    use fake::Fake;
    use fake::Faker;
    use glob::glob;
    use rand::SeedableRng;
    use rand::rngs::SmallRng;

    fn generate_rng() -> rand::rngs::SmallRng {
        use std::time::SystemTime;
        use std::time::UNIX_EPOCH;

        use rand::SeedableRng;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("Failed to get system time").as_secs();
        rand::rngs::SmallRng::seed_from_u64(now)
    }

    fn deterministic_rng() -> SmallRng {
        SeedableRng::seed_from_u64(0)
    }

    /// Fake the first `size` values of type `T` using the default seed.
    ///
    /// Multiple calls of this (for the same `T` and `size`) will return the same list.
    pub fn fake_list<T: fake::Dummy<Faker>>(size: usize) -> Vec<T> {
        let mut rng = deterministic_rng();
        (0..size).map(|_| Faker.fake_with_rng::<T, _>(&mut rng)).collect()
    }

    /// Fake the first `T` value in the default seed.
    ///
    /// Multiple calls of this (for the same `T`) will return the same value.
    pub fn fake_first<T: fake::Dummy<Faker>>() -> T {
        let mut rng = deterministic_rng();
        Faker.fake_with_rng::<T, _>(&mut rng)
    }

    pub fn glob_to_string_paths(pattern: impl AsRef<str>) -> anyhow::Result<Vec<String>> {
        let pattern = pattern.as_ref();

        let iter = glob(pattern).with_context(|| format!("failed to parse glob pattern: {pattern}"))?;
        let mut paths = vec![];

        for entry in iter {
            let entry = entry.with_context(|| format!("failed to read glob entry with pattern: {pattern}"))?;
            let path = entry.to_str().with_context(|| format!("failed to convert path to string: {entry:?}"))?;
            paths.push(path.to_owned());
        }

        Ok(paths)
    }

    pub fn fake_option<T: Dummy<Faker>>() -> Option<T> {
        let mut rng = generate_rng();
        Some(Faker.fake_with_rng::<T, _>(&mut rng))
    }

    pub fn fake_option_uint<const N: usize, const L: usize>() -> Option<Uint<N, L>> {
        let mut rng = generate_rng();
        Some(Uint::random_with(&mut rng))
    }

    pub fn fake_uint<const N: usize, const L: usize>() -> Uint<N, L> {
        let mut rng = generate_rng();
        Uint::random_with(&mut rng)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// Spawns a thread acquiring a permit; returns a channel the thread signals on completion.
    fn spawn_acquire(sem: &Semaphore) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        let sem = Semaphore { sem: Arc::clone(&sem.sem) };
        std::thread::spawn(move || {
            let _permit = sem.acquire();
            let _ = tx.send(());
        });
        rx
    }

    #[test]
    fn test_acquire_blocks_at_limit() {
        let sem = Semaphore::new(1);
        let first = sem.acquire().unwrap();

        let rx = spawn_acquire(&sem);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "must block at the limit");

        drop(first);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must proceed after a release");
    }

    #[test]
    fn test_permit_releases_on_drop() {
        let sem = Semaphore::new(1);
        drop(sem.acquire().unwrap());

        let rx = spawn_acquire(&sem);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must not block after the permit drops");
    }

    #[test]
    fn test_admit_relaxed_exceeds_limit() {
        let sem = Semaphore::new(2);
        assert!(sem.acquire_slot().is_ok());
        assert!(sem.acquire_slot().is_ok());

        sem.admit_relaxed();
        assert_eq!(*sem.sem.inflight.lock(), 3);

        sem.release_slot();
        assert_eq!(*sem.sem.inflight.lock(), 2);
    }
}
