use std::ops::Add;
use std::ops::Sub;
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

/// Interval between shutdown checks while blocked waiting for a permit.
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Counting unit and empty state of a semaphore counter.
pub trait ZeroAndOne {
    /// The empty state, zero: the counter blocks when no permits remain.
    const ZERO: Self;
    /// The counting unit, one: the smallest positive step the counter moves by.
    const ONE: Self;
}

impl ZeroAndOne for usize {
    const ZERO: Self = 0;
    const ONE: Self = 1;
}

impl ZeroAndOne for i32 {
    const ZERO: Self = 0;
    const ONE: Self = 1;
}

/// Bounded semaphore holding the remaining permits, shutdown-aware.
///
/// Relaxed admissions on signed counters take permits below zero, where negative permits read as
/// permits owed to the semaphore.
#[derive(Deref)]
pub struct Semaphore<T> {
    #[deref]
    sem: Arc<SemaphoreInner<T>>,
}

pub struct SemaphoreInner<T> {
    permits: Mutex<T>,
    cvar: Condvar,
}

/// Semaphore permit released on drop.
pub struct Permit<T>
where
    T: Add<Output = T> + Sub<Output = T> + PartialOrd + ZeroAndOne + Copy,
{
    sem: Arc<SemaphoreInner<T>>,
}

impl<T> Semaphore<T>
where
    T: Add<Output = T> + Sub<Output = T> + PartialOrd + ZeroAndOne + Copy,
{
    pub fn new(permits: T) -> Self {
        Self {
            sem: Arc::new(SemaphoreInner {
                permits: Mutex::new(permits),
                cvar: Condvar::new(),
            }),
        }
    }

    /// Acquires a permit, blocking while none are available and returning a permit released on
    /// drop. Returns an error when the application starts shutting down.
    pub fn acquire(&self) -> Result<Permit<T>, StateError> {
        self.acquire_slot()?;
        Ok(Permit { sem: Arc::clone(&self.sem) })
    }
}

impl<T> SemaphoreInner<T>
where
    T: Add<Output = T> + Sub<Output = T> + PartialOrd + ZeroAndOne + Copy,
{
    /// Acquires a permit, blocking while none are available.
    /// Returns an error when the application starts shutting down.
    pub fn acquire_slot(&self) -> Result<(), StateError> {
        let mut permits = self.permits.lock();
        while *permits <= T::ZERO {
            if GlobalState::is_shutdown() {
                return Err(StateError::StratusShutdown);
            }
            self.cvar.wait_for(&mut permits, SHUTDOWN_POLL_INTERVAL);
        }
        *permits = *permits - T::ONE;
        Ok(())
    }

    /// Releases a permit taken by acquire_slot or admit_relaxed.
    pub fn release_slot(&self) {
        let mut permits = self.permits.lock();
        *permits = *permits + T::ONE;
        self.cvar.notify_one();
    }
}

impl SemaphoreInner<i32> {
    /// Relaxed admission: takes a permit without checking availability, counting it as owed.
    pub fn admit_relaxed(&self) {
        let mut permits = self.permits.lock();
        *permits -= 1;
    }
}

impl<T> Drop for Permit<T>
where
    T: Add<Output = T> + Sub<Output = T> + PartialOrd + ZeroAndOne + Copy,
{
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
    fn spawn_acquire(sem: &Semaphore<usize>) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        let sem = Semaphore { sem: Arc::clone(&sem.sem) };
        std::thread::spawn(move || {
            let _permit = sem.acquire();
            let _ = tx.send(());
        });
        rx
    }

    #[test]
    fn test_acquire_blocks_without_permits() {
        let sem = Semaphore::new(1usize);
        let first = sem.acquire().unwrap();

        let rx = spawn_acquire(&sem);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "must block while permits are held");

        drop(first);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must proceed after a release");
    }

    #[test]
    fn test_permit_releases_on_drop() {
        let sem = Semaphore::new(1usize);
        drop(sem.acquire().unwrap());

        let rx = spawn_acquire(&sem);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "must not block after the permit drops");
    }

    #[test]
    fn test_admit_relaxed_takes_permits_below_zero() {
        let sem = Semaphore::new(2i32);
        assert!(sem.acquire_slot().is_ok());
        assert!(sem.acquire_slot().is_ok());
        assert_eq!(*sem.sem.permits.lock(), 0);

        // relaxed admission takes an owed permit, and acquire_slot must block while the debt is held
        sem.admit_relaxed();
        assert_eq!(*sem.sem.permits.lock(), -1);

        sem.release_slot();
        assert_eq!(*sem.sem.permits.lock(), 0);
    }
}
