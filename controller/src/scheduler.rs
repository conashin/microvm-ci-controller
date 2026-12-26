//! Decides how many runners each pool may have. Pure: no I/O, fully unit tested.
//!
//! The CI platform owns the job queue. Every tick this computes, per pool, the
//! number of runners that should exist, and the runtime moves towards it.

#[derive(Debug, Clone, Copy, Default)]
pub struct PoolState {
    pub min_idle: u32,
    pub max: u32,
    pub mem_mib: u64,
    /// Being booted or restored, or not yet online.
    pub starting: u32,
    pub idle: u32,
    pub busy: u32,
    /// Jobs waiting on the platform that this pool can run.
    pub queued: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allocation {
    /// Runners (busy included) the pool should have.
    pub allowed: u32,
    /// Queued jobs that cannot get a runner because of global limits.
    pub unmet: u32,
}

/// Priorities under the global limits:
/// 1. busy runners are never touched;
/// 2. queued jobs, keeping runners that already exist where they are;
/// 3. the warm reserve (`min_idle`), in configuration order.
pub fn allocate(pools: &[PoolState], max_runners: u32, mem_budget_mib: u64, turn: usize) -> Vec<Allocation> {
    let n = pools.len();
    let mut allowed: Vec<u32> = pools.iter().map(|p| p.busy).collect();
    let mut count: u32 = allowed.iter().sum();
    let mut mem: u64 = pools.iter().map(|p| p.busy as u64 * p.mem_mib).sum();
    let queued_need: Vec<u32> = pools.iter().map(|p| p.queued.min(p.max.saturating_sub(p.busy))).collect();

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
    for i in 0..n {
        for _ in 0..queued_need[i].min(pools[i].starting + pools[i].idle) {
            if !grant(i, &mut allowed) {
                break;
            }
        }
    }
    round_robin(n, turn, &mut allowed, &mut grant, |i, a| a - pools[i].busy < queued_need[i]);

    let target: Vec<u32> = pools.iter().map(|p| p.max.min(p.busy + p.queued.max(p.min_idle))).collect();
    round_robin(n, 0, &mut allowed, &mut grant, |i, a| a < target[i]);

    (0..n)
        .map(|i| Allocation { allowed: allowed[i], unmet: queued_need[i].saturating_sub(allowed[i] - pools[i].busy) })
        .collect()
}

fn round_robin(
    n: usize,
    turn: usize,
    allowed: &mut Vec<u32>,
    grant: &mut impl FnMut(usize, &mut Vec<u32>) -> bool,
    wants: impl Fn(usize, u32) -> bool,
) {
    loop {
        let mut progressed = false;
        for k in 0..n {
            let i = (turn + k) % n;
            if wants(i, allowed[i]) && grant(i, allowed) {
                progressed = true;
            }
        }
        if !progressed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(min_idle: u32, max: u32) -> PoolState {
        PoolState { min_idle, max, mem_mib: 1000, ..Default::default() }
    }

    fn allowed(p: &[PoolState], max: u32, mem: u64) -> Vec<u32> {
        allocate(p, max, mem, 0).iter().map(|a| a.allowed).collect()
    }

    #[test]
    fn fills_the_warm_reserve() {
        assert_eq!(allowed(&[pool(2, 5), pool(0, 5)], 10, 100_000), vec![2, 0]);
    }

    #[test]
    fn scales_up_for_queued_jobs_up_to_max() {
        let p = PoolState { queued: 9, idle: 1, ..pool(1, 4) };
        assert_eq!(allowed(&[p], 10, 100_000), vec![4]);
    }

    #[test]
    fn replaces_a_runner_that_became_busy() {
        let p = PoolState { busy: 1, ..pool(1, 3) };
        assert_eq!(allowed(&[p], 10, 100_000), vec![2]);
    }

    #[test]
    fn queued_jobs_beat_the_warm_reserve() {
        let a = PoolState { idle: 2, ..pool(2, 4) };
        let b = PoolState { queued: 1, ..pool(0, 4) };
        assert_eq!(allowed(&[a, b], 2, 100_000), vec![1, 1]);
    }

    #[test]
    fn respects_memory_budget() {
        let p = PoolState { queued: 8, mem_mib: 4000, ..pool(0, 8) };
        let r = allocate(&[p], 10, 10_000, 0);
        assert_eq!(r[0], Allocation { allowed: 2, unmet: 6 });
    }

    #[test]
    fn busy_runners_are_never_revoked() {
        let p = PoolState { busy: 3, ..pool(0, 3) };
        assert_eq!(allowed(&[p], 1, 1000), vec![3]);
    }

    #[test]
    fn saturated_host_does_not_shuffle_between_pools() {
        let a = PoolState { starting: 2, queued: 2, ..pool(0, 4) };
        let b = PoolState { queued: 2, ..pool(0, 4) };
        for turn in 0..4 {
            let r: Vec<u32> = allocate(&[a, b], 2, 100_000, turn).iter().map(|x| x.allowed).collect();
            assert_eq!(r, vec![2, 0]);
        }
    }

    #[test]
    fn shares_capacity_between_queued_repos() {
        let a = PoolState { queued: 5, ..pool(0, 5) };
        assert_eq!(allowed(&[a, a], 4, 100_000), vec![2, 2]);
    }
}
