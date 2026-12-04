//! `histogram(rows, "column")`: a quick text bar chart of one column.
//!
//! Decisions (see docs/grammar.md):
//! - Numbers with more than 10 distinct values are grouped into 10 equal
//!   ranges from min to max (empty ranges are kept, to show the shape).
//!   Otherwise each distinct value gets its own bar.
//! - Distinct values are ordered numerically for numbers, and by count
//!   (highest first, then alphabetically) for everything else.
//! - Nulls, and rows missing the field, are counted as `(null)`, last.
//! - The longest bar is 10 blocks; any non-zero count gets at least one.

use crate::value::Value;

const MAX_BAR: usize = 10;
const BUCKETS: usize = 10;
/// Text histograms with more distinct values than this show the most
/// common ones and a "(N more)" line.
const MAX_CATEGORIES: usize = 20;

pub fn histogram(rows: &[Value], column: &str) -> Result<String, String> {
    let mut values = Vec::with_capacity(rows.len());
    let mut found = false;
    for row in rows {
        let Value::Record(fields) = row else {
            return Err("histogram(rows, column) expects a list of records".to_string());
        };
        match fields.iter().find(|(name, _)| name == column) {
            Some((_, v)) => {
                found = true;
                values.push(v.clone());
            }
            None => values.push(Value::Null),
        }
    }
    if rows.is_empty() {
        return Ok("(no rows)".to_string());
    }
    if !found {
        return Err(format!("no row has a field named '{column}'"));
    }

    let nulls = values.iter().filter(|v| **v == Value::Null).count();
    let present: Vec<&Value> = values.iter().filter(|v| **v != Value::Null).collect();
    let numbers: Option<Vec<f64>> = present
        .iter()
        .map(|v| match v {
            Value::Int(n) => Some(*n as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        })
        .collect();

    let mut bars: Vec<(String, usize)> = match numbers {
        Some(nums) if !nums.is_empty() => {
            let all_ints = present.iter().all(|v| matches!(v, Value::Int(_)));
            number_bars(&nums, all_ints)
        }
        _ => text_bars(&present),
    };
    if nulls > 0 {
        bars.push(("(null)".to_string(), nulls));
    }
    Ok(render(&bars))
}

/// One bar per distinct number, or 10 ranges if there are more than 10.
fn number_bars(nums: &[f64], all_ints: bool) -> Vec<(String, usize)> {
    let mut distinct: Vec<f64> = nums.to_vec();
    distinct.sort_by(f64::total_cmp);
    distinct.dedup();
    let label = |n: f64| {
        if all_ints {
            format!("{}", n as i64)
        } else {
            format!("{n}")
        }
    };

    if distinct.len() <= BUCKETS {
        return distinct
            .iter()
            .map(|d| (label(*d), nums.iter().filter(|n| *n == d).count()))
            .collect();
    }

    let (min, max) = (distinct[0], distinct[distinct.len() - 1]);
    let mut counts = [0usize; BUCKETS];
    if all_ints {
        // Integer ranges like 10-19, so every whole number lands in exactly one.
        let span = (max - min) as i64 + 1;
        let width = (span + BUCKETS as i64 - 1) / BUCKETS as i64;
        for n in nums {
            counts[(((*n - min) as i64) / width) as usize] += 1;
        }
        counts
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let lo = min as i64 + i as i64 * width;
                (format!("{lo}-{}", lo + width - 1), *c)
            })
            .collect()
    } else {
        let width = (max - min) / BUCKETS as f64;
        for n in nums {
            let i = (((n - min) / width) as usize).min(BUCKETS - 1);
            counts[i] += 1;
        }
        counts
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let lo = min + i as f64 * width;
                (format!("{lo:.2}-{:.2}", lo + width), *c)
            })
            .collect()
    }
}

/// One bar per distinct value, most common first.
fn text_bars(values: &[&Value]) -> Vec<(String, usize)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for v in values {
        let text = v.to_string();
        match counts.iter_mut().find(|(t, _)| *t == text) {
            Some((_, c)) => *c += 1,
            None => counts.push((text, 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if counts.len() > MAX_CATEGORIES {
        let rest: usize = counts[MAX_CATEGORIES..].iter().map(|(_, c)| c).sum();
        let more = counts.len() - MAX_CATEGORIES;
        counts.truncate(MAX_CATEGORIES);
        counts.push((format!("({more} more)"), rest));
    }
    counts
}

fn render(bars: &[(String, usize)]) -> String {
    let label_width = bars
        .iter()
        .map(|(l, _)| l.chars().count())
        .max()
        .unwrap_or(0);
    let max_count = bars.iter().map(|(_, c)| *c).max().unwrap_or(0).max(1);
    bars.iter()
        .map(|(label, count)| {
            let mut blocks = (count * MAX_BAR + max_count / 2) / max_count;
            if *count > 0 {
                blocks = blocks.max(1);
            }
            let pad = " ".repeat(label_width - label.chars().count());
            format!("{label}{pad}  {} {count}", "\u{2588}".repeat(blocks))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(column: &str, values: Vec<Value>) -> Vec<Value> {
        values
            .into_iter()
            .map(|v| Value::Record(vec![(column.to_string(), v)]))
            .collect()
    }

    fn s(text: &str) -> Value {
        Value::Str(text.into())
    }

    #[test]
    fn text_values_are_counted_most_common_first_with_nulls_last() {
        let r = rows(
            "city",
            vec![
                s("Olympia"),
                s("Tacoma"),
                Value::Null,
                s("Olympia"),
                s("Seattle"),
            ],
        );
        assert_eq!(
            histogram(&r, "city").unwrap(),
            "Olympia  ██████████ 2\n\
             Seattle  █████ 1\n\
             Tacoma   █████ 1\n\
             (null)   █████ 1"
        );
    }

    #[test]
    fn few_distinct_numbers_get_one_bar_each_in_order() {
        let r = rows("n", vec![Value::Int(3), Value::Int(1), Value::Int(3)]);
        assert_eq!(histogram(&r, "n").unwrap(), "1  █████ 1\n3  ██████████ 2");
    }

    #[test]
    fn many_ints_are_grouped_into_ten_whole_number_ranges() {
        let r = rows("age", (0..100).map(Value::Int).collect());
        let out = histogram(&r, "age").unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 10);
        assert!(lines[0].starts_with("0-9 "), "{out}");
        assert!(lines[9].starts_with("90-99 "), "{out}");
        assert!(lines.iter().all(|l| l.ends_with(" 10")), "{out}");
    }

    #[test]
    fn many_floats_are_grouped_into_ten_ranges_and_the_max_is_included() {
        let r = rows(
            "x",
            (0..=20).map(|i| Value::Float(i as f64 / 2.0)).collect(),
        );
        let out = histogram(&r, "x").unwrap();
        assert_eq!(out.lines().count(), 10);
        assert!(out.starts_with("0.00-1.00"), "{out}");
        let total: usize = out
            .lines()
            .map(|l| l.rsplit(' ').next().unwrap().parse::<usize>().unwrap())
            .sum();
        assert_eq!(total, 21);
    }

    #[test]
    fn empty_rows_unknown_column_and_non_records() {
        assert_eq!(histogram(&[], "a").unwrap(), "(no rows)");
        let r = rows("a", vec![Value::Int(1)]);
        assert!(
            histogram(&r, "b")
                .unwrap_err()
                .contains("no row has a field named 'b'")
        );
        assert!(
            histogram(&[Value::Int(1)], "a")
                .unwrap_err()
                .contains("list of records")
        );
    }

    #[test]
    fn long_text_histograms_are_capped() {
        let r = rows("id", (0..25).map(|i| s(&format!("v{i:02}"))).collect());
        let out = histogram(&r, "id").unwrap();
        assert_eq!(out.lines().count(), 21);
        assert!(out.ends_with("(5 more)  ██████████ 5"), "{out}");
    }
}
