use std::collections::BTreeMap;

use serde::Serialize;

use crate::config::SimConfig;
use crate::nfi::cmd_gen::{NfiCommand, NfiOpCategory};

#[derive(Debug, Default, Clone, Serialize)]
pub struct HostReadPatternStats {
    pub repeat_cmds: u64,
    pub sequential_cmds: u64,
    pub random_cmds: u64,
    pub repeat_4k_units: u64,
    pub sequential_4k_units: u64,
    pub random_4k_units: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct NfiReadPatternStats {
    /// Same (ch, ce, die, plane) consecutively reading the exact same (block, gppa_page)
    pub repeat_same_page_cmds: u64,
    /// Globally adjacent two NFI read commands hitting the exact same (ch, ce, die, plane, block, gppa_page)
    pub global_consecutive_same_page_cmds: u64,
    /// Same (ch, ce, die, plane) consecutively reading (block, prev_page + 1)
    pub sequential_next_page_cmds: u64,
    /// Same (ch, ce, die, plane) jumping to another page/block (or first read on this plane)
    pub random_cmds: u64,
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
    pub filtered_by_command: BTreeMap<String, u64>,
    pub read_4k_units: u64,
    pub write_4k_units: u64,
    pub unmap_4k_units: u64,
    pub read_pattern: HostReadPatternStats,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct FtlStats {
    pub wb_read_hit_4k_units: u64,
    pub warm_read_4k_units: u64,
    pub cold_read_4k_units: u64,
    pub skipped_cold_read_4k_units: u64,
    pub dummy_pad_4k_units: u64,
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
    pub op_counts: BTreeMap<String, u64>,
    /// Backend NAND read size distribution by KB (e.g. 4, 8, 12, 16 KB -> command count)
    pub read_size_dist_kb: BTreeMap<u32, u64>,
    /// Backend physical read locality: repeat same-page / sequential next-page / random
    pub read_pattern: NfiReadPatternStats,
    pub multiplane_read_groups: u64,
    pub multiplane_prog_groups: u64,
    pub multiplane_erase_groups: u64,
    pub per_channel: BTreeMap<u16, TargetLoad>,
    pub per_die: BTreeMap<String, TargetLoad>,
    pub per_plane: BTreeMap<u16, TargetLoad>,
    pub channel_skew_pct: f64,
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
    last_host_read: Option<LastHostRead>,
    #[serde(skip)]
    last_nfi_read_global: Option<LastNfiReadAddr>,
    #[serde(skip)]
    last_nfi_read_per_plane: BTreeMap<(u16, u16, u16, u16), (u32, u32)>,
    pub host: HostStats,
    pub ftl: FtlStats,
    pub nfi: NfiStats,
}

impl SimStats {
    pub fn new(cfg: &SimConfig) -> Self {
        let mut s = Self {
            profile_name: cfg.profile.name.clone(),
            mapping_unit_kb: cfg.nand.mapping_unit_kb as u32,
            ..Default::default()
        };
        // Pre-populate read size buckets (e.g. 4, 8, 12, 16 KB for 16KB page / 4KB unit)
        let units = cfg.units_per_page() as u32;
        for u in 1..=units {
            s.nfi
                .read_size_dist_kb
                .insert(u * cfg.nand.mapping_unit_kb as u32, 0);
        }
        // Pre-populate all configured channels, dies, and planes so zero-traffic units show up in skew calculation
        for ch in 0..cfg.nand.channels {
            s.nfi.per_channel.insert(ch, TargetLoad::default());
            for ce in 0..cfg.nand.ces_per_channel {
                for die in 0..cfg.nand.dies_per_ce {
                    let key = format!("CH{ch}_CE{ce}_D{die}");
                    s.nfi.per_die.insert(key, TargetLoad::default());
                }
            }
        }
        for p in 0..cfg.nand.planes_per_die {
            s.nfi.per_plane.insert(p, TargetLoad::default());
        }
        s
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
            self.host.read_pattern.random_cmds += 1;
            self.host.read_pattern.random_4k_units += glpa_count;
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

    pub fn record_nfi_cmd(&mut self, cmd: &NfiCommand) {
        self.nfi.total_cmds += 1;
        *self
            .nfi
            .op_counts
            .entry(cmd.op_type.as_str().to_string())
            .or_insert(0) += 1;

        let cat = cmd.op_type.category();
        if matches!(
            cmd.op_type,
            crate::nfi::cmd_gen::NfiOpType::AiprRead
                | crate::nfi::cmd_gen::NfiOpType::SingleRead
                | crate::nfi::cmd_gen::NfiOpType::MpReadMid
                | crate::nfi::cmd_gen::NfiOpType::MpReadLast
        ) {
            let sectors = cmd.sector_mask.count_ones();
            if sectors > 0 {
                let unit_kb = self.mapping_unit_kb.max(4);
                *self.nfi.read_size_dist_kb.entry(sectors * unit_kb).or_insert(0) += 1;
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

            let plane_key = (cmd.ch, cmd.ce, cmd.die, cmd.plane);
            let units = sectors as u64;
            match self.last_nfi_read_per_plane.get(&plane_key).copied() {
                Some((prev_blk, prev_page))
                    if prev_blk == cmd.block && prev_page == cmd.gppa_page =>
                {
                    self.nfi.read_pattern.repeat_same_page_cmds += 1;
                    self.nfi.read_pattern.repeat_4k_units += units;
                }
                Some((prev_blk, prev_page))
                    if prev_blk == cmd.block && cmd.gppa_page == prev_page.saturating_add(1) =>
                {
                    self.nfi.read_pattern.sequential_next_page_cmds += 1;
                    self.nfi.read_pattern.sequential_4k_units += units;
                }
                _ => {
                    self.nfi.read_pattern.random_cmds += 1;
                    self.nfi.read_pattern.random_4k_units += units;
                }
            }
            self.last_nfi_read_per_plane
                .insert(plane_key, (cmd.block, cmd.gppa_page));
        }
        self.nfi
            .per_channel
            .entry(cmd.ch)
            .or_default()
            .record(cat, cmd.glpa_count);

        let die_key = format!("CH{}_CE{}_D{}", cmd.ch, cmd.ce, cmd.die);
        self.nfi
            .per_die
            .entry(die_key)
            .or_default()
            .record(cat, cmd.glpa_count);

        self.nfi
            .per_plane
            .entry(cmd.plane)
            .or_default()
            .record(cat, cmd.glpa_count);
    }

    pub fn finalize(&mut self) {
        self.nfi.channel_skew_pct = compute_skew_pct(
            self.nfi.per_channel.values().map(|v| v.total_ops),
        );
        self.nfi.die_skew_pct = compute_skew_pct(
            self.nfi.per_die.values().map(|v| v.total_ops),
        );
    }

    pub fn to_json_pretty(&self) -> std::result::Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn format_summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("=== Simulation Summary ({}) ===\n", self.profile_name));
        out.push_str(&format!(
            "Host Events : total={}, READ={} ({}x4KB), WRITE={} ({}x4KB), UNMAP={} ({}x4KB), SYNC={}, Filtered={}\n",
            self.host.total_events,
            self.host.read_cmds,
            self.host.read_4k_units,
            self.host.write_cmds,
            self.host.write_4k_units,
            self.host.unmap_cmds,
            self.host.unmap_4k_units,
            self.host.sync_cmds,
            self.host.filtered_cmds,
        ));
        out.push_str(&format!(
            "FTL Summary : wb_read_hit_4k={}, warm_read_4k={}, cold_read_4k={}, skipped_cold_4k={}, pu_flushed={}, dummy_pad_4k={}, superblocks_opened={}, L2P_chunks={}\n",
            self.ftl.wb_read_hit_4k_units,
            self.ftl.warm_read_4k_units,
            self.ftl.cold_read_4k_units,
            self.ftl.skipped_cold_read_4k_units,
            self.ftl.pu_flushed_count,
            self.ftl.dummy_pad_4k_units,
            self.ftl.superblocks_opened,
            self.ftl.l2p_allocated_chunks,
        ));
        out.push_str(&format!(
            "NFI Summary : total_cmds={}, mp_read_groups={}, mp_prog_groups={}, mp_erase_groups={}, ch_skew={:.2}%, die_skew={:.2}%\n",
            self.nfi.total_cmds,
            self.nfi.multiplane_read_groups,
            self.nfi.multiplane_prog_groups,
            self.nfi.multiplane_erase_groups,
            self.nfi.channel_skew_pct,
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
        let h_tot = hp.repeat_cmds + hp.sequential_cmds + hp.random_cmds;
        let h_pct = |v: u64| if h_tot > 0 { v as f64 / h_tot as f64 * 100.0 } else { 0.0 };
        out.push_str(&format!(
            "Host Read Pattern : repeat={} ({:.2}%, {}x4KB), sequential={} ({:.2}%, {}x4KB), random={} ({:.2}%, {}x4KB)\n",
            hp.repeat_cmds, h_pct(hp.repeat_cmds), hp.repeat_4k_units,
            hp.sequential_cmds, h_pct(hp.sequential_cmds), hp.sequential_4k_units,
            hp.random_cmds, h_pct(hp.random_cmds), hp.random_4k_units,
        ));
        let np = &self.nfi.read_pattern;
        let n_tot = np.repeat_same_page_cmds + np.sequential_next_page_cmds + np.random_cmds;
        let n_pct = |v: u64| if n_tot > 0 { v as f64 / n_tot as f64 * 100.0 } else { 0.0 };
        out.push_str(&format!(
            "NFI Read Pattern  : repeat_same_page={} ({:.2}%, global_consec={}, {}x4KB), sequential_next_page={} ({:.2}%, {}x4KB), random={} ({:.2}%, {}x4KB)\n",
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
        out.push_str("Die Load Balance:\n");
        for (die, load) in &self.nfi.per_die {
            out.push_str(&format!(
                "  - {:<12}: total={} (R={}, P={}, E={})\n",
                die, load.total_ops, load.read_ops, load.prog_ops, load.erase_ops
            ));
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
