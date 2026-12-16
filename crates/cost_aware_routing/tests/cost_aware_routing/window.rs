use cost_aware_routing::{sum_buckets, ValidationError, Window, MAX_BUCKETS};

/// 15-minute window of 1-minute buckets (the SPEC defaults).
fn default_window() -> Window {
    Window::new(900, 60).expect("SPEC defaults are valid")
}

fn invalid(window_secs: u64, bucket_secs: u64) -> ValidationError {
    ValidationError::InvalidWindow {
        window_secs,
        bucket_secs,
    }
}

// ---------- configuration ----------

#[test]
fn spec_defaults_give_15_buckets_and_ttl_of_960() {
    let window = default_window();
    assert_eq!(window.bucket_count(), 15);
    assert_eq!(window.ttl_secs(), 960);
}

#[test]
fn window_equal_to_bucket_is_a_single_bucket() {
    let window = Window::new(60, 60).unwrap();
    assert_eq!(window.bucket_count(), 1);
    assert_eq!(window.bucket_starts(1_000_000), vec![999_960]);
}

#[test]
fn zero_bucket_is_rejected() {
    assert_eq!(Window::new(900, 0), Err(invalid(900, 0)));
}

#[test]
fn zero_window_is_rejected() {
    assert_eq!(Window::new(0, 60), Err(invalid(0, 60)));
}

#[test]
fn window_shorter_than_bucket_is_rejected() {
    assert_eq!(Window::new(30, 60), Err(invalid(30, 60)));
}

#[test]
fn window_not_a_multiple_of_bucket_is_rejected() {
    assert_eq!(Window::new(900, 70), Err(invalid(900, 70)));
}

#[test]
fn exactly_max_buckets_is_allowed_and_one_more_is_rejected() {
    assert_eq!(MAX_BUCKETS, 60);
    assert_eq!(Window::new(3600, 60).unwrap().bucket_count(), MAX_BUCKETS);
    assert_eq!(Window::new(61, 1), Err(invalid(61, 1)));
}

#[test]
fn ttl_that_would_overflow_is_rejected() {
    // One bucket of u64::MAX seconds: window + bucket does not fit in u64.
    assert_eq!(
        Window::new(u64::MAX, u64::MAX),
        Err(invalid(u64::MAX, u64::MAX))
    );
}

#[test]
fn error_message_names_both_values() {
    let message = Window::new(900, 70).unwrap_err().to_string();
    assert!(
        message.contains("900") && message.contains("70"),
        "{message}"
    );
}

// ---------- bucket boundaries ----------

#[test]
fn bucket_start_on_an_exact_boundary_is_that_boundary() {
    assert_eq!(default_window().bucket_start(1_200), 1_200);
}

#[test]
fn bucket_start_inside_a_bucket_rounds_down() {
    let window = default_window();
    assert_eq!(window.bucket_start(1_201), 1_200);
    assert_eq!(window.bucket_start(1_259), 1_200);
    assert_eq!(window.bucket_start(1_260), 1_260);
}

/// A Unix time that starts a minute (`1_700_000_040 % 60 == 0`).
const MINUTE: u64 = 1_700_000_040;

#[test]
fn test_base_time_is_on_a_minute_boundary() {
    assert_eq!(MINUTE % 60, 0);
}

#[test]
fn bucket_start_is_aligned_to_absolute_time_not_to_the_caller() {
    // Two instances calling at different moments of the same minute agree on the bucket.
    let window = default_window();
    assert_eq!(window.bucket_start(MINUTE + 5), MINUTE);
    assert_eq!(window.bucket_start(MINUTE + 55), MINUTE);
}

// ---------- rolling window ----------

#[test]
fn window_has_15_buckets_newest_first_60_seconds_apart() {
    let starts = default_window().bucket_starts(MINUTE + 30);
    assert_eq!(starts.len(), 15);
    assert_eq!(starts.first(), Some(&MINUTE));
    assert_eq!(starts.last(), Some(&(MINUTE - 14 * 60)));
    assert!(starts.windows(2).all(|pair| pair[0] - pair[1] == 60));
}

#[test]
fn current_bucket_is_included() {
    let now = MINUTE + 30;
    let starts = default_window().bucket_starts(now);
    assert!(starts.contains(&default_window().bucket_start(now)));
}

#[test]
fn bucket_from_exactly_window_secs_ago_is_excluded() {
    let now = MINUTE; // on a boundary
    let starts = default_window().bucket_starts(now);
    assert!(!starts.contains(&(now - 900)));
    assert!(starts.contains(&(now - 840)));
}

#[test]
fn window_rolls_forward_by_one_bucket() {
    let window = default_window();
    let before = window.bucket_starts(MINUTE + 59);
    let after = window.bucket_starts(MINUTE + 60);
    assert_eq!(after.first(), Some(&(MINUTE + 60))); // new bucket enters
    assert!(!after.contains(before.last().unwrap())); // oldest bucket leaves
    assert_eq!(after[1..], before[..14]); // the rest is shared
}

// ---------- timestamps near zero ----------

#[test]
fn time_zero_has_only_bucket_zero() {
    assert_eq!(default_window().bucket_starts(0), vec![0]);
}

#[test]
fn early_timestamps_leave_out_buckets_before_time_zero() {
    let window = default_window();
    assert_eq!(window.bucket_starts(30), vec![0]);
    assert_eq!(window.bucket_starts(150), vec![120, 60, 0]);
    // From 840 s on, the full window exists.
    assert_eq!(window.bucket_starts(840).len(), 15);
    assert_eq!(window.bucket_starts(840).last(), Some(&0));
}

#[test]
fn largest_timestamp_does_not_overflow() {
    let window = default_window();
    let starts = window.bucket_starts(u64::MAX);
    assert_eq!(starts.len(), 15);
    assert!(starts.iter().all(|start| start % 60 == 0));
}

// ---------- summing counts ----------

#[test]
fn no_buckets_sum_to_zero() {
    let stats = sum_buckets(Vec::new()).unwrap();
    assert_eq!((stats.success(), stats.total()), (0, 0));
}

#[test]
fn buckets_are_added_up() {
    let stats = sum_buckets([(9, 10), (0, 0), (8, 10)]).unwrap();
    assert_eq!((stats.success(), stats.total()), (17, 20));
}

#[test]
fn sum_with_more_successes_than_attempts_is_rejected() {
    assert_eq!(
        sum_buckets([(5, 3), (1, 1)]),
        Err(ValidationError::InvalidStats {
            success: 6,
            total: 4
        })
    );
}

#[test]
fn only_the_sum_is_checked_not_each_bucket() {
    // SPEC 6.B.5: a connector is dropped only when its sums are invalid.
    let stats = sum_buckets([(5, 3), (0, 10)]).unwrap();
    assert_eq!((stats.success(), stats.total()), (5, 13));
}

#[test]
fn total_overflow_is_an_error_not_a_saturated_value() {
    assert_eq!(
        sum_buckets([(0, u64::MAX), (0, 1)]),
        Err(ValidationError::CountOverflow)
    );
}

#[test]
fn success_overflow_is_an_error_not_a_saturated_value() {
    assert_eq!(
        sum_buckets([(u64::MAX, u64::MAX), (1, 0)]),
        Err(ValidationError::CountOverflow)
    );
}

#[test]
fn largest_sum_that_fits_is_accepted() {
    let stats = sum_buckets([(1, u64::MAX - 1), (0, 1)]).unwrap();
    assert_eq!(stats.total(), u64::MAX);
}

// ---------- invariants ----------

/// Same small deterministic generator as in `ranking.rs`, so these checks never flake.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.0 >> 33) % bound
    }
}

#[test]
fn bucket_starts_hold_their_invariants_for_random_inputs() {
    let mut rng = Lcg(7);
    for _ in 0..500 {
        let bucket_secs = 1 + rng.next(300);
        let window_secs = bucket_secs * (1 + rng.next(MAX_BUCKETS));
        let window = Window::new(window_secs, bucket_secs).unwrap();
        let now = match rng.next(4) {
            0 => rng.next(window_secs * 2), // near time zero
            _ => 1_000_000_000 + rng.next(1_000_000_000),
        };

        let starts = window.bucket_starts(now);

        assert!(!starts.is_empty());
        assert!(u64::try_from(starts.len()).unwrap() <= window.bucket_count());
        assert_eq!(
            starts.first(),
            Some(&window.bucket_start(now)),
            "current bucket first"
        );
        for start in &starts {
            assert!(*start <= now, "no bucket in the future");
            assert_eq!(start % bucket_secs, 0, "aligned to absolute time");
            assert!(
                now - start < window_secs,
                "within (now - window, now]: now={now} start={start} window={window_secs}"
            );
        }
        assert!(
            starts
                .windows(2)
                .all(|pair| pair[0] - pair[1] == bucket_secs),
            "newest first, consecutive, unique"
        );
        if now >= window_secs {
            assert_eq!(
                u64::try_from(starts.len()).unwrap(),
                window.bucket_count(),
                "full window away from time zero"
            );
        }
        assert_eq!(starts, window.bucket_starts(now), "deterministic");
    }
}
