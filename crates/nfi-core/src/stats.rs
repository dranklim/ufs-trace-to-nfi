use std::collections::BTreeMap;

use serde::Serialize;

use crate::config::SimConfig;
use crate::flow_control::FlowControlStats;
use crate::nfi::cmd_gen::{CmdSource, NfiCommand, NfiOpCategory, NfiOpType};
use crate::segment::SegmentSummary;

#[derive(Debug, Default, Clone, Serialize)]
pub struct HostReadPatternStats {
    /// Very first host read (no prior read to compare locality against)
    pub first_touch_cmds: u64,
    pub repeat_cmds: u64,
    pub sequential_cmds: u64,
    pub random_cmds: u64,
    pub first_touch_4k_units: u64,
    pub repeat_4k_units: u64,
    pub sequential_4k_units: u64,
    pub random_4k_units: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct NfiReadPatternStats {
    /// First read observed on a given (ch, ce, die, plane) — separated from genuine random jumps
    pub first_touch_cmds: u64,
    /// Same (ch, ce, die, plane) consecutively reading the exact same (block, gppa_page)
    pub repeat_same_page_cmds: u64,
    /// Globally adjacent two NFI read commands hitting the exact same (ch, ce, die, plane, block, gppa_page)
    pub global_consecutive_same_page_cmds: u64,
    /// Same (ch, ce, die, plane) consecutively reading (block, prev_page + 1)
    pub sequential_next_page_cmds: u64,
    /// Same (ch, ce, die, plane) jumping to another page/block after a prior read on that plane
    pub random_cmds: u64,
    pub first_touch_4k_units: u64,
    pub repeat_4k_units: u64,
    pub sequential_4k_units: u64,
    pub random_4k_units: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct HostStats {
    pub total_events: u64,
    pub read_cmds: u64,
    pub write_cmds: u64,
    pub unmap_cmds: u64,
    pub sync_cmds: u64,
    pub filtered_cmds: u64,
    pub skipped_unmatched_cmds: u64,
    pub malformed_io_cmds: u64,
    pub filtered_by_command: BTreeMap<String, u64>,
    pub read_4k_units: u64,
    pub write_4k_units: u64,
    pub unmap_4k_units: u64,
    pub read_pattern: HostReadPatternStats,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct FtlStats {
    pub wb_read_hit_4k_units: u64,
    pub wb_write_overwrite_4k_units: u64,
    pub dropped_wb_4k_units: u64,
    pub warm_read_4k_units: u64,
    pub cold_read_4k_units: u64,
    pub skipped_cold_read_4k_units: u64,
    pub physical_prog_4k_units: u64,
    pub dummy_pad_4k_units: u64,
    /// Write amplification = physical_prog_4k_units / host_write_4k_units (0.0 if no writes)
    pub write_amplification: f64,
    pub pu_flushed_count: u64,
    pub superblocks_opened: u32,
    pub final_superblock: u32,
    pub final_wl: u32,
    pub l2p_allocated_chunks: usize,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct TargetLoad {
    pub read_ops: u64,
    pub prog_ops: u64,
    pub erase_ops: u64,
    pub total_ops: u64,
    pub read_4k_units: u64,
    pub prog_4k_units: u64,
}

impl TargetLoad {
    #[inline]
    fn record(&mut self, cat: NfiOpCategory, units: u32) {
        match cat {
            NfiOpCategory::Read => {
                self.read_ops += 1;
                self.read_4k_units += units as u64;
            }
            NfiOpCategory::Program => {
                self.prog_ops += 1;
                self.prog_4k_units += units as u64;
            }
            NfiOpCategory::Erase => {
                self.erase_ops += 1;
            }
        }
        self.total_ops += 1;
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct NfiStats {
    pub total_cmds: u64,
    /// Host-originated NFI commands (reads including cold reads, and non-dummy user-data programs)
    pub host_cmds: u64,
    /// FTL-originated NFI commands (erases and dummy program pads)
    pub ftl_cmds: u64,
    pub ftl_erase_cmds: u64,
    pub ftl_dummy_prog_cmds: u64,
    /// Partial Read commands emitted (4KB / 8KB within a 16KB page when `enable_partial_read` is on)
    pub partial_read_cmds: u64,
    /// Multi-plane Program groups upgraded to Cache Program (`8015`)
    pub cache_prog_groups: u64,
    /// Bus data-out transfer phases (`05E0`), excluded from per-channel/CE/Die/Plane array ops
    pub bus_data_out_cmds: u64,
    pub op_counts: BTreeMap<String, u64>,
    /// Backend NAND read size distribution by KB (e.g. 4, 8, 12, 16 KB -> command count)
    pub read_size_dist_kb: BTreeMap<u32, u64>,
    /// Backend physical read locality: repeat same-page / sequential next-page / random
    pub read_pattern: NfiReadPatternStats,
    pub multiplane_read_groups: u64,
    pub multiplane_prog_groups: u64,
    pub multiplane_erase_groups: u64,
    pub per_channel: BTreeMap<u16, TargetLoad>,
    pub per_ce: BTreeMap<String, TargetLoad>,
    pub per_die: BTreeMap<String, TargetLoad>,
    pub per_plane: BTreeMap<u16, TargetLoad>,
    /// Die -> per-plane total op counts (for Die × Plane load heatmap)
    pub per_die_plane: BTreeMap<String, Vec<u64>>,
    pub channel_skew_pct: f64,
    pub ce_skew_pct: f64,
    pub die_skew_pct: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastHostRead {
    glpa_start: u64,
    glpa_end: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastNfiReadAddr {
    ch: u16,
    ce: u16,
    die: u16,
    plane: u16,
    block: u32,
    gppa_page: u32,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct SimStats {
    pub profile_name: String,
    #[serde(skip)]
    mapping_unit_kb: u32,
    #[serde(skip)]
    units_per_page: usize,
    #[serde(skip)]
    channels: usize,
    #[serde(skip)]
    ces_per_channel: usize,
    #[serde(skip)]
    dies_per_ce: usize,
    #[serde(skip)]
    planes_per_die: usize,
    #[serde(skip)]
    last_host_read: Option<LastHostRead>,
    #[serde(skip)]
    last_nfi_read_global: Option<LastNfiReadAddr>,
    #[serde(skip)]
    last_nfi_read_per_plane: Vec<Option<(u32, u32)>>,
    #[serde(skip)]
    op_counts_arr: [u64; NfiOpType::COUNT],
    #[serde(skip)]
    read_size_buckets: Vec<u64>,
    #[serde(skip)]
    ch_loads: Vec<TargetLoad>,
    #[serde(skip)]
    ce_loads: Vec<TargetLoad>,
    #[serde(skip)]
    die_loads: Vec<TargetLoad>,
    #[serde(skip)]
    plane_loads: Vec<TargetLoad>,
    #[serde(skip)]
    die_plane_ops: Vec<u64>,
    pub host: HostStats,
    pub ftl: FtlStats,
    pub nfi: NfiStats,
    /// Per-segment independent analysis when `trace.segmentation.mode != none`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<SegmentSummary>,
    /// Flow-control & busy/idle window statistics when `nfi.flow_control.enabled == true`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_control: Option<FlowControlStats>,
}

impl SimStats {
    pub fn new(cfg: &SimConfig) -> Self {
        let channels = cfg.nand.channels as usize;
        let ces_per_channel = cfg.nand.ces_per_channel as usize;
        let dies_per_ce = cfg.nand.dies_per_ce as usize;
        let planes_per_die = cfg.nand.planes_per_die as usize;
        let units_per_page = cfg.units_per_page();
        let total_ces = channels * ces_per_channel;
        let total_dies = total_ces * dies_per_ce;
        let total_planes = total_dies * planes_per_die;

        Self {
            profile_name: cfg.profile.name.clone(),
            mapping_unit_kb: cfg.nand.mapping_unit_kb as u32,
            units_per_page,
            channels,
            ces_per_channel,
            dies_per_ce,
            planes_per_die,
            last_host_read: None,
            last_nfi_read_global: None,
            last_nfi_read_per_plane: vec![None; total_planes],
            op_counts_arr: [0; NfiOpType::COUNT],
            read_size_buckets: vec![0; units_per_page + 1],
            ch_loads: vec![TargetLoad::default(); channels],
            ce_loads: vec![TargetLoad::default(); total_ces],
            die_loads: vec![TargetLoad::default(); total_dies],
            plane_loads: vec![TargetLoad::default(); planes_per_die],
            die_plane_ops: vec![0; total_planes],
            host: HostStats::default(),
            ftl: FtlStats::default(),
            nfi: NfiStats::default(),
            segments: Vec::new(),
            flow_control: None,
        }
    }

    pub fn record_host_read(&mut self, glpa_start: u64, glpa_count: u64) {
        self.host.read_cmds += 1;
        self.host.read_4k_units += glpa_count;
        let glpa_end = glpa_start.saturating_add(glpa_count);

        if let Some(prev) = self.last_host_read {
            // Overlap or identical start with previous host read -> repeat
            if glpa_start == prev.glpa_start
                || (glpa_start < prev.glpa_end && glpa_end > prev.glpa_start)
            {
                self.host.read_pattern.repeat_cmds += 1;
                self.host.read_pattern.repeat_4k_units += glpa_count;
            } else if glpa_start == prev.glpa_end {
                self.host.read_pattern.sequential_cmds += 1;
                self.host.read_pattern.sequential_4k_units += glpa_count;
            } else {
                self.host.read_pattern.random_cmds += 1;
                self.host.read_pattern.random_4k_units += glpa_count;
            }
        } else {
            self.host.read_pattern.first_touch_cmds += 1;
            self.host.read_pattern.first_touch_4k_units += glpa_count;
        }

        self.last_host_read = Some(LastHostRead {
            glpa_start,
            glpa_end,
        });
    }

    pub fn record_filtered(&mut self, opcode: &str, command: &str) {
        self.host.filtered_cmds += 1;
        let label = if command.is_empty() {
            opcode.to_string()
        } else {
            command.to_string()
        };
        *self.host.filtered_by_command.entry(label).or_insert(0) += 1;
    }

    /// Hot-path NFI statistics recorder: O(1) flat array indexing with ZERO heap allocations.
    #[inline]
    pub fn record_nfi_cmd(&mut self, cmd: &NfiCommand) {
        self.nfi.total_cmds += 1;
        match cmd.cmd_source {
            CmdSource::Host => self.nfi.host_cmds += 1,
            CmdSource::Ftl => {
                self.nfi.ftl_cmds += 1;
                if cmd.op_type.category() == NfiOpCategory::Erase {
                    self.nfi.ftl_erase_cmds += 1;
                } else if cmd.is_dummy {
                    self.nfi.ftl_dummy_prog_cmds += 1;
                }
            }
        }
        self.op_counts_arr[cmd.op_type.as_index()] += 1;

        // ReadDataOut (05E0) is a bus transfer phase following an array read; track separately
        // so read ops, read data units, read size distribution, and locality are not double-counted.
        if cmd.op_type == NfiOpType::ReadDataOut {
            self.nfi.bus_data_out_cmds += 1;
            return;
        }

        let ch = cmd.ch as usize;
        let ce = cmd.ce as usize;
        let die = cmd.die as usize;
        let plane = cmd.plane as usize;

        let ce_idx = ch * self.ces_per_channel + ce;
        let die_idx = ce_idx * self.dies_per_ce + die;
        let plane_global_idx = die_idx * self.planes_per_die + plane;

        if cmd.op_type == NfiOpType::PartialRead {
            self.nfi.partial_read_cmds += 1;
        }

        if matches!(
            cmd.op_type,
            NfiOpType::AiprRead
                | NfiOpType::PartialRead
                | NfiOpType::SingleRead
                | NfiOpType::MpReadMid
                | NfiOpType::MpReadLast
        ) {
            let sectors = cmd.sector_mask.count_ones() as usize;
            if sectors > 0 && sectors < self.read_size_buckets.len() {
                self.read_size_buckets[sectors] += 1;
            }

            let cur_addr = LastNfiReadAddr {
                ch: cmd.ch,
                ce: cmd.ce,
                die: cmd.die,
                plane: cmd.plane,
                block: cmd.block,
                gppa_page: cmd.gppa_page,
            };
            if self.last_nfi_read_global == Some(cur_addr) {
                self.nfi.read_pattern.global_consecutive_same_page_cmds += 1;
            }
            self.last_nfi_read_global = Some(cur_addr);

            let units = sectors as u64;
            if let Some(slot) = self.last_nfi_read_per_plane.get_mut(plane_global_idx) {
                match *slot {
                    None => {
                        self.nfi.read_pattern.first_touch_cmds += 1;
                        self.nfi.read_pattern.first_touch_4k_units += units;
                    }
                    Some((prev_blk, prev_page))
                        if prev_blk == cmd.block && prev_page == cmd.gppa_page =>
                    {
                        self.nfi.read_pattern.repeat_same_page_cmds += 1;
                        self.nfi.read_pattern.repeat_4k_units += units;
                    }
                    Some((prev_blk, prev_page))
                        if prev_blk == cmd.block
                            && cmd.gppa_page == prev_page.saturating_add(1) =>
                    {
                        self.nfi.read_pattern.sequential_next_page_cmds += 1;
                        self.nfi.read_pattern.sequential_4k_units += units;
                    }
                    Some(_) => {
                        self.nfi.read_pattern.random_cmds += 1;
                        self.nfi.read_pattern.random_4k_units += units;
                    }
                }
                *slot = Some((cmd.block, cmd.gppa_page));
            }
        }

        let cat = cmd.op_type.category();
        if let Some(load) = self.ch_loads.get_mut(ch) {
            load.record(cat, cmd.glpa_count);
        }
        if let Some(load) = self.ce_loads.get_mut(ce_idx) {
            load.record(cat, cmd.glpa_count);
        }
        if let Some(load) = self.die_loads.get_mut(die_idx) {
            load.record(cat, cmd.glpa_count);
        }
        if let Some(load) = self.plane_loads.get_mut(plane) {
            load.record(cat, cmd.glpa_count);
        }
        if let Some(cell) = self.die_plane_ops.get_mut(plane_global_idx) {
            *cell += 1;
        }
    }

    /// Materialize serializable maps and skew percentages once after streaming completes.
    /// Reclassify one `MP_PROG_LAST` (`8010`) group to `MP_PROG_CACHE` (`8015`) after cache-program chaining.
    #[inline]
    pub fn reclassify_mp_prog_to_cache(&mut self) {
        let last_idx = NfiOpType::MpProgLast.as_index();
        let cache_idx = NfiOpType::MpProgCache.as_index();
        if self.op_counts_arr[last_idx] > 0 {
            self.op_counts_arr[last_idx] -= 1;
            self.op_counts_arr[cache_idx] += 1;
            self.nfi.cache_prog_groups += 1;
        }
    }

    pub fn finalize(&mut self) {
        self.nfi.op_counts.clear();
        for op in NfiOpType::ALL {
            let cnt = self.op_counts_arr[op.as_index()];
            if cnt > 0 {
                self.nfi.op_counts.insert(op.as_str().to_string(), cnt);
            }
        }

        self.nfi.read_size_dist_kb.clear();
        for u in 1..=self.units_per_page {
            let kb = (u as u32) * self.mapping_unit_kb;
            self.nfi.read_size_dist_kb.insert(kb, self.read_size_buckets[u]);
        }

        self.nfi.per_channel.clear();
        for (ch, load) in self.ch_loads.iter().enumerate() {
            self.nfi.per_channel.insert(ch as u16, load.clone());
        }

        self.nfi.per_ce.clear();
        for ch in 0..self.channels {
            for ce in 0..self.ces_per_channel {
                let idx = ch * self.ces_per_channel + ce;
                self.nfi
                    .per_ce
                    .insert(format!("CH{ch}_CE{ce}"), self.ce_loads[idx].clone());
            }
        }

        self.nfi.per_die.clear();
        for ch in 0..self.channels {
            for ce in 0..self.ces_per_channel {
                for die in 0..self.dies_per_ce {
                    let idx = (ch * self.ces_per_channel + ce) * self.dies_per_ce + die;
                    self.nfi.per_die.insert(
                        format!("CH{ch}_CE{ce}_D{die}"),
                        self.die_loads[idx].clone(),
                    );
                }
            }
        }

        self.nfi.per_plane.clear();
        for (p, load) in self.plane_loads.iter().enumerate() {
            self.nfi.per_plane.insert(p as u16, load.clone());
        }

        self.nfi.per_die_plane.clear();
        for ch in 0..self.channels {
            for ce in 0..self.ces_per_channel {
                for die in 0..self.dies_per_ce {
                    let die_idx = (ch * self.ces_per_channel + ce) * self.dies_per_ce + die;
                    let start = die_idx * self.planes_per_die;
                    let end = start + self.planes_per_die;
                    self.nfi.per_die_plane.insert(
                        format!("CH{ch}_CE{ce}_D{die}"),
                        self.die_plane_ops[start..end].to_vec(),
                    );
                }
            }
        }

        self.nfi.channel_skew_pct =
            compute_skew_pct(self.ch_loads.iter().map(|v| v.total_ops));
        self.nfi.ce_skew_pct = compute_skew_pct(self.ce_loads.iter().map(|v| v.total_ops));
        self.nfi.die_skew_pct = compute_skew_pct(self.die_loads.iter().map(|v| v.total_ops));

        self.ftl.write_amplification = if self.host.write_4k_units > 0 {
            self.ftl.physical_prog_4k_units as f64 / self.host.write_4k_units as f64
        } else {
            0.0
        };
    }

    pub fn to_json_pretty(&self) -> std::result::Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn format_summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("=== Simulation Summary ({}) ===\n", self.profile_name));
        out.push_str(&format!(
            "Host Events : total={}, READ={} ({}x4KB), WRITE={} ({}x4KB), UNMAP={} ({}x4KB), SYNC={}, Filtered={}, Unmatched={}, Malformed={}\n",
            self.host.total_events,
            self.host.read_cmds,
            self.host.read_4k_units,
            self.host.write_cmds,
            self.host.write_4k_units,
            self.host.unmap_cmds,
            self.host.unmap_4k_units,
            self.host.sync_cmds,
            self.host.filtered_cmds,
            self.host.skipped_unmatched_cmds,
            self.host.malformed_io_cmds,
        ));
        out.push_str(&format!(
            "FTL Summary : wb_read_hit_4k={}, wb_overwrite_4k={}, dropped_wb_4k={}, warm_read_4k={}, cold_read_4k={}, skipped_cold_4k={}, pu_flushed={}, phys_prog_4k={}, dummy_pad_4k={}, WA={:.3}, superblocks_opened={}, L2P_chunks={}\n",
            self.ftl.wb_read_hit_4k_units,
            self.ftl.wb_write_overwrite_4k_units,
            self.ftl.dropped_wb_4k_units,
            self.ftl.warm_read_4k_units,
            self.ftl.cold_read_4k_units,
            self.ftl.skipped_cold_read_4k_units,
            self.ftl.pu_flushed_count,
            self.ftl.physical_prog_4k_units,
            self.ftl.dummy_pad_4k_units,
            self.ftl.write_amplification,
            self.ftl.superblocks_opened,
            self.ftl.l2p_allocated_chunks,
        ));
        out.push_str(&format!(
            "NFI Summary : total_cmds={} (HOST={}, FTL={} [erase={}, dummy={}], partial_read={}, cache_prog={}, bus_data_out={}), mp_read_groups={}, mp_prog_groups={}, mp_erase_groups={}, ch_skew={:.2}%, ce_skew={:.2}%, die_skew={:.2}%\n",
            self.nfi.total_cmds,
            self.nfi.host_cmds,
            self.nfi.ftl_cmds,
            self.nfi.ftl_erase_cmds,
            self.nfi.ftl_dummy_prog_cmds,
            self.nfi.partial_read_cmds,
            self.nfi.cache_prog_groups,
            self.nfi.bus_data_out_cmds,
            self.nfi.multiplane_read_groups,
            self.nfi.multiplane_prog_groups,
            self.nfi.multiplane_erase_groups,
            self.nfi.channel_skew_pct,
            self.nfi.ce_skew_pct,
            self.nfi.die_skew_pct,
        ));
        out.push_str("NFI Op Counts:\n");
        for (op, cnt) in &self.nfi.op_counts {
            out.push_str(&format!("  - {:<16}: {}\n", op, cnt));
        }
        let total_reads: u64 = self.nfi.read_size_dist_kb.values().sum();
        out.push_str("NFI Read Size Distribution:\n");
        for (kb, cnt) in &self.nfi.read_size_dist_kb {
            let pct = if total_reads > 0 {
                (*cnt as f64 / total_reads as f64) * 100.0
            } else {
                0.0
            };
            out.push_str(&format!("  - {:>2}KB : {:<8} ({:.2}%)\n", kb, cnt, pct));
        }
        let hp = &self.host.read_pattern;
        let h_tot = hp.first_touch_cmds + hp.repeat_cmds + hp.sequential_cmds + hp.random_cmds;
        let h_pct = |v: u64| if h_tot > 0 { v as f64 / h_tot as f64 * 100.0 } else { 0.0 };
        out.push_str(&format!(
            "Host Read Pattern : first_touch={} ({:.2}%), repeat={} ({:.2}%, {}x4KB), sequential={} ({:.2}%, {}x4KB), random={} ({:.2}%, {}x4KB)\n",
            hp.first_touch_cmds, h_pct(hp.first_touch_cmds),
            hp.repeat_cmds, h_pct(hp.repeat_cmds), hp.repeat_4k_units,
            hp.sequential_cmds, h_pct(hp.sequential_cmds), hp.sequential_4k_units,
            hp.random_cmds, h_pct(hp.random_cmds), hp.random_4k_units,
        ));
        let np = &self.nfi.read_pattern;
        let n_tot = np.first_touch_cmds
            + np.repeat_same_page_cmds
            + np.sequential_next_page_cmds
            + np.random_cmds;
        let n_pct = |v: u64| if n_tot > 0 { v as f64 / n_tot as f64 * 100.0 } else { 0.0 };
        out.push_str(&format!(
            "NFI Read Pattern  : first_touch={} ({:.2}%), repeat_same_page={} ({:.2}%, global_consec={}, {}x4KB), sequential_next_page={} ({:.2}%, {}x4KB), random={} ({:.2}%, {}x4KB)\n",
            np.first_touch_cmds, n_pct(np.first_touch_cmds),
            np.repeat_same_page_cmds, n_pct(np.repeat_same_page_cmds), np.global_consecutive_same_page_cmds, np.repeat_4k_units,
            np.sequential_next_page_cmds, n_pct(np.sequential_next_page_cmds), np.sequential_4k_units,
            np.random_cmds, n_pct(np.random_cmds), np.random_4k_units,
        ));
        out.push_str("Channel Load Balance:\n");
        for (ch, load) in &self.nfi.per_channel {
            out.push_str(&format!(
                "  - CH{}: total={} (R={}, P={}, E={})\n",
                ch, load.total_ops, load.read_ops, load.prog_ops, load.erase_ops
            ));
        }
        out.push_str("CE Load Balance:\n");
        for (ce, load) in &self.nfi.per_ce {
            out.push_str(&format!(
                "  - {:<12}: total={} (R={}, P={}, E={})\n",
                ce, load.total_ops, load.read_ops, load.prog_ops, load.erase_ops
            ));
        }
        out.push_str("Die Load Balance:\n");
        for (die, load) in &self.nfi.per_die {
            out.push_str(&format!(
                "  - {:<12}: total={} (R={}, P={}, E={})\n",
                die, load.total_ops, load.read_ops, load.prog_ops, load.erase_ops
            ));
        }
        if let Some(ref fc) = self.flow_control {
            out.push_str(&format!(
                "Flow Control ({}, {}, die_ch={}x{}, nfi_global_cap={}, nfi_die_cap={}, tR={}us, tRp={}us, tPROG={}us, tCBSY={}us, tBERS={}us):\n",
                fc.inferred_policy.mode,
                fc.timing_corner,
                fc.num_die_channels,
                fc.max_die_channel_depth,
                fc.max_global_cmds,
                fc.max_die_cmds,
                fc.t_r_us,
                fc.t_r_partial_us,
                fc.t_prog_us,
                fc.t_cbsy_us,
                fc.t_bers_us,
            ));
            out.push_str(&format!(
                "  - wall={:.2} ms, active_busy={:.2} ms, sum_busy={:.2} ms (array={:.2} ms, bus={:.2} ms), hidden={:.2} ms, parallelism={:.2}x\n",
                fc.wall_duration_us / 1000.0,
                fc.active_busy_span_us / 1000.0,
                fc.sum_total_busy_us / 1000.0,
                fc.sum_array_busy_us / 1000.0,
                fc.sum_bus_busy_us / 1000.0,
                fc.hidden_busy_us / 1000.0,
                fc.effective_parallelism,
            ));
            out.push_str(&format!(
                "  - FTL die-ch: peak_total_depth={}, stalls={}, wait={:.2} ms\n",
                fc.peak_total_ch_depth,
                fc.ftl_ch_stall_count,
                fc.ftl_ch_wait_us / 1000.0,
            ));
            out.push_str(&format!(
                "  - NFI pool  : peak_global={}/{}, global_stalls={}, die_stalls={}, nfi_wait={:.2} ms, bypassed_groups={}, max_wait={:.1} us\n",
                fc.peak_global_inflight,
                fc.max_global_cmds,
                fc.global_stall_count,
                fc.die_stall_count,
                fc.nfi_wait_us / 1000.0,
                fc.bypassed_groups,
                fc.max_wait_us,
            ));
            out.push_str(&format!(
                "  - HOST: cmds={}, ch_stalls={}, global_stalls={}, die_stalls={}, wait={:.2} ms, array_busy={:.2} ms\n",
                fc.host.issued_cmds,
                fc.host.ch_stall_count,
                fc.host.global_stall_count,
                fc.host.die_stall_count,
                fc.host.wait_us / 1000.0,
                fc.host.sum_array_busy_us / 1000.0,
            ));
            out.push_str(&format!(
                "  - FTL : cmds={}, ch_stalls={}, global_stalls={}, die_stalls={}, wait={:.2} ms, array_busy={:.2} ms\n",
                fc.ftl.issued_cmds,
                fc.ftl.ch_stall_count,
                fc.ftl.global_stall_count,
                fc.ftl.die_stall_count,
                fc.ftl.wait_us / 1000.0,
                fc.ftl.sum_array_busy_us / 1000.0,
            ));
            for ch in &fc.per_channel {
                out.push_str(&format!(
                    "  - CH{}: cmds={}, active={:.2} ms, hidden={:.2} ms, parallelism={:.2}x\n",
                    ch.ch,
                    ch.issued_cmds,
                    ch.active_span_us / 1000.0,
                    ch.hidden_busy_us / 1000.0,
                    ch.avg_parallelism,
                ));
            }
            if !fc.inferred_policy.recommendations.is_empty() {
                out.push_str("Inferred NFI Flow-Control Policy:\n");
                for rec in &fc.inferred_policy.recommendations {
                    out.push_str(&format!("  * {rec}\n"));
                }
            }
        }
        if !self.segments.is_empty() {
            out.push_str(&format!("Time Segments ({}):\n", self.segments.len()));
            for seg in &self.segments {
                out.push_str(&format!(
                    "  - [{}] {} | dur={:.2} ms | R={} ({:.1} MB/s) W={} ({:.1} MB/s) | NFI={} | die_skew={:.2}%\n",
                    seg.segment_id,
                    seg.label,
                    seg.duration_ms,
                    seg.stats.host.read_cmds,
                    seg.read_mb_s,
                    seg.stats.host.write_cmds,
                    seg.write_mb_s,
                    seg.stats.nfi.total_cmds,
                    seg.stats.nfi.die_skew_pct,
                ));
            }
        }
        out
    }
}

/// Relative load skew = (max - min) / avg * 100%. Returns 0.0 if all loads are 0.
fn compute_skew_pct(values: impl Iterator<Item = u64>) -> f64 {
    let vals: Vec<u64> = values.collect();
    if vals.is_empty() {
        return 0.0;
    }
    let sum: u64 = vals.iter().sum();
    if sum == 0 {
        return 0.0;
    }
    let max = *vals.iter().max().unwrap() as f64;
    let min = *vals.iter().min().unwrap() as f64;
    let avg = sum as f64 / vals.len() as f64;
    ((max - min) / avg) * 100.0
}
