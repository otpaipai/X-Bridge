use xb_protocol::live::RateEstimator;

#[test]
fn one_way_recalibrates_after_a_persistent_clock_step() {
    let mut r = RateEstimator::default();
    r.observe_one_way(64, 1_000_000, 1_010_000);
    for i in 0..8 {
        let s = 2_000_000 + 100_000 * i;
        r.observe_one_way(65_536, s, s + 11_000);
    }
    let old = r.estimated_bytes_per_sec().unwrap();
    for i in 0..32 {
        let s = 4_000_000 + 200_000 * i;
        r.observe_one_way(64, s, s + 6_010_000);
        r.observe_one_way(65_536, s + 50_000, s + 6_080_000);
    }
    let new = r.estimated_bytes_per_sec().unwrap();
    let expected = 65_536_000_000u64 / 20_000;
    assert!(
        new < old,
        "old={old} new={new} baseline={:?}",
        r.min_owd_us()
    );
    assert_eq!(new, expected);
    assert_eq!(r.min_owd_us(), Some(6_010_000));
}

#[test]
fn one_way_isolated_forward_outlier_does_not_overwrite_floor() {
    let mut r = RateEstimator::default();
    r.observe_one_way(64, 1_000_000, 1_010_000);
    r.observe_one_way(65_536, 2_000_000, 2_011_000);
    assert_eq!(r.min_owd_us(), Some(10_000));
    let before = r.estimated_bytes_per_sec().unwrap();
    // Single +6s stall followed by normal traffic must not shift the floor.
    r.observe_one_way(65_536, 3_000_000, 9_010_000);
    assert_eq!(r.min_owd_us(), Some(10_000));
    r.observe_one_way(65_536, 4_000_000, 4_011_000);
    assert_eq!(r.min_owd_us(), Some(10_000));
    assert_eq!(r.estimated_bytes_per_sec().unwrap(), before);
}
