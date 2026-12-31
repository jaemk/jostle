//! Fisher's exact test, which decides what the search believes.

/// The natural log of n!.
fn ln_factorial(n: u64) -> f64 {
    (2..=n).map(|k| (k as f64).ln()).sum()
}

fn ln_choose(n: u64, k: u64) -> f64 {
    ln_factorial(n) - ln_factorial(k) - ln_factorial(n - k)
}

/// The one-sided p value that a condition fails more often than plain runs do, from the table
///
/// ```text
///               failed   passed
///  condition      a        b
///  plain          c        d
/// ```
///
/// It is the chance, with all of the failures and runs fixed and dealt out at random, of
/// at least `a` failures among the `a + b` runs of the condition.
pub fn fisher_greater(a: u64, b: u64, c: u64, d: u64) -> f64 {
    let (condition, failures, total) = (a + b, a + c, a + b + c + d);
    if condition == 0 || failures == 0 || c + d == 0 {
        return 1.0;
    }
    let base = ln_choose(total, failures);
    let last = condition.min(failures);
    let p: f64 = (a..=last)
        .filter(|x| failures - x <= total - condition)
        .map(|x| {
            (ln_choose(condition, x) + ln_choose(total - condition, failures - x) - base).exp()
        })
        .sum();
    p.min(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(got: f64, want: f64) {
        assert!((got - want).abs() < 1e-12, "got {got}, want {want}");
    }

    #[test]
    fn all_failures_against_none_is_one_over_a_choice() {
        // 3 of 3 against 0 of 3: 1 / C(6,3) = 1/20
        close(fisher_greater(3, 0, 0, 3), 1.0 / 20.0);
        // 4 and 4: 1 / C(8,4) = 1/70
        close(fisher_greater(4, 0, 0, 4), 1.0 / 70.0);
        // 5 of 5 against 0 of 8: 1 / C(13,5) = 1/1287
        close(fisher_greater(5, 0, 0, 8), 1.0 / 1287.0);
    }

    #[test]
    fn a_table_summed_by_hand() {
        // 3 of 4 against 1 of 4: (C(4,3)C(4,1) + C(4,4)C(4,0)) / C(8,4) = 17/70
        close(fisher_greater(3, 1, 1, 3), 17.0 / 70.0);
        // 2 of 4 against 0 of 4, two failures in all: C(2,2)C(6,2) / C(8,4) = 15/70
        close(fisher_greater(2, 2, 0, 4), 15.0 / 70.0);
        // 2 of 3 against 1 of 6: (C(3,2)C(6,1) + C(3,3)C(6,0)) / C(9,3) = 19/84
        close(fisher_greater(2, 1, 1, 5), 19.0 / 84.0);
    }

    #[test]
    fn no_difference_is_not_evidence() {
        // The same rate on both sides sits near the middle.
        assert!(fisher_greater(2, 2, 2, 2) > 0.5);
        // Fewer failures than plain gives a p value near one.
        assert!(fisher_greater(0, 5, 4, 1) > 0.99);
        close(fisher_greater(0, 5, 0, 5), 1.0);
        close(fisher_greater(0, 0, 3, 3), 1.0);
    }

    #[test]
    fn a_small_p_needs_a_clear_difference() {
        assert!(fisher_greater(7, 0, 0, 7) < 0.001);
        assert!(fisher_greater(3, 0, 0, 6) > 0.001);
        assert!(fisher_greater(8, 0, 1, 10) < 0.01);
    }
}
