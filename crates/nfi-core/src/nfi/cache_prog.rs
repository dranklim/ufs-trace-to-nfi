use std::collections::HashMap;

use crate::config::OpcodeConfig;
use crate::error::Result;
use crate::export::NfiExporter;
use crate::nfi::addr::WlType;
use crate::nfi::cmd_gen::{NfiCommand, NfiOpCategory, NfiOpType};

type DieKey = (u16, u16, u16);

struct PendingProg {
    cmds: Vec<NfiCommand>,
    block: u32,
    wl_idx: u32,
}

/// Returns whether `prev` (a held `MP_PROG` group on the same Die) can be upgraded from
/// `8010` (`MP_PROG_LAST`) to `8015` (`MP_PROG_CACHE`) because `next` continues on the same Die.
///
/// Current placeholder condition (easy to refine as hardware rules expand):
/// - Same Die (enforced by caller's per-Die map)
/// - Same Block
/// - Different WL
#[inline]
fn can_chain_cache_prog(prev: &PendingProg, next: &PendingProg) -> bool {
    prev.block == next.block && prev.wl_idx != next.wl_idx
}

/// Per-Die Cache Program rewriter placed between `FtlEngine` and downstream exporters.
///
/// Holds the latest `MP_PROG` group per Die independently (cross-Die ordering is intentionally
/// not constrained). When the next chainable `MP_PROG` arrives on the same Die, the held group's
/// terminating `8010` (`MP_PROG_LAST`) is upgraded to `8015` (`MP_PROG_CACHE`).
/// Flushes held groups as normal `8010` on `SYNC` (`flush_barrier`), EOF (`finish`),
/// any Read/Erase/SingleProg on that Die, or a non-chainable `MP_PROG` (e.g. different Block).
pub struct CacheProgramFilter<E: NfiExporter> {
    inner: E,
    opcodes: OpcodeConfig,
    staging_prog: HashMap<u64, Vec<NfiCommand>>,
    pending_by_die: HashMap<DieKey, PendingProg>,
    upgraded_seg_ids: Vec<Option<usize>>,
}

impl<E: NfiExporter> CacheProgramFilter<E> {
    pub fn new(inner: E, opcodes: OpcodeConfig) -> Self {
        Self {
            inner,
            opcodes,
            staging_prog: HashMap::new(),
            pending_by_die: HashMap::new(),
            upgraded_seg_ids: Vec::new(),
        }
    }

    pub fn take_upgraded_segments(&mut self) -> Vec<Option<usize>> {
        std::mem::take(&mut self.upgraded_seg_ids)
    }

    pub fn into_inner(self) -> E {
        self.inner
    }

    fn format_cache_cmd(&self, wl_type: WlType, page_offset: u8) -> String {
        let prefix = match (wl_type, page_offset) {
            (WlType::Tlc, 0) => self.opcodes.tlc_program_prefix.lower.as_str(),
            (WlType::Tlc, 1) => self.opcodes.tlc_program_prefix.middle.as_str(),
            (WlType::Tlc, 2) => self.opcodes.tlc_program_prefix.upper.as_str(),
            _ => "",
        };
        if prefix.is_empty() {
            self.opcodes.program_multiplane_cache.clone()
        } else {
            format!("{prefix}-{}", self.opcodes.program_multiplane_cache)
        }
    }

    fn emit_group(&mut self, mut prog: PendingProg, as_cache: bool) -> Result<()> {
        if as_cache {
            if let Some(last) = prog.cmds.last_mut() {
                if last.op_type == NfiOpType::MpProgLast {
                    last.op_type = NfiOpType::MpProgCache;
                    last.nand_cmd = self.format_cache_cmd(last.wl_type, last.page_offset);
                    self.upgraded_seg_ids.push(last.segment_id);
                }
            }
        }
        for cmd in &prog.cmds {
            self.inner.write_cmd(cmd)?;
        }
        Ok(())
    }

    fn flush_die(&mut self, die_key: DieKey) -> Result<()> {
        if let Some(prev) = self.pending_by_die.remove(&die_key) {
            self.emit_group(prev, false)?;
        }
        Ok(())
    }

    fn flush_all(&mut self) -> Result<()> {
        if !self.staging_prog.is_empty() {
            let mut orphans: Vec<(u64, Vec<NfiCommand>)> = self.staging_prog.drain().collect();
            orphans.sort_by_key(|(gid, _)| *gid);
            for (_, cmds) in orphans {
                for cmd in &cmds {
                    self.inner.write_cmd(cmd)?;
                }
            }
        }
        if !self.pending_by_die.is_empty() {
            let mut pending: Vec<(DieKey, PendingProg)> = self.pending_by_die.drain().collect();
            pending.sort_by_key(|(_, p)| p.cmds.first().map(|c| c.seq_id).unwrap_or(0));
            for (_, prog) in pending {
                self.emit_group(prog, false)?;
            }
        }
        Ok(())
    }
}

impl<E: NfiExporter> NfiExporter for CacheProgramFilter<E> {
    #[inline]
    fn set_arrival_time_us(&mut self, us: f64) {
        self.inner.set_arrival_time_us(us);
    }

    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()> {
        let die_key = (cmd.ch, cmd.ce, cmd.die);

        match cmd.op_type {
            NfiOpType::MpProgMid | NfiOpType::MpProgPageEnd => {
                self.staging_prog
                    .entry(cmd.mp_group_id)
                    .or_default()
                    .push(cmd.clone());
                Ok(())
            }
            NfiOpType::MpProgLast => {
                let mut cmds = self
                    .staging_prog
                    .remove(&cmd.mp_group_id)
                    .unwrap_or_default();
                cmds.push(cmd.clone());
                let next_prog = PendingProg {
                    cmds,
                    block: cmd.block,
                    wl_idx: cmd.wl_idx,
                };
                if let Some(prev) = self.pending_by_die.remove(&die_key) {
                    let chain = can_chain_cache_prog(&prev, &next_prog);
                    self.emit_group(prev, chain)?;
                }
                self.pending_by_die.insert(die_key, next_prog);
                Ok(())
            }
            op if op.category() == NfiOpCategory::Read
                || op.category() == NfiOpCategory::Erase
                || op == NfiOpType::SingleProg =>
            {
                self.flush_die(die_key)?;
                self.inner.write_cmd(cmd)
            }
            _ => self.inner.write_cmd(cmd),
        }
    }

    fn flush_barrier(&mut self) -> Result<()> {
        self.flush_all()?;
        self.inner.flush_barrier()
    }

    fn finish(&mut self) -> Result<()> {
        self.flush_all()?;
        self.inner.finish()
    }
}
