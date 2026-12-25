//! Mean and spread of every full window of a series.

use crate::stats::welford_mean_m2;

/// Number of neighbouring windows that one pass computes side by side.
const LANES: usize = 8;

/// Calls `emit(end, mean, m2)` for each full window of `period` values.
///
/// `end` is the index of the last value of the window. `mean` and `m2` are
/// bit for bit the result of [`welford_mean_m2`] on that window. Each window
/// starts from zero, because an update that adds the new value and removes the
/// old one collects rounding errors.
///
/// Welford's method is a chain of divisions in which each step waits for the
/// one before. Neighbouring windows do not depend on each other, so this
/// function runs [`LANES`] of them in step and the compiler uses vector
/// instructions. Each window still sees the same operations in the same order.
pub(crate) fn for_each_window(
    values: &[f64],
    period: usize,
    mut emit: impl FnMut(usize, f64, f64),
) {
    if period == 0 || values.len() < period {
        return;
    }
    let windows = values.len() - period + 1;
    let blocks = windows / LANES;

    for block in 0..blocks {
        let start = block * LANES;
        let mut mean = [0.0_f64; LANES];
        let mut m2 = [0.0_f64; LANES];
        let mut n = 0.0_f64;
        // Step `j` reads value `j` of each window: `LANES` neighbours in memory.
        for step in values[start..start + period + LANES - 1].windows(LANES) {
            n += 1.0;
            for lane in 0..LANES {
                let x = step[lane];
                let delta = x - mean[lane];
                mean[lane] += delta / n;
                m2[lane] += delta * (x - mean[lane]);
            }
        }
        for lane in 0..LANES {
            emit(start + lane + period - 1, mean[lane], m2[lane]);
        }
    }

    for start in blocks * LANES..windows {
        let (mean, m2) = welford_mean_m2(&values[start..start + period]);
        emit(start + period - 1, mean, m2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Equal bits, or both NaN. The payload of a NaN carries no meaning.
    fn same(a: f64, b: f64) -> bool {
        a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
    }

    proptest! {
        #[test]
        fn equals_welford_on_each_window(
            values in prop::collection::vec(
                prop_oneof![
                    8 => 0.01_f64..1e5,
                    2 => any::<f64>(),
                    1 => Just(1000.0),
                    1 => Just(f64::NAN),
                ],
                0..80,
            ),
            period in 0_usize..30,
        ) {
            let mut seen = Vec::new();
            for_each_window(&values, period, |end, mean, m2| seen.push((end, mean, m2)));

            let expected: Vec<_> = if period == 0 {
                Vec::new()
            } else {
                values
                    .windows(period)
                    .enumerate()
                    .map(|(start, window)| {
                        let (mean, m2) = welford_mean_m2(window);
                        (start + period - 1, mean, m2)
                    })
                    .collect()
            };
            prop_assert_eq!(seen.len(), expected.len());
            for (got, want) in seen.iter().zip(&expected) {
                prop_assert_eq!(got.0, want.0);
                prop_assert!(same(got.1, want.1), "mean {} and {}", got.1, want.1);
                prop_assert!(same(got.2, want.2), "m2 {} and {}", got.2, want.2);
            }
        }
    }
}
