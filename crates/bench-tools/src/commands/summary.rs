//! `bench-tools summary` renders a markdown table for `$GITHUB_STEP_SUMMARY`
//!
//! Per-row metric is RPS for batch throughput, B/s for byte throughput,
//! and time otherwise. For `gungraun` we render a separate
//! instruction-count table from the callgrind output with different
//! schema and unit, but same rough shape so the step summary stays
//! consistent.

use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;

use crate::callgrind;
use crate::criterion;
use crate::markdown;
use crate::meta::Meta;

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long)]
    pub bench: String,

    #[arg(long, env = "CARGO_TARGET_DIR")]
    pub target_dir: Option<PathBuf>,

    /// GitHub Actions run id (`$GITHUB_RUN_ID`). Used in the
    /// download-artifact pointer.
    #[arg(long, env = "GITHUB_RUN_ID")]
    pub run_id: Option<String>,
}

pub fn run(args: Args) -> Result<()> {
    let target_dir = args.target_dir.unwrap_or_else(|| PathBuf::from("target"));
    let meta = Meta::capture()?;
    let run_id = args.run_id.unwrap_or_else(|| "local".to_string());

    // Single locked handle for the whole render — fewer syscalls and no
    // interleaving if anything else writes to stdout.
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if crate::callgrind::is_instruction_bench(&args.bench) {
        return render_gungraun_stub(&mut out, &args.bench, &meta, &target_dir, &run_id);
    }
    if let Some(reports) = crate::commands::jsonl::pressure_reports(&target_dir, &args.bench)? {
        return render_pressure(&mut out, &args.bench, &meta, &reports);
    }
    if let Some(reports) = crate::commands::jsonl::density_reports(&target_dir, &args.bench)? {
        return render_density(&mut out, &args.bench, &meta, &reports);
    }

    let crit_dir = criterion::dir_from_target(&target_dir);
    let marker = target_dir.join(format!(".bench-start-{}", args.bench));
    let rows = criterion::walk(&crit_dir, Some(&marker))?;
    if rows.is_empty() {
        writeln!(
            out,
            "## bench: `{}`\n\n_no criterion output at `{}`_",
            args.bench,
            crit_dir.display()
        )?;
        return Ok(());
    }

    render_criterion(&mut out, &args.bench, &meta, rows, &run_id)
}

fn render_criterion<W: Write>(
    out: &mut W,
    bench: &str,
    meta: &Meta,
    rows: Vec<criterion::Row>,
    run_id: &str,
) -> Result<()> {
    writeln!(out, "## bench: `{bench}`")?;
    writeln!(out)?;
    writeln!(
        out,
        "_commit_ `{}` &middot; _ref_ `{}` &middot; _host_ `{}` &middot; _cpus_ {}",
        meta.short_sha, meta.ref_name, meta.host, meta.cpus_online,
    )?;
    writeln!(out)?;
    writeln!(
        out,
        "| group | param | metric | mean | median | std-dev | 95 % CI |"
    )?;
    writeln!(out, "|---|---|---|---:|---:|---:|---:|")?;
    for row in &rows {
        let (unit, vals) = markdown::metric(row);
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {}–{} |",
            row.group,
            row.param,
            unit.label(),
            markdown::fmt(vals.mean, unit),
            markdown::fmt(vals.median, unit),
            markdown::fmt(vals.std_dev, unit),
            markdown::fmt(vals.ci_low, unit),
            markdown::fmt(vals.ci_high, unit),
        )?;
    }
    writeln!(out)?;
    writeln!(out, "<details><summary>raw criterion output</summary>")?;
    writeln!(out)?;
    writeln!(
        out,
        "Download the workflow artifact `bench-{bench}-{run_id}` or fetch \
         from S3 (see scripts/bench/README.md).",
    )?;
    writeln!(out)?;
    writeln!(out, "</details>")?;
    Ok(())
}

fn render_gungraun_stub<W: Write>(
    out: &mut W,
    bench: &str,
    meta: &Meta,
    target_dir: &std::path::Path,
    run_id: &str,
) -> Result<()> {
    writeln!(out, "## bench: `{bench}` (gungraun · cachegrind)")?;
    writeln!(out)?;
    writeln!(
        out,
        "_commit_ `{}` &middot; _ref_ `{}` &middot; _host_ `{}` &middot; _cpus_ {}",
        meta.short_sha, meta.ref_name, meta.host, meta.cpus_online,
    )?;
    writeln!(out)?;
    writeln!(
        out,
        "Instruction-count bench (cachegrind via gungraun). Raw counts \
         and callgrind output are archived under the workflow artifact \
         `bench-{bench}-{run_id}` and in S3 (see scripts/bench/README.md).",
    )?;
    writeln!(out)?;

    let gungraun_dir = callgrind::dir_from_target(target_dir);
    let rows = callgrind::walk(&gungraun_dir)?;
    if !rows.is_empty() {
        writeln!(out, "| group | param | unit | median | min–max | samples |")?;
        writeln!(out, "|---|---|---|---:|---:|---:|")?;
        for row in rows {
            let values: Vec<f64> = row.sample_values().collect();
            writeln!(
                out,
                "| {} | {} | {} | {} | {}–{} | {} |",
                row.group,
                row.param,
                callgrind::unit(&row.param),
                markdown::fmt_instruction_count(row.value()),
                markdown::fmt_instruction_count(values.first().copied().unwrap_or_default()),
                markdown::fmt_instruction_count(values.last().copied().unwrap_or_default()),
                values.len(),
            )?;
        }
    }
    Ok(())
}

fn render_density<W: Write>(
    out: &mut W,
    bench: &str,
    meta: &Meta,
    reports: &[bench_tools::density::Report],
) -> Result<()> {
    writeln!(out, "## bench: `{bench}` (density)")?;
    writeln!(out)?;
    let memory_limit_name = if bench == "scale_density" {
        "max-process-memory"
    } else {
        "memory limit"
    };
    let limits: std::collections::BTreeSet<_> = reports
        .iter()
        .map(|report| report.memory_limit_bytes)
        .collect();
    let limits = limits
        .into_iter()
        .map(|bytes| {
            if bytes == 0 {
                "-".into()
            } else {
                format!("{:.2} GiB", bytes as f64 / (1_u64 << 30) as f64)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(
        out,
        "_commit_ `{}` &middot; _ref_ `{}` &middot; _host_ `{}` &middot; _cpus_ {} &middot; _{memory_limit_name}_ {limits}",
        meta.short_sha, meta.ref_name, meta.host, meta.cpus_online,
    )?;
    writeln!(out)?;
    writeln!(out, "| flavour | {memory_limit_name} |")?;
    writeln!(out, "|---|---:|")?;
    for report in reports {
        let limit = if report.memory_limit_bytes == 0 {
            "-".into()
        } else {
            bench_tools::density::render_bytes(report.memory_limit_bytes)
        };
        writeln!(out, "| {} | {limit} |", report.label)?;
    }
    writeln!(out)?;
    writeln!(
        out,
        "| flavour | metric | value | unit | better | stopped by |"
    )?;
    writeln!(out, "|---|---|---:|---|---|---|")?;
    for report in reports {
        for metric in report.metrics() {
            writeln!(
                out,
                "| {} | {} | {:.2} | {} | {} | {} |",
                report.label,
                metric.name,
                metric.value,
                metric.unit,
                metric.better.as_str(),
                report.stop,
            )?;
        }
    }
    Ok(())
}

fn render_pressure<W: Write>(
    out: &mut W,
    bench: &str,
    meta: &Meta,
    reports: &[bench_tools::pressure::Report],
) -> Result<()> {
    use bench_tools::density::render_bytes;
    use bench_tools::pressure::Phase;
    let bytes = |n: Option<u64>| n.map_or_else(|| "-".into(), render_bytes);
    writeln!(out, "## bench: `{bench}` (pressure)")?;
    writeln!(out)?;
    writeln!(
        out,
        "_commit_ `{}` &middot; _ref_ `{}` &middot; _host_ `{}` &middot; _cpus_ {}",
        meta.short_sha, meta.ref_name, meta.host, meta.cpus_online,
    )?;
    writeln!(out)?;
    writeln!(
        out,
        "| case | outcome | initial cap policy | admitted / budget | completed | charged | uncharged | cgroup peak | page tables / kernel at admission | THP (anon / shmem) | stopped by |"
    )?;
    writeln!(out, "|---|---|---|---:|---:|---:|---:|---:|---|---|---|")?;
    for report in reports {
        let ready = report.sample(Phase::Ready);
        let last = ready.or(report.last_admission.as_ref());
        // THP for anonymous memories (CoW off), then for image mappings (CoW on).
        let thp = report.host.as_ref().map_or_else(
            || "-".to_owned(),
            |h| {
                format!(
                    "{} / {}",
                    h.transparent_hugepage.as_deref().unwrap_or("-"),
                    h.shmem_hugepage.as_deref().unwrap_or("-")
                )
            },
        );
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            report.case.label(),
            report.outcome.map_or("-", |o| o.name()),
            report.case.cap_policy(),
            report.admissions(),
            report.completed(),
            bytes(ready.map(|s| s.guest_memory_bytes)),
            bytes(ready.map(|s| s.initial_memory_bytes)),
            bytes(report.cgroup_peak()),
            format_args!(
                "{} / {}",
                bytes(last.and_then(|s| s.cgroup_page_tables)),
                bytes(last.and_then(|s| s.cgroup_kernel))
            ),
            thp,
            // One table row: escape cell separators and fold line breaks.
            report.stop.replace('|', "\\|").replace(['\r', '\n'], " "),
        )?;
    }
    Ok(())
}
