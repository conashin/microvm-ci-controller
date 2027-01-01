//! Decides how many runners each pool may have. Pure: no I/O, fully unit tested.
//!
//! The CI platform owns the job queue. Every tick this computes, per pool, the
//! number of runners that should exist, and the runtime moves towards it.

use std::time::Duration;

#[derive(Debug, Clone, Copy, Default)]
pub struct PoolState {
    pub min_idle: u32,
    pub max: u32,
    pub mem_mib: u64,
    /// Being booted or restored, or not yet online.
    pub starting: u32,
    pub idle: u32,
    pub busy: u32,
    /// Gets no new runners for now, so it must not hold up the others.
    pub paused: bool,
}

/// A job waiting on the platform.
#[derive(Debug, Clone, Copy)]
pub struct Job {
    /// The one that can run it.
    pub pool: usize,
    pub waited: Duration,
}

/// When a job has waited this long for room, younger ones no longer take what
/// room there is. Until then they may, as it would be idle.
pub const PATIENCE: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allocation {
    /// Runners (busy included) the pool should have.
    pub allowed: u32,
    /// Queued jobs that cannot get a runner because of global limits.
    pub unmet: u32,
}

/// Priorities under the global limits:
/// 1. busy runners are never touched;
/// 2. queued jobs, keeping runners that already exist where they are, then those
///    that have waited longest;
/// 3. the warm reserve (`min_idle`), in configuration order.
pub fn allocate(pools: &[PoolState], jobs: &[Job], max_runners: u32, mem_budget_mib: u64) -> Vec<Allocation> {
    let n = pools.len();
    let mut allowed: Vec<u32> = pools.iter().map(|p| p.busy).collect();
    let mut count: u32 = allowed.iter().sum();
    let mut mem: u64 = pools.iter().map(|p| p.busy as u64 * p.mem_mib).sum();
    let mut need = vec![0u32; n];
    for j in jobs {
        need[j.pool] += 1;
    }
    for (need, p) in need.iter_mut().zip(pools) {
        *need = (*need).min(if p.paused { p.starting + p.idle } else { p.max.saturating_sub(p.busy) });
    }

    let mut grant = |i: usize, allowed: &mut Vec<u32>| -> bool {
        if count >= max_runners || mem + pools[i].mem_mib > mem_budget_mib {
            return false;
        }
        allowed[i] += 1;
        count += 1;
        mem += pools[i].mem_mib;
        true
    };

    // Existing not-yet-busy runners that can serve queued jobs stay where they are,
    // so a saturated host does not shuffle runners between pools every tick.
    let mut kept = vec![0u32; n];
    for i in 0..n {
        while kept[i] < need[i].min(pools[i].starting + pools[i].idle) && grant(i, &mut allowed) {
            kept[i] += 1;
        }
    }
    let mut oldest_first = jobs.to_vec();
    oldest_first.sort_by_key(|j| std::cmp::Reverse(j.waited));
    let mut reserved = false;
    for Job { pool: i, waited } in oldest_first {
        if kept[i] > 0 {
            kept[i] -= 1;
        } else if allowed[i] - pools[i].busy < need[i] && !grant(i, &mut allowed) {
            // Not for one that had no room even on an empty host.
            reserved = waited >= PATIENCE && pools[i].mem_mib <= mem_budget_mib;
            if reserved {
                break;
            }
        }
    }

    let mut progressed = !reserved;
    while progressed {
        progressed = false;
        for (i, p) in pools.iter().enumerate() {
            progressed |= !p.paused && allowed[i] < p.max.min(p.busy + p.min_idle) && grant(i, &mut allowed);
        }
    }

    (0..n)
        .map(|i| Allocation { allowed: allowed[i], unmet: need[i].saturating_sub(allowed[i] - pools[i].busy) })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(min_idle: u32, max: u32) -> PoolState {
        PoolState { min_idle, max, mem_mib: 1000, ..Default::default() }
    }

    /// One job for each (pool, minutes it has waited).
    fn jobs(list: &[(usize, u64)]) -> Vec<Job> {
        list.iter().map(|&(pool, min)| Job { pool, waited: Duration::from_secs(min * 60) }).collect()
    }

    fn allowed(p: &[PoolState], j: &[(usize, u64)], max: u32, mem: u64) -> Vec<u32> {
        allocate(p, &jobs(j), max, mem).iter().map(|a| a.allowed).collect()
    }

    #[test]
    fn fills_the_warm_reserve() {
        assert_eq!(allowed(&[pool(2, 5), pool(0, 5)], &[], 10, 100_000), vec![2, 0]);
    }

    #[test]
    fn scales_up_for_queued_jobs_up_to_max() {
        let p = PoolState { idle: 1, ..pool(1, 4) };
        assert_eq!(allowed(&[p], &[(0, 1); 9], 10, 100_000), vec![4]);
    }

    #[test]
    fn replaces_a_runner_that_became_busy() {
        let p = PoolState { busy: 1, ..pool(1, 3) };
        assert_eq!(allowed(&[p], &[], 10, 100_000), vec![2]);
    }

    #[test]
    fn queued_jobs_beat_the_warm_reserve() {
        let a = PoolState { idle: 2, ..pool(2, 4) };
        assert_eq!(allowed(&[a, pool(0, 4)], &[(1, 0)], 2, 100_000), vec![1, 1]);
    }

    #[test]
    fn respects_memory_budget() {
        let p = PoolState { mem_mib: 4000, ..pool(0, 8) };
        let r = allocate(&[p], &jobs(&[(0, 1); 8]), 10, 10_000);
        assert_eq!(r[0], Allocation { allowed: 2, unmet: 6 });
    }

    #[test]
    fn busy_runners_are_never_revoked() {
        let p = PoolState { busy: 3, ..pool(0, 3) };
        assert_eq!(allowed(&[p], &[], 1, 1000), vec![3]);
    }

    #[test]
    fn saturated_host_does_not_shuffle_between_pools() {
        let a = PoolState { starting: 2, ..pool(0, 4) };
        // Not even for older jobs: these runners are about to take one.
        assert_eq!(allowed(&[a, pool(0, 4)], &[(0, 1), (0, 1), (1, 9), (1, 9)], 2, 100_000), vec![2, 0]);
    }

    #[test]
    fn the_jobs_that_have_waited_longest_come_first() {
        let p = [pool(0, 5), pool(0, 5), pool(0, 1)];
        let waiting = [(0, 1), (0, 2), (0, 3), (1, 4), (1, 0), (2, 6), (2, 5)];
        for (max, expected) in [(1, [0, 0, 1]), (2, [0, 1, 1]), (3, [1, 1, 1]), (5, [3, 1, 1]), (9, [3, 2, 1])] {
            assert_eq!(allowed(&p, &waiting, max, 100_000), expected, "{max} runners");
        }
        // The runner that is starting is for the oldest job of its pool.
        let a = PoolState { starting: 1, ..pool(0, 5) };
        assert_eq!(allowed(&[a, pool(0, 5)], &[(0, 9), (0, 1), (1, 5)], 2, 100_000), vec![1, 1]);
    }

    #[test]
    fn a_pool_that_cannot_start_runners_holds_up_nobody() {
        let broken = PoolState { paused: true, ..pool(1, 5) };
        assert_eq!(allowed(&[broken, pool(0, 5)], &[(0, 99), (1, 1)], 1, 100_000), vec![0, 1]);
        let broken = PoolState { starting: 1, ..broken };
        assert_eq!(allowed(&[broken, pool(0, 5)], &[(0, 99), (0, 99), (1, 1)], 2, 100_000), vec![1, 1]);
    }

    #[test]
    fn a_large_job_is_passed_over_only_for_a_while() {
        let large = PoolState { mem_mib: 3000, ..pool(0, 1) };
        let small = PoolState { busy: 2, ..pool(1, 9) };
        // 2000 of 4000 are free.
        assert_eq!(allowed(&[large, small], &[(0, 9), (1, 1)], 9, 4000), vec![0, 3]);
        assert_eq!(allowed(&[large, small], &[(0, 10), (1, 1)], 9, 4000), vec![0, 2]);
        // What could never fit holds up nobody.
        assert_eq!(allowed(&[large, small], &[(0, 99), (1, 1)], 9, 2999), vec![0, 2]);
        assert_eq!(allowed(&[large, pool(0, 9)], &[(0, 99), (1, 1)], 9, 2999), vec![0, 1]);
    }
}
