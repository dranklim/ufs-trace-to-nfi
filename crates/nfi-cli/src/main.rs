use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use nfi_core::config::SimConfig;
use nfi_core::{run_file_stats_only, run_file_to_csv};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    /// Standard streaming NFI stimulus CSV
    Csv,
    /// Skip writing stimulus output file; compute full statistics only
    StatsOnly,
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
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let start = Instant::now();

    let cfg = SimConfig::from_file(&cli.profile)
        .with_context(|| format!("failed to load profile: {}", cli.profile.display()))?;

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
