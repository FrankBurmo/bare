use std::sync::{Mutex, MutexGuard};

/// Behold tilstanden og logg når en lås må gjenopprettes etter en panikk.
pub(crate) fn lock_or_recover<'a, T>(mutex: &'a Mutex<T>, name: &str) -> MutexGuard<'a, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            log::warn!("Gjenoppretter forgiftet lås: {name}");
            mutex.clear_poison();
            guard
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_existing_state_without_leaving_the_mutex_poisoned() {
        let mutex = Mutex::new(0);
        let panic = std::panic::catch_unwind(|| {
            let mut value = mutex.lock().unwrap();
            *value = 42;
            panic!("test panic while holding the lock");
        });
        assert!(panic.is_err());
        assert!(mutex.is_poisoned());

        assert_eq!(*lock_or_recover(&mutex, "test"), 42);
        assert!(!mutex.is_poisoned());
        assert_eq!(*mutex.lock().unwrap(), 42);
    }
}
