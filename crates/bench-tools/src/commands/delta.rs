//! `bench-tools delta` — render a markdown delta table from two snapshotted
//! runs produced by `compare-bench.sh`.
//!
//! Expects the snapshot layout that `compare-bench.sh` writes:
//!
//! ```text
//! $WASMCLOUD_BENCH_COMPARE_DIR/
//!   a/iter-1/criterion/ …
//!   a/iter-1/gungraun/       …
//!   a/iter-2/…          (three interleaved iterations by default)
//!   b/iter-1/criterion/ …
//!   b/iter-1/gungraun/       …
//! ```
//!
//! For each side we collect one numeric value per `(group, param)` per
//! iteration (criterion → `mean_ns`; gungraun → `Ir`), take the median across
//! iterations, then compute `Δ = (B − A) / A · 100`. Output is markdown
//! plus a sibling `$WASMCLOUD_BENCH_COMPARE_DIR/delta.md` file that the
//! bench-compare workflow appends to `$GITHUB_STEP_SUMMARY`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::callgrind;
use crate::criterion;
use crate::markdown;
use crate::meta::Meta;

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long, env = "WASMCLOUD_BENCH_COMPARE_DIR")]
    pub compare_dir: PathBuf,
    #[arg(long, env = "WASMCLOUD_BENCH_NAME")]
    pub bench: String,
    #[arg(long, env = "WASMCLOUD_BENCH_REF_A")]
    pub ref_a: String,
    #[arg(long, env = "WASMCLOUD_BENCH_REF_B")]
    pub ref_b: String,
    #[arg(long, env = "WASMCLOUD_BENCH_SHORT_A")]
    pub short_a: String,
    #[arg(long, env = "WASMCLOUD_BENCH_SHORT_B")]
    pub short_b: String,
    #[arg(long, env = "WASMCLOUD_BENCH_ITERS")]
    pub iters: u32,
}

/// `(group, param) → [values across iterations]`
type Series = BTreeMap<(String, String), Vec<f64>>;

pub fn run(args: Args) -> Result<()> {
    let kind = Kind::for_bench(&args.bench);

    // One capture for the whole render — host/kernel/timestamp are constant
    // across the run, and Meta::capture() forks ~5 subprocesses we don't
    // want to repeat per call site.
    let meta = Meta::capture()?;

    let a = collect_side(&args.compare_dir.join("a"), kind)?;
    let b = collect_side(&args.compare_dir.join("b"), kind)?;

    let body = render(&args, kind, &meta, &a, &b);

    let out_path = args.compare_dir.join("delta.md");
    std::fs::write(&out_path, &body).with_context(|| format!("write {}", out_path.display()))?;

    print!("{body}");
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    /// criterion mean_ns; "lower is better".
    Time,
    /// gungraun Ir; "lower is better".
    Instructions,
}

impl Kind {
    fn for_bench(bench: &str) -> Self {
        if crate::callgrind::is_instruction_bench(bench) {
            Kind::Instructions
        } else {
            Kind::Time
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Time => "mean time",
            Kind::Instructions => "Ir (instructions)",
        }
    }

    fn unit(self) -> &'static str {
        match self {
            Kind::Time => "ns",
            Kind::Instructions => "instr",
        }
    }
}

fn collect_side(side_dir: &Path, kind: Kind) -> Result<Series> {
    let mut series: Series = BTreeMap::new();
    if !side_dir.exists() {
        return Ok(series);
    }
    for entry in
        std::fs::read_dir(side_dir).with_context(|| format!("read_dir {}", side_dir.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let iter_dir = entry.path();
        let name = entry.file_name();
        // Only look at `iter-*` children.
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("iter-") {
            continue;
        }
        match kind {
            Kind::Time => collect_criterion(&iter_dir, &mut series)?,
            Kind::Instructions => collect_gungraun(&iter_dir, &mut series)?,
        }
    }
    Ok(series)
}

fn collect_criterion(iter_dir: &Path, series: &mut Series) -> Result<()> {
    let crit_dir = iter_dir.join("criterion");
    // No marker filter when reading snapshots — they're already isolated per
    // iteration on disk.
    let rows = criterion::walk(&crit_dir, None)?;
    for row in rows {
        series
            .entry((row.group, row.param))
            .or_default()
            .push(row.estimates.mean.point_estimate);
    }
    Ok(())
}

fn collect_gungraun(iter_dir: &Path, series: &mut Series) -> Result<()> {
    let gungraun_dir = iter_dir.join("gungraun");
    let rows = callgrind::walk(&gungraun_dir)?;
    for row in rows {
        let values: Vec<f64> = row.sample_values().collect();
        series
            .entry((row.group, row.param))
            .or_default()
            .extend(values);
    }
    Ok(())
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted: Vec<f64> = values.to_vec();
    sorted.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    // Matches the jq implementation we replaced: pick the upper-middle for
    // even-length series.
    sorted.get(mid).copied()
}

fn render(args: &Args, kind: Kind, meta: &Meta, a: &Series, b: &Series) -> String {
    use std::collections::BTreeSet;
    use std::fmt::Write;

    let mut keys: BTreeSet<&(String, String)> = BTreeSet::new();
    keys.extend(a.keys());
    keys.extend(b.keys());

    let mut out = String::new();
    let _ = writeln!(out, "## bench-compare: `{}`", args.bench);
    let _ = writeln!(out);
    let _ = writeln!(out, "| | |");
    let _ = writeln!(out, "|---|---|");
    let _ = writeln!(
        out,
        "| **A (baseline)** | `{}` @ `{}` |",
        args.ref_a, args.short_a
    );
    let _ = writeln!(
        out,
        "| **B (candidate)** | `{}` @ `{}` |",
        args.ref_b, args.short_b
    );
    let _ = writeln!(out, "| **iters per side** | {} (median used) |", args.iters);
    let _ = writeln!(
        out,
        "| **metric** | {} ({}) — lower is better |",
        kind.label(),
        kind.unit()
    );
    let _ = writeln!(
        out,
        "| **host** | `{}` · {} cpu · isolated cpu: `{}` |",
        meta.host, meta.cpus_online, meta.isolated_cpu,
    );
    let _ = writeln!(out, "| **timestamp** | {} |", meta.timestamp);
    let _ = writeln!(out);

    if keys.is_empty() {
        let _ = writeln!(
            out,
            "_no measurement output found at `{}` — was the bench run successfully?_",
            args.compare_dir.display()
        );
        return out;
    }

    let _ = writeln!(
        out,
        "| group | param | unit | A median [min–max]; n | B median [min–max]; n | Δ |"
    );
    let _ = writeln!(out, "|---|---|---|---:|---:|---:|");
    for key in keys {
        let am = a.get(key).and_then(|v| median(v));
        let bm = b.get(key).and_then(|v| median(v));
        let delta = match (am, bm) {
            (Some(av), Some(bv)) if av != 0.0 => Some((bv - av) / av * 100.0),
            _ => None,
        };
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} |",
            key.0,
            key.1,
            match kind {
                Kind::Time => "ns",
                Kind::Instructions => callgrind::unit(&key.1),
            },
            fmt_samples(a.get(key).map(Vec::as_slice), kind),
            fmt_samples(b.get(key).map(Vec::as_slice), kind),
            fmt_delta(delta),
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "_Δ is `(B − A) / A · 100` of the median across {} iteration(s). \
         Ranges show the observed minimum and maximum, not confidence intervals. \
         Async instruction counts also vary with scheduling and background work; \
         a single sample does not establish a regression._",
        args.iters
    );
    out
}

fn fmt_value(v: Option<f64>, kind: Kind) -> String {
    match (v, kind) {
        (Some(v), Kind::Time) => format!("{v:.0}"),
        (Some(v), Kind::Instructions) => markdown::fmt_instruction_count(v),
        (None, _) => "—".to_string(),
    }
}

fn fmt_samples(values: Option<&[f64]>, kind: Kind) -> String {
    let Some(values) = values.filter(|values| !values.is_empty()) else {
        return "—".to_string();
    };
    format!(
        "{} [{}–{}]; n={}",
        fmt_value(median(values), kind),
        fmt_value(values.iter().copied().reduce(f64::min), kind),
        fmt_value(values.iter().copied().reduce(f64::max), kind),
        values.len(),
    )
}

fn fmt_delta(v: Option<f64>) -> String {
    match v {
        Some(pct) => format!("{pct:.2}%"),
        None => "—".to_string(),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn median_picks_the_middle_or_upper_middle_value() {
        for (name, values, expected) in [
            ("empty", &[][..], None),
            ("single", &[100.0], Some(100.0)),
            ("odd, unsorted", &[99.0, 101.0, 100.0], Some(100.0)),
            // `length / 2 | floor` semantics — for [1,2,3,4] the median is
            // the 3rd element. Documented so a future refactor doesn't
            // "fix" this into the arithmetic mean of the two middle values.
            ("even", &[1.0, 2.0, 3.0, 4.0], Some(3.0)),
        ] {
            assert_eq!(median(values), expected, "{name}");
        }
    }
}
