use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use nfi_core::config::SimConfig;
use nfi_core::flow_control::TimingCorner;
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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliTimingCorner {
    Typical,
    Max,
}

impl From<CliTimingCorner> for TimingCorner {
    fn from(c: CliTimingCorner) -> Self {
        match c {
            CliTimingCorner::Typical => TimingCorner::Typical,
            CliTimingCorner::Max => TimingCorner::Max,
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

    /// Enable Partial Read (4KB / 8KB within a 16KB page -> PARTIAL_READ)
    #[arg(long)]
    enable_partial_read: bool,

    /// Enable Cache Program (consecutive chainable MP writes on same Die -> 8015)
    #[arg(long)]
    enable_cache_program: bool,

    /// Enable NFI flow-control & timing sequence analyzer (default passive observe mode)
    #[arg(long)]
    fc_enable: bool,

    /// Switch flow-control from passive observe mode to active backpressure blocking
    #[arg(long)]
    fc_active_block: bool,

    /// Global in-flight NFI command limit across all Dies (NFI-side resource; e.g. 256 or 512)
    #[arg(long)]
    fc_global_cap: Option<usize>,

    /// Per-Die FTL->NFI command channel depth limit (FTL-side resource; default 64)
    #[arg(long)]
    fc_die_ch_depth: Option<usize>,

    /// Optional per-Die in-flight NFI command limit (default 18; 0 disables extra per-Die cap)
    #[arg(long)]
    fc_die_cap: Option<usize>,

    /// Timing corner override (typical | max)
    #[arg(long, value_enum)]
    fc_corner: Option<CliTimingCorner>,

    /// Override active TLC tR (us)
    #[arg(long)]
    fc_tr_us: Option<f64>,

    /// Override active Partial Read tR_partial (us)
    #[arg(long)]
    fc_tr_partial_us: Option<f64>,

    /// Override active TLC tPROG (us)
    #[arg(long)]
    fc_tprog_us: Option<f64>,

    /// Override active Cache Program tCBSY (us)
    #[arg(long)]
    fc_tcbsy_us: Option<f64>,

    /// Override active TLC tBERS (us)
    #[arg(long)]
    fc_tbers_us: Option<f64>,

    /// Ignore host send_time and feed commands back-to-back from t=0
    #[arg(long)]
    fc_no_send_time: bool,

    /// Disable bypassing a full Die (strict head-of-line blocking)
    #[arg(long)]
    fc_no_bypass: bool,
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

    if cli.enable_partial_read {
        cfg.ftl.enable_partial_read = true;
    }
    if cli.enable_cache_program {
        cfg.ftl.enable_cache_program = true;
    }

    let mut fc_overridden = false;
    if cli.fc_enable {
        cfg.nfi.flow_control.enabled = true;
        fc_overridden = true;
    }
    if cli.fc_active_block {
        cfg.nfi.flow_control.array_timing_blocks_issue = true;
        fc_overridden = true;
    }
    if let Some(cap) = cli.fc_global_cap {
        cfg.nfi.flow_control.max_global_cmds = cap;
        fc_overridden = true;
    }
    if let Some(depth) = cli.fc_die_ch_depth {
        cfg.nfi.flow_control.max_die_channel_depth = depth;
        fc_overridden = true;
    }
    if let Some(cap) = cli.fc_die_cap {
        cfg.nfi.flow_control.max_die_cmds = cap;
        fc_overridden = true;
    }
    if let Some(corner) = cli.fc_corner {
        cfg.nfi.flow_control.timing_corner = corner.into();
        fc_overridden = true;
    }
    if let Some(tr) = cli.fc_tr_us {
        match cfg.nfi.flow_control.timing_corner {
            TimingCorner::Typical => cfg.nfi.flow_control.t_r_typ_us = tr,
            TimingCorner::Max => cfg.nfi.flow_control.t_r_max_us = tr,
        }
        fc_overridden = true;
    }
    if let Some(trp) = cli.fc_tr_partial_us {
        match cfg.nfi.flow_control.timing_corner {
            TimingCorner::Typical => cfg.nfi.flow_control.t_r_partial_typ_us = trp,
            TimingCorner::Max => cfg.nfi.flow_control.t_r_partial_max_us = trp,
        }
        fc_overridden = true;
    }
    if let Some(tp) = cli.fc_tprog_us {
        match cfg.nfi.flow_control.timing_corner {
            TimingCorner::Typical => cfg.nfi.flow_control.t_prog_typ_us = tp,
            TimingCorner::Max => cfg.nfi.flow_control.t_prog_max_us = tp,
        }
        fc_overridden = true;
    }
    if let Some(tc) = cli.fc_tcbsy_us {
        match cfg.nfi.flow_control.timing_corner {
            TimingCorner::Typical => cfg.nfi.flow_control.t_cbsy_typ_us = tc,
            TimingCorner::Max => cfg.nfi.flow_control.t_cbsy_max_us = tc,
        }
        fc_overridden = true;
    }
    if let Some(tb) = cli.fc_tbers_us {
        match cfg.nfi.flow_control.timing_corner {
            TimingCorner::Typical => cfg.nfi.flow_control.t_bers_typ_us = tb,
            TimingCorner::Max => cfg.nfi.flow_control.t_bers_max_us = tb,
        }
        fc_overridden = true;
    }
    if cli.fc_no_send_time {
        cfg.nfi.flow_control.use_send_time = false;
        fc_overridden = true;
    }
    if cli.fc_no_bypass {
        cfg.nfi.flow_control.bypass_blocked_die = false;
        fc_overridden = true;
    }
    if fc_overridden {
        cfg.nfi
            .flow_control
            .validate()
            .context("invalid flow control configuration")?;
    }
    if cfg.nfi.flow_control.enabled {
        let mp_prog_rows = (cfg.nand.planes_per_die as usize) * 3;
        if cfg.nfi.flow_control.max_die_channel_depth < mp_prog_rows {
            eprintln!(
                "[WARN] max_die_channel_depth ({}) < single MP_PROG group size ({mp_prog_rows} rows); empty-queue guard prevents deadlock, but one MP write will fill the entire channel.",
                cfg.nfi.flow_control.max_die_channel_depth
            );
        }
        if cfg.nfi.flow_control.max_die_cmds > 0 && cfg.nfi.flow_control.max_die_cmds < mp_prog_rows
        {
            eprintln!(
                "[WARN] max_die_cmds ({}) < single MP_PROG group size ({mp_prog_rows} rows); empty-Die guard prevents deadlock, but one MP write will fill the entire Die quota.",
                cfg.nfi.flow_control.max_die_cmds
            );
        }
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
