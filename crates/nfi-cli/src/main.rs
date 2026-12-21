use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use nfi_core::config::SimConfig;
use nfi_core::segment::{parse_manual_ranges_str, SplitMode, TimeUnit};
use nfi_core::{run_file_stats_only, run_file_to_csv};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    /// Standard streaming NFI stimulus CSV
    Csv,
    /// Skip writing stimulus output file; compute full statistics only
    StatsOnly,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliSplitMode {
    None,
    IdleGap,
    ManualRanges,
}

impl From<CliSplitMode> for SplitMode {
    fn from(m: CliSplitMode) -> Self {
        match m {
            CliSplitMode::None => SplitMode::None,
            CliSplitMode::IdleGap => SplitMode::IdleGap,
            CliSplitMode::ManualRanges => SplitMode::ManualRanges,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliTimeUnit {
    S,
    Ms,
    Us,
    Ns,
}

impl From<CliTimeUnit> for TimeUnit {
    fn from(u: CliTimeUnit) -> Self {
        match u {
            CliTimeUnit::S => TimeUnit::Seconds,
            CliTimeUnit::Ms => TimeUnit::Milliseconds,
            CliTimeUnit::Us => TimeUnit::Microseconds,
            CliTimeUnit::Ns => TimeUnit::Nanoseconds,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "nfi-sim",
    version,
    about = "UFS Host-to-NFI full-pipeline trace converter & load-balance analyzer"
)]
struct Cli {
    /// Path to NAND/FTL/NFI TOML profile (e.g. profiles/ymtc_x4_9070.toml)
    #[arg(short, long)]
    profile: PathBuf,

    /// Input UFS Host Trace CSV/TXT file
    #[arg(short, long)]
    input: PathBuf,

    /// Output format: csv (default) or stats-only
    #[arg(short, long, value_enum, default_value_t = OutputFormat::Csv)]
    format: OutputFormat,

    /// Output NFI backend stimulus file (required when --format csv)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Optional path to write detailed JSON statistics report
    #[arg(short, long)]
    stats: Option<PathBuf>,

    /// Time-based segmentation mode override (none | idle-gap | manual-ranges)
    #[arg(long, value_enum)]
    split_mode: Option<CliSplitMode>,

    /// Input trace send_time unit override (s | ms | us | ns)
    #[arg(long, value_enum)]
    time_unit: Option<CliTimeUnit>,

    /// Idle gap threshold in ms for idle-gap segmentation
    #[arg(long)]
    split_gap_ms: Option<f64>,

    /// Manual time ranges in native time_unit (e.g. "362.3~362.5, 363.7~364.0")
    #[arg(long)]
    split_ranges: Option<String>,

    /// Also export individual per-segment CSV files (<stem>_seg_000.csv, ...)
    #[arg(long)]
    split_export_csv: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let start = Instant::now();

    let mut cfg = SimConfig::from_file(&cli.profile)
        .with_context(|| format!("failed to load profile: {}", cli.profile.display()))?;

    let mut seg_overridden = false;
    if let Some(m) = cli.split_mode {
        cfg.trace.segmentation.mode = m.into();
        seg_overridden = true;
    }
    if let Some(u) = cli.time_unit {
        cfg.trace.segmentation.time_unit = u.into();
        seg_overridden = true;
    }
    if let Some(gap) = cli.split_gap_ms {
        cfg.trace.segmentation.idle_gap_ms = gap;
        seg_overridden = true;
    }
    if let Some(ref raw_ranges) = cli.split_ranges {
        cfg.trace.segmentation.manual_ranges =
            parse_manual_ranges_str(raw_ranges).context("invalid --split-ranges value")?;
        seg_overridden = true;
    }
    if cli.split_export_csv {
        cfg.trace.segmentation.split_csv_files = true;
        seg_overridden = true;
    }
    if seg_overridden {
        cfg.trace
            .segmentation
            .validate()
            .context("invalid segmentation configuration")?;
    }

    let stats = match cli.format {
        OutputFormat::Csv => {
            let Some(out_path) = &cli.output else {
                bail!("--output is required when --format csv is selected");
            };
            run_file_to_csv(&cfg, &cli.input, out_path).with_context(|| {
                format!(
                    "failed converting '{}' -> '{}'",
                    cli.input.display(),
                    out_path.display()
                )
            })?
        }
        OutputFormat::StatsOnly => run_file_stats_only(&cfg, &cli.input)
            .with_context(|| format!("failed analyzing '{}'", cli.input.display()))?,
    };

    if let Some(stats_path) = &cli.stats {
        let json = stats.to_json_pretty()?;
        fs::write(stats_path, json)
            .with_context(|| format!("failed writing stats JSON: {}", stats_path.display()))?;
    }

    let elapsed = start.elapsed();
    println!("{}", stats.format_summary());
    match (&cli.format, &cli.output) {
        (OutputFormat::Csv, Some(p)) => println!(
            "Done in {:.2} ms -> {}",
            elapsed.as_secs_f64() * 1000.0,
            p.display()
        ),
        _ => println!("Done (stats-only) in {:.2} ms", elapsed.as_secs_f64() * 1000.0),
    }
    Ok(())
}
