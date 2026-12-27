//! Pre-boot replacements for any persistent driver. A spare can only
//! replace an active worker, so concurrency never exceeds the job limit.
use crate::project::Project;
#[cfg(test)]
use crate::project::Protocol;
use std::{sync::Mutex, time::Duration};

pub(crate) const SLOW_AFTER: Duration = Duration::from_secs(10);

pub fn reserve<T>(
    config: &Project,
    cold: bool,
    jobs: usize,
    total: usize,
    mut spawn: impl FnMut() -> Option<T>,
) -> Mutex<Vec<T>> {
    let mut idle = Vec::new();
    if config.protocol.persistent() && !cold && jobs > 1 && total > jobs {
        for _ in 0..config.worker_spares {
            if let Some(worker) = spawn() {
                idle.push(worker);
            }
        }
    }
    Mutex::new(idle)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reserves_are_optional_bounded_and_never_spawn_for_cold_or_small_runs() {
        let mut cfg = Project::default();
        cfg.protocol = Protocol::Ready;
        cfg.worker_spares = 2;
        for (cold, jobs, total, expected) in [
            (true, 2, 30, 0),
            (false, 1, 30, 0),
            (false, 8, 5, 0),
            (false, 2, 30, 2),
        ] {
            let spares = reserve(&cfg, cold, jobs, total, || Some(42));
            assert_eq!(spares.into_inner().unwrap().len(), expected);
        }
        let none = reserve(&cfg, false, 2, 30, || None::<usize>);
        assert!(none.into_inner().unwrap().is_empty());
    }
}
