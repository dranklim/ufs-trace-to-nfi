use serde::{Deserialize, Serialize};

use crate::config::SimConfig;
use crate::error::{CoreError, Result};
use crate::stats::SimStats;

/// Unit of the `send_time` column in the input Host trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeUnit {
    #[default]
    #[serde(alias = "s", alias = "sec", alias = "second", alias = "seconds")]
    Seconds,
    #[serde(alias = "ms", alias = "msec", alias = "millisecond", alias = "milliseconds")]
    Milliseconds,
    #[serde(alias = "us", alias = "usec", alias = "microsecond", alias = "microseconds")]
    Microseconds,
    #[serde(alias = "ns", alias = "nsec", alias = "nanosecond", alias = "nanoseconds")]
    Nanoseconds,
}

impl TimeUnit {
    #[inline]
    pub fn to_ms(self, raw: f64) -> f64 {
        match self {
            Self::Seconds => raw * 1_000.0,
            Self::Milliseconds => raw,
            Self::Microseconds => raw / 1_000.0,
            Self::Nanoseconds => raw / 1_000_000.0,
        }
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Self::Seconds => "s",
            Self::Milliseconds => "ms",
            Self::Microseconds => "us",
            Self::Nanoseconds => "ns",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitMode {
    #[default]
    None,
    IdleGap,
    ManualRanges,
}

/// Half-closed / inclusive `[start, end]` time interval specified in the trace's native `time_unit`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct TimeRange {
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SegmentationConfig {
    #[serde(default)]
    pub mode: SplitMode,
    #[serde(default)]
    pub time_unit: TimeUnit,
    /// Idle gap threshold in milliseconds for `SplitMode::IdleGap`.
    #[serde(default = "default_idle_gap_ms")]
    pub idle_gap_ms: f64,
    /// Explicit time intervals (in `time_unit`) for `SplitMode::ManualRanges`.
    #[serde(default)]
    pub manual_ranges: Vec<TimeRange>,
    /// Also write individual per-segment stimulus CSV files (`<stem>_seg_000.csv`, ...).
    #[serde(default)]
    pub split_csv_files: bool,
}

fn default_idle_gap_ms() -> f64 {
    100.0
}

impl Default for SegmentationConfig {
    fn default() -> Self {
        Self {
            mode: SplitMode::None,
            time_unit: TimeUnit::Seconds,
            idle_gap_ms: default_idle_gap_ms(),
            manual_ranges: Vec::new(),
            split_csv_files: false,
        }
    }
}

impl SegmentationConfig {
    pub fn validate(&self) -> Result<()> {
        match self.mode {
            SplitMode::None => Ok(()),
            SplitMode::IdleGap => {
                if !self.idle_gap_ms.is_finite() || self.idle_gap_ms <= 0.0 {
                    return Err(CoreError::Config(
                        "trace.segmentation.idle_gap_ms must be a finite number > 0".into(),
                    ));
                }
                Ok(())
            }
            SplitMode::ManualRanges => {
                if self.manual_ranges.is_empty() {
                    return Err(CoreError::Config(
                        "trace.segmentation.manual_ranges must contain at least one interval in manual_ranges mode".into(),
                    ));
                }
                for (i, r) in self.manual_ranges.iter().enumerate() {
                    if !r.start.is_finite() || !r.end.is_finite() || r.end < r.start {
                        return Err(CoreError::Config(format!(
                            "trace.segmentation.manual_ranges[{i}]: invalid range [{}, {}]",
                            r.start, r.end
                        )));
                    }
                }
                Ok(())
            }
        }
    }
}

/// Parse user-supplied interval text such as `"362.3~362.5, 363.7~364.0"` or multi-line ranges.
/// Supports `~`, `～`, `-` (when separating two numbers), or whitespace/comma/semicolon list delimiters.
pub fn parse_manual_ranges_str(input: &str) -> Result<Vec<TimeRange>> {
    let mut ranges = Vec::new();
    for raw_item in input.split([',', ';', '\n', '\r']) {
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        let normalized = item.replace('～', "~");
        let parts: Vec<&str> = if normalized.contains('~') {
            normalized.split('~').map(str::trim).collect()
        } else {
            normalized.split('-').map(str::trim).collect()
        };
        if parts.len() != 2 {
            return Err(CoreError::Config(format!(
                "invalid time range '{item}' (expected format like '362.3~362.5')"
            )));
        }
        let start = parts[0].parse::<f64>().map_err(|_| {
            CoreError::Config(format!("invalid start timestamp '{}' in '{item}'", parts[0]))
        })?;
        let end = parts[1].parse::<f64>().map_err(|_| {
            CoreError::Config(format!("invalid end timestamp '{}' in '{item}'", parts[1]))
        })?;
        if !start.is_finite() || !end.is_finite() || end < start {
            return Err(CoreError::Config(format!(
                "time range end must be >= start in '{item}'"
            )));
        }
        ranges.push(TimeRange { start, end });
    }
    Ok(ranges)
}

#[derive(Debug, Clone, Serialize)]
pub struct SegmentSummary {
    pub segment_id: usize,
    pub label: String,
    pub time_unit: String,
    pub start_time_raw: Option<f64>,
    pub end_time_raw: Option<f64>,
    pub duration_ms: f64,
    pub read_iops: f64,
    pub write_iops: f64,
    pub read_mb_s: f64,
    pub write_mb_s: f64,
    pub stats: SimStats,
}

struct SegmentBucket {
    segment_id: usize,
    label: String,
    start_raw: Option<f64>,
    end_raw: Option<f64>,
    start_ms: Option<f64>,
    end_ms: Option<f64>,
    stats: SimStats,
}

impl SegmentBucket {
    fn new(segment_id: usize, label: String, cfg: &SimConfig) -> Self {
        Self {
            segment_id,
            label,
            start_raw: None,
            end_raw: None,
            start_ms: None,
            end_ms: None,
            stats: SimStats::new(cfg),
        }
    }

    fn touch_time(&mut self, raw: f64, ms: f64) {
        self.start_raw = Some(self.start_raw.map_or(raw, |s| s.min(raw)));
        self.end_raw = Some(self.end_raw.map_or(raw, |e| e.max(raw)));
        self.start_ms = Some(self.start_ms.map_or(ms, |s| s.min(ms)));
        self.end_ms = Some(self.end_ms.map_or(ms, |e| e.max(ms)));
    }
}

/// Manages time-based segmentation while keeping global FTL state continuous.
pub struct SegmentTracker {
    cfg: SimConfig,
    mode: SplitMode,
    time_unit: TimeUnit,
    idle_gap_ms: f64,
    manual_ranges_ms: Vec<(f64, f64)>,
    last_data_time_ms: Option<f64>,
    current_idle_seg: Option<usize>,
    buckets: Vec<SegmentBucket>,
    mapping_unit_kb: f64,
}

impl SegmentTracker {
    pub fn new(cfg: &SimConfig) -> Self {
        let sc = &cfg.trace.segmentation;
        let manual_ranges_ms: Vec<(f64, f64)> = sc
            .manual_ranges
            .iter()
            .map(|r| (sc.time_unit.to_ms(r.start), sc.time_unit.to_ms(r.end)))
            .collect();

        let mut buckets = Vec::new();
        if sc.mode == SplitMode::ManualRanges {
            for (idx, r) in sc.manual_ranges.iter().enumerate() {
                let label = format!(
                    "Seg {} ({:.3}~{:.3} {})",
                    idx,
                    r.start,
                    r.end,
                    sc.time_unit.suffix()
                );
                let mut b = SegmentBucket::new(idx, label, cfg);
                b.start_raw = Some(r.start);
                b.end_raw = Some(r.end);
                b.start_ms = Some(manual_ranges_ms[idx].0);
                b.end_ms = Some(manual_ranges_ms[idx].1);
                buckets.push(b);
            }
        }

        Self {
            cfg: cfg.clone(),
            mode: sc.mode,
            time_unit: sc.time_unit,
            idle_gap_ms: sc.idle_gap_ms,
            manual_ranges_ms,
            last_data_time_ms: None,
            current_idle_seg: None,
            buckets,
            mapping_unit_kb: cfg.nand.mapping_unit_kb as f64,
        }
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.mode != SplitMode::None
    }

    /// Assign a data-plane command's `segment_id` based on its raw `send_time`.
    /// Returns `None` when segmentation is disabled or when `manual_ranges` excludes this timestamp.
    pub fn assign_data_cmd(&mut self, send_time_raw: Option<f64>) -> Option<usize> {
        match self.mode {
            SplitMode::None => None,
            SplitMode::IdleGap => {
                let raw = send_time_raw?;
                let ms = self.time_unit.to_ms(raw);
                let need_new = match self.last_data_time_ms {
                    None => true,
                    Some(prev) => (ms - prev) > self.idle_gap_ms,
                };
                self.last_data_time_ms = Some(ms);

                let seg_id = if need_new {
                    let id = self.buckets.len();
                    self.buckets
                        .push(SegmentBucket::new(id, format!("Seg {id}"), &self.cfg));
                    self.current_idle_seg = Some(id);
                    id
                } else {
                    self.current_idle_seg.unwrap_or(0)
                };

                self.buckets[seg_id].touch_time(raw, ms);
                Some(seg_id)
            }
            SplitMode::ManualRanges => {
                let raw = send_time_raw?;
                let ms = self.time_unit.to_ms(raw);
                self.manual_ranges_ms
                    .iter()
                    .position(|&(s, e)| ms >= s && ms <= e)
            }
        }
    }

    #[inline]
    pub fn stats_mut(&mut self, seg_id: Option<usize>) -> Option<&mut SimStats> {
        let id = seg_id?;
        self.buckets.get_mut(id).map(|b| &mut b.stats)
    }

    /// Finalize all segment buckets and compute per-segment duration, IOPS, and bandwidth (MB/s).
    pub fn finalize(mut self) -> Vec<SegmentSummary> {
        let unit_suffix = self.time_unit.suffix().to_string();
        let unit_mb = self.mapping_unit_kb / 1024.0;
        let is_idle_mode = self.mode == SplitMode::IdleGap;

        self.buckets
            .drain(..)
            .map(|mut b| {
                b.stats.finalize();
                let duration_ms = match (b.start_ms, b.end_ms) {
                    (Some(s), Some(e)) if e > s => e - s,
                    _ => 0.0,
                };
                let (read_iops, write_iops, read_mb_s, write_mb_s) = if duration_ms > 0.0 {
                    let secs = duration_ms / 1000.0;
                    (
                        b.stats.host.read_cmds as f64 / secs,
                        b.stats.host.write_cmds as f64 / secs,
                        (b.stats.host.read_4k_units as f64 * unit_mb) / secs,
                        (b.stats.host.write_4k_units as f64 * unit_mb) / secs,
                    )
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };

                let label = if is_idle_mode {
                    match (b.start_raw, b.end_raw) {
                        (Some(s), Some(e)) => format!("Seg {} ({:.3}~{:.3} {})", b.segment_id, s, e, unit_suffix),
                        _ => b.label,
                    }
                } else {
                    b.label
                };

                SegmentSummary {
                    segment_id: b.segment_id,
                    label,
                    time_unit: unit_suffix.clone(),
                    start_time_raw: b.start_raw,
                    end_time_raw: b.end_raw,
                    duration_ms,
                    read_iops,
                    write_iops,
                    read_mb_s,
                    write_mb_s,
                    stats: b.stats,
                }
            })
            .collect()
    }
}
