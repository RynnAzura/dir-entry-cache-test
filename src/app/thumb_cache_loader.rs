use std::collections::{HashMap, HashSet};

pub(super) const RECONCILE_INTERVAL_MS: u64 = 1200;

pub(super) fn orphaned_requests(
    requested_keys: impl Iterator<Item = u128>,
    waiters: &HashMap<u128, Vec<(usize, usize)>>,
    window_rows: &HashSet<usize>,
    mut is_cached: impl FnMut(u128) -> bool,
    mut is_in_flight: impl FnMut(u128) -> bool,
    mut has_pending_result: impl FnMut(u128) -> bool,
) -> Vec<u128> {
    requested_keys
        .filter(|key| {
            waiters
                .get(key)
                .is_some_and(|rows| rows.iter().any(|(row, _)| window_rows.contains(row)))
                && !is_cached(*key)
                && !is_in_flight(*key)
                && !has_pending_result(*key)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_retries_uncached_idle_requests_with_waiters_in_window() {
        let waiters = HashMap::from([
            (1, vec![(3, 0)]),
            (2, vec![(3, 1)]),
            (3, vec![(4, 0)]),
            (4, vec![(5, 0)]),
            (5, vec![(30, 0)]),
        ]);
        let window_rows = HashSet::from([3, 4, 5]);
        let orphaned = orphaned_requests(
            (1..=5).map(|key| key as u128),
            &waiters,
            &window_rows,
            |key| key == 1,
            |key| key == 2,
            |key| key == 3,
        );

        assert_eq!(orphaned, vec![4]);
    }
}
