//! Default Myers diffstat without a retained edit script.
//!
//! Delegates to [`super::alignment::quick_counts`], sharing the exact same
//! frequent-line discarding, frontier bounds, and early-split tie-breaks as
//! full Myers patch alignment.

pub(crate) fn counts(before: &[u8], after: &[u8]) -> Option<(usize, usize)> {
    super::alignment::quick_counts(before, after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_line_count_agrees_with_small_lcs() {
        // Independent quadratic LCS oracle for small sequences where no line
        // crosses the frequent-line discard threshold.
        for a in 1u32..64 {
            for b in 1u32..64 {
                let make = |n: u32| -> (Vec<u8>, Vec<u8>) {
                    let bits: Vec<u8> = (0..n.ilog2()).map(|k| ((n >> k) & 1) as u8).collect();
                    let mut text = Vec::new();
                    for &bit in &bits {
                        text.push(b'0' + bit);
                        text.push(b'\n');
                    }
                    (bits, text)
                };
                let (x, x_bytes) = make(a);
                let (y, y_bytes) = make(b);
                let mut prev = vec![0usize; y.len() + 1];
                for &u in &x {
                    let mut row = vec![0usize];
                    for (j, &v) in y.iter().enumerate() {
                        row.push(if u == v {
                            prev[j] + 1
                        } else {
                            prev[j + 1].max(row[j])
                        });
                    }
                    prev = row;
                }
                let lcs = prev[y.len()];
                assert_eq!(
                    counts(&x_bytes, &y_bytes),
                    Some((y.len() - lcs, x.len() - lcs))
                );
            }
        }
    }

    #[test]
    fn large_reordered_runs_bound_frontier_work() {
        for n in [512usize, 1024, 2048] {
            let a: Vec<u8> = (0..n).flat_map(|i| format!("{i}\n").into_bytes()).collect();
            let b: Vec<u8> = (0..n)
                .rev()
                .flat_map(|i| format!("{i}\n").into_bytes())
                .collect();
            let start = super::super::alignment::alignment_work();
            let Some((ins, del)) = counts(&a, &b) else {
                panic!("counts returned None for n={n}");
            };
            let work = super::super::alignment::alignment_work() - start;
            assert!(work > 0 && work <= 2048 * n, "{n}: {work}");
            assert!(ins == n || ins == n - 1);
            assert!(del == n || del == n - 1);
        }
        assert_eq!(counts(b"a\r\nb\n", b"a\nb"), Some((2, 2)));
    }
}
