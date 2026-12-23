pub mod config;
pub mod error;
pub mod export;
pub mod fe;
pub mod flow_control;
pub mod ftl;
pub mod nfi;
pub mod parser;
pub mod segment;
pub mod stats;

use std::cell::Cell;
use std::io::Read;
use std::path::Path;
use std::rc::Rc;

use config::SimConfig;
use error::Result;
use export::csv_exporter::CsvExporter;
use export::split_csv_exporter::SplitCsvExporter;
use export::NfiExporter;
use fe::Frontend;
use flow_control::{FlowControlExporter, TimelineSpan};
use ftl::engine::FtlEngine;
use nfi::cache_prog::CacheProgramFilter;
use parser::{HostEvent, TraceParser};
use segment::SegmentTracker;
use stats::SimStats;

/// Periodic progress snapshot emitted during streaming pipeline execution.
#[derive(Debug, Clone, Copy)]
pub struct ProgressSnapshot {
    pub host_events: u64,
    pub nfi_cmds: u64,
    pub bytes_read: u64,
    pub total_bytes: Option<u64>,
}

struct CountingReader<R: Read> {
    inner: R,
    bytes: Rc<Cell<u64>>,
}

impl<R: Read> Read for CountingReader<R> {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes.set(self.bytes.get() + n as u64);
        Ok(n)
    }
}

/// Run full streaming Host -> FE -> FTL -> NFI pipeline from a reader into any `NfiExporter`.
pub fn run_pipeline<R: Read, E: NfiExporter>(
    cfg: &SimConfig,
    reader: R,
    exporter: &mut E,
) -> Result<SimStats> {
    run_pipeline_with_progress(cfg, reader, None, exporter, |_| {})
}

/// Run full streaming pipeline while invoking `on_progress` every `PROGRESS_INTERVAL` host events.
pub fn run_pipeline_with_progress<R: Read, E: NfiExporter, F: FnMut(ProgressSnapshot)>(
    cfg: &SimConfig,
    reader: R,
    total_bytes: Option<u64>,
    exporter: &mut E,
    on_progress: F,
) -> Result<SimStats> {
    let (stats, _) = run_pipeline_with_progress_and_timeline(
        cfg,
        reader,
        total_bytes,
        exporter,
        0,
        on_progress,
    )?;
    Ok(stats)
}

/// Run full streaming pipeline and optionally capture up to `timeline_limit` flow-control
/// timeline spans for sequence/Gantt visualization in the GUI.
pub fn run_pipeline_with_progress_and_timeline<
    R: Read,
    E: NfiExporter,
    F: FnMut(ProgressSnapshot),
>(
    cfg: &SimConfig,
    reader: R,
    total_bytes: Option<u64>,
    exporter: &mut E,
    timeline_limit: usize,
    mut on_progress: F,
) -> Result<(SimStats, Vec<TimelineSpan>)> {
    const PROGRESS_INTERVAL: u64 = 10_000;

    let bytes_counter = Rc::new(Cell::new(0u64));
    let counting = CountingReader {
        inner: reader,
        bytes: Rc::clone(&bytes_counter),
    };

    let mut parser = TraceParser::from_reader_with_config(counting, cfg)?;
    let fe = Frontend::new(cfg);
    let mut ftl = FtlEngine::new(cfg.clone())?;
    let mut stats = SimStats::new(cfg);
    let mut seg_tracker = SegmentTracker::new(cfg);
    let time_unit = cfg.trace.segmentation.time_unit;
    let mut timeline = Vec::new();
    let mut cache_upgrades: Vec<Option<usize>> = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn drive<R: Read, E: NfiExporter, F: FnMut(ProgressSnapshot)>(
        parser: &mut TraceParser<CountingReader<R>>,
        fe: &Frontend,
        ftl: &mut FtlEngine,
        sink: &mut E,
        stats: &mut SimStats,
        seg_tracker: &mut SegmentTracker,
        time_unit: segment::TimeUnit,
        send_arrival: bool,
        bytes_counter: &Rc<Cell<u64>>,
        total_bytes: Option<u64>,
        on_progress: &mut F,
    ) -> Result<()> {
        while let Some(event) = parser.next_event()? {
            stats.host.total_events += 1;
            match &event {
                HostEvent::Filtered {
                    opcode, command, ..
                } => {
                    stats.record_filtered(opcode, command);
                }
                HostEvent::SkippedUnmatched => {
                    stats.host.skipped_unmatched_cmds += 1;
                }
                HostEvent::MalformedIo { .. } => {
                    stats.host.malformed_io_cmds += 1;
                }
                _ => {
                    if let Some(req) = fe.translate(&event) {
                        let send_time = match &req {
                            fe::FeRequest::Read { send_time, .. }
                            | fe::FeRequest::Write { send_time, .. }
                            | fe::FeRequest::Unmap { send_time, .. }
                            | fe::FeRequest::SyncCache { send_time, .. } => *send_time,
                        };
                        if send_arrival {
                            if let Some(raw_t) = send_time {
                                sink.set_arrival_time_us(time_unit.to_ms(raw_t) * 1000.0);
                            }
                        }
                        let seg_id = seg_tracker.assign_data_cmd(send_time);
                        if let Some(ss) = seg_tracker.stats_mut(seg_id) {
                            ss.host.total_events += 1;
                        }
                        ftl.process_request(&req, seg_id, sink, stats, seg_tracker)?;
                    }
                }
            }
            if stats.host.total_events.is_multiple_of(PROGRESS_INTERVAL) {
                on_progress(ProgressSnapshot {
                    host_events: stats.host.total_events,
                    nfi_cmds: stats.nfi.total_cmds,
                    bytes_read: bytes_counter.get(),
                    total_bytes,
                });
            }
        }
        ftl.finish(sink, stats, seg_tracker)?;
        sink.finish()?;
        Ok(())
    }

    match (cfg.nfi.flow_control.enabled, cfg.ftl.enable_cache_program) {
        (true, true) => {
            let fc_exp = FlowControlExporter::new(exporter, cfg).with_timeline_limit(timeline_limit);
            let mut cp_exp = CacheProgramFilter::new(fc_exp, cfg.nfi.opcodes.clone());
            drive(
                &mut parser,
                &fe,
                &mut ftl,
                &mut cp_exp,
                &mut stats,
                &mut seg_tracker,
                time_unit,
                true,
                &bytes_counter,
                total_bytes,
                &mut on_progress,
            )?;
            cache_upgrades = cp_exp.take_upgraded_segments();
            // Flush completed inside drive(); recover inner FlowControlExporter for stats/timeline.
            // Extract stats by reconstructing via helper: add `into_inner` on CacheProgramFilter below.
            let mut fc_exp = cp_exp.into_inner();
            stats.flow_control = Some(fc_exp.finalize_stats());
            timeline = fc_exp.take_timeline();
        }
        (true, false) => {
            let mut fc_exp =
                FlowControlExporter::new(exporter, cfg).with_timeline_limit(timeline_limit);
            drive(
                &mut parser,
                &fe,
                &mut ftl,
                &mut fc_exp,
                &mut stats,
                &mut seg_tracker,
                time_unit,
                true,
                &bytes_counter,
                total_bytes,
                &mut on_progress,
            )?;
            stats.flow_control = Some(fc_exp.finalize_stats());
            timeline = fc_exp.take_timeline();
        }
        (false, true) => {
            let mut cp_exp = CacheProgramFilter::new(exporter, cfg.nfi.opcodes.clone());
            drive(
                &mut parser,
                &fe,
                &mut ftl,
                &mut cp_exp,
                &mut stats,
                &mut seg_tracker,
                time_unit,
                false,
                &bytes_counter,
                total_bytes,
                &mut on_progress,
            )?;
            cache_upgrades = cp_exp.take_upgraded_segments();
        }
        (false, false) => {
            drive(
                &mut parser,
                &fe,
                &mut ftl,
                exporter,
                &mut stats,
                &mut seg_tracker,
                time_unit,
                false,
                &bytes_counter,
                total_bytes,
                &mut on_progress,
            )?;
        }
    }

    for seg_id in cache_upgrades {
        stats.reclassify_mp_prog_to_cache();
        if let Some(ss) = seg_tracker.stats_mut(seg_id) {
            ss.reclassify_mp_prog_to_cache();
        }
    }

    stats.finalize();
    if seg_tracker.is_enabled() {
        stats.segments = seg_tracker.finalize();
    }
    on_progress(ProgressSnapshot {
        host_events: stats.host.total_events,
        nfi_cmds: stats.nfi.total_cmds,
        bytes_read: total_bytes.unwrap_or_else(|| bytes_counter.get()),
        total_bytes,
    });
    Ok((stats, timeline))
}

/// Convenience helper for file-to-file CSV conversion (honors `trace.segmentation.split_csv_files`).
pub fn run_file_to_csv(
    cfg: &SimConfig,
    trace_path: impl AsRef<Path>,
    output_csv_path: impl AsRef<Path>,
) -> Result<SimStats> {
    let file = std::fs::File::open(trace_path)?;
    let reader = std::io::BufReader::with_capacity(256 * 1024, file);
    let include_fc = cfg.nfi.flow_control.enabled;
    if cfg.trace.segmentation.split_csv_files && cfg.trace.segmentation.mode != segment::SplitMode::None {
        let mut exporter = SplitCsvExporter::create_with_fc(output_csv_path, true, include_fc)?;
        run_pipeline(cfg, reader, &mut exporter)
    } else {
        let mut exporter = CsvExporter::create_with_fc(output_csv_path, include_fc)?;
        run_pipeline(cfg, reader, &mut exporter)
    }
}

/// Convenience helper for stats-only streaming analysis without writing a stimulus file.
pub fn run_file_stats_only(
    cfg: &SimConfig,
    trace_path: impl AsRef<Path>,
) -> Result<SimStats> {
    let file = std::fs::File::open(trace_path)?;
    let reader = std::io::BufReader::with_capacity(256 * 1024, file);
    let mut exporter = export::NullExporter;
    run_pipeline(cfg, reader, &mut exporter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Page2WlRuleConfig, validate_page2wl_rule};
    use crate::export::VecExporter;
    use crate::nfi::addr::{Gppa, Page2WlTable, WlType};
    use crate::nfi::cmd_gen::NfiOpType;

    fn sample_toml() -> &'static str {
        include_str!("../../../profiles/ymtc_x4_9070.toml")
    }

    #[test]
    fn test_page2wl_rule_single_and_hybrid_segments() {
        // Hybrid block using firmware-style arrays:
        // seg 0: pages 0..8      -> 8 SLC WLs (wl 0..8), wl_type = 0 (1 page/WL)
        // seg 1: pages 8..3080   -> 1024 TLC WLs (wl 8..1032), wl_type = 2 (3 pages/WL)
        // seg 2: pages 3080..3088 -> 2 QLC WLs (wl 1032..1034), wl_type = 3 (4 pages/WL)
        // seg 3: pages 3088..3096 -> 4 MLC WLs (wl 1034..1038), wl_type = 1 (2 pages/WL)
        let rule = Page2WlRuleConfig {
            blk_type_id: 1,
            segments: None,
            page2wl_seg: Some(vec![0, 8, 3080, 3088]),
            wltype_seg: Some(vec![0, 8, 1032, 1034]),
            wltype_list: Some(vec![0, 2, 3, 1]),
        };
        validate_page2wl_rule("hybrid", &rule, 3096).expect("hybrid rule should be valid");
        let tbl = Page2WlTable::from_config("hybrid", &rule, 3096).unwrap();

        let p0 = tbl.resolve(0);
        assert_eq!((p0.wl_type, p0.wl_idx, p0.page_offset), (WlType::Slc, 0, 0));

        let p7 = tbl.resolve(7);
        assert_eq!((p7.wl_type, p7.wl_idx, p7.page_offset), (WlType::Slc, 7, 0));

        let p8 = tbl.resolve(8);
        assert_eq!((p8.wl_type, p8.wl_idx, p8.page_offset), (WlType::Tlc, 8, 0));

        let p9 = tbl.resolve(9);
        assert_eq!((p9.wl_type, p9.wl_idx, p9.page_offset), (WlType::Tlc, 8, 1));

        let p10 = tbl.resolve(10);
        assert_eq!((p10.wl_type, p10.wl_idx, p10.page_offset), (WlType::Tlc, 8, 2));

        let p11 = tbl.resolve(11);
        assert_eq!((p11.wl_type, p11.wl_idx, p11.page_offset), (WlType::Tlc, 9, 0));

        let p3083 = tbl.resolve(3083);
        assert_eq!((p3083.wl_type, p3083.wl_idx, p3083.page_offset), (WlType::Qlc, 1032, 3));

        let p3089 = tbl.resolve(3089);
        assert_eq!((p3089.wl_type, p3089.wl_idx, p3089.page_offset), (WlType::Mlc, 1034, 1));
    }

    #[test]
    fn test_page2wl_rule_rejects_inconsistent_wl_seg() {
        let bad_rule = Page2WlRuleConfig {
            blk_type_id: 2,
            segments: None,
            page2wl_seg: Some(vec![0, 8]),
            wltype_seg: Some(vec![0, 9]), // should be 8
            wltype_list: Some(vec![0, 2]),
        };
        assert!(validate_page2wl_rule("bad", &bad_rule, 3080).is_err());

        // Segment start page >= pages_per_block must be rejected
        let oob_rule = Page2WlRuleConfig {
            blk_type_id: 3,
            segments: None,
            page2wl_seg: Some(vec![0, 3000]),
            wltype_seg: Some(vec![0, 1000]),
            wltype_list: Some(vec![2, 0]),
        };
        assert!(validate_page2wl_rule("oob", &oob_rule, 3000).is_err());

        // Tail span not divisible by wl_type+1 must be rejected
        let bad_tail = Page2WlRuleConfig {
            blk_type_id: 4,
            segments: None,
            page2wl_seg: Some(vec![0]),
            wltype_seg: Some(vec![0]),
            wltype_list: Some(vec![2]), // TLC requires multiple of 3
        };
        assert!(validate_page2wl_rule("bad_tail", &bad_tail, 10).is_err());
    }

    #[test]
    fn test_qlc_with_tlc_edge_wl_segments_config() {
        let mut toml_str = sample_toml().replace("\r\n", "\n");
        toml_str = toml_str.replace("pages_per_block = 3072", "pages_per_block = 20");
        toml_str = toml_str.replace(
            "segments = [\n  { start_page = 0, end_page = 3072, wl_type = \"TLC\" },\n]",
            "segments = [\n  { start_page = 0, end_page = 6, wl_type = \"TLC\" },\n  { start_page = 6, end_page = 14, wl_type = \"QLC\" },\n  { start_page = 14, end_page = 20, wl_type = \"TLC\" },\n]",
        );
        let cfg = SimConfig::from_toml_str(&toml_str).expect("QLC+TLC edge WL config should parse");
        // 2 TLC WLs (6 pages) + 2 QLC WLs (8 pages) + 2 TLC WLs (6 pages) = 6 WLs / 20 pages
        assert_eq!(cfg.default_total_wls().unwrap(), 6);

        let tr = nfi::addr::PageTranslator::from_config(&cfg).unwrap();
        let p0 = tr.resolve(0, 0);
        assert_eq!((p0.wl_type, p0.wl_idx, p0.page_offset), (WlType::Tlc, 0, 0));
        let p5 = tr.resolve(0, 5);
        assert_eq!((p5.wl_type, p5.wl_idx, p5.page_offset), (WlType::Tlc, 1, 2));
        let p6 = tr.resolve(0, 6);
        assert_eq!((p6.wl_type, p6.wl_idx, p6.page_offset), (WlType::Qlc, 2, 0));
        let p13 = tr.resolve(0, 13);
        assert_eq!((p13.wl_type, p13.wl_idx, p13.page_offset), (WlType::Qlc, 3, 3));
        let p14 = tr.resolve(0, 14);
        assert_eq!((p14.wl_type, p14.wl_idx, p14.page_offset), (WlType::Tlc, 4, 0));
        let p19 = tr.resolve(0, 19);
        assert_eq!((p19.wl_type, p19.wl_idx, p19.page_offset), (WlType::Tlc, 5, 2));
    }

    #[test]
    fn test_gppa_bitpack_roundtrip() {
        let g = Gppa::encode(3, 15, 7, 5, 5, 12345, 9876, 3);
        assert!(g.is_valid());
        assert_eq!(g.blk_type(), 3);
        assert_eq!(g.ch(), 15);
        assert_eq!(g.ce(), 7);
        assert_eq!(g.die(), 5);
        assert_eq!(g.plane(), 5);
        assert_eq!(g.block(), 12345);
        assert_eq!(g.page(), 9876);
        assert_eq!(g.offset_4k(), 3);
    }

    #[test]
    fn test_fe_4k_alignment_and_lun_offset() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.trace.host_sector_size_bytes = 512;
        cfg.trace.lun_offsets.insert("0x04".into(), 1000);
        let fe = Frontend::new(&cfg);

        // LBA 7 * 512 = 3584, size = 1024 -> spans [3584, 4608) -> crosses 4KB boundary (units 0 and 1)
        let cmd = parser::HostIoCmd {
            line_index: 1,
            send_time: None,
            tag: Some(1),
            lun: 4,
            opcode: parser::OP_READ_10,
            lba: 7,
            byte_size: 1024,
            chunk_raw: 2,
        };
        let (glpa_start, glpa_count) = fe.lba_to_glpa_range(&cmd);
        assert_eq!(glpa_start, 1000);
        assert_eq!(glpa_count, 2);
    }

    #[test]
    fn test_cold_read_consistency_and_plane_major_oneshot_mp_write() {
        let cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // 1. Cold read LBA 100 twice -> hits same physical location; second read is warm; AIPR_READ (0030)
        // 2. Write 288KB (72 * 4KB = 1 full 6-Plane TLC PU) starting at LBA 100:
        //    - FTL packs Plane-major: Plane 0 = LBA 100..111 (LP 100..103, MP 104..107, UP 108..111),
        //      Plane 1 = LBA 112..123, ..., Plane 5 = LBA 160..171.
        //    - NFI emits:
        //      LP: 5x 8011 + 1x 801A
        //      MP: 5x 8011 + 1x 801A
        //      UP: 5x 8011 + 1x 8010
        // 3. Read LBA 104 (Plane 0 MP) and LBA 112 (Plane 1 LP) -> verifies Plane-major L2P placement!
        let trace = "\
send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1,0x04,0x28,READ (10),100,4096,1
2,2,0x04,0x28,READ (10),100,4096,1
3,3,0x04,0x2a,WRITE (10),100,294912,72
4,4,0x04,0x28,READ (10),104,4096,1
5,5,0x04,0x28,READ (10),112,4096,1
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        assert_eq!(stats.ftl.cold_read_4k_units, 1);
        assert_eq!(stats.ftl.warm_read_4k_units, 3);
        assert_eq!(stats.ftl.pu_flushed_count, 1);
        assert_eq!(stats.ftl.dummy_pad_4k_units, 0);
        assert_eq!(stats.nfi.multiplane_read_groups, 0); // AIPR mode: no MP read

        // First two cmds are AIPR cold read + warm read at identical physical coordinates
        let r1 = &exporter.commands[0];
        let r2 = &exporter.commands[1];
        assert_eq!(r1.op_type, NfiOpType::AiprRead);
        assert_eq!(r1.nand_cmd, "0030");
        assert!(r1.is_cold_read);
        assert!(!r2.is_cold_read);
        assert_eq!(
            (r1.ch, r1.ce, r1.die, r1.plane, r1.block, r1.gppa_page),
            (r2.ch, r2.ce, r2.die, r2.plane, r2.block, r2.gppa_page)
        );

        // Next 6 cmds are Multi-plane Erase (60D1 x5 + 60D0 x1) on block 0
        let erases = &exporter.commands[2..8];
        assert_eq!(erases[0].op_type, NfiOpType::MpEraseMid);
        assert_eq!(erases[0].nand_cmd, "60D1");
        assert_eq!(erases[5].op_type, NfiOpType::MpEraseLast);
        assert_eq!(erases[5].nand_cmd, "60D0");

        // Next 18 cmds are NFI One-shot 6-Plane TLC Multi-plane Program:
        // LP: 5x 8011 + 1x 801A; MP: 5x 8011 + 1x 801A; UP: 5x 8011 + 1x 8010
        let progs = &exporter.commands[8..26];
        // Lower page (indices 0..6)
        for (i, cmd) in progs.iter().enumerate().take(5) {
            assert_eq!(cmd.op_type, NfiOpType::MpProgMid);
            assert_eq!(cmd.nand_cmd, "8011");
            assert_eq!(cmd.page_offset, 0);
            assert_eq!(cmd.plane, i as u16);
        }
        assert_eq!(progs[5].op_type, NfiOpType::MpProgPageEnd);
        assert_eq!(progs[5].nand_cmd, "801A");
        assert_eq!(progs[5].plane, 5);
        assert_eq!(progs[5].page_offset, 0);

        // Middle page (indices 6..12)
        for i in 0..5 {
            assert_eq!(progs[6 + i].op_type, NfiOpType::MpProgMid);
            assert_eq!(progs[6 + i].nand_cmd, "8011");
            assert_eq!(progs[6 + i].page_offset, 1);
        }
        assert_eq!(progs[11].op_type, NfiOpType::MpProgPageEnd);
        assert_eq!(progs[11].nand_cmd, "801A");
        assert_eq!(progs[11].page_offset, 1);

        // Upper page (indices 12..18)
        for i in 0..5 {
            assert_eq!(progs[12 + i].op_type, NfiOpType::MpProgMid);
            assert_eq!(progs[12 + i].nand_cmd, "8011");
            assert_eq!(progs[12 + i].page_offset, 2);
        }
        assert_eq!(progs[17].op_type, NfiOpType::MpProgLast);
        assert_eq!(progs[17].nand_cmd, "8010");
        assert_eq!(progs[17].page_offset, 2);

        // Verify Plane-major FTL vertical mapping:
        // LBA 104 -> Plane 0, Middle page (page_offset=1)
        let r_p0_mp = &exporter.commands[26];
        assert_eq!(r_p0_mp.op_type, NfiOpType::AiprRead);
        assert_eq!(
            (r_p0_mp.ch, r_p0_mp.ce, r_p0_mp.die, r_p0_mp.plane, r_p0_mp.block, r_p0_mp.wl_idx, r_p0_mp.page_offset),
            (0, 0, 0, 0, 0, 0, 1)
        );
        // LBA 112 -> Plane 1, Lower page (page_offset=0)
        let r_p1_lp = &exporter.commands[27];
        assert_eq!(r_p1_lp.op_type, NfiOpType::AiprRead);
        assert_eq!(
            (r_p1_lp.ch, r_p1_lp.ce, r_p1_lp.die, r_p1_lp.plane, r_p1_lp.block, r_p1_lp.wl_idx, r_p1_lp.page_offset),
            (0, 0, 0, 1, 0, 0, 0)
        );
    }

    #[test]
    fn test_write_buffer_read_hit_and_unmap() {
        let cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // Write 16KB (4 units) at LBA 500 -> stays in Write Buffer (PU is 72 units)
        // Read LBA 500..503 immediately -> must hit Write Buffer (0 NAND reads!)
        // Unmap LBA 500 -> removes from WB
        // Read LBA 500 -> now misses WB and triggers 1 cold AIPR read
        let trace = "\
send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1,0x04,0x2a,WRITE (10),500,16384,4
2,2,0x04,0x28,READ (10),500,16384,4
3,3,0x04,0x42,UNMAP,500,4096,1
4,4,0x04,0x28,READ (10),500,4096,1
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        assert_eq!(stats.ftl.wb_read_hit_4k_units, 4);
        assert_eq!(stats.ftl.cold_read_4k_units, 1);
        assert_eq!(stats.nfi.op_counts.get("AIPR_READ").copied().unwrap_or(0), 1);
    }

    #[test]
    fn test_hybrid_page2wl_allocator_and_superblock_rollover() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // Tiny hybrid block: 1 CH, 1 CE, 1 Die, 2 Planes, 4 pages/block:
        // WL 0 = SLC (page 0 -> PU = 2*1*4 = 8 units = 32KB)
        // WL 1 = TLC (pages 1..3 -> PU = 2*3*4 = 24 units = 96KB)
        cfg.nand.channels = 1;
        cfg.nand.ces_per_channel = 1;
        cfg.nand.dies_per_ce = 1;
        cfg.nand.planes_per_die = 2;
        cfg.nand.pages_per_block = 4;
        cfg.nand.blocks_per_plane = 4;
        cfg.nand.page2wl_rules.insert(
            "tlc_default".into(),
            Page2WlRuleConfig {
                blk_type_id: 0,
                segments: None,
                page2wl_seg: Some(vec![0, 1]),
                wltype_seg: Some(vec![0, 1]),
                wltype_list: Some(vec![0, 2]),
            },
        );

        // Write 32KB (8 units) -> fills SB 0 WL 0 (SLC: 8011 + 8010)
        // Write 96KB (24 units) -> fills SB 0 WL 1 (TLC: 8011+801A, 8011+801A, 8011+8010)
        // Write 16KB + SYNC -> rolls over to SB 1 WL 0 (SLC) with Erase on Block 1!
        let trace = "\
send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1,0x04,0x2a,WRITE (10),0,32768,8
2,2,0x04,0x2a,WRITE (10),100,98304,24
3,3,0x04,0x2a,WRITE (10),200,16384,4
4,4,0x04,0x35,SYNCHRONIZE CACHE (10),0,-1,0
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        assert_eq!(stats.ftl.pu_flushed_count, 3);
        assert_eq!(stats.ftl.superblocks_opened, 2);
        assert_eq!(stats.nfi.multiplane_erase_groups, 2);
        // Check SLC WL 0 generated SLC commands at gppa_page 0, TLC WL 1 at gppa_page 1..3
        assert!(exporter
            .commands
            .iter()
            .any(|c| c.block == 0 && c.wl_idx == 0 && c.wl_type == WlType::Slc && c.nand_cmd == "8010"));
        assert!(exporter
            .commands
            .iter()
            .any(|c| c.block == 0 && c.wl_idx == 1 && c.wl_type == WlType::Tlc && c.nand_cmd == "801A"));
        assert!(exporter
            .commands
            .iter()
            .any(|c| c.block == 1 && c.op_type == NfiOpType::MpEraseLast));
    }

    #[test]
    fn test_nfi_read_size_distribution_4k_8k_12k_16k() {
        let cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // Aligned 4KB, 8KB, 12KB, 16KB cold reads on distinct 16KB page boundaries (LBA multiples of 4)
        let trace = "\
send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1,0x04,0x28,READ (10),0,4096,1
2,2,0x04,0x28,READ (10),4,8192,2
3,3,0x04,0x28,READ (10),8,12288,3
4,4,0x04,0x28,READ (10),12,16384,4
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        assert_eq!(stats.nfi.read_size_dist_kb.get(&4).copied(), Some(1));
        assert_eq!(stats.nfi.read_size_dist_kb.get(&8).copied(), Some(1));
        assert_eq!(stats.nfi.read_size_dist_kb.get(&12).copied(), Some(1));
        assert_eq!(stats.nfi.read_size_dist_kb.get(&16).copied(), Some(1));
    }

    #[test]
    fn test_read_pattern_repeat_sequential_and_random() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // 1 CH, 1 CE, 1 Die, 1 Plane so consecutive 16KB reads land on page 0, page 1, page 1 (repeat), page 100 (random)
        cfg.nand.channels = 1;
        cfg.nand.ces_per_channel = 1;
        cfg.nand.dies_per_ce = 1;
        cfg.nand.planes_per_die = 1;

        let trace = "\
send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1,0x04,0x28,READ (10),0,16384,4
2,2,0x04,0x28,READ (10),4,16384,4
3,3,0x04,0x28,READ (10),4,16384,4
4,4,0x04,0x28,READ (10),400,16384,4
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        // Host: cmd1=first_touch, cmd2=sequential(0+4==4), cmd3=repeat(4==4), cmd4=random(400!=8)
        assert_eq!(stats.host.read_pattern.first_touch_cmds, 1);
        assert_eq!(stats.host.read_pattern.sequential_cmds, 1);
        assert_eq!(stats.host.read_pattern.repeat_cmds, 1);
        assert_eq!(stats.host.read_pattern.random_cmds, 1);

        // NFI: page 0 (first_touch), page 1 (0+1->seq), page 1 (1==1->repeat & global_consec), page 100 (random)
        assert_eq!(stats.nfi.read_pattern.first_touch_cmds, 1);
        assert_eq!(stats.nfi.read_pattern.sequential_next_page_cmds, 1);
        assert_eq!(stats.nfi.read_pattern.repeat_same_page_cmds, 1);
        assert_eq!(stats.nfi.read_pattern.global_consecutive_same_page_cmds, 1);
        assert_eq!(stats.nfi.read_pattern.random_cmds, 1);
    }

    #[test]
    fn test_config_validation_rejects_gppa_overflow_and_empty_opcode() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.nand.channels = 33; // exceeds 5-bit GPPA field
        assert!(cfg.validate().is_err());

        let mut cfg2 = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg2.nfi.opcodes.program_multiplane_page_end = "   ".into();
        assert!(cfg2.validate().is_err());

        // Duplicate explicit LUN offsets must be rejected
        let mut cfg3 = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg3.trace.lun_offsets.insert("0x00".into(), 0);
        cfg3.trace.lun_offsets.insert("0x04".into(), 0);
        assert!(cfg3.validate().is_err());
    }

    #[test]
    fn test_multi_lun_isolation_and_unmap_chunk_fallback_and_unmatched_skip() {
        let cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // 1. LUN 0x00 LBA 10 and LUN 0x04 LBA 10 must map to distinct GLPAs (no L2P collision)
        // 2. match=False row is skipped and counted in skipped_unmatched_cmds
        // 3. UNMAP with byte_sizes=-1 and chunksize_raw=2 falls back to 2 * 4KB = 8KB unmap
        // 4. Malformed READ with byte_sizes=-1 and chunksize_raw=0 counts in malformed_io_cmds
        let trace = "\
match,send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
True,1,1,0x00,0x28,READ (10),10,4096,1
True,2,2,0x04,0x28,READ (10),10,4096,1
False,3,3,0x04,0x28,READ (10),20,4096,1
True,4,4,0x04,0x42,UNMAP,10,-1,2
True,5,5,0x04,0x28,READ (10),30,-1,0
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        assert_eq!(stats.host.read_cmds, 2);
        assert_eq!(stats.host.unmap_cmds, 1);
        assert_eq!(stats.host.unmap_4k_units, 2);
        assert_eq!(stats.host.skipped_unmatched_cmds, 1);
        assert_eq!(stats.host.malformed_io_cmds, 1);
        // Both LUNs cold-read distinctly (if they collided, the second would be a warm read!)
        assert_eq!(stats.ftl.cold_read_4k_units, 2);
        assert_eq!(stats.ftl.warm_read_4k_units, 0);
        assert_ne!(exporter.commands[0].glpa_start, exporter.commands[1].glpa_start);
    }

    #[test]
    fn test_read_data_out_does_not_double_count_loads_and_ce_stats_populated() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.ftl.emit_read_data_out = true;
        let trace = "\
send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1,0x04,0x28,READ (10),0,4096,1
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        // Emits 1 AIPR_READ + 1 READ_DATA_OUT = 2 total commands
        assert_eq!(exporter.commands.len(), 2);
        assert_eq!(stats.nfi.total_cmds, 2);
        assert_eq!(stats.nfi.bus_data_out_cmds, 1);
        assert_eq!(stats.nfi.op_counts.get("AIPR_READ").copied(), Some(1));
        assert_eq!(stats.nfi.op_counts.get("READ_DATA_OUT").copied(), Some(1));
        // Read load & 4KB size distribution must count ONCE (not doubled by READ_DATA_OUT)
        let total_ch_ops: u64 = stats.nfi.per_channel.values().map(|v| v.total_ops).sum();
        assert_eq!(total_ch_ops + stats.nfi.bus_data_out_cmds, stats.nfi.total_cmds);
        let total_ch_reads: u64 = stats.nfi.per_channel.values().map(|v| v.read_ops).sum();
        let total_ce_reads: u64 = stats.nfi.per_ce.values().map(|v| v.read_ops).sum();
        assert_eq!(total_ch_reads, 1);
        assert_eq!(total_ce_reads, 1);
        assert_eq!(stats.nfi.per_ce.len(), 4); // 2 CH * 2 CE
        assert_eq!(stats.nfi.read_size_dist_kb.get(&4).copied(), Some(1));
    }

    #[test]
    fn test_cold_read_matches_plane_major_vertical_layout() {
        let cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // Sequential 48KB cold read (12 * 4KB = 3 * 16KB pages starting at aligned LBA 0):
        // Under Plane-major vertical layout, all 3 pages (LP/MP/UP) must land on the SAME Plane (Plane 0)
        // on pages 0, 1, 2 (WL 0), producing 1 random + 2 sequential_next_page reads!
        let trace = "\
send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1,0x00,0x28,READ (10),0,49152,12
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        assert_eq!(exporter.commands.len(), 3);
        for (idx, cmd) in exporter.commands.iter().enumerate() {
            assert_eq!(cmd.plane, 0);
            assert_eq!(cmd.wl_idx, 0);
            assert_eq!(cmd.page_offset, idx as u8);
        }
        assert_eq!(stats.nfi.read_pattern.sequential_next_page_cmds, 2);
    }

    #[test]
    fn test_hybrid_cold_read_is_bijective_zero_aliasing() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // Hybrid block: 1 CH, 1 CE, 1 Die, 2 Planes, 4 pages/block:
        // WL 0 = SLC (page 0 -> 2 pages/SB-WL)
        // WL 1 = TLC (pages 1..3 -> 6 pages/SB-WL)
        // Total unique 16KB pages per Superblock = 8
        cfg.nand.channels = 1;
        cfg.nand.ces_per_channel = 1;
        cfg.nand.dies_per_ce = 1;
        cfg.nand.planes_per_die = 2;
        cfg.nand.pages_per_block = 4;
        cfg.nand.blocks_per_plane = 4;
        cfg.nand.page2wl_rules.insert(
            "tlc_default".into(),
            Page2WlRuleConfig {
                blk_type_id: 0,
                segments: None,
                page2wl_seg: Some(vec![0, 1]),
                wltype_seg: Some(vec![0, 1]),
                wltype_list: Some(vec![0, 2]),
            },
        );

        let translator = nfi::addr::PageTranslator::from_config(&cfg).unwrap();
        let alloc = ftl::allocator::SuperblockAllocator::new(&cfg, translator);
        let mut seen = std::collections::HashSet::new();
        for p in 0..8u64 {
            let gppa = alloc.deterministic_cold_gppa(p * 4);
            let key = (gppa.ch(), gppa.ce(), gppa.die(), gppa.plane(), gppa.block(), gppa.page());
            assert!(seen.insert(key), "aliasing detected for logical page {p} -> {key:?}");
        }
        assert_eq!(seen.len(), 8);
    }

    #[test]
    fn test_giant_unmap_wb_overwrite_dropped_tail_and_tsv_hex_suffix() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.ftl.flush_pad_dummy = false;

        // Tab-separated TXT with `2Ah`/`28h`/`42h` hex-suffix opcodes:
        // 1. Write 16KB at LBA 10..13
        // 2. Overwrite 8KB at LBA 10..11 in Write Buffer -> wb_write_overwrite_4k = 2
        // 3. Giant 64GB UNMAP (16,777,216 * 4KB) starting at LBA 0 -> finishes instantly, clears WB + L2P
        // 4. Write 4KB at LBA 500 -> stays unflushed at EOF because flush_pad_dummy = false -> dropped_wb_4k = 1
        let tsv = "\
send_line_index\ttag\tlun\topcode\tcommand\tLBA\tbyte_sizes\tchunksize_raw
1\t1\t0x04\t2Ah\tWRITE (10)\t10\t16384\t4
2\t2\t0x04\t2Ah\tWRITE (10)\t10\t8192\t2
3\t3\t0x04\t42h\tUNMAP\t0\t68719476736\t16777216
4\t4\t0x04\t2Ah\tWRITE (10)\t500\t4096\t1
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, tsv.as_bytes(), &mut exporter).unwrap();

        assert_eq!(stats.host.write_cmds, 3);
        assert_eq!(stats.host.unmap_cmds, 1);
        assert_eq!(stats.ftl.wb_write_overwrite_4k_units, 2);
        assert_eq!(stats.ftl.dropped_wb_4k_units, 1);
        assert_eq!(stats.ftl.l2p_allocated_chunks, 0);
    }

    #[test]
    fn test_write_amplification_and_progress_bytes() {
        let cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        // Write 144KB (36 * 4KB) -> SYNC pads to 288KB (72 * 4KB) -> WA = 2.0
        let trace = "\
send_line_index,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1,0x04,0x2a,WRITE (10),0,147456,36
2,2,0x04,0x35,SYNCHRONIZE CACHE (10),0,-1,0
";
        let total = trace.len() as u64;
        let mut last_snap = None;
        let mut exporter = VecExporter::default();
        let stats = run_pipeline_with_progress(&cfg, trace.as_bytes(), Some(total), &mut exporter, |s| {
            last_snap = Some(s);
        })
        .unwrap();

        assert!((stats.ftl.write_amplification - 2.0).abs() < 1e-6);
        let snap = last_snap.unwrap();
        assert_eq!(snap.bytes_read, total);
        assert_eq!(snap.total_bytes, Some(total));
    }

    #[test]
    fn test_idle_gap_segmentation_continuous_ftl_state() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.trace.segmentation.mode = segment::SplitMode::IdleGap;
        cfg.trace.segmentation.time_unit = segment::TimeUnit::Seconds;
        cfg.trace.segmentation.idle_gap_ms = 200.0;

        // Burst 0 (t=10.000..10.050): Write 288KB (72 units) -> triggers Erase + 18 Prog cmds in Seg 0
        // Idle gap of 500ms (10.050 -> 10.550) splits to Seg 1!
        // Background DME_SET at t=10.300 must NOT break idle-gap detection.
        // Burst 1 (t=10.550..10.600): Read LBA 100 -> must hit WARM L2P written in Seg 0 (proving continuous FTL state!)
        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,10.000,1,0x04,0x2a,WRITE (10),100,294912,72
2,10.300,,,0x2,DME_SET,,,
3,10.550,2,0x04,0x28,READ (10),100,4096,1
4,10.600,3,0x04,0x28,READ (10),104,4096,1
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        assert_eq!(stats.segments.len(), 2);
        // Seg 0: 1 write (Erase 6 + Prog 18 = 24 NFI cmds)
        assert_eq!(stats.segments[0].segment_id, 0);
        assert_eq!(stats.segments[0].stats.host.write_cmds, 1);
        assert_eq!(stats.segments[0].stats.nfi.total_cmds, 24);
        // Seg 1: 2 warm reads hitting data written in Seg 0!
        assert_eq!(stats.segments[1].segment_id, 1);
        assert_eq!(stats.segments[1].stats.host.read_cmds, 2);
        assert_eq!(stats.segments[1].stats.ftl.warm_read_4k_units, 2);
        assert_eq!(stats.segments[1].stats.ftl.cold_read_4k_units, 0);
        assert!(exporter.commands.iter().take(24).all(|c| c.segment_id == Some(0)));
        assert!(exporter.commands.iter().skip(24).all(|c| c.segment_id == Some(1)));
    }

    #[test]
    fn test_manual_ranges_segmentation() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.trace.segmentation.mode = segment::SplitMode::ManualRanges;
        cfg.trace.segmentation.time_unit = segment::TimeUnit::Seconds;
        cfg.trace.segmentation.manual_ranges =
            segment::parse_manual_ranges_str("362.0~362.5, 363.5～364.0").unwrap();

        // t=362.10 -> Seg 0; t=363.00 -> outside ranges (None); t=363.80 -> Seg 1
        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,362.10,1,0x04,0x28,READ (10),0,4096,1
2,363.00,2,0x04,0x28,READ (10),4,4096,1
3,363.80,3,0x04,0x28,READ (10),8,4096,1
";
        let mut exporter = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exporter).unwrap();

        assert_eq!(stats.host.read_cmds, 3);
        assert_eq!(stats.segments.len(), 2);
        assert_eq!(stats.segments[0].stats.host.read_cmds, 1);
        assert_eq!(stats.segments[1].stats.host.read_cmds, 1);
        assert_eq!(exporter.commands[0].segment_id, Some(0));
        assert_eq!(exporter.commands[1].segment_id, None);
        assert_eq!(exporter.commands[2].segment_id, Some(1));
    }

    #[test]
    fn test_flow_control_die_cap_mp_write_and_timing_corners() {
        // Test typical corner (tR=22, tPROG=335, tBERS=7000) vs max corner (tR=23, tPROG=700, tBERS=16000)
        // with max_global_cmds=256 and max_die_cmds=18 (exact size of one 6-plane TLC MP write group).
        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,10.000000,1,0x04,0x2a,WRITE (10),0,294912,72
2,10.000000,2,0x04,0x28,READ (10),1000,524288,128
";
        let mut cfg_typ = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg_typ.nfi.flow_control.enabled = true;
        cfg_typ.nfi.flow_control.array_timing_blocks_issue = true;
        cfg_typ.nfi.flow_control.max_global_cmds = 256;
        cfg_typ.nfi.flow_control.max_die_cmds = 18;
        cfg_typ.nfi.flow_control.timing_corner = flow_control::TimingCorner::Typical;

        let mut exp_typ = VecExporter::default();
        let stats_typ = run_pipeline(&cfg_typ, trace.as_bytes(), &mut exp_typ).unwrap();
        let fc_typ = stats_typ.flow_control.as_ref().unwrap();
        assert_eq!(fc_typ.t_r_us, 22.0);
        assert_eq!(fc_typ.t_prog_us, 335.0);
        assert_eq!(fc_typ.t_bers_us, 7000.0);
        assert!(fc_typ.peak_global_inflight <= 256);
        // Erase (6) + MP Prog (18) + Read (33) -> must complete with zero deadlock and parallel overlap
        assert_eq!(exp_typ.commands.len(), stats_typ.nfi.total_cmds as usize);
        assert!(fc_typ.hidden_busy_us > 0.0, "expected same-CH/cross-CH interleave hiding");
        assert!(fc_typ.effective_parallelism > 1.0);
        // Die 0 received Erase (6) + MP Prog (18) = 24 slots > max_die_cmds(18) -> must stall until Erase finishes at 7000us!
        assert!(fc_typ.die_stall_count > 0, "expected die stall when 18-row prog follows 6-row erase");
        assert!(fc_typ.max_wait_us >= 7000.0);
        // Verify MP write commands all share the same done_us = issue_us + 335us
        let prog_cmds: Vec<_> = exp_typ
            .commands
            .iter()
            .filter(|c| c.op_type.as_str().starts_with("MP_PROG"))
            .collect();
        assert_eq!(prog_cmds.len(), 18);
        let p0 = prog_cmds[0];
        for p in &prog_cmds {
            assert_eq!(p.issue_us, p0.issue_us);
            assert_eq!(p.done_us, p0.done_us);
            assert!((p.done_us.unwrap() - p.issue_us.unwrap() - 335.0).abs() < 1e-6);
        }

        // Max corner must scale tPROG to 700us and tBERS to 16000us
        let mut cfg_max = cfg_typ.clone();
        cfg_max.nfi.flow_control.timing_corner = flow_control::TimingCorner::Max;
        let mut exp_max = VecExporter::default();
        let stats_max = run_pipeline(&cfg_max, trace.as_bytes(), &mut exp_max).unwrap();
        let fc_max = stats_max.flow_control.as_ref().unwrap();
        assert_eq!(fc_max.t_r_us, 23.0);
        assert_eq!(fc_max.t_prog_us, 700.0);
        assert_eq!(fc_max.t_bers_us, 16000.0);
        assert!(fc_max.max_wait_us >= 16000.0);
    }

    #[test]
    fn test_flow_control_2ch_parallel_and_configurable_timings() {
        // Two channels (CH0, CH1) issuing independent AIPR reads simultaneously must hide latency across CHs.
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.nfi.flow_control.enabled = true;
        cfg.nfi.flow_control.array_timing_blocks_issue = true;
        cfg.nfi.flow_control.max_global_cmds = 512;
        cfg.nfi.flow_control.max_die_cmds = 18;
        cfg.nfi.flow_control.t_r_typ_us = 30.0; // custom configurable tR
        cfg.nfi.flow_control.bus_xfer_read_us = 2.0;

        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1.000000,1,0x04,0x28,READ (10),0,524288,128
";
        let mut exp = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exp).unwrap();
        let fc = stats.flow_control.as_ref().unwrap();
        assert_eq!(fc.max_global_cmds, 512);
        assert_eq!(fc.t_r_us, 30.0);
        assert_eq!(fc.per_channel.len(), 2);
        assert!(fc.per_channel[0].issued_cmds > 0 && fc.per_channel[1].issued_cmds > 0);
        // Both channels must start their very first command at t=0.0 us in parallel!
        let ch0_first = exp.commands.iter().find(|c| c.ch == 0).unwrap().issue_us.unwrap();
        let ch1_first = exp.commands.iter().find(|c| c.ch == 1).unwrap().issue_us.unwrap();
        assert_eq!(ch0_first, 0.0);
        assert_eq!(ch1_first, 0.0);
        assert!(fc.effective_parallelism > 2.0);
    }

    #[test]
    fn test_flow_control_csv_columns_and_custom_die_cap_no_deadlock() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.nfi.flow_control.enabled = true;
        cfg.nfi.flow_control.array_timing_blocks_issue = true;
        // Intentionally smaller than 18-row MP write group to verify deadlock-free admission guard.
        cfg.nfi.flow_control.max_die_cmds = 10;
        cfg.ftl.erase_on_new_block = false;

        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,5.000000,1,0x04,0x2a,WRITE (10),0,294912,72
2,5.001000,2,0x04,0x28,READ (10),0,4096,1
";
        let mut buf = Vec::new();
        {
            let mut csv_exp = export::csv_exporter::CsvExporter::new_with_fc(&mut buf, true).unwrap();
            let stats = run_pipeline(&cfg, trace.as_bytes(), &mut csv_exp).unwrap();
            assert_eq!(stats.nfi.total_cmds, 19);
        }
        let text = String::from_utf8(buf).unwrap();
        let mut lines = text.lines();
        let header = lines.next().unwrap();
        assert!(header.ends_with(",segment_id,cmd_source,issue_us,done_us,fc_wait_us"));
        assert_eq!(header.split(',').count(), 25);
        assert_eq!(lines.count(), 19);
    }

    #[test]
    fn test_cmd_source_host_vs_ftl_classification() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.nfi.flow_control.enabled = true;
        cfg.ftl.erase_on_new_block = true;
        cfg.ftl.flush_pad_dummy = true;

        // Write 16KB (4x4K) + SYNC -> triggers 6 Erase (FTL) + 1 real Prog (HOST) + 17 Dummy Prog (FTL)
        // Plus 1 cold Read (HOST)
        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1.000000,1,0x04,0x2a,WRITE (10),0,16384,4
2,1.001000,2,0x04,0x35,SYNCHRONIZE CACHE (10),0,-1,0
3,1.002000,3,0x04,0x28,READ (10),1000,4096,1
";
        let mut exp = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exp).unwrap();
        assert_eq!(stats.nfi.total_cmds, 25);
        assert_eq!(stats.nfi.host_cmds, 2); // 1 real prog + 1 cold read
        assert_eq!(stats.nfi.ftl_cmds, 23); // 6 erase + 17 dummy prog
        assert_eq!(stats.nfi.ftl_erase_cmds, 6);
        assert_eq!(stats.nfi.ftl_dummy_prog_cmds, 17);

        let fc = stats.flow_control.as_ref().unwrap();
        assert_eq!(fc.host.issued_cmds, 2);
        assert_eq!(fc.ftl.issued_cmds, 23);
        assert_eq!(fc.ftl.sum_array_busy_us, 7000.0); // erase tBERS goes to FTL
        assert_eq!(fc.host.sum_array_busy_us, 335.0 + 22.0); // mixed MP prog + cold read go to HOST
    }

    #[test]
    fn test_flow_control_per_die_channels_and_independent_backpressure() {
        use export::NfiExporter;
        use nfi::addr::WlType;
        use nfi::cmd_gen::{CmdSource, NfiCommand, NfiOpType};

        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.nfi.flow_control.enabled = true;
        cfg.nfi.flow_control.array_timing_blocks_issue = true;
        cfg.nfi.flow_control.max_global_cmds = 256;
        cfg.nfi.flow_control.max_die_channel_depth = 64;
        cfg.nfi.flow_control.max_die_cmds = 18;
        cfg.nfi.flow_control.use_send_time = true;

        let make_cmd = |seq_id: u64, ch: u16, ce: u16, die: u16, plane: u16| NfiCommand {
            seq_id,
            host_line: seq_id,
            host_tag: Some(seq_id as u32),
            op_type: NfiOpType::AiprRead,
            mp_group_id: seq_id,
            ch,
            ce,
            die,
            plane,
            block: 0,
            gppa_page: 0,
            wl_type: WlType::Tlc,
            wl_idx: 0,
            page_offset: 0,
            sector_mask: 0x1,
            nand_cmd: "0030".to_string(),
            glpa_start: Some(seq_id),
            glpa_count: 1,
            is_cold_read: false,
            is_dummy: false,
            segment_id: None,
            cmd_source: CmdSource::Host,
            issue_us: None,
            done_us: None,
            fc_wait_us: None,
        };

        let inner = VecExporter::default();
        let mut fc_exp = flow_control::FlowControlExporter::new(inner, &cfg);
        fc_exp.set_arrival_time_us(0.0);

        // Burst 100 AIPR reads to Die 0 (CH0_CE0_D0): exceeds NFI die cap 18 AND FTL channel depth 64
        for i in 1..=100 {
            fc_exp.write_cmd(&make_cmd(i, 0, 0, 0, (i % 6) as u16)).unwrap();
        }
        // Immediately follow with 10 AIPR reads to Die 1 (CH1_CE0_D0) at the same arrival timestamp
        for i in 101..=110 {
            fc_exp.write_cmd(&make_cmd(i, 1, 0, 0, (i % 6) as u16)).unwrap();
        }
        fc_exp.finish().unwrap();

        let stats = fc_exp.finalize_stats();
        let out = fc_exp.into_inner();
        assert_eq!(out.commands.len(), 110);
        // 2 * 2 * 2 = 8 independent Die channels, each depth 64
        assert_eq!(stats.num_die_channels, 8);
        assert_eq!(stats.max_die_channel_depth, 64);

        // Die 0 must hit FTL channel depth cap (64) and record channel stalls
        let d0 = stats.per_die.iter().find(|d| d.die_label == "CH0_CE0_D0").unwrap();
        assert_eq!(d0.peak_ch_depth, 64);
        assert!(d0.ch_stall_count > 0);
        assert!(d0.ch_wait_us > 0.0);
        assert_eq!(d0.peak_inflight, 18);

        // Die 1 must NOT be blocked by Die 0's full channel — issued immediately at t=0.0 us!
        let d1 = stats.per_die.iter().find(|d| d.die_label == "CH1_CE0_D0").unwrap();
        assert_eq!(d1.ch_stall_count, 0);
        assert_eq!(d1.wait_us, 0.0);
        let d1_first = out.commands.iter().find(|c| c.seq_id == 101).unwrap();
        assert_eq!(d1_first.issue_us, Some(0.0));

        // Strict FIFO preserved within Die 0
        let d0_seqs: Vec<u64> = out
            .commands
            .iter()
            .filter(|c| c.ch == 0 && c.ce == 0 && c.die == 0)
            .map(|c| c.seq_id)
            .collect();
        let expected: Vec<u64> = (1..=100).collect();
        assert_eq!(d0_seqs, expected);

        // Wait-time conservation: total_wait == ftl_ch_wait + nfi_wait
        assert!((stats.total_wait_us - (stats.ftl_ch_wait_us + stats.nfi_wait_us)).abs() < 1e-6);

        // Verify max_die_cmds == 0 disables extra per-Die NFI in-flight cap while keeping global 256 + ch 64
        let mut cfg_no_die_cap = cfg.clone();
        cfg_no_die_cap.nfi.flow_control.max_die_cmds = 0;
        let mut fc_exp2 = flow_control::FlowControlExporter::new(VecExporter::default(), &cfg_no_die_cap);
        fc_exp2.set_arrival_time_us(0.0);
        for i in 1..=100 {
            fc_exp2.write_cmd(&make_cmd(i, 0, 0, 0, (i % 6) as u16)).unwrap();
        }
        fc_exp2.finish().unwrap();
        let s2 = fc_exp2.finalize_stats();
        assert_eq!(s2.die_stall_count, 0);
        assert_eq!(s2.peak_global_inflight, 100);
    }

    #[test]
    fn test_flow_control_bus_gating_stall_breakdown_and_bounded_burst() {
        use export::NfiExporter;
        use nfi::addr::WlType;
        use nfi::cmd_gen::{CmdSource, NfiCommand, NfiOpType};

        let make_cmd = |seq_id: u64, ch: u16, ce: u16, die: u16| NfiCommand {
            seq_id,
            host_line: seq_id,
            host_tag: Some(seq_id as u32),
            op_type: NfiOpType::AiprRead,
            mp_group_id: seq_id,
            ch,
            ce,
            die,
            plane: (seq_id % 6) as u16,
            block: 0,
            gppa_page: 0,
            wl_type: WlType::Tlc,
            wl_idx: 0,
            page_offset: 0,
            sector_mask: 0x1,
            nand_cmd: "0030".to_string(),
            glpa_start: Some(seq_id),
            glpa_count: 1,
            is_cold_read: false,
            is_dummy: false,
            segment_id: None,
            cmd_source: CmdSource::Host,
            issue_us: None,
            done_us: None,
            fc_wait_us: None,
        };

        // 1. Strict physical CH bus gating + aligned sum_total_busy_us (array + bus)
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.nfi.flow_control.enabled = true;
        cfg.nfi.flow_control.array_timing_blocks_issue = true;
        cfg.nfi.flow_control.use_send_time = false;
        cfg.nfi.flow_control.t_r_typ_us = 20.0;
        cfg.nfi.flow_control.bus_xfer_read_us = 5.0;
        cfg.nfi.flow_control.max_global_cmds = 256;
        cfg.nfi.flow_control.max_die_channel_depth = 64;
        cfg.nfi.flow_control.max_die_cmds = 18;

        let mut fc_exp = flow_control::FlowControlExporter::new(VecExporter::default(), &cfg);
        // Two reads on CH0 (same bus, different Dies) must serialize bus start at 0.0 and 5.0 us.
        fc_exp.write_cmd(&make_cmd(1, 0, 0, 0)).unwrap();
        fc_exp.write_cmd(&make_cmd(2, 0, 0, 1)).unwrap();
        // One read on CH1 starts independently at 0.0 us.
        fc_exp.write_cmd(&make_cmd(3, 1, 0, 0)).unwrap();
        fc_exp.finish().unwrap();
        let s = fc_exp.finalize_stats();
        let out = fc_exp.into_inner();
        let c1 = out.commands.iter().find(|c| c.seq_id == 1).unwrap();
        let c2 = out.commands.iter().find(|c| c.seq_id == 2).unwrap();
        let c3 = out.commands.iter().find(|c| c.seq_id == 3).unwrap();
        assert_eq!(c1.issue_us, Some(0.0));
        assert_eq!(c2.issue_us, Some(5.0));
        assert_eq!(c3.issue_us, Some(0.0));
        assert_eq!(s.sum_array_busy_us, 60.0);
        assert_eq!(s.sum_bus_busy_us, 15.0);
        assert_eq!(s.sum_total_busy_us, 75.0);
        assert_eq!(s.active_busy_span_us, 30.0); // [0, 30]
        assert_eq!(s.hidden_busy_us, 45.0); // 75 - 30
        // Waiting solely on busy CH bus must NOT charge global or Die slot stalls.
        assert_eq!(s.global_stall_count, 0);
        assert_eq!(s.die_stall_count, 0);

        // 2. Massive burst (> 2048 groups) with use_send_time = false must drain smoothly & attribute stalls accurately
        let mut cfg_burst = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg_burst.nfi.flow_control.enabled = true;
        cfg_burst.nfi.flow_control.array_timing_blocks_issue = true;
        cfg_burst.nfi.flow_control.use_send_time = false;
        cfg_burst.nfi.flow_control.max_global_cmds = 256;
        cfg_burst.nfi.flow_control.max_die_channel_depth = 64;
        cfg_burst.nfi.flow_control.max_die_cmds = 18;
        let mut fc_burst =
            flow_control::FlowControlExporter::new(VecExporter::default(), &cfg_burst);
        for i in 1..=2500u64 {
            fc_burst.write_cmd(&make_cmd(i, 0, 0, 0)).unwrap();
        }
        fc_burst.finish().unwrap();
        let sb = fc_burst.finalize_stats();
        let out_b = fc_burst.into_inner();
        assert_eq!(out_b.commands.len(), 2500);
        assert_eq!(sb.host.ch_stall_count, sb.ftl_ch_stall_count);
        assert_eq!(sb.host.global_stall_count, sb.global_stall_count);
        assert_eq!(sb.host.die_stall_count, sb.die_stall_count);
        assert!(sb.ftl_ch_stall_count > 0);
        assert!(sb.die_stall_count > 0);
    }

    #[test]
    fn test_partial_read_4k_8k_vs_12k_16k_and_timing() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.ftl.enable_partial_read = true;
        cfg.nfi.flow_control.enabled = true;
        cfg.nfi.flow_control.t_r_partial_typ_us = 15.0;
        cfg.nfi.flow_control.t_r_typ_us = 22.0;

        // 4KB (1 unit), 8KB (2 units), 12KB (3 units), 16KB (4 units) on distinct cold pages
        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1.000000,1,0x04,0x28,READ (10),0,4096,1
2,1.001000,2,0x04,0x28,READ (10),100,8192,2
3,1.002000,3,0x04,0x28,READ (10),200,12288,3
4,1.003000,4,0x04,0x28,READ (10),300,16384,4
";
        let mut exp = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exp).unwrap();
        assert_eq!(stats.nfi.partial_read_cmds, 2);
        assert_eq!(stats.nfi.op_counts.get("PARTIAL_READ").copied().unwrap_or(0), 2);
        assert_eq!(stats.nfi.op_counts.get("AIPR_READ").copied().unwrap_or(0), 2);

        let r4 = exp.commands.iter().find(|c| c.host_line == 1).unwrap();
        let r8 = exp.commands.iter().find(|c| c.host_line == 2).unwrap();
        let r12 = exp.commands.iter().find(|c| c.host_line == 3).unwrap();
        let r16 = exp.commands.iter().find(|c| c.host_line == 4).unwrap();
        assert_eq!(r4.op_type, nfi::cmd_gen::NfiOpType::PartialRead);
        assert_eq!(r8.op_type, nfi::cmd_gen::NfiOpType::PartialRead);
        assert_eq!(r12.op_type, nfi::cmd_gen::NfiOpType::AiprRead);
        assert_eq!(r16.op_type, nfi::cmd_gen::NfiOpType::AiprRead);
        assert_eq!(r4.done_us.unwrap() - r4.issue_us.unwrap(), 15.0);
        assert_eq!(r8.done_us.unwrap() - r8.issue_us.unwrap(), 15.0);
        assert_eq!(r12.done_us.unwrap() - r12.issue_us.unwrap(), 22.0);
        assert_eq!(r16.done_us.unwrap() - r16.issue_us.unwrap(), 22.0);
    }

    #[test]
    fn test_cache_program_chaining_tcbsy_and_sync_flush() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.nand.channels = 1;
        cfg.nand.ces_per_channel = 1;
        cfg.nand.dies_per_ce = 1; // 1 Die so consecutive 288KB PUs hit same Die, same Block, WL0 -> WL1 -> WL2
        cfg.ftl.erase_on_new_block = false;
        cfg.ftl.enable_cache_program = true;
        cfg.nfi.flow_control.enabled = true;
        cfg.nfi.flow_control.t_cbsy_typ_us = 15.0;
        cfg.nfi.flow_control.t_prog_typ_us = 335.0;

        // 3 full PUs (3 * 288KB = 864KB = 216x4K) + SYNC -> WL0(8015), WL1(8015), WL2(8010)
        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1.000000,1,0x04,0x2a,WRITE (10),0,884736,216
2,1.001000,2,0x04,0x35,SYNCHRONIZE CACHE (10),0,-1,0
";
        let mut exp = VecExporter::default();
        let stats = run_pipeline(&cfg, trace.as_bytes(), &mut exp).unwrap();
        assert_eq!(stats.nfi.multiplane_prog_groups, 3);
        assert_eq!(stats.nfi.cache_prog_groups, 2);
        assert_eq!(stats.nfi.op_counts.get("MP_PROG_CACHE").copied().unwrap_or(0), 2);
        assert_eq!(stats.nfi.op_counts.get("MP_PROG_LAST").copied().unwrap_or(0), 1);

        let cache_cmds: Vec<_> = exp
            .commands
            .iter()
            .filter(|c| c.op_type == nfi::cmd_gen::NfiOpType::MpProgCache)
            .collect();
        let last_cmds: Vec<_> = exp
            .commands
            .iter()
            .filter(|c| c.op_type == nfi::cmd_gen::NfiOpType::MpProgLast)
            .collect();
        assert_eq!(cache_cmds.len(), 2);
        assert_eq!(last_cmds.len(), 1);
        assert_eq!(cache_cmds[0].nand_cmd, "8015");
        assert_eq!(last_cmds[0].nand_cmd, "8010");
        assert_eq!(cache_cmds[0].done_us.unwrap() - cache_cmds[0].issue_us.unwrap(), 15.0);
        assert_eq!(last_cmds[0].done_us.unwrap() - last_cmds[0].issue_us.unwrap(), 335.0);
    }

    #[test]
    fn test_passive_observe_mode_no_blocking_timeline_and_inferred_policy() {
        let mut cfg = SimConfig::from_toml_str(sample_toml()).unwrap();
        cfg.nand.channels = 1;
        cfg.nand.ces_per_channel = 1;
        cfg.nand.dies_per_ce = 1;
        cfg.ftl.erase_on_new_block = true;
        cfg.nfi.flow_control.enabled = true;
        assert!(!cfg.nfi.flow_control.array_timing_blocks_issue); // default passive observe mode

        // Erase (tBERS=7000us) + Write (tPROG=335us) + Read (tR=22us) all arriving within 100us
        let trace = "\
send_line_index,send_time,tag,lun,opcode,command,LBA,byte_sizes,chunksize_raw
1,1.000000,1,0x04,0x2a,WRITE (10),0,294912,72
2,1.000050,2,0x04,0x28,READ (10),1000,4096,1
";
        let mut exp = VecExporter::default();
        let (stats, timeline) = run_pipeline_with_progress_and_timeline(
            &cfg,
            trace.as_bytes(),
            None,
            &mut exp,
            100,
            |_| {},
        )
        .unwrap();
        let fc = stats.flow_control.as_ref().unwrap();
        // Non-blocking: ZERO stalls and ZERO wait time despite tBERS = 7ms and tPROG = 335us!
        assert_eq!(fc.global_stall_count, 0);
        assert_eq!(fc.die_stall_count, 0);
        assert_eq!(fc.ftl_ch_stall_count, 0);
        assert_eq!(fc.total_wait_us, 0.0);
        assert_eq!(fc.inferred_policy.mode, "passive_observe");
        assert!(fc.inferred_policy.same_die_read_during_erase >= 1);
        assert!(fc.inferred_policy.same_die_read_during_prog >= 1);
        assert!(fc.inferred_policy.same_die_write_during_erase >= 1);
        assert!(!fc.inferred_policy.recommendations.is_empty());
        // Timeline captures Erase + Prog + Read = 3 groups
        assert_eq!(timeline.len(), 3);
        assert_eq!(timeline[0].done_us - timeline[0].issue_us, 7000.0);
        assert_eq!(timeline[1].done_us - timeline[1].issue_us, 335.0);
        assert_eq!(timeline[2].done_us - timeline[2].issue_us, 22.0);
    }
}
