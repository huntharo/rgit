//! Default Myers diffstat without a retained edit script.
//! Count common lines on two diagonal frontiers. Long, unrelated
//! regions split at a high-progress point to cap the quadratic search.

use std::collections::HashMap;

// Smallest power of two strictly greater than sqrt(n).
fn scale(n: usize) -> usize {
    1 << (n.ilog2() / 2 + 1)
}

pub(crate) fn counts(before: &[u8], after: &[u8]) -> Option<(usize, usize)> {
    if before.is_empty() || after.is_empty() {
        let lines = |data: &[u8]| data.split_inclusive(|&c| c == b'\n').count();
        return Some((lines(after), lines(before)));
    }
    // Do not allocate per-line hash entries for unbounded inputs.
    if before.len().saturating_add(after.len()) > 32 * 1024 * 1024 {
        return None;
    }
    let mut ids = HashMap::new();
    let mut freq = Vec::new();
    let mut index = |data, side: usize| {
        let data: &[u8] = data;
        data.split_inclusive(|&c| c == b'\n')
            .map(|line| {
                let id = *ids.entry(line).or_insert_with(|| {
                    freq.push([0usize; 2]);
                    freq.len() - 1
                });
                freq[id][side] += 1;
                id
            })
            .collect::<Vec<_>>()
    };
    let old = index(before, 0);
    let new = index(after, 1);
    drop(ids);
    let (a, b, border) = trim(&old, &new);
    let x = reduce(a, &freq, 1, old.len());
    let y = reduce(b, &freq, 0, new.len());
    let limit = scale(x.len() + y.len() + 3).clamp(256, 2048);
    // Bound diagonal expansions even across repeated splits. On
    // exhaustion use the shared bounded patch alignment.
    let mut budget = (old.len() + new.len()).saturating_mul(512);
    let common = border + matches(&x, &y, limit, &mut budget)?;
    Some((new.len() - common, old.len() - common))
}

fn trim<'a>(a: &'a [usize], b: &'a [usize]) -> (&'a [usize], &'a [usize], usize) {
    let start = a.iter().zip(b).take_while(|(l, r)| l == r).count();
    let (a, b) = (&a[start..], &b[start..]);
    let tail = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(l, r)| l == r)
        .count();
    (&a[..a.len() - tail], &b[..b.len() - tail], start + tail)
}

fn reduce(lines: &[usize], freq: &[[usize; 2]], side: usize, len: usize) -> Vec<usize> {
    candidate_positions(lines, freq, side, len)
        .map(|i| lines[i])
        .collect()
}

// A line absent from the other file cannot match. A very frequent
// line (e.g. a blank line) in a mostly unmatched run can create a
// misleading match. Look a bounded distance to either side of it.
pub(crate) fn candidate_positions(
    lines: &[usize],
    freq: &[[usize; 2]],
    side: usize,
    len: usize,
) -> impl Iterator<Item = usize> {
    let threshold = scale(len).min(1024);
    let classes: Vec<_> = lines
        .iter()
        .map(|&id| match freq[id][side] {
            0 => 0,
            n if n >= threshold => 2,
            _ => 1,
        })
        .collect();
    (0..lines.len()).filter(move |&i| {
        if classes[i] != 2 {
            return classes[i] == 1;
        }
        // Count the current frequent line once for each direction.
        let mut unmatched = 0;
        let mut frequent = 2;
        for direction in [false, true] {
            let mut absent = 0;
            for distance in 1..=100 {
                let j = if direction {
                    i + distance
                } else {
                    i.wrapping_sub(distance)
                };
                match classes.get(j) {
                    Some(0) => absent += 1,
                    Some(2) => frequent += 1,
                    _ => break,
                }
            }
            if absent == 0 {
                return true;
            }
            unmatched += absent;
        }
        unmatched <= 3 * frequent
    })
}

fn matches<'a>(
    mut a: &'a [usize],
    mut b: &'a [usize],
    limit: usize,
    budget: &mut usize,
) -> Option<usize> {
    let mut total = 0;
    let mut f = vec![0usize; 2 * limit + 3];
    let mut r = f.clone();
    loop {
        let (x, y, border) = trim(a, b);
        total += border;
        if x.is_empty() || y.is_empty() {
            return Some(total);
        }
        let delta = x.len() as isize - y.len() as isize;
        let center = limit + 1;
        // Each frontier stores the furthest x at diagonal x-y.
        // On intersection there is an exact distance. Otherwise
        // commit the best prefix or suffix and continue on the rest.
        let cut = 'search: {
            for d in 1..=limit {
                let mut long = false;
                for reverse in [false, true] {
                    let (front, back) = if reverse { (&mut r, &f) } else { (&mut f, &r) };
                    let other_depth = d - usize::from(!reverse);
                    for idx in (center - d..=center + d).step_by(2) {
                        *budget = budget.checked_sub(1)?;
                        let k = idx as isize - center as isize;
                        let mut i = if idx == center - d
                            || idx != center + d && front[idx - 1] < front[idx + 1]
                        {
                            front[idx + 1]
                        } else {
                            front[idx - 1] + 1
                        };
                        let mut j = i + center - idx;
                        let initial = i;
                        while i < x.len()
                            && j < y.len()
                            && if reverse {
                                x[x.len() - 1 - i] == y[y.len() - 1 - j]
                            } else {
                                x[i] == y[j]
                            }
                        {
                            i += 1;
                            j += 1;
                        }
                        *budget = budget.checked_sub(i - initial)?;
                        long |= i - initial > 20;
                        front[idx] = i;
                        let opposite = delta - k;
                        if opposite.unsigned_abs() <= other_depth
                            && opposite.unsigned_abs() % 2 == other_depth % 2
                            && i + back[(center as isize + opposite) as usize] >= x.len()
                        {
                            return Some(total + (x.len() + y.len() - d - other_depth) / 2);
                        }
                    }
                }
                // Prefer an interior run of 20 equal lines after
                // substantial progress on both sides of a large edit.
                if d > 256 && long {
                    for (reverse, front) in [(false, &f), (true, &r)] {
                        let mut best = None;
                        for (idx, &i) in front
                            .iter()
                            .enumerate()
                            .take(center + d + 1)
                            .skip(center - d)
                            .step_by(2)
                        {
                            let j = i + center - idx;
                            if i <= 20
                                || j <= 20
                                || i >= x.len()
                                || j >= y.len()
                                || i.min(j) <= 2 * d
                            {
                                continue;
                            }
                            let aligned = if reverse {
                                x[x.len() - i..x.len() - i + 20] == y[y.len() - j..y.len() - j + 20]
                            } else {
                                x[i - 20..i] == y[j - 20..j]
                            };
                            if aligned {
                                best =
                                    best.max(Some((i.min(j), if reverse { j } else { i }, i, j)));
                            }
                        }
                        if let Some((_, _, i, j)) = best {
                            break 'search (reverse, i, j, d);
                        }
                    }
                }
            }
            // Clip paths that extend past a file boundary. Break
            // equal progress toward the end of the original files.
            let mut best = None;
            for (reverse, front) in [(false, &f), (true, &r)] {
                for (idx, &end) in front
                    .iter()
                    .enumerate()
                    .take(center + limit + 1)
                    .skip(center - limit)
                    .step_by(2)
                {
                    let i = end.min(x.len()).min((y.len() + idx).saturating_sub(center));
                    if i + center < idx {
                        continue;
                    }
                    let j = i + center - idx;
                    if j > y.len() {
                        continue;
                    }
                    best = best.max(Some((i + j, reverse, if reverse { j } else { i }, i, j)));
                }
            }
            let (_, rev, _, i, j) = best?;
            (rev, i, j, limit)
        };
        let (rev, i, j, d) = cut;
        total += (i + j).checked_sub(d)? / 2;
        (a, b) = if rev {
            (&x[..x.len() - i], &y[..y.len() - j])
        } else {
            (&x[i..], &y[j..])
        };
        f.fill(0);
        r.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_line_count_agrees_with_small_lcs() {
        // A quadratic independent oracle for the exact frontier, before
        // discarding repetitive records or splitting large rewrites.
        for a in 1u32..64 {
            for b in 1u32..64 {
                let bits = |n: u32| {
                    (0..n.ilog2())
                        .map(|k| ((n >> k) & 1) as usize)
                        .collect::<Vec<_>>()
                };
                let (x, y) = (bits(a), bits(b));
                let mut prev = vec![0; y.len() + 1];
                for u in &x {
                    let mut row = vec![0];
                    for (j, v) in y.iter().enumerate() {
                        row.push(if u == v {
                            prev[j] + 1
                        } else {
                            prev[j + 1].max(row[j])
                        });
                    }
                    prev = row;
                }
                assert_eq!(matches(&x, &y, 16, &mut 1024), Some(prev[y.len()]));
            }
        }
    }

    #[test]
    fn large_reordered_runs_bound_frontier_work() {
        for n in [512, 1024, 2048] {
            let a = (0..n).collect::<Vec<_>>();
            let b = (0..n).rev().collect::<Vec<_>>();
            let mut budget = 512 * n;
            let matched = matches(&a, &b, 256, &mut budget);
            assert!(matches!(matched, Some(0 | 1)));
            assert!(budget > 0);
            assert_eq!(matches(&a, &b, 256, &mut 8), None);
        }
        assert_eq!(counts(b"a\r\nb\n", b"a\nb"), Some((2, 2)));
    }
}
