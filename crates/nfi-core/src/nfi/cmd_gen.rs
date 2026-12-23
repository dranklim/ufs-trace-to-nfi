use serde::Serialize;

use crate::config::OpcodeConfig;
use crate::nfi::addr::{PageTranslator, ResolvedPage, WlType};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(u8)]
pub enum NfiOpType {
    SingleProg = 0,
    MpProgMid = 1,
    /// Intermediate TLC/MLC/QLC page end in One-shot Multi-plane Program (e.g. 801A on LP/MP last plane)
    MpProgPageEnd = 2,
    MpProgLast = 3,
    /// Asynchronous Independent Plane Read (default read mode, no MP read grouping)
    AiprRead = 4,
    SingleRead = 5,
    MpReadMid = 6,
    MpReadLast = 7,
    ReadDataOut = 8,
    SingleErase = 9,
    MpEraseMid = 10,
    MpEraseLast = 11,
    /// Multi-plane Cache Program terminating confirm (e.g. 8015, uses tCBSY instead of full tPROG)
    MpProgCache = 12,
    /// Partial Read (4KB / 8KB within a 16KB page, uses tR_partial)
    PartialRead = 13,
}

impl NfiOpType {
    pub const COUNT: usize = 14;

    pub const ALL: [Self; Self::COUNT] = [
        Self::SingleProg,
        Self::MpProgMid,
        Self::MpProgPageEnd,
        Self::MpProgLast,
        Self::AiprRead,
        Self::SingleRead,
        Self::MpReadMid,
        Self::MpReadLast,
        Self::ReadDataOut,
        Self::SingleErase,
        Self::MpEraseMid,
        Self::MpEraseLast,
        Self::MpProgCache,
        Self::PartialRead,
    ];

    #[inline]
    pub fn as_index(self) -> usize {
        self as usize
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SingleProg => "SINGLE_PROG",
            Self::MpProgMid => "MP_PROG_MID",
            Self::MpProgPageEnd => "MP_PROG_PAGE_END",
            Self::MpProgLast => "MP_PROG_LAST",
            Self::AiprRead => "AIPR_READ",
            Self::SingleRead => "SINGLE_READ",
            Self::MpReadMid => "MP_READ_MID",
            Self::MpReadLast => "MP_READ_LAST",
            Self::ReadDataOut => "READ_DATA_OUT",
            Self::SingleErase => "SINGLE_ERASE",
            Self::MpEraseMid => "MP_ERASE_MID",
            Self::MpEraseLast => "MP_ERASE_LAST",
            Self::MpProgCache => "MP_PROG_CACHE",
            Self::PartialRead => "PARTIAL_READ",
        }
    }

    pub fn category(self) -> NfiOpCategory {
        match self {
            Self::SingleProg
            | Self::MpProgMid
            | Self::MpProgPageEnd
            | Self::MpProgCache
            | Self::MpProgLast => NfiOpCategory::Program,
            Self::AiprRead
            | Self::PartialRead
            | Self::SingleRead
            | Self::MpReadMid
            | Self::MpReadLast
            | Self::ReadDataOut => NfiOpCategory::Read,
            Self::SingleErase | Self::MpEraseMid | Self::MpEraseLast => NfiOpCategory::Erase,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NfiOpCategory {
    Read,
    Program,
    Erase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CmdSource {
    #[default]
    Host,
    Ftl,
}

impl CmdSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "HOST",
            Self::Ftl => "FTL",
        }
    }
}

#[inline]
pub fn classify_cmd_source(op_type: NfiOpType, is_dummy: bool) -> CmdSource {
    if is_dummy
        || matches!(
            op_type,
            NfiOpType::SingleErase | NfiOpType::MpEraseMid | NfiOpType::MpEraseLast
        )
    {
        CmdSource::Ftl
    } else {
        CmdSource::Host
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NfiCommand {
    pub seq_id: u64,
    pub host_line: u64,
    pub host_tag: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment_id: Option<usize>,
    pub cmd_source: CmdSource,
    pub op_type: NfiOpType,
    pub mp_group_id: u64,
    pub ch: u16,
    pub ce: u16,
    pub die: u16,
    pub plane: u16,
    pub block: u32,
    pub gppa_page: u32,
    pub wl_type: WlType,
    pub wl_idx: u32,
    pub page_offset: u8,
    pub sector_mask: u16,
    pub nand_cmd: String,
    pub glpa_start: Option<u64>,
    pub glpa_count: u32,
    pub is_cold_read: bool,
    pub is_dummy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_us: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_us: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fc_wait_us: Option<f64>,
}

pub struct NfiCmdGenerator {
    opcodes: OpcodeConfig,
    translator: PageTranslator,
    next_seq_id: u64,
    next_mp_group_id: u64,
}

impl NfiCmdGenerator {
    pub fn new(opcodes: OpcodeConfig, translator: PageTranslator) -> Self {
        Self {
            opcodes,
            translator,
            next_seq_id: 1,
            next_mp_group_id: 1,
        }
    }

    pub fn alloc_mp_group(&mut self) -> u64 {
        let id = self.next_mp_group_id;
        self.next_mp_group_id += 1;
        id
    }

    #[inline]
    pub fn resolve_page(&self, blk_type: u8, page: u32) -> ResolvedPage {
        self.translator.resolve(blk_type, page)
    }

    pub fn format_nand_cmd(&self, op_type: NfiOpType, wl_type: WlType, page_offset: u8) -> String {
        let prefix = match (op_type, wl_type, page_offset) {
            (
                NfiOpType::SingleProg
                | NfiOpType::MpProgMid
                | NfiOpType::MpProgPageEnd
                | NfiOpType::MpProgCache
                | NfiOpType::MpProgLast,
                WlType::Tlc,
                0,
            ) => self.opcodes.tlc_program_prefix.lower.as_str(),
            (
                NfiOpType::SingleProg
                | NfiOpType::MpProgMid
                | NfiOpType::MpProgPageEnd
                | NfiOpType::MpProgCache
                | NfiOpType::MpProgLast,
                WlType::Tlc,
                1,
            ) => self.opcodes.tlc_program_prefix.middle.as_str(),
            (
                NfiOpType::SingleProg
                | NfiOpType::MpProgMid
                | NfiOpType::MpProgPageEnd
                | NfiOpType::MpProgCache
                | NfiOpType::MpProgLast,
                WlType::Tlc,
                2,
            ) => self.opcodes.tlc_program_prefix.upper.as_str(),
            (
                NfiOpType::AiprRead
                | NfiOpType::PartialRead
                | NfiOpType::SingleRead
                | NfiOpType::MpReadMid
                | NfiOpType::MpReadLast,
                WlType::Tlc,
                0,
            ) => self.opcodes.tlc_read_prefix.lower.as_str(),
            (
                NfiOpType::AiprRead
                | NfiOpType::PartialRead
                | NfiOpType::SingleRead
                | NfiOpType::MpReadMid
                | NfiOpType::MpReadLast,
                WlType::Tlc,
                1,
            ) => self.opcodes.tlc_read_prefix.middle.as_str(),
            (
                NfiOpType::AiprRead
                | NfiOpType::PartialRead
                | NfiOpType::SingleRead
                | NfiOpType::MpReadMid
                | NfiOpType::MpReadLast,
                WlType::Tlc,
                2,
            ) => self.opcodes.tlc_read_prefix.upper.as_str(),
            _ => "",
        };

        let base = match op_type {
            NfiOpType::SingleProg => &self.opcodes.program_single,
            NfiOpType::MpProgMid => &self.opcodes.program_multiplane_mid,
            NfiOpType::MpProgPageEnd => &self.opcodes.program_multiplane_page_end,
            NfiOpType::MpProgCache => &self.opcodes.program_multiplane_cache,
            NfiOpType::MpProgLast => &self.opcodes.program_multiplane_last,
            NfiOpType::AiprRead => &self.opcodes.read_aipr,
            NfiOpType::PartialRead => &self.opcodes.read_partial,
            NfiOpType::SingleRead => &self.opcodes.read_single,
            NfiOpType::MpReadMid => &self.opcodes.read_multiplane_mid,
            NfiOpType::MpReadLast => &self.opcodes.read_multiplane_last,
            NfiOpType::ReadDataOut => &self.opcodes.read_data_out,
            NfiOpType::SingleErase => &self.opcodes.erase_single,
            NfiOpType::MpEraseMid => &self.opcodes.erase_multiplane_mid,
            NfiOpType::MpEraseLast => &self.opcodes.erase_multiplane_last,
        };

        if prefix.is_empty() {
            base.clone()
        } else {
            format!("{prefix}-{base}")
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_cmd(
        &mut self,
        host_line: u64,
        host_tag: Option<u32>,
        segment_id: Option<usize>,
        op_type: NfiOpType,
        mp_group_id: u64,
        blk_type: u8,
        ch: u16,
        ce: u16,
        die: u16,
        plane: u16,
        block: u32,
        gppa_page: u32,
        sector_mask: u16,
        glpa_start: Option<u64>,
        glpa_count: u32,
        is_cold_read: bool,
        is_dummy: bool,
    ) -> NfiCommand {
        let resolved = self.resolve_page(blk_type, gppa_page);
        let nand_cmd = self.format_nand_cmd(op_type, resolved.wl_type, resolved.page_offset);
        let seq_id = self.next_seq_id;
        self.next_seq_id += 1;

        NfiCommand {
            seq_id,
            host_line,
            host_tag,
            segment_id,
            cmd_source: classify_cmd_source(op_type, is_dummy),
            op_type,
            mp_group_id,
            ch,
            ce,
            die,
            plane,
            block,
            gppa_page,
            wl_type: resolved.wl_type,
            wl_idx: resolved.wl_idx,
            page_offset: resolved.page_offset,
            sector_mask,
            nand_cmd,
            glpa_start,
            glpa_count,
            is_cold_read,
            is_dummy,
            issue_us: None,
            done_us: None,
            fc_wait_us: None,
        }
    }
}
