use std::collections::{BTreeMap, HashMap};

use crate::config::{ColdReadPolicy, ReadMode, SimConfig};
use crate::error::Result;
use crate::export::NfiExporter;
use crate::fe::FeRequest;
use crate::ftl::allocator::SuperblockAllocator;
use crate::ftl::l2p::L2pTable;
use crate::nfi::addr::{Gppa, PageTranslator};
use crate::nfi::cmd_gen::{NfiCmdGenerator, NfiCommand, NfiOpType};
use crate::segment::SegmentTracker;
use crate::stats::SimStats;

#[derive(Debug, Clone, Copy)]
struct PendingWriteUnit {
    glpa: u64,
    host_line: u64,
    host_tag: Option<u32>,
    segment_id: Option<usize>,
    valid: bool,
}

pub struct FtlEngine {
    cfg: SimConfig,
    l2p: L2pTable,
    allocator: SuperblockAllocator,
    cmd_gen: NfiCmdGenerator,
    write_buf: Vec<PendingWriteUnit>,
    /// Tracks GLPA -> index in `write_buf` for O(1) Read-after-Write hit & UNMAP invalidation.
    wb_index: HashMap<u64, usize>,
    units_per_page: usize,
    default_blk_type: u8,
}

impl FtlEngine {
    pub fn new(cfg: SimConfig) -> Result<Self> {
        let translator = PageTranslator::from_config(&cfg)?;
        let allocator = SuperblockAllocator::new(&cfg, translator.clone());
        let cmd_gen = NfiCmdGenerator::new(cfg.nfi.opcodes.clone(), translator);
        let units_per_page = cfg.units_per_page();
        let initial_pu_units = allocator.next_pu_units();
        let default_blk_type = cfg.default_blk_type_id();

        Ok(Self {
            cfg,
            l2p: L2pTable::new(),
            allocator,
            cmd_gen,
            write_buf: Vec::with_capacity(initial_pu_units),
            wb_index: HashMap::with_capacity(initial_pu_units),
            units_per_page,
            default_blk_type,
        })
    }

    pub fn process_request<E: NfiExporter>(
        &mut self,
        req: &FeRequest,
        segment_id: Option<usize>,
        exporter: &mut E,
        stats: &mut SimStats,
        seg_tracker: &mut SegmentTracker,
    ) -> Result<()> {
        match *req {
            FeRequest::Read {
                line_index,
                tag,
                glpa_start,
                glpa_count,
                ..
            } => {
                stats.record_host_read(glpa_start, glpa_count);
                if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                    ss.record_host_read(glpa_start, glpa_count);
                }
                self.handle_read(
                    line_index,
                    tag,
                    segment_id,
                    glpa_start,
                    glpa_count,
                    exporter,
                    stats,
                    seg_tracker,
                )?;
            }
            FeRequest::Write {
                line_index,
                tag,
                glpa_start,
                glpa_count,
                ..
            } => {
                stats.host.write_cmds += 1;
                stats.host.write_4k_units += glpa_count;
                if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                    ss.host.write_cmds += 1;
                    ss.host.write_4k_units += glpa_count;
                }
                self.handle_write(
                    line_index,
                    tag,
                    segment_id,
                    glpa_start,
                    glpa_count,
                    exporter,
                    stats,
                    seg_tracker,
                )?;
            }
            FeRequest::Unmap {
                glpa_start,
                glpa_count,
                ..
            } => {
                stats.host.unmap_cmds += 1;
                stats.host.unmap_4k_units += glpa_count;
                if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                    ss.host.unmap_cmds += 1;
                    ss.host.unmap_4k_units += glpa_count;
                }
                let glpa_end = glpa_start.saturating_add(glpa_count);

                // Fast chunk-aware unmap on L2P table
                self.l2p.unmap_range(glpa_start, glpa_count);

                // Invalidate matching entries in Write Buffer without looping huge discard ranges
                if !self.wb_index.is_empty() {
                    if glpa_count > (self.wb_index.len() as u64).saturating_mul(2) + 64 {
                        let to_remove: Vec<(u64, usize)> = self
                            .wb_index
                            .iter()
                            .filter(|&(&g, _)| g >= glpa_start && g < glpa_end)
                            .map(|(&g, &idx)| (g, idx))
                            .collect();
                        for (g, idx) in to_remove {
                            self.wb_index.remove(&g);
                            self.write_buf[idx].valid = false;
                        }
                    } else {
                        for offset in 0..glpa_count {
                            let glpa = glpa_start + offset;
                            if let Some(idx) = self.wb_index.remove(&glpa) {
                                self.write_buf[idx].valid = false;
                            }
                        }
                    }
                    // Compact write_buf tombstones if excessive unmaps accumulate before flush
                    if self.write_buf.len() > self.wb_index.len() * 2 + 256 {
                        self.compact_write_buf();
                    }
                }
            }
            FeRequest::SyncCache {
                line_index, tag, ..
            } => {
                stats.host.sync_cmds += 1;
                if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                    ss.host.sync_cmds += 1;
                }
                if self.cfg.ftl.flush_pad_dummy && !self.wb_index.is_empty() {
                    self.flush_write_buffer(
                        line_index,
                        tag,
                        segment_id,
                        exporter,
                        stats,
                        seg_tracker,
                    )?;
                }
                exporter.flush_barrier()?;
            }
        }
        Ok(())
    }

    pub fn finish<E: NfiExporter>(
        &mut self,
        exporter: &mut E,
        stats: &mut SimStats,
        seg_tracker: &mut SegmentTracker,
    ) -> Result<()> {
        if !self.wb_index.is_empty() {
            let last_valid = self.write_buf.iter().rev().find(|u| u.valid).copied();
            let last_line = last_valid.map(|u| u.host_line).unwrap_or(0);
            let last_tag = last_valid.and_then(|u| u.host_tag);
            let last_seg = last_valid.and_then(|u| u.segment_id);

            if self.cfg.ftl.flush_pad_dummy {
                self.flush_write_buffer(
                    last_line,
                    last_tag,
                    last_seg,
                    exporter,
                    stats,
                    seg_tracker,
                )?;
            } else {
                let dropped = self.wb_index.len() as u64;
                stats.ftl.dropped_wb_4k_units += dropped;
                if let Some(ss) = seg_tracker.stats_mut(last_seg) {
                    ss.ftl.dropped_wb_4k_units += dropped;
                }
                self.wb_index.clear();
                self.write_buf.clear();
            }
        }
        stats.ftl.superblocks_opened = self.allocator.superblocks_opened();
        stats.ftl.final_superblock = self.allocator.current_sb();
        stats.ftl.final_wl = self.allocator.current_wl();
        stats.ftl.l2p_allocated_chunks = self.l2p.allocated_chunks();
        Ok(())
    }

    fn compact_write_buf(&mut self) {
        let mut new_buf = Vec::with_capacity(self.wb_index.len().max(64));
        self.wb_index.clear();
        for unit in self.write_buf.drain(..) {
            if unit.valid {
                let idx = new_buf.len();
                self.wb_index.insert(unit.glpa, idx);
                new_buf.push(unit);
            }
        }
        self.write_buf = new_buf;
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_read<E: NfiExporter>(
        &mut self,
        line_index: u64,
        tag: Option<u32>,
        segment_id: Option<usize>,
        glpa_start: u64,
        glpa_count: u64,
        exporter: &mut E,
        stats: &mut SimStats,
        seg_tracker: &mut SegmentTracker,
    ) -> Result<()> {
        #[derive(Default)]
        struct PlaneReadAgg {
            sector_mask: u16,
            first_glpa: Option<u64>,
            unit_count: u32,
            any_cold: bool,
        }

        // Physical page key: (ch, ce, die, block, gppa_page, blk_type) -> per-plane coalesced read
        type GroupKey = (u16, u16, u16, u32, u32, u8);
        let mut groups: BTreeMap<GroupKey, BTreeMap<u16, PlaneReadAgg>> = BTreeMap::new();

        for i in 0..glpa_count {
            let glpa = glpa_start + i;

            // Check Write Buffer first for Read-after-Write cache hit (no NAND Read issued)
            if self.wb_index.contains_key(&glpa) {
                stats.ftl.wb_read_hit_4k_units += 1;
                if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                    ss.ftl.wb_read_hit_4k_units += 1;
                }
                continue;
            }

            let mut gppa = self.l2p.get(glpa);
            let mut is_cold = false;

            if !gppa.is_valid() {
                match self.cfg.ftl.cold_read_policy {
                    ColdReadPolicy::DeterministicMap => {
                        gppa = self.allocator.deterministic_cold_gppa(glpa);
                        self.l2p.set(glpa, gppa);
                        is_cold = true;
                        stats.ftl.cold_read_4k_units += 1;
                        if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                            ss.ftl.cold_read_4k_units += 1;
                        }
                    }
                    ColdReadPolicy::SkipUnmapped => {
                        stats.ftl.skipped_cold_read_4k_units += 1;
                        if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                            ss.ftl.skipped_cold_read_4k_units += 1;
                        }
                        continue;
                    }
                }
            } else {
                stats.ftl.warm_read_4k_units += 1;
                if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                    ss.ftl.warm_read_4k_units += 1;
                }
            }

            let key: GroupKey = (
                gppa.ch(),
                gppa.ce(),
                gppa.die(),
                gppa.block(),
                gppa.page(),
                gppa.blk_type(),
            );
            let entry = groups
                .entry(key)
                .or_default()
                .entry(gppa.plane())
                .or_default();
            entry.sector_mask |= 1u16 << gppa.offset_4k();
            if entry.first_glpa.is_none() {
                entry.first_glpa = Some(glpa);
            }
            entry.unit_count += 1;
            entry.any_cold |= is_cold;
        }

        match self.cfg.ftl.read_mode {
            ReadMode::Aipr => {
                // AIPR (Asynchronous Independent Plane Read): every plane issues its own
                // independent read command without multi-plane grouping.
                for ((ch, ce, die, block, gppa_page, blk_type), plane_map) in groups {
                    for (plane, agg) in plane_map {
                        let group_id = self.cmd_gen.alloc_mp_group();
                        let read_kb = agg.unit_count as u16 * self.cfg.nand.mapping_unit_kb;
                        let op_type = if self.cfg.ftl.enable_partial_read && read_kb <= 8 {
                            NfiOpType::PartialRead
                        } else {
                            NfiOpType::AiprRead
                        };
                        let cmd = self.cmd_gen.build_cmd(
                            line_index,
                            tag,
                            segment_id,
                            op_type,
                            group_id,
                            blk_type,
                            ch,
                            ce,
                            die,
                            plane,
                            block,
                            gppa_page,
                            agg.sector_mask,
                            agg.first_glpa,
                            agg.unit_count,
                            agg.any_cold,
                            false,
                        );
                        emit(cmd, exporter, stats, seg_tracker)?;

                        if self.cfg.ftl.emit_read_data_out {
                            let dout = self.cmd_gen.build_cmd(
                                line_index,
                                tag,
                                segment_id,
                                NfiOpType::ReadDataOut,
                                group_id,
                                blk_type,
                                ch,
                                ce,
                                die,
                                plane,
                                block,
                                gppa_page,
                                agg.sector_mask,
                                agg.first_glpa,
                                agg.unit_count,
                                agg.any_cold,
                                false,
                            );
                            emit(dout, exporter, stats, seg_tracker)?;
                        }
                    }
                }
            }
            ReadMode::Multiplane => {
                for ((ch, ce, die, block, gppa_page, blk_type), plane_map) in groups {
                    let plane_count = plane_map.len();
                    let mp_group = self.cmd_gen.alloc_mp_group();
                    if plane_count > 1 {
                        stats.nfi.multiplane_read_groups += 1;
                        if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                            ss.nfi.multiplane_read_groups += 1;
                        }
                    }

                    let mut dout_list = Vec::new();
                    for (idx, (plane, agg)) in plane_map.into_iter().enumerate() {
                        let op_type = if plane_count == 1 {
                            NfiOpType::SingleRead
                        } else if idx + 1 < plane_count {
                            NfiOpType::MpReadMid
                        } else {
                            NfiOpType::MpReadLast
                        };

                        let cmd = self.cmd_gen.build_cmd(
                            line_index,
                            tag,
                            segment_id,
                            op_type,
                            mp_group,
                            blk_type,
                            ch,
                            ce,
                            die,
                            plane,
                            block,
                            gppa_page,
                            agg.sector_mask,
                            agg.first_glpa,
                            agg.unit_count,
                            agg.any_cold,
                            false,
                        );
                        emit(cmd, exporter, stats, seg_tracker)?;

                        if self.cfg.ftl.emit_read_data_out {
                            dout_list.push((plane, agg));
                        }
                    }

                    for (plane, agg) in dout_list {
                        let dout = self.cmd_gen.build_cmd(
                            line_index,
                            tag,
                            segment_id,
                            NfiOpType::ReadDataOut,
                            mp_group,
                            blk_type,
                            ch,
                            ce,
                            die,
                            plane,
                            block,
                            gppa_page,
                            agg.sector_mask,
                            agg.first_glpa,
                            agg.unit_count,
                            agg.any_cold,
                            false,
                        );
                        emit(dout, exporter, stats, seg_tracker)?;
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_write<E: NfiExporter>(
        &mut self,
        line_index: u64,
        tag: Option<u32>,
        segment_id: Option<usize>,
        glpa_start: u64,
        glpa_count: u64,
        exporter: &mut E,
        stats: &mut SimStats,
        seg_tracker: &mut SegmentTracker,
    ) -> Result<()> {
        for i in 0..glpa_count {
            let glpa = glpa_start + i;
            // Overwrite inside the still-buffered Write Buffer: coalesce in-place and record stat
            if let Some(&prev_idx) = self.wb_index.get(&glpa) {
                self.write_buf[prev_idx].host_line = line_index;
                self.write_buf[prev_idx].host_tag = tag;
                self.write_buf[prev_idx].segment_id = segment_id;
                stats.ftl.wb_write_overwrite_4k_units += 1;
                if let Some(ss) = seg_tracker.stats_mut(segment_id) {
                    ss.ftl.wb_write_overwrite_4k_units += 1;
                }
                continue;
            }
            let idx = self.write_buf.len();
            self.write_buf.push(PendingWriteUnit {
                glpa,
                host_line: line_index,
                host_tag: tag,
                segment_id,
                valid: true,
            });
            self.wb_index.insert(glpa, idx);

            if self.wb_index.len() >= self.allocator.next_pu_units() {
                self.flush_write_buffer(line_index, tag, segment_id, exporter, stats, seg_tracker)?;
            }
        }
        Ok(())
    }

    /// Flush the write buffer as one full Die Multi-plane PU.
    ///
    /// 1. FTL vertical Plane-major layout:
    ///    - Assigns buffered 4KB units in Plane order (`plane 0..planes-1`),
    ///      filling each plane's `LP -> MP -> UP` (all `pages_in_wl` pages) before moving to the next plane.
    /// 2. NFI Multi-plane TLC One-shot assembly:
    ///    - Groups the 6 planes into page-level Multi-plane transfers in `LP -> MP -> UP` order:
    ///      - Lower Page:  `(planes-1) × 8011` + `1 × 801A`
    ///      - Middle Page: `(planes-1) × 8011` + `1 × 801A`
    ///      - Upper Page:  `(planes-1) × 8011` + `1 × 8010`
    fn flush_write_buffer<E: NfiExporter>(
        &mut self,
        trigger_line: u64,
        trigger_tag: Option<u32>,
        trigger_segment_id: Option<usize>,
        exporter: &mut E,
        stats: &mut SimStats,
        seg_tracker: &mut SegmentTracker,
    ) -> Result<()> {
        if self.wb_index.is_empty() {
            self.write_buf.clear();
            return Ok(());
        }

        let alloc = self.allocator.alloc_die_pu()?;
        let planes = self.cfg.nand.planes_per_die as usize;
        let pages_in_wl = alloc.pages_in_wl as usize;
        let pu_units = planes * pages_in_wl * self.units_per_page;

        // Emit Multi-plane Block Erase when opening a new Block on this Die
        if alloc.needs_erase {
            let erase_group = self.cmd_gen.alloc_mp_group();
            if planes > 1 {
                stats.nfi.multiplane_erase_groups += 1;
                if let Some(ss) = seg_tracker.stats_mut(trigger_segment_id) {
                    ss.nfi.multiplane_erase_groups += 1;
                }
            }
            for plane in 0..planes {
                let op_type = if planes == 1 {
                    NfiOpType::SingleErase
                } else if plane + 1 < planes {
                    NfiOpType::MpEraseMid
                } else {
                    NfiOpType::MpEraseLast
                };
                let cmd = self.cmd_gen.build_cmd(
                    trigger_line,
                    trigger_tag,
                    trigger_segment_id,
                    op_type,
                    erase_group,
                    self.default_blk_type,
                    alloc.slot.ch,
                    alloc.slot.ce,
                    alloc.slot.die,
                    plane as u16,
                    alloc.superblock,
                    0,
                    0,
                    None,
                    0,
                    false,
                    false,
                );
                emit(cmd, exporter, stats, seg_tracker)?;
            }
        }

        // Compact valid buffered units and clear Write Buffer
        let raw_buf = std::mem::take(&mut self.write_buf);
        self.wb_index.clear();
        let buffered: Vec<PendingWriteUnit> = raw_buf.into_iter().filter(|u| u.valid).collect();
        let real_count = buffered.len();
        let dummy_count = pu_units.saturating_sub(real_count);
        stats.ftl.physical_prog_4k_units += pu_units as u64;
        stats.ftl.dummy_pad_4k_units += dummy_count as u64;
        stats.ftl.pu_flushed_count += 1;
        if let Some(ss) = seg_tracker.stats_mut(trigger_segment_id) {
            ss.ftl.physical_prog_4k_units += pu_units as u64;
            ss.ftl.dummy_pad_4k_units += dummy_count as u64;
            ss.ftl.pu_flushed_count += 1;
        }

        // Step 1 (FTL): Plane-major vertical packing (Plane 0: LP/MP/UP -> Plane 1: LP/MP/UP -> ...)
        #[derive(Clone, Copy)]
        struct PlanePageSlot {
            first_glpa: Option<u64>,
            real_in_page: u32,
            host_line: u64,
            host_tag: Option<u32>,
            segment_id: Option<usize>,
        }

        let mut grid = vec![
            PlanePageSlot {
                first_glpa: None,
                real_in_page: 0,
                host_line: trigger_line,
                host_tag: trigger_tag,
                segment_id: trigger_segment_id,
            };
            planes * pages_in_wl
        ];

        let mut cursor = 0usize;
        for plane in 0..planes {
            for page_in_wl in 0..pages_in_wl {
                let gppa_page = alloc.base_gppa_page + page_in_wl as u32;
                let slot = &mut grid[plane * pages_in_wl + page_in_wl];

                for offset_4k in 0..self.units_per_page {
                    if cursor < real_count {
                        let unit = buffered[cursor];
                        let gppa = Gppa::encode(
                            self.default_blk_type,
                            alloc.slot.ch,
                            alloc.slot.ce,
                            alloc.slot.die,
                            plane as u16,
                            alloc.superblock,
                            gppa_page,
                            offset_4k as u8,
                        );
                        self.l2p.set(unit.glpa, gppa);
                        if slot.first_glpa.is_none() {
                            slot.first_glpa = Some(unit.glpa);
                            slot.host_line = unit.host_line;
                            slot.host_tag = unit.host_tag;
                            slot.segment_id = unit.segment_id;
                        }
                        slot.real_in_page += 1;
                    }
                    cursor += 1;
                }
            }
        }

        // Step 2 (NFI): Group planes into Multi-plane TLC Program sequence:
        // LP: (planes-1)*8011 + 1*801A
        // MP: (planes-1)*8011 + 1*801A
        // UP: (planes-1)*8011 + 1*8010
        let mp_group = self.cmd_gen.alloc_mp_group();
        if planes > 1 {
            stats.nfi.multiplane_prog_groups += 1;
            if let Some(ss) = seg_tracker.stats_mut(trigger_segment_id) {
                ss.nfi.multiplane_prog_groups += 1;
            }
        }
        let full_sector_mask: u16 = (1u16 << self.units_per_page) - 1;

        for page_in_wl in 0..pages_in_wl {
            let gppa_page = alloc.base_gppa_page + page_in_wl as u32;
            let is_last_page_in_wl = page_in_wl + 1 == pages_in_wl;

            for plane in 0..planes {
                let slot = grid[plane * pages_in_wl + page_in_wl];
                let op_type = if plane + 1 < planes {
                    NfiOpType::MpProgMid
                } else if !is_last_page_in_wl {
                    NfiOpType::MpProgPageEnd
                } else if planes == 1 {
                    NfiOpType::SingleProg
                } else {
                    NfiOpType::MpProgLast
                };

                let is_dummy = slot.real_in_page == 0;
                let cmd = self.cmd_gen.build_cmd(
                    slot.host_line,
                    slot.host_tag,
                    slot.segment_id,
                    op_type,
                    mp_group,
                    self.default_blk_type,
                    alloc.slot.ch,
                    alloc.slot.ce,
                    alloc.slot.die,
                    plane as u16,
                    alloc.superblock,
                    gppa_page,
                    full_sector_mask,
                    slot.first_glpa,
                    slot.real_in_page,
                    false,
                    is_dummy,
                );
                emit(cmd, exporter, stats, seg_tracker)?;
            }
        }

        Ok(())
    }
}

fn emit<E: NfiExporter>(
    cmd: NfiCommand,
    exporter: &mut E,
    stats: &mut SimStats,
    seg_tracker: &mut SegmentTracker,
) -> Result<()> {
    stats.record_nfi_cmd(&cmd);
    if let Some(ss) = seg_tracker.stats_mut(cmd.segment_id) {
        ss.record_nfi_cmd(&cmd);
    }
    exporter.write_cmd(&cmd)
}
