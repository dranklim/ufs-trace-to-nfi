use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::config::SimConfig;
use crate::error::{CoreError, Result};
use crate::export::NfiExporter;
use crate::nfi::cmd_gen::{CmdSource, NfiCommand, NfiOpCategory, NfiOpType};

const MAX_PENDING_LOOKAHEAD: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingCorner {
    #[default]
    #[serde(alias = "typ", alias = "TYP", alias = "TYPICAL")]
    Typical,
    #[serde(alias = "MAX", alias = "worst", alias = "worst_case")]
    Max,
}

impl TimingCorner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Typical => "typical",
            Self::Max => "max",
        }
    }
}

/// Configurable NFI active flow-control & simplified busy/idle window parameters.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FlowControlConfig {
    /// Enable flow-control & busy/idle window scheduling (default false for pure logical mode).
    #[serde(default)]
    pub enabled: bool,
    /// When false (default, passive observe mode), tR/tR_partial/tPROG/tCBSY/tBERS do NOT block
    /// or reorder NFI command issuance; instead they project a sequence timeline and infer
    /// recommended flow-control limits. Set true for active backpressure simulation.
    #[serde(default)]
    pub array_timing_blocks_issue: bool,
    /// Global in-flight NFI command limit across all Dies (NFI-side resource; default 256, max typical 512).
    #[serde(default = "default_max_global_cmds")]
    pub max_global_cmds: usize,
    /// Per-Die FTL->NFI command channel queue depth limit (FTL-side resource; default 64).
    /// Total Die channels = channels * ces_per_channel * dies_per_ce.
    #[serde(default = "default_max_die_channel_depth")]
    pub max_die_channel_depth: usize,
    /// Optional per-Die in-flight NFI command limit (default 18; set 0 to disable extra per-Die NFI cap).
    #[serde(default = "default_max_die_cmds")]
    pub max_die_cmds: usize,
    /// Bypass a full Die to issue commands targeting other ready Dies (preserves per-Die FIFO).
    #[serde(default = "default_true")]
    pub bypass_blocked_die: bool,
    /// Active timing corner selecting typical or max values for tR / tPROG / tBERS.
    #[serde(default)]
    pub timing_corner: TimingCorner,
    /// TLC read array busy time tR (typical, us). YMTC default: 22 us.
    #[serde(default = "default_tr_typ_us")]
    pub t_r_typ_us: f64,
    /// TLC read array busy time tR (max, us). YMTC default: 23 us.
    #[serde(default = "default_tr_max_us")]
    pub t_r_max_us: f64,
    /// Partial Read (4KB / 8KB) array busy time tR_partial (typical, us). Placeholder default: 15 us.
    #[serde(default = "default_tr_partial_typ_us")]
    pub t_r_partial_typ_us: f64,
    /// Partial Read (4KB / 8KB) array busy time tR_partial (max, us). Placeholder default: 16 us.
    #[serde(default = "default_tr_partial_max_us")]
    pub t_r_partial_max_us: f64,
    /// TLC program array busy time tPROG (typical, us). YMTC default: 335 us.
    #[serde(default = "default_tprog_typ_us")]
    pub t_prog_typ_us: f64,
    /// TLC program array busy time tPROG (max, us). YMTC default: 700 us.
    #[serde(default = "default_tprog_max_us")]
    pub t_prog_max_us: f64,
    /// Cache Program (8015) busy time tCBSY (typical, us). Placeholder default: 15 us.
    #[serde(default = "default_tcbsy_typ_us")]
    pub t_cbsy_typ_us: f64,
    /// Cache Program (8015) busy time tCBSY (max, us). Placeholder default: 30 us.
    #[serde(default = "default_tcbsy_max_us")]
    pub t_cbsy_max_us: f64,
    /// TLC erase array busy time tBERS (typical, us). YMTC default: 7000 us (7 ms).
    #[serde(default = "default_tbers_typ_us")]
    pub t_bers_typ_us: f64,
    /// TLC erase array busy time tBERS (max, us). YMTC default: 16000 us (16 ms).
    #[serde(default = "default_tbers_max_us")]
    pub t_bers_max_us: f64,
    /// Optional per-Channel bus transfer/issue time for a read command (us, default 0).
    #[serde(default)]
    pub bus_xfer_read_us: f64,
    /// Optional per-Channel bus transfer/issue time for a program group (us, default 0).
    #[serde(default)]
    pub bus_xfer_prog_us: f64,
    /// Optional per-Channel bus transfer/issue time for an erase group (us, default 0).
    #[serde(default)]
    pub bus_xfer_erase_us: f64,
    /// Respect input Trace `send_time` as earliest command arrival timestamp (default true).
    #[serde(default = "default_true")]
    pub use_send_time: bool,
}

fn default_max_global_cmds() -> usize {
    256
}
fn default_max_die_channel_depth() -> usize {
    64
}
fn default_max_die_cmds() -> usize {
    18
}
fn default_true() -> bool {
    true
}
fn default_tr_typ_us() -> f64 {
    22.0
}
fn default_tr_max_us() -> f64 {
    23.0
}
fn default_tr_partial_typ_us() -> f64 {
    15.0
}
fn default_tr_partial_max_us() -> f64 {
    16.0
}
fn default_tprog_typ_us() -> f64 {
    335.0
}
fn default_tprog_max_us() -> f64 {
    700.0
}
fn default_tcbsy_typ_us() -> f64 {
    15.0
}
fn default_tcbsy_max_us() -> f64 {
    30.0
}
fn default_tbers_typ_us() -> f64 {
    7_000.0
}
fn default_tbers_max_us() -> f64 {
    16_000.0
}

impl Default for FlowControlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            array_timing_blocks_issue: false,
            max_global_cmds: default_max_global_cmds(),
            max_die_channel_depth: default_max_die_channel_depth(),
            max_die_cmds: default_max_die_cmds(),
            bypass_blocked_die: true,
            timing_corner: TimingCorner::Typical,
            t_r_typ_us: default_tr_typ_us(),
            t_r_max_us: default_tr_max_us(),
            t_r_partial_typ_us: default_tr_partial_typ_us(),
            t_r_partial_max_us: default_tr_partial_max_us(),
            t_prog_typ_us: default_tprog_typ_us(),
            t_prog_max_us: default_tprog_max_us(),
            t_cbsy_typ_us: default_tcbsy_typ_us(),
            t_cbsy_max_us: default_tcbsy_max_us(),
            t_bers_typ_us: default_tbers_typ_us(),
            t_bers_max_us: default_tbers_max_us(),
            bus_xfer_read_us: 0.0,
            bus_xfer_prog_us: 0.0,
            bus_xfer_erase_us: 0.0,
            use_send_time: true,
        }
    }
}

impl FlowControlConfig {
    #[inline]
    pub fn effective_tr_us(&self) -> f64 {
        match self.timing_corner {
            TimingCorner::Typical => self.t_r_typ_us,
            TimingCorner::Max => self.t_r_max_us,
        }
    }

    #[inline]
    pub fn effective_tr_partial_us(&self) -> f64 {
        match self.timing_corner {
            TimingCorner::Typical => self.t_r_partial_typ_us,
            TimingCorner::Max => self.t_r_partial_max_us,
        }
    }

    #[inline]
    pub fn effective_tprog_us(&self) -> f64 {
        match self.timing_corner {
            TimingCorner::Typical => self.t_prog_typ_us,
            TimingCorner::Max => self.t_prog_max_us,
        }
    }

    #[inline]
    pub fn effective_tcbsy_us(&self) -> f64 {
        match self.timing_corner {
            TimingCorner::Typical => self.t_cbsy_typ_us,
            TimingCorner::Max => self.t_cbsy_max_us,
        }
    }

    #[inline]
    pub fn effective_tbers_us(&self) -> f64 {
        match self.timing_corner {
            TimingCorner::Typical => self.t_bers_typ_us,
            TimingCorner::Max => self.t_bers_max_us,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.max_global_cmds == 0 {
            return Err(CoreError::Config(
                "nfi.flow_control.max_global_cmds must be > 0".into(),
            ));
        }
        if self.max_die_channel_depth == 0 {
            return Err(CoreError::Config(
                "nfi.flow_control.max_die_channel_depth must be > 0".into(),
            ));
        }
        for (name, val) in [
            ("t_r_typ_us", self.t_r_typ_us),
            ("t_r_max_us", self.t_r_max_us),
            ("t_r_partial_typ_us", self.t_r_partial_typ_us),
            ("t_r_partial_max_us", self.t_r_partial_max_us),
            ("t_prog_typ_us", self.t_prog_typ_us),
            ("t_prog_max_us", self.t_prog_max_us),
            ("t_cbsy_typ_us", self.t_cbsy_typ_us),
            ("t_cbsy_max_us", self.t_cbsy_max_us),
            ("t_bers_typ_us", self.t_bers_typ_us),
            ("t_bers_max_us", self.t_bers_max_us),
            ("bus_xfer_read_us", self.bus_xfer_read_us),
            ("bus_xfer_prog_us", self.bus_xfer_prog_us),
            ("bus_xfer_erase_us", self.bus_xfer_erase_us),
        ] {
            if !val.is_finite() || val < 0.0 {
                return Err(CoreError::Config(format!(
                    "nfi.flow_control.{name} must be a finite number >= 0"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct ChannelFcStats {
    pub ch: u16,
    pub issued_cmds: u64,
    pub sum_array_busy_us: f64,
    pub active_span_us: f64,
    pub hidden_busy_us: f64,
    pub bus_busy_us: f64,
    pub avg_parallelism: f64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct DieFcStats {
    pub die_label: String,
    pub issued_cmds: u64,
    pub peak_ch_depth: usize,
    pub ch_stall_count: u64,
    pub ch_wait_us: f64,
    pub peak_inflight: usize,
    pub stall_count: u64,
    pub nfi_wait_us: f64,
    pub wait_us: f64,
    pub active_busy_us: f64,
    pub sum_array_busy_us: f64,
    pub utilization_pct: f64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct SourceFcStats {
    pub issued_cmds: u64,
    pub ch_stall_count: u64,
    pub global_stall_count: u64,
    pub die_stall_count: u64,
    pub wait_us: f64,
    pub sum_array_busy_us: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineSpan {
    pub seq_id: u64,
    pub die_idx: usize,
    pub die_label: String,
    pub ch: u16,
    pub op_type: String,
    pub nand_cmd: String,
    pub cmd_source: String,
    pub slots: usize,
    pub issue_us: f64,
    pub done_us: f64,
    pub bus_xfer_us: f64,
    pub array_busy_us: f64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct InferredFcPolicy {
    pub mode: String,
    pub observed_peak_global_inflight: usize,
    pub observed_peak_die_inflight: usize,
    pub observed_max_concurrent_prog_dies: usize,
    pub observed_max_concurrent_erase_dies: usize,
    pub same_die_read_during_prog: u64,
    pub same_die_read_during_erase: u64,
    pub same_die_write_during_erase: u64,
    pub same_die_prog_during_prog: u64,
    pub recommended_global_cap: usize,
    pub recommended_die_cap: usize,
    pub recommended_die_ch_depth: usize,
    pub hotspot_die: String,
    pub recommendations: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct FlowControlStats {
    pub enabled: bool,
    pub array_timing_blocks_issue: bool,
    pub timing_corner: String,
    pub num_die_channels: usize,
    pub max_die_channel_depth: usize,
    pub peak_total_ch_depth: usize,
    pub ftl_ch_stall_count: u64,
    pub ftl_ch_wait_us: f64,
    pub nfi_wait_us: f64,
    pub max_global_cmds: usize,
    pub max_die_cmds: usize,
    pub bypass_blocked_die: bool,
    pub use_send_time: bool,
    pub t_r_us: f64,
    pub t_r_partial_us: f64,
    pub t_prog_us: f64,
    pub t_cbsy_us: f64,
    pub t_bers_us: f64,
    pub bus_xfer_read_us: f64,
    pub bus_xfer_prog_us: f64,
    pub bus_xfer_erase_us: f64,
    pub wall_duration_us: f64,
    pub active_busy_span_us: f64,
    pub sum_array_busy_us: f64,
    pub sum_bus_busy_us: f64,
    pub sum_total_busy_us: f64,
    pub hidden_busy_us: f64,
    pub effective_parallelism: f64,
    pub peak_global_inflight: usize,
    pub global_stall_count: u64,
    pub die_stall_count: u64,
    pub total_wait_us: f64,
    pub max_wait_us: f64,
    pub bypassed_groups: u64,
    pub host: SourceFcStats,
    pub ftl: SourceFcStats,
    pub per_channel: Vec<ChannelFcStats>,
    pub per_die: Vec<DieFcStats>,
    pub inferred_policy: InferredFcPolicy,
}

#[derive(Debug, Clone, Copy)]
struct CompletionEvent {
    done_us: f64,
    ch: usize,
    die_idx: usize,
    seq_id: u64,
    slots: usize,
    op_cat: NfiOpCategory,
    has_array_busy: bool,
}

impl PartialEq for CompletionEvent {
    fn eq(&self, other: &Self) -> bool {
        self.done_us.total_cmp(&other.done_us) == Ordering::Equal
            && self.ch == other.ch
            && self.die_idx == other.die_idx
            && self.seq_id == other.seq_id
            && self.slots == other.slots
    }
}

impl Eq for CompletionEvent {}

impl PartialOrd for CompletionEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CompletionEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse order for deterministic min-heap: earliest done_us, then (ch, die_idx, seq_id).
        other
            .done_us
            .total_cmp(&self.done_us)
            .then_with(|| other.ch.cmp(&self.ch))
            .then_with(|| other.die_idx.cmp(&self.die_idx))
            .then_with(|| other.seq_id.cmp(&self.seq_id))
    }
}

struct PendingGroup {
    first_seq_id: u64,
    ch: usize,
    die_idx: usize,
    source: CmdSource,
    op_type: NfiOpType,
    nand_cmd: String,
    arrival_us: f64,
    ch_enter_us: f64,
    op_busy_us: f64,
    bus_xfer_us: f64,
    cmds: Vec<NfiCommand>,
    saw_ch_stall: bool,
    saw_global_stall: bool,
    saw_die_stall: bool,
}

#[derive(Default)]
struct IntervalTracker {
    inflight: usize,
    span_start: Option<f64>,
    active_us: f64,
}

impl IntervalTracker {
    #[inline]
    fn on_start(&mut self, now_us: f64, slots: usize) {
        if self.inflight == 0 {
            self.span_start = Some(now_us);
        }
        self.inflight += slots;
    }

    #[inline]
    fn on_done(&mut self, done_us: f64, slots: usize) {
        self.inflight = self.inflight.saturating_sub(slots);
        if self.inflight == 0 {
            if let Some(start) = self.span_start.take() {
                if done_us > start {
                    self.active_us += done_us - start;
                }
            }
        }
    }
}

/// Streaming two-stage FTL <-> NFI active flow-control & busy/idle window scheduler.
///
/// Stage 1 — FTL-side per-Die command channels:
/// - One independent FIFO channel per Die (`channels * ces_per_channel * dies_per_ce`)
/// - Each Die channel has configurable max depth (`max_die_channel_depth`, default 64 rows)
/// - Full Die channel only backpressures that Die; other Die channels remain unblocked
///
/// Stage 2 — NFI-side shared resources & physical NAND buses:
/// - Global in-flight command cap across all Dies (`max_global_cmds`, e.g. 256 / 512)
/// - Optional per-Die in-flight cap (`max_die_cmds`, default 18; 0 disables extra cap)
/// - Parallel per-Channel command/data buses (e.g. CH0 and CH1 fully independent)
/// - Same-Channel multi-Die interleave hiding `tR / tPROG / tBERS` array busy windows
/// - Atomic `mp_group_id` staging: every NFI row occupies 1 slot, while `tPROG`/`tBERS`
///   is attached only once on the terminating `8010`/`60D0` command and releases all
///   rows of that group together upon completion.
pub struct FlowControlExporter<E: NfiExporter> {
    inner: E,
    cfg: FlowControlConfig,
    ces_per_channel: usize,
    dies_per_ce: usize,
    t_r_us: f64,
    t_r_partial_us: f64,
    t_prog_us: f64,
    t_cbsy_us: f64,
    t_bers_us: f64,
    t0_us: Option<f64>,
    cur_arrival_us: f64,
    now_us: f64,
    min_issue_us: Option<f64>,
    max_done_us: f64,
    global_inflight: usize,
    global_interval: IntervalTracker,
    ch_bus_free_us: Vec<f64>,
    ch_intervals: Vec<IntervalTracker>,
    ch_stats: Vec<ChannelFcStats>,
    die_channels: Vec<VecDeque<PendingGroup>>,
    die_ch_depth: Vec<usize>,
    total_ch_depth: usize,
    peak_total_ch_depth: usize,
    ftl_ch_stall_count: u64,
    ftl_ch_wait_us: f64,
    nfi_wait_us: f64,
    die_inflight: Vec<usize>,
    die_active_progs: Vec<usize>,
    die_active_erases: Vec<usize>,
    concurrent_prog_dies: usize,
    max_concurrent_prog_dies: usize,
    concurrent_erase_dies: usize,
    max_concurrent_erase_dies: usize,
    same_die_read_during_prog: u64,
    same_die_read_during_erase: u64,
    same_die_write_during_erase: u64,
    same_die_prog_during_prog: u64,
    capture_timeline_limit: usize,
    timeline_spans: Vec<TimelineSpan>,
    die_intervals: Vec<IntervalTracker>,
    die_stats: Vec<DieFcStats>,
    staging_groups: HashMap<u64, Vec<NfiCommand>>,
    incoming: VecDeque<PendingGroup>,
    candidates_buf: Vec<(u64, usize)>,
    heap: BinaryHeap<CompletionEvent>,
    peak_global_inflight: usize,
    global_stall_count: u64,
    die_stall_count: u64,
    total_wait_us: f64,
    max_wait_us: f64,
    bypassed_groups: u64,
    sum_array_busy_us: f64,
    sum_bus_busy_us: f64,
    host_fc: SourceFcStats,
    ftl_fc: SourceFcStats,
}

impl<E: NfiExporter> FlowControlExporter<E> {
    pub fn new(inner: E, sim_cfg: &SimConfig) -> Self {
        let fc = sim_cfg.nfi.flow_control.clone();
        let channels = sim_cfg.nand.channels as usize;
        let ces_per_channel = sim_cfg.nand.ces_per_channel as usize;
        let dies_per_ce = sim_cfg.nand.dies_per_ce as usize;
        let total_dies = channels * ces_per_channel * dies_per_ce;

        let ch_stats = (0..channels)
            .map(|ch| ChannelFcStats {
                ch: ch as u16,
                ..Default::default()
            })
            .collect();

        let mut die_stats = Vec::with_capacity(total_dies);
        for ch in 0..channels {
            for ce in 0..ces_per_channel {
                for die in 0..dies_per_ce {
                    die_stats.push(DieFcStats {
                        die_label: format!("CH{ch}_CE{ce}_D{die}"),
                        ..Default::default()
                    });
                }
            }
        }

        let t_r_us = fc.effective_tr_us();
        let t_r_partial_us = fc.effective_tr_partial_us();
        let t_prog_us = fc.effective_tprog_us();
        let t_cbsy_us = fc.effective_tcbsy_us();
        let t_bers_us = fc.effective_tbers_us();

        Self {
            inner,
            cfg: fc,
            ces_per_channel,
            dies_per_ce,
            t_r_us,
            t_r_partial_us,
            t_prog_us,
            t_cbsy_us,
            t_bers_us,
            t0_us: None,
            cur_arrival_us: 0.0,
            now_us: 0.0,
            min_issue_us: None,
            max_done_us: 0.0,
            global_inflight: 0,
            global_interval: IntervalTracker::default(),
            ch_bus_free_us: vec![0.0; channels],
            ch_intervals: (0..channels).map(|_| IntervalTracker::default()).collect(),
            ch_stats,
            die_channels: (0..total_dies).map(|_| VecDeque::new()).collect(),
            die_ch_depth: vec![0; total_dies],
            total_ch_depth: 0,
            peak_total_ch_depth: 0,
            ftl_ch_stall_count: 0,
            ftl_ch_wait_us: 0.0,
            nfi_wait_us: 0.0,
            die_inflight: vec![0; total_dies],
            die_active_progs: vec![0; total_dies],
            die_active_erases: vec![0; total_dies],
            concurrent_prog_dies: 0,
            max_concurrent_prog_dies: 0,
            concurrent_erase_dies: 0,
            max_concurrent_erase_dies: 0,
            same_die_read_during_prog: 0,
            same_die_read_during_erase: 0,
            same_die_write_during_erase: 0,
            same_die_prog_during_prog: 0,
            capture_timeline_limit: 0,
            timeline_spans: Vec::new(),
            die_intervals: (0..total_dies).map(|_| IntervalTracker::default()).collect(),
            die_stats,
            staging_groups: HashMap::new(),
            incoming: VecDeque::new(),
            candidates_buf: Vec::with_capacity(total_dies),
            heap: BinaryHeap::new(),
            peak_global_inflight: 0,
            global_stall_count: 0,
            die_stall_count: 0,
            total_wait_us: 0.0,
            max_wait_us: 0.0,
            bypassed_groups: 0,
            sum_array_busy_us: 0.0,
            sum_bus_busy_us: 0.0,
            host_fc: SourceFcStats::default(),
            ftl_fc: SourceFcStats::default(),
        }
    }

    pub fn with_timeline_limit(mut self, limit: usize) -> Self {
        self.capture_timeline_limit = limit;
        self
    }

    pub fn take_timeline(&mut self) -> Vec<TimelineSpan> {
        std::mem::take(&mut self.timeline_spans)
    }

    #[inline]
    fn die_index(&self, ch: u16, ce: u16, die: u16) -> usize {
        ((ch as usize) * self.ces_per_channel + (ce as usize)) * self.dies_per_ce + (die as usize)
    }

    #[inline]
    fn op_timing(&self, op: NfiOpType) -> (f64, f64) {
        match op {
            NfiOpType::AiprRead | NfiOpType::SingleRead | NfiOpType::MpReadLast => {
                (self.t_r_us, self.cfg.bus_xfer_read_us)
            }
            NfiOpType::PartialRead => (self.t_r_partial_us, self.cfg.bus_xfer_read_us),
            NfiOpType::MpProgLast | NfiOpType::SingleProg => {
                (self.t_prog_us, self.cfg.bus_xfer_prog_us)
            }
            NfiOpType::MpProgCache => (self.t_cbsy_us, self.cfg.bus_xfer_prog_us),
            NfiOpType::MpEraseLast | NfiOpType::SingleErase => {
                (self.t_bers_us, self.cfg.bus_xfer_erase_us)
            }
            NfiOpType::ReadDataOut
            | NfiOpType::MpProgMid
            | NfiOpType::MpProgPageEnd
            | NfiOpType::MpReadMid
            | NfiOpType::MpEraseMid => (0.0, 0.0),
        }
    }

    fn retire_until(&mut self, limit_us: f64) {
        while let Some(ev) = self.heap.peek().copied() {
            if ev.done_us <= limit_us {
                self.heap.pop();
                self.apply_completion(ev);
            } else {
                break;
            }
        }
    }

    fn apply_completion(&mut self, ev: CompletionEvent) {
        self.global_inflight = self.global_inflight.saturating_sub(ev.slots);
        self.global_interval.on_done(ev.done_us, ev.slots);
        self.ch_intervals[ev.ch].on_done(ev.done_us, ev.slots);
        self.die_inflight[ev.die_idx] = self.die_inflight[ev.die_idx].saturating_sub(ev.slots);
        self.die_intervals[ev.die_idx].on_done(ev.done_us, ev.slots);
        if ev.has_array_busy {
            match ev.op_cat {
                NfiOpCategory::Program => {
                    if self.die_active_progs[ev.die_idx] > 0 {
                        self.die_active_progs[ev.die_idx] -= 1;
                        if self.die_active_progs[ev.die_idx] == 0 {
                            self.concurrent_prog_dies = self.concurrent_prog_dies.saturating_sub(1);
                        }
                    }
                }
                NfiOpCategory::Erase => {
                    if self.die_active_erases[ev.die_idx] > 0 {
                        self.die_active_erases[ev.die_idx] -= 1;
                        if self.die_active_erases[ev.die_idx] == 0 {
                            self.concurrent_erase_dies =
                                self.concurrent_erase_dies.saturating_sub(1);
                        }
                    }
                }
                NfiOpCategory::Read => {}
            }
        }
    }

    #[inline]
    fn can_admit(&self, group: &PendingGroup) -> (bool, bool, bool) {
        if !self.cfg.array_timing_blocks_issue {
            return (true, false, false);
        }
        let slots = group.cmds.len();
        let global_ok =
            self.global_inflight + slots <= self.cfg.max_global_cmds || self.global_inflight == 0;
        let die_ok = self.cfg.max_die_cmds == 0
            || self.die_inflight[group.die_idx] + slots <= self.cfg.max_die_cmds
            || self.die_inflight[group.die_idx] == 0;
        (global_ok && die_ok, !global_ok, !die_ok)
    }

    /// Stage 1: Move ready commands from `incoming` into their independent per-Die FTL->NFI
    /// command channel (`max_die_channel_depth`). A full Die channel only blocks that Die while
    /// preserving per-Die FIFO; other Die channels continue accepting commands independently.
    fn dispatch_to_die_channels(&mut self) -> bool {
        let mut moved = false;
        let mut blocked_dies: Vec<usize> = Vec::new();
        let mut i = 0;

        while i < self.incoming.len() {
            if self.incoming[i].arrival_us > self.now_us {
                break;
            }
            let die_idx = self.incoming[i].die_idx;
            if blocked_dies.contains(&die_idx) {
                i += 1;
                continue;
            }
            let slots = self.incoming[i].cmds.len();
            let depth = self.die_ch_depth[die_idx];
            let ch_ok = !self.cfg.array_timing_blocks_issue
                || depth + slots <= self.cfg.max_die_channel_depth
                || depth == 0;
            if ch_ok {
                if let Some(mut group) = self.incoming.remove(i) {
                    let enter_us = self.now_us.max(group.arrival_us);
                    let ftl_wait = (enter_us - group.arrival_us).max(0.0);
                    group.ch_enter_us = enter_us;
                    self.ftl_ch_wait_us += ftl_wait;
                    self.die_stats[die_idx].ch_wait_us += ftl_wait;

                    let new_depth = depth + slots;
                    self.die_ch_depth[die_idx] = new_depth;
                    self.die_stats[die_idx].peak_ch_depth =
                        self.die_stats[die_idx].peak_ch_depth.max(new_depth);
                    self.total_ch_depth += slots;
                    self.peak_total_ch_depth =
                        self.peak_total_ch_depth.max(self.total_ch_depth);
                    self.die_channels[die_idx].push_back(group);
                    moved = true;
                    continue;
                }
            } else {
                if !self.incoming[i].saw_ch_stall {
                    let src = self.incoming[i].source;
                    self.incoming[i].saw_ch_stall = true;
                    self.ftl_ch_stall_count += 1;
                    self.die_stats[die_idx].ch_stall_count += 1;
                    match src {
                        CmdSource::Host => self.host_fc.ch_stall_count += 1,
                        CmdSource::Ftl => self.ftl_fc.ch_stall_count += 1,
                    }
                }
                blocked_dies.push(die_idx);
                i += 1;
            }
        }
        moved
    }

    /// Stage 2: Select the oldest admissible Die-channel head to issue to NFI.
    /// Requires physical CH bus to be free (`ch_bus_free_us[ch] <= now_us`).
    /// When `bypass_blocked_die` is true, a Die blocked by NFI per-Die cap or busy CH bus
    /// does not stall other ready Die channels. NFI global cap stops further bypass.
    fn find_schedulable_die(&mut self) -> Option<usize> {
        self.candidates_buf.clear();
        for (d, q) in self.die_channels.iter().enumerate() {
            if let Some(g) = q.front() {
                self.candidates_buf.push((g.first_seq_id, d));
            }
        }
        if self.candidates_buf.is_empty() {
            return None;
        }
        self.candidates_buf.sort_unstable_by_key(|&(seq, _)| seq);

        let max_scan = if self.cfg.bypass_blocked_die {
            self.candidates_buf.len()
        } else {
            1
        };

        for idx in 0..max_scan {
            let die_idx = self.candidates_buf[idx].1;
            let ch = self.die_channels[die_idx][0].ch;
            if self.ch_bus_free_us[ch] > self.now_us {
                // Physical CH bus is currently busy; do not charge global/Die slot stalls.
                // In strict mode (max_scan == 1), this naturally waits for the bus.
                continue;
            }
            let group = &self.die_channels[die_idx][0];
            let (ok, g_block, d_block) = self.can_admit(group);
            if ok {
                if idx > 0 {
                    self.bypassed_groups += 1;
                }
                return Some(die_idx);
            }
            if g_block && !self.die_channels[die_idx][0].saw_global_stall {
                let src = self.die_channels[die_idx][0].source;
                self.die_channels[die_idx][0].saw_global_stall = true;
                self.global_stall_count += 1;
                match src {
                    CmdSource::Host => self.host_fc.global_stall_count += 1,
                    CmdSource::Ftl => self.ftl_fc.global_stall_count += 1,
                }
            }
            if d_block && !self.die_channels[die_idx][0].saw_die_stall {
                let src = self.die_channels[die_idx][0].source;
                self.die_channels[die_idx][0].saw_die_stall = true;
                self.die_stall_count += 1;
                self.die_stats[die_idx].stall_count += 1;
                match src {
                    CmdSource::Host => self.host_fc.die_stall_count += 1,
                    CmdSource::Ftl => self.ftl_fc.die_stall_count += 1,
                }
            }
            if g_block {
                // Global NFI cap hit: cannot bypass any further Die channel either.
                break;
            }
        }
        None
    }

    fn next_blocked_bus_free_us(&self) -> Option<f64> {
        let mut earliest: Option<f64> = None;
        for q in &self.die_channels {
            if let Some(g) = q.front() {
                let bus_t = self.ch_bus_free_us[g.ch];
                if bus_t > self.now_us {
                    earliest = Some(earliest.map_or(bus_t, |m| m.min(bus_t)));
                }
            }
        }
        earliest
    }

    fn issue_group(&mut self, group: PendingGroup) -> Result<()> {
        let slots = group.cmds.len();
        let ch = group.ch;
        let die_idx = group.die_idx;

        // Caller guarantees `self.ch_bus_free_us[ch] <= self.now_us` and `group.ch_enter_us <= self.now_us`.
        let bus_start = self.now_us;
        let nfi_wait = (bus_start - group.ch_enter_us).max(0.0);
        let wait_us = (bus_start - group.arrival_us).max(0.0);
        let bus_end = bus_start + group.bus_xfer_us;
        self.ch_bus_free_us[ch] = bus_end;
        let done_us = bus_end + group.op_busy_us;

        self.min_issue_us = Some(self.min_issue_us.map_or(bus_start, |m| m.min(bus_start)));
        self.max_done_us = self.max_done_us.max(done_us);

        self.nfi_wait_us += nfi_wait;
        self.total_wait_us += wait_us;
        self.max_wait_us = self.max_wait_us.max(wait_us);
        self.sum_array_busy_us += group.op_busy_us;
        self.sum_bus_busy_us += group.bus_xfer_us;
        match group.source {
            CmdSource::Host => {
                self.host_fc.wait_us += wait_us;
                self.host_fc.sum_array_busy_us += group.op_busy_us;
            }
            CmdSource::Ftl => {
                self.ftl_fc.wait_us += wait_us;
                self.ftl_fc.sum_array_busy_us += group.op_busy_us;
            }
        }

        self.global_inflight += slots;
        self.peak_global_inflight = self.peak_global_inflight.max(self.global_inflight);
        self.global_interval.on_start(bus_start, slots);

        self.ch_intervals[ch].on_start(bus_start, slots);
        self.ch_stats[ch].issued_cmds += slots as u64;
        self.ch_stats[ch].sum_array_busy_us += group.op_busy_us;
        self.ch_stats[ch].bus_busy_us += group.bus_xfer_us;

        self.die_inflight[die_idx] += slots;
        self.die_stats[die_idx].peak_inflight =
            self.die_stats[die_idx].peak_inflight.max(self.die_inflight[die_idx]);
        self.die_stats[die_idx].issued_cmds += slots as u64;
        self.die_stats[die_idx].nfi_wait_us += nfi_wait;
        self.die_stats[die_idx].wait_us += wait_us;
        self.die_stats[die_idx].sum_array_busy_us += group.op_busy_us;
        self.die_intervals[die_idx].on_start(bus_start, slots);

        let op_cat = group.op_type.category();
        let has_array_busy = group.op_busy_us > 0.0;
        if has_array_busy {
            match op_cat {
                NfiOpCategory::Read => {
                    if self.die_active_progs[die_idx] > 0 {
                        self.same_die_read_during_prog += 1;
                    }
                    if self.die_active_erases[die_idx] > 0 {
                        self.same_die_read_during_erase += 1;
                    }
                }
                NfiOpCategory::Program => {
                    if self.die_active_progs[die_idx] > 0 {
                        self.same_die_prog_during_prog += 1;
                    }
                    if self.die_active_erases[die_idx] > 0 {
                        self.same_die_write_during_erase += 1;
                    }
                    if self.die_active_progs[die_idx] == 0 {
                        self.concurrent_prog_dies += 1;
                        self.max_concurrent_prog_dies =
                            self.max_concurrent_prog_dies.max(self.concurrent_prog_dies);
                    }
                    self.die_active_progs[die_idx] += 1;
                }
                NfiOpCategory::Erase => {
                    if self.die_active_erases[die_idx] == 0 {
                        self.concurrent_erase_dies += 1;
                        self.max_concurrent_erase_dies =
                            self.max_concurrent_erase_dies.max(self.concurrent_erase_dies);
                    }
                    self.die_active_erases[die_idx] += 1;
                }
            }
        }

        if self.timeline_spans.len() < self.capture_timeline_limit {
            self.timeline_spans.push(TimelineSpan {
                seq_id: group.first_seq_id,
                die_idx,
                die_label: self.die_stats[die_idx].die_label.clone(),
                ch: ch as u16,
                op_type: group.op_type.as_str().to_string(),
                nand_cmd: group.nand_cmd.clone(),
                cmd_source: group.source.as_str().to_string(),
                slots,
                issue_us: bus_start,
                done_us,
                bus_xfer_us: group.bus_xfer_us,
                array_busy_us: group.op_busy_us,
            });
        }

        self.heap.push(CompletionEvent {
            done_us,
            ch,
            die_idx,
            seq_id: group.first_seq_id,
            slots,
            op_cat,
            has_array_busy,
        });

        for mut cmd in group.cmds {
            match cmd.cmd_source {
                CmdSource::Host => self.host_fc.issued_cmds += 1,
                CmdSource::Ftl => self.ftl_fc.issued_cmds += 1,
            }
            cmd.issue_us = Some(bus_start);
            cmd.done_us = Some(done_us);
            cmd.fc_wait_us = Some(wait_us);
            self.inner.write_cmd(&cmd)?;
        }
        Ok(())
    }

    fn drain_ready_up_to(&mut self, target_us: Option<f64>) -> Result<()> {
        loop {
            self.retire_until(self.now_us);
            let dispatched = self.dispatch_to_die_channels();
            if let Some(die_idx) = self.find_schedulable_die() {
                if let Some(group) = self.die_channels[die_idx].pop_front() {
                    let slots = group.cmds.len();
                    self.die_ch_depth[die_idx] = self.die_ch_depth[die_idx].saturating_sub(slots);
                    self.total_ch_depth = self.total_ch_depth.saturating_sub(slots);
                    self.issue_group(group)?;
                }
                continue;
            }
            if dispatched {
                continue;
            }

            if self.incoming.is_empty() && self.total_ch_depth == 0 {
                if let Some(t) = target_us {
                    if t > self.now_us {
                        self.now_us = t;
                        self.retire_until(self.now_us);
                    }
                }
                break;
            }

            // Pick the next meaningful event timestamp: earliest completion, busy CH bus release, or future arrival.
            let next_comp = self.heap.peek().map(|ev| ev.done_us);
            let next_bus = self.next_blocked_bus_free_us();
            let next_arr = self
                .incoming
                .front()
                .map(|g| g.arrival_us)
                .filter(|&a| a > self.now_us);

            let mut next_t: Option<f64> = None;
            for cand in [next_comp, next_bus, next_arr].into_iter().flatten() {
                next_t = Some(next_t.map_or(cand, |m| m.min(cand)));
            }
            let Some(next_t) = next_t else {
                break;
            };

            if let Some(limit) = target_us {
                if next_t > limit {
                    if limit > self.now_us {
                        self.now_us = limit;
                        self.retire_until(self.now_us);
                    }
                    break;
                }
            }

            self.now_us = next_t.max(self.now_us);
            self.retire_until(self.now_us);
        }
        Ok(())
    }

    /// Bounded-memory backpressure drain: when `incoming` hits `MAX_PENDING_LOOKAHEAD`
    /// (e.g., `use_send_time = false` or a massive same-timestamp burst), advance `now_us`
    /// past the burst timestamp until at least half the lookahead buffer has drained.
    fn drain_incoming_below(&mut self, target_len: usize) -> Result<()> {
        loop {
            self.retire_until(self.now_us);
            let dispatched = self.dispatch_to_die_channels();
            if let Some(die_idx) = self.find_schedulable_die() {
                if let Some(group) = self.die_channels[die_idx].pop_front() {
                    let slots = group.cmds.len();
                    self.die_ch_depth[die_idx] = self.die_ch_depth[die_idx].saturating_sub(slots);
                    self.total_ch_depth = self.total_ch_depth.saturating_sub(slots);
                    self.issue_group(group)?;
                }
                continue;
            }
            if dispatched {
                continue;
            }
            if self.incoming.len() <= target_len {
                break;
            }

            let next_comp = self.heap.peek().map(|ev| ev.done_us);
            let next_bus = self.next_blocked_bus_free_us();
            let mut next_t: Option<f64> = None;
            for cand in [next_comp, next_bus].into_iter().flatten() {
                next_t = Some(next_t.map_or(cand, |m| m.min(cand)));
            }
            let Some(next_t) = next_t else {
                break;
            };
            self.now_us = next_t.max(self.now_us);
            self.retire_until(self.now_us);
        }
        Ok(())
    }

    fn enqueue_group(&mut self, group: PendingGroup) -> Result<()> {
        let arr = group.arrival_us;
        if arr > self.now_us && (!self.incoming.is_empty() || self.total_ch_depth > 0) {
            self.drain_ready_up_to(Some(arr))?;
        } else if arr > self.now_us {
            self.now_us = arr;
            self.retire_until(self.now_us);
        }
        self.incoming.push_back(group);
        if self.incoming.len() >= MAX_PENDING_LOOKAHEAD {
            // Relax arrival cap so `use_send_time = false` or huge same-timestamp bursts stay bounded in memory.
            self.drain_incoming_below(MAX_PENDING_LOOKAHEAD / 2)?;
        }
        Ok(())
    }

    pub fn finalize_stats(&mut self) -> FlowControlStats {
        let wall_duration_us = match self.min_issue_us {
            Some(start) if self.max_done_us > start => self.max_done_us - start,
            _ => 0.0,
        };
        let active_busy_span_us = self.global_interval.active_us;
        let sum_total_busy_us = self.sum_array_busy_us + self.sum_bus_busy_us;
        let hidden_busy_us = (sum_total_busy_us - active_busy_span_us).max(0.0);
        let effective_parallelism = if active_busy_span_us > 0.0 {
            sum_total_busy_us / active_busy_span_us
        } else {
            0.0
        };

        let mut per_channel = self.ch_stats.clone();
        for (i, ch_s) in per_channel.iter_mut().enumerate() {
            ch_s.active_span_us = self.ch_intervals[i].active_us;
            let ch_total_busy = ch_s.sum_array_busy_us + ch_s.bus_busy_us;
            ch_s.hidden_busy_us = (ch_total_busy - ch_s.active_span_us).max(0.0);
            ch_s.avg_parallelism = if ch_s.active_span_us > 0.0 {
                ch_total_busy / ch_s.active_span_us
            } else {
                0.0
            };
        }

        let mut per_die = self.die_stats.clone();
        for (i, d_s) in per_die.iter_mut().enumerate() {
            d_s.active_busy_us = self.die_intervals[i].active_us;
            d_s.utilization_pct = if active_busy_span_us > 0.0 {
                (d_s.active_busy_us / active_busy_span_us) * 100.0
            } else {
                0.0
            };
        }

        let ceil_pow2_min = |v: usize, min_v: usize| -> usize {
            let x = v.max(min_v);
            x.next_power_of_two()
        };
        let observed_peak_die_inflight = per_die.iter().map(|d| d.peak_inflight).max().unwrap_or(0);
        let observed_peak_ch_depth = per_die.iter().map(|d| d.peak_ch_depth).max().unwrap_or(0);
        let hotspot_die = per_die
            .iter()
            .max_by(|a, b| {
                a.peak_inflight
                    .cmp(&b.peak_inflight)
                    .then_with(|| a.active_busy_us.total_cmp(&b.active_busy_us))
            })
            .map(|d| d.die_label.clone())
            .unwrap_or_default();

        let recommended_global_cap = ceil_pow2_min(self.peak_global_inflight, 64);
        let recommended_die_cap = {
            let base = observed_peak_die_inflight.max(18);
            // Round up to nearest multiple of 18 (one 6-Plane TLC MP write group) for clean hardware sizing
            base.div_ceil(18) * 18
        };
        let recommended_die_ch_depth = ceil_pow2_min(observed_peak_ch_depth.max(observed_peak_die_inflight), 32);

        let mode_str = if self.cfg.array_timing_blocks_issue {
            "active_backpressure"
        } else {
            "passive_observe"
        };

        let mut recommendations = Vec::new();
        recommendations.push(format!(
            "全局在飞峰值 {} 条 → 建议 NFI 全局命令池上限设为 {}（按 2 的幂次留余量）。",
            self.peak_global_inflight, recommended_global_cap
        ));
        recommendations.push(format!(
            "单 Die 最大重叠 {} 条（热点 {}）→ 建议单 Die 在飞上限设为 {}，FTL→NFI 单 Die 通道深度建议 {}。",
            observed_peak_die_inflight,
            if hotspot_die.is_empty() { "-" } else { &hotspot_die },
            recommended_die_cap,
            recommended_die_ch_depth
        ));
        if self.same_die_read_during_erase > 0 || self.same_die_write_during_erase > 0 {
            recommendations.push(format!(
                "检测到同 Die 擦除窗口（tBERS）内重叠 {} 次读、{} 次写 → 真实控制器建议启用 Erase Suspend 或按 Die 阻塞擦写冲突。",
                self.same_die_read_during_erase, self.same_die_write_during_erase
            ));
        }
        if self.same_die_read_during_prog > 0 {
            recommendations.push(format!(
                "检测到同 Die 编程窗口（tPROG/tCBSY）内重叠 {} 次读 → 建议结合读优先/Program Suspend 或 AIPR 错峰降低读尾延迟。",
                self.same_die_read_during_prog
            ));
        }
        if self.same_die_prog_during_prog > 0 {
            recommendations.push(format!(
                "检测到同 Die 并发叠写 {} 次 → 若未启用 Cache Program (8015)，建议在 NFI 侧限制单 Die 写并发。",
                self.same_die_prog_during_prog
            ));
        }
        if self.max_concurrent_prog_dies > 1 || self.max_concurrent_erase_dies > 1 {
            recommendations.push(format!(
                "最多 {} 个 Die 同时编程、{} 个 Die 同时擦除 → 多 Die 并行度良好，需关注电源峰值电流与 CH 总线带宽。",
                self.max_concurrent_prog_dies, self.max_concurrent_erase_dies
            ));
        }

        let inferred_policy = InferredFcPolicy {
            mode: mode_str.to_string(),
            observed_peak_global_inflight: self.peak_global_inflight,
            observed_peak_die_inflight,
            observed_max_concurrent_prog_dies: self.max_concurrent_prog_dies,
            observed_max_concurrent_erase_dies: self.max_concurrent_erase_dies,
            same_die_read_during_prog: self.same_die_read_during_prog,
            same_die_read_during_erase: self.same_die_read_during_erase,
            same_die_write_during_erase: self.same_die_write_during_erase,
            same_die_prog_during_prog: self.same_die_prog_during_prog,
            recommended_global_cap,
            recommended_die_cap,
            recommended_die_ch_depth,
            hotspot_die,
            recommendations,
        };

        FlowControlStats {
            enabled: true,
            array_timing_blocks_issue: self.cfg.array_timing_blocks_issue,
            timing_corner: self.cfg.timing_corner.as_str().to_string(),
            num_die_channels: self.die_channels.len(),
            max_die_channel_depth: self.cfg.max_die_channel_depth,
            peak_total_ch_depth: self.peak_total_ch_depth,
            ftl_ch_stall_count: self.ftl_ch_stall_count,
            ftl_ch_wait_us: self.ftl_ch_wait_us,
            nfi_wait_us: self.nfi_wait_us,
            max_global_cmds: self.cfg.max_global_cmds,
            max_die_cmds: self.cfg.max_die_cmds,
            bypass_blocked_die: self.cfg.bypass_blocked_die,
            use_send_time: self.cfg.use_send_time,
            t_r_us: self.t_r_us,
            t_r_partial_us: self.t_r_partial_us,
            t_prog_us: self.t_prog_us,
            t_cbsy_us: self.t_cbsy_us,
            t_bers_us: self.t_bers_us,
            bus_xfer_read_us: self.cfg.bus_xfer_read_us,
            bus_xfer_prog_us: self.cfg.bus_xfer_prog_us,
            bus_xfer_erase_us: self.cfg.bus_xfer_erase_us,
            wall_duration_us,
            active_busy_span_us,
            sum_array_busy_us: self.sum_array_busy_us,
            sum_bus_busy_us: self.sum_bus_busy_us,
            sum_total_busy_us,
            hidden_busy_us,
            effective_parallelism,
            peak_global_inflight: self.peak_global_inflight,
            global_stall_count: self.global_stall_count,
            die_stall_count: self.die_stall_count,
            total_wait_us: self.total_wait_us,
            max_wait_us: self.max_wait_us,
            bypassed_groups: self.bypassed_groups,
            host: self.host_fc.clone(),
            ftl: self.ftl_fc.clone(),
            per_channel,
            per_die,
            inferred_policy,
        }
    }

    pub fn into_inner(self) -> E {
        self.inner
    }
}

impl<E: NfiExporter> NfiExporter for FlowControlExporter<E> {
    #[inline]
    fn set_arrival_time_us(&mut self, us: f64) {
        if !self.cfg.use_send_time || !us.is_finite() {
            return;
        }
        let t0 = *self.t0_us.get_or_insert(us);
        let rel = (us - t0).max(0.0);
        if rel > self.cur_arrival_us {
            self.cur_arrival_us = rel;
        }
    }

    #[inline]
    fn flush_barrier(&mut self) -> Result<()> {
        self.inner.flush_barrier()
    }

    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()> {
        let is_intermediate = matches!(
            cmd.op_type,
            NfiOpType::MpProgMid
                | NfiOpType::MpProgPageEnd
                | NfiOpType::MpReadMid
                | NfiOpType::MpEraseMid
        );

        if is_intermediate {
            self.staging_groups
                .entry(cmd.mp_group_id)
                .or_default()
                .push(cmd.clone());
            return Ok(());
        }

        let (op_busy_us, bus_xfer_us) = self.op_timing(cmd.op_type);
        let mut cmds = if cmd.op_type == NfiOpType::ReadDataOut {
            vec![cmd.clone()]
        } else {
            let mut staged = self
                .staging_groups
                .remove(&cmd.mp_group_id)
                .unwrap_or_default();
            staged.push(cmd.clone());
            staged
        };

        // Ensure deterministic sequence inside the group
        if cmds.len() > 1 {
            cmds.sort_by_key(|c| c.seq_id);
        }

        let ch = cmd.ch as usize;
        let die_idx = self.die_index(cmd.ch, cmd.ce, cmd.die);
        let source = if cmds.iter().any(|c| c.cmd_source == CmdSource::Host) {
            CmdSource::Host
        } else {
            CmdSource::Ftl
        };
        let first_seq_id = cmds.first().map(|c| c.seq_id).unwrap_or(0);
        let group = PendingGroup {
            first_seq_id,
            ch,
            die_idx,
            source,
            op_type: cmd.op_type,
            nand_cmd: cmd.nand_cmd.clone(),
            arrival_us: self.cur_arrival_us,
            ch_enter_us: self.cur_arrival_us,
            op_busy_us,
            bus_xfer_us,
            cmds,
            saw_ch_stall: false,
            saw_global_stall: false,
            saw_die_stall: false,
        };
        self.enqueue_group(group)
    }

    fn finish(&mut self) -> Result<()> {
        // Flush any unexpectedly orphaned staged commands so nothing is lost.
        if !self.staging_groups.is_empty() {
            let mut orphans: Vec<(u64, Vec<NfiCommand>)> = self.staging_groups.drain().collect();
            orphans.sort_by_key(|(gid, _)| *gid);
            for (_, cmds) in orphans {
                if let Some(first) = cmds.first() {
                    let first_seq_id = first.seq_id;
                    let ch = first.ch as usize;
                    let die_idx = self.die_index(first.ch, first.ce, first.die);
                    let source = if cmds.iter().any(|c| c.cmd_source == CmdSource::Host) {
                        CmdSource::Host
                    } else {
                        CmdSource::Ftl
                    };
                    self.incoming.push_back(PendingGroup {
                        first_seq_id,
                        ch,
                        die_idx,
                        source,
                        op_type: first.op_type,
                        nand_cmd: first.nand_cmd.clone(),
                        arrival_us: self.cur_arrival_us,
                        ch_enter_us: self.cur_arrival_us,
                        op_busy_us: 0.0,
                        bus_xfer_us: 0.0,
                        cmds,
                        saw_ch_stall: false,
                        saw_global_stall: false,
                        saw_die_stall: false,
                    });
                }
            }
        }

        self.drain_ready_up_to(None)?;
        // Retire all remaining in-flight array busy windows to finalize exact active spans.
        while let Some(ev) = self.heap.pop() {
            if ev.done_us > self.now_us {
                self.now_us = ev.done_us;
            }
            self.apply_completion(ev);
        }
        self.inner.finish()
    }
}
