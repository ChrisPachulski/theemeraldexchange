//! Scoring a set of predicted breaks against hand-labelled ones, and reading
//! the files the `ad-eval` tool takes: label CSVs and Comskip's output. Pure;
//! the tool in `src/bin/ad_eval.rs` does the I/O.

use std::collections::HashMap;

use serde::Serialize;

/// A break, in seconds from the start of the file.
pub type Span = (f64, f64);

/// Sorted, merged, clipped to the file.
pub fn normalise(spans: &[Span], duration: f64) -> Vec<Span> {
    let mut v: Vec<Span> = spans
        .iter()
        .map(|&(a, b)| (a.max(0.0), b.min(duration)))
        .filter(|(a, b)| b > a)
        .collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<Span> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn total(spans: &[Span]) -> f64 {
    spans.iter().map(|(a, b)| b - a).sum()
}

fn overlap(a: Span, b: Span) -> f64 {
    (a.1.min(b.1) - a.0.max(b.0)).max(0.0)
}

fn intersection(a: &[Span], b: &[Span]) -> f64 {
    a.iter()
        .map(|&x| b.iter().map(|&y| overlap(x, y)).sum::<f64>())
        .sum()
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Score {
    pub duration_secs: f64,
    pub ad_secs: f64,
    pub ad_secs_found: f64,
    /// Share of labelled ad seconds inside a predicted break, percent.
    pub ad_found_pct: Option<f64>,
    pub programme_secs_marked: f64,
    /// Programme seconds wrongly marked, per recorded hour.
    pub programme_marked_per_hour: f64,
    pub breaks_labelled: usize,
    pub breaks_predicted: usize,
    /// Labelled breaks no prediction overlaps.
    pub breaks_missed: usize,
    /// Predicted breaks that overlap no labelled one.
    pub breaks_false: usize,
    /// Distance from each edge of a found labelled break to the edge of the
    /// prediction that overlaps it most, seconds.
    #[serde(skip)]
    pub edge_errors: Vec<f64>,
    pub edge_median_secs: Option<f64>,
    pub edge_p95_secs: Option<f64>,
    pub edges_within_half_sec_pct: Option<f64>,
}

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    (!sorted.is_empty()).then(|| {
        let rank = (p * sorted.len() as f64).ceil() as usize;
        sorted[rank.clamp(1, sorted.len()) - 1]
    })
}

impl Score {
    fn finish(mut self) -> Score {
        self.edge_errors.sort_by(f64::total_cmp);
        self.ad_found_pct = (self.ad_secs > 0.0).then(|| 100.0 * self.ad_secs_found / self.ad_secs);
        self.programme_marked_per_hour = if self.duration_secs > 0.0 {
            self.programme_secs_marked * 3600.0 / self.duration_secs
        } else {
            0.0
        };
        self.edge_median_secs = percentile(&self.edge_errors, 0.5);
        self.edge_p95_secs = percentile(&self.edge_errors, 0.95);
        let within = self.edge_errors.iter().filter(|e| **e <= 0.5).count();
        self.edges_within_half_sec_pct = (!self.edge_errors.is_empty())
            .then(|| 100.0 * within as f64 / self.edge_errors.len() as f64);
        self
    }

    /// The pooled score of several files: seconds add, edges pool.
    pub fn pooled<'a>(scores: impl Iterator<Item = &'a Score>) -> Score {
        let mut all = Score::default();
        for s in scores {
            all.duration_secs += s.duration_secs;
            all.ad_secs += s.ad_secs;
            all.ad_secs_found += s.ad_secs_found;
            all.programme_secs_marked += s.programme_secs_marked;
            all.breaks_labelled += s.breaks_labelled;
            all.breaks_predicted += s.breaks_predicted;
            all.breaks_missed += s.breaks_missed;
            all.breaks_false += s.breaks_false;
            all.edge_errors.extend(&s.edge_errors);
        }
        all.finish()
    }
}

/// Score `predicted` against `labelled` for a file `duration` seconds long.
pub fn score(labelled: &[Span], predicted: &[Span], duration: f64) -> Score {
    let truth = normalise(labelled, duration);
    let pred = normalise(predicted, duration);
    let found = intersection(&truth, &pred);
    let mut s = Score {
        duration_secs: duration,
        ad_secs: total(&truth),
        ad_secs_found: found,
        programme_secs_marked: (total(&pred) - found).max(0.0),
        breaks_labelled: truth.len(),
        breaks_predicted: pred.len(),
        ..Score::default()
    };
    for &t in &truth {
        let best = pred
            .iter()
            .filter(|&&p| overlap(t, p) > 0.0)
            .max_by(|a, b| overlap(t, **a).total_cmp(&overlap(t, **b)));
        match best {
            None => s.breaks_missed += 1,
            Some(p) => {
                s.edge_errors.push((p.0 - t.0).abs());
                s.edge_errors.push((p.1 - t.1).abs());
            }
        }
    }
    s.breaks_false = pred
        .iter()
        .filter(|&&p| truth.iter().all(|&t| overlap(t, p) == 0.0))
        .count();
    s.finish()
}

/// The file name a label row, a holdout line or a recording is matched by.
pub fn key(path: &str) -> String {
    path.trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Labels: CSV `file,start_secs,end_secs`, one row per break, fractional
/// seconds. A header row and `#` comments are skipped. A row with a file and
/// no times says the file was labelled and has no breaks. Keyed by file name.
pub fn parse_labels(text: &str) -> Result<HashMap<String, Vec<Span>>, String> {
    let mut out: HashMap<String, Vec<Span>> = HashMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 3 {
            return Err(format!(
                "labels line {}: expected file,start_secs,end_secs",
                n + 1
            ));
        }
        // The file may itself hold commas: times are the last two columns.
        let file = key(cols[..cols.len() - 2].join(",").trim().trim_matches('"'));
        let (a, b) = (cols[cols.len() - 2].trim(), cols[cols.len() - 1].trim());
        if a.is_empty() && b.is_empty() {
            out.entry(file).or_default();
            continue;
        }
        match (a.parse::<f64>(), b.parse::<f64>()) {
            (Ok(a), Ok(b)) if b > a && a >= 0.0 => out.entry(file).or_default().push((a, b)),
            // The header.
            _ if n == 0 => {}
            _ => return Err(format!("labels line {}: bad times {a:?},{b:?}", n + 1)),
        }
    }
    Ok(out)
}

/// One file name per line (`#` comments allowed).
pub fn parse_holdout(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(key)
        .collect()
}

/// Comskip's `.edl`: `start end action` in seconds, one cut per line.
pub fn parse_edl(text: &str) -> Vec<Span> {
    text.lines()
        .filter_map(|l| {
            let mut cols = l.split_whitespace();
            let a = cols.next()?.parse::<f64>().ok()?;
            let b = cols.next()?.parse::<f64>().ok()?;
            (b > a).then_some((a, b))
        })
        .collect()
}

/// Comskip's default `.txt`: a header naming the frame rate times 100
/// (`FILE PROCESSING COMPLETE  53946 FRAMES AT  2997`), a rule, then
/// `first_frame last_frame` per commercial block.
pub fn parse_comskip_txt(text: &str) -> Result<Vec<Span>, String> {
    let header = text.lines().next().unwrap_or_default();
    let rate = header
        .split_whitespace()
        .skip_while(|w| *w != "AT")
        .nth(1)
        .and_then(|w| w.parse::<f64>().ok())
        .filter(|r| *r > 0.0)
        .ok_or("comskip txt: no frame rate in the header")?
        / 100.0;
    Ok(text
        .lines()
        .skip(1)
        .filter_map(|l| {
            let mut cols = l.split_whitespace();
            let a = cols.next()?.parse::<f64>().ok()?;
            let b = cols.next()?.parse::<f64>().ok()?;
            (b > a).then_some((a / rate, (b + 1.0) / rate))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_perfect_prediction_scores_full_marks() {
        let truth = [(300.0, 420.0), (900.0, 1080.0)];
        let s = score(&truth, &truth, 1800.0);
        assert_eq!(s.ad_found_pct, Some(100.0));
        assert_eq!(s.programme_marked_per_hour, 0.0);
        assert_eq!(s.edge_median_secs, Some(0.0));
        assert_eq!(s.edges_within_half_sec_pct, Some(100.0));
        assert_eq!((s.breaks_missed, s.breaks_false), (0, 0));
    }

    #[test]
    fn misses_false_marks_and_edge_errors_are_counted_in_seconds() {
        let truth = [(300.0, 420.0), (900.0, 1080.0)];
        // First break found 2 s late and 0.3 s long; second missed; one false.
        let pred = [(302.0, 420.3), (1500.0, 1530.0)];
        let s = score(&truth, &pred, 1800.0);
        assert!((s.ad_secs_found - 118.0).abs() < 1e-9);
        assert!((s.ad_found_pct.unwrap() - 100.0 * 118.0 / 300.0).abs() < 1e-9);
        // 0.3 s past the break and the 30 s false one, in half an hour.
        assert!((s.programme_secs_marked - 30.3).abs() < 1e-9);
        assert!((s.programme_marked_per_hour - 60.6).abs() < 1e-9);
        assert_eq!((s.breaks_missed, s.breaks_false), (1, 1));
        assert_eq!(s.edge_errors.len(), 2);
        assert!((s.edge_errors[0] - 0.3).abs() < 1e-9 && (s.edge_errors[1] - 2.0).abs() < 1e-9);
        assert_eq!(s.edges_within_half_sec_pct, Some(50.0));
        assert!((s.edge_p95_secs.unwrap() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn a_file_with_no_ads_scores_only_what_was_wrongly_marked() {
        let s = score(&[], &[(100.0, 160.0)], 3600.0);
        assert_eq!(s.ad_found_pct, None);
        assert_eq!(s.programme_marked_per_hour, 60.0);
        assert_eq!(s.edge_median_secs, None);
        let quiet = score(&[], &[], 3600.0);
        assert_eq!(quiet.programme_marked_per_hour, 0.0);
    }

    #[test]
    fn overlapping_and_out_of_range_spans_are_merged_and_clipped() {
        assert_eq!(
            normalise(
                &[(50.0, 70.0), (-5.0, 10.0), (60.0, 90.0), (95.0, 200.0)],
                100.0
            ),
            vec![(0.0, 10.0), (50.0, 90.0), (95.0, 100.0)]
        );
    }

    #[test]
    fn pooling_adds_seconds_and_pools_edges() {
        let a = score(&[(10.0, 40.0)], &[(10.0, 40.0)], 1800.0);
        let b = score(&[(10.0, 40.0)], &[(100.0, 130.0)], 1800.0);
        let all = Score::pooled([&a, &b].into_iter());
        assert_eq!(all.ad_found_pct, Some(50.0));
        assert_eq!(all.programme_marked_per_hour, 30.0);
        assert_eq!((all.breaks_missed, all.breaks_false), (1, 1));
        assert_eq!(all.edge_errors.len(), 2);
    }

    #[test]
    fn labels_are_keyed_by_file_name_with_header_comments_and_no_ad_files() {
        let text = "file,start_secs,end_secs\n\
                    # hand labelled\n\
                    /rec/news.ts,300.5,420.25\n\
                    news.ts, 900 , 1080\n\
                    \"a, b.ts\",1,2\n\
                    sport.ts,,\n";
        let l = parse_labels(text).unwrap();
        assert_eq!(l["news.ts"], vec![(300.5, 420.25), (900.0, 1080.0)]);
        assert_eq!(l["a, b.ts"], vec![(1.0, 2.0)]);
        assert_eq!(l["sport.ts"], vec![]);
        assert!(parse_labels("news.ts,5,2\nnews.ts,9,3\n").is_err());
        assert!(parse_labels("news.ts,5\n").is_err());
    }

    #[test]
    fn holdout_lists_file_names() {
        assert_eq!(
            parse_holdout("# held out\n/rec/a.ts\n\nb.ts\n"),
            vec!["a.ts", "b.ts"]
        );
    }

    #[test]
    fn comskip_edl_and_txt_both_read_as_seconds() {
        assert_eq!(
            parse_edl("300.10\t420.50\t0\n900.00\t1080.00\t3\n"),
            vec![(300.1, 420.5), (900.0, 1080.0)]
        );
        let txt = "FILE PROCESSING COMPLETE  53946 FRAMES AT  2500\n\
                   -------------------\n\
                   7500\t10499\n\
                   22500\t26999\n";
        assert_eq!(
            parse_comskip_txt(txt).unwrap(),
            vec![(300.0, 420.0), (900.0, 1080.0)]
        );
        assert!(parse_comskip_txt("no header\n1 2\n").is_err());
    }
}
