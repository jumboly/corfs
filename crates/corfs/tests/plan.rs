//! `plan_ranges`: which byte ranges `Archive::get_many` (remote) requests.

use corfs::Extent;
use corfs::remote::{PlannedRange, plan_ranges};
use proptest::prelude::*;

fn ext(offset: u64, length: u64) -> Extent {
    Extent {
        offset,
        length,
        crc32c: 0,
    }
}

/// `(offset, len, members)` of each planned range.
fn plan(exts: &[(u64, u64)], gap: u64, max: u64) -> Vec<(u64, u64, Vec<usize>)> {
    let e: Vec<Extent> = exts.iter().map(|&(o, l)| ext(o, l)).collect();
    plan_ranges(&e, gap, max)
        .unwrap()
        .into_iter()
        .map(|r| (r.offset, r.len, r.members))
        .collect()
}

#[test]
fn empty_and_single() {
    assert!(plan(&[], 10, 100).is_empty());
    assert_eq!(plan(&[(5, 3)], 10, 100), [(5, 3, vec![0])]);
}

#[test]
fn gap_boundary() {
    // Gap 0 (adjacent), exactly max_gap, max_gap + 1.
    assert_eq!(plan(&[(0, 10), (10, 5)], 0, 100), [(0, 15, vec![0, 1])]);
    assert_eq!(plan(&[(0, 10), (14, 5)], 4, 100), [(0, 19, vec![0, 1])]);
    assert_eq!(
        plan(&[(0, 10), (15, 5)], 4, 100),
        [(0, 10, vec![0]), (15, 5, vec![1])]
    );
}

#[test]
fn max_len_boundary() {
    assert_eq!(plan(&[(0, 10), (12, 8)], 5, 20), [(0, 20, vec![0, 1])]);
    assert_eq!(
        plan(&[(0, 10), (12, 9)], 5, 20),
        [(0, 10, vec![0]), (12, 9, vec![1])]
    );
    // Greedy from the left: the third joins the second once the first is closed.
    assert_eq!(
        plan(&[(0, 10), (10, 10), (20, 10)], 0, 20),
        [(0, 20, vec![0, 1]), (20, 10, vec![2])]
    );
}

#[test]
fn identical_nested_and_overlapping_extents_share_a_range() {
    assert_eq!(plan(&[(0, 10), (0, 10)], 0, 100), [(0, 10, vec![0, 1])]);
    assert_eq!(plan(&[(0, 10), (2, 3)], 0, 100), [(0, 10, vec![0, 1])]);
    assert_eq!(plan(&[(0, 10), (5, 10)], 0, 100), [(0, 15, vec![0, 1])]);
    // Even beyond max_len and with no gap allowed, so no byte is fetched twice.
    assert_eq!(plan(&[(0, 10), (5, 10)], 0, 4), [(0, 15, vec![0, 1])]);
    assert_eq!(plan(&[(0, 50), (0, 50)], 0, 10), [(0, 50, vec![0, 1])]);
}

#[test]
fn unsorted_input_and_member_order() {
    assert_eq!(
        plan(&[(30, 5), (0, 10), (12, 3), (100, 1)], 15, 1000),
        [(0, 35, vec![1, 2, 0]), (100, 1, vec![3])]
    );
}

#[test]
fn zero_length_members_need_no_request() {
    assert!(plan(&[(0, 0), (u64::MAX, 0)], 10, 100).is_empty());
    // An empty extent between two others does not bridge them.
    assert_eq!(
        plan(&[(0, 10), (15, 0), (30, 10)], 5, 100),
        [(0, 10, vec![0]), (30, 10, vec![2])]
    );
}

#[test]
fn oversized_extent_is_its_own_request() {
    assert_eq!(
        plan(&[(0, 5), (5, 50), (55, 5)], 0, 20),
        [(0, 5, vec![0]), (5, 50, vec![1]), (55, 5, vec![2])]
    );
    assert_eq!(plan(&[(0, 50)], 0, 0), [(0, 50, vec![0])]);
}

#[test]
fn offsets_near_u64_max() {
    let m = u64::MAX;
    assert_eq!(
        plan(&[(m - 10, 10), (m - 30, 10)], m, m),
        [(m - 30, 30, vec![1, 0])]
    );
    // The whole u64 space in one range: gap m - 2, length m.
    let ends = [(m - 1, 1), (0, 1)];
    assert_eq!(plan(&ends, m - 2, m), [(0, m, vec![1, 0])]);
    assert_eq!(plan(&ends, m - 3, m).len(), 2);
    assert_eq!(plan(&ends, m, m - 1).len(), 2);
    // An end past u64::MAX is an error, not a panic or a wrapped range.
    let e = [ext(m, 1)];
    assert!(plan_ranges(&e, 0, 0).is_err());
    assert!(plan_ranges(&[ext(1, m)], m, m).is_err());
    assert!(plan(&[(1, m - 1)], m, m) == [(1, m - 1, vec![0])]);
}

/// Checks every invariant of a plan of `exts`, independently of how it was made.
fn check(exts: &[Extent], max_gap: u64, max_len: u64, plan: &[PlannedRange]) {
    let end = |r: &PlannedRange| u128::from(r.offset) + u128::from(r.len);
    let mut seen = vec![0; exts.len()];
    for (k, r) in plan.iter().enumerate() {
        assert!(r.len > 0 && !r.members.is_empty());
        assert!(end(r) <= u128::from(u64::MAX));
        for &m in &r.members {
            seen[m] += 1;
            let e = exts[m];
            assert!(e.length > 0);
            assert!(e.offset >= r.offset && u128::from(e.offset) + u128::from(e.length) <= end(r));
        }
        if r.len > max_len {
            // Only one extent, or overlapping ones that could not be split: their
            // union, sorted by offset, has no hole.
            let mut ms: Vec<Extent> = r.members.iter().map(|&m| exts[m]).collect();
            ms.sort_by_key(|e| e.offset);
            let mut reach = u128::from(ms[0].offset);
            assert_eq!(reach, u128::from(r.offset));
            for (j, e) in ms.iter().enumerate() {
                assert!(
                    j == 0 || u128::from(e.offset) < reach,
                    "{r:?} merged across a gap"
                );
                reach = reach.max(u128::from(e.offset) + u128::from(e.length));
            }
        }
        if let Some(next) = plan.get(k + 1) {
            // Sorted, disjoint, and not mergeable under the rules.
            assert!(end(r) <= u128::from(next.offset));
            let gap = u128::from(next.offset) - end(r);
            let merged = end(next) - u128::from(r.offset);
            assert!(gap > u128::from(max_gap) || merged > u128::from(max_len));
        }
    }
    for (m, e) in exts.iter().enumerate() {
        assert_eq!(seen[m], usize::from(e.length > 0), "member {m}");
    }
    let requested: u128 = plan.iter().map(|r| u128::from(r.len)).sum();
    let wanted: u128 = exts.iter().map(|e| u128::from(e.length)).sum();
    let gaps = plan
        .iter()
        .map(|r| r.members.len() as u128 - 1)
        .sum::<u128>();
    assert!(requested <= wanted + gaps * u128::from(max_gap));
}

fn extents() -> impl Strategy<Value = Vec<Extent>> {
    // Small offsets so that extents overlap, touch and sit near each other often;
    // a few near u64::MAX for the overflow paths.
    let small = (0u64..400, 0u64..60).prop_map(|(o, l)| ext(o, l));
    let high = (0u64..100, 0u64..100).prop_map(|(o, l)| ext(u64::MAX - 100 + o, l.min(100 - o)));
    proptest::collection::vec(prop_oneof![8 => small, 1 => high], 0..40)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn plans_keep_their_invariants(
        exts in extents(),
        max_gap in prop_oneof![0u64..80, Just(u64::MAX)],
        max_len in prop_oneof![0u64..300, Just(u64::MAX)],
    ) {
        let plan = plan_ranges(&exts, max_gap, max_len).unwrap();
        check(&exts, max_gap, max_len, &plan);
    }
}
