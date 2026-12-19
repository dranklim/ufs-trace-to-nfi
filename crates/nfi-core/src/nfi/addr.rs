use std::collections::HashMap;

use serde::Serialize;

use crate::config::{Page2WlRuleConfig, SimConfig, MAX_PAGE2WL_SEGMENTS};
use crate::error::{CoreError, Result};

/// WL type encoding matching firmware/algorithm spec:
/// 0 = SLC (1 page/WL), 1 = MLC (2 pages/WL), 2 = TLC (3 pages/WL), 3 = QLC (4 pages/WL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(u8)]
pub enum WlType {
    Slc = 0,
    Mlc = 1,
    Tlc = 2,
    Qlc = 3,
}

impl WlType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Slc),
            1 => Ok(Self::Mlc),
            2 => Ok(Self::Tlc),
            3 => Ok(Self::Qlc),
            _ => Err(CoreError::Address(format!("invalid wl_type: {v}"))),
        }
    }

    pub fn pages_per_wl(self) -> u32 {
        self as u32 + 1
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Slc => "SLC",
            Self::Mlc => "MLC",
            Self::Tlc => "TLC",
            Self::Qlc => "QLC",
        }
    }
}

/// Bit-packed 64-bit Global Physical Page Address (GPPA).
///
/// Layout (64 bits total):
/// - bit  63:      valid (1 = mapped, 0 = invalid)
/// - bits 62..59:  blk_type (4 bits, 0..15)
/// - bits 58..55:  offset_4k (4 bits, 0..15)
/// - bits 54..50:  ch (5 bits, 0..31)
/// - bits 49..46:  ce (4 bits, 0..15)
/// - bits 45..42:  die (4 bits, 0..15)
/// - bits 41..38:  plane (4 bits, 0..15)
/// - bits 37..20:  block (18 bits, 0..262143)
/// - bits 19..0:   page (20 bits, 0..1048575)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Gppa(pub u64);

impl Gppa {
    pub const INVALID: Self = Self(0);

    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        blk_type: u8,
        ch: u16,
        ce: u16,
        die: u16,
        plane: u16,
        block: u32,
        page: u32,
        offset_4k: u8,
    ) -> Self {
        debug_assert!(blk_type < 16);
        debug_assert!(offset_4k < 16);
        debug_assert!(ch < 32);
        debug_assert!(ce < 16);
        debug_assert!(die < 16);
        debug_assert!(plane < 16);
        debug_assert!(block < (1 << 18));
        debug_assert!(page < (1 << 20));

        let raw = (1u64 << 63)
            | ((blk_type as u64 & 0xF) << 59)
            | ((offset_4k as u64 & 0xF) << 55)
            | ((ch as u64 & 0x1F) << 50)
            | ((ce as u64 & 0xF) << 46)
            | ((die as u64 & 0xF) << 42)
            | ((plane as u64 & 0xF) << 38)
            | ((block as u64 & 0x3FFFF) << 20)
            | (page as u64 & 0xF_FFFF);
        Self(raw)
    }

    #[inline]
    pub fn is_valid(self) -> bool {
        (self.0 >> 63) != 0
    }

    #[inline]
    pub fn blk_type(self) -> u8 {
        ((self.0 >> 59) & 0xF) as u8
    }

    #[inline]
    pub fn offset_4k(self) -> u8 {
        ((self.0 >> 55) & 0xF) as u8
    }

    #[inline]
    pub fn ch(self) -> u16 {
        ((self.0 >> 50) & 0x1F) as u16
    }

    #[inline]
    pub fn ce(self) -> u16 {
        ((self.0 >> 46) & 0xF) as u16
    }

    #[inline]
    pub fn die(self) -> u16 {
        ((self.0 >> 42) & 0xF) as u16
    }

    #[inline]
    pub fn plane(self) -> u16 {
        ((self.0 >> 38) & 0xF) as u16
    }

    #[inline]
    pub fn block(self) -> u32 {
        ((self.0 >> 20) & 0x3FFFF) as u32
    }

    #[inline]
    pub fn page(self) -> u32 {
        (self.0 & 0xF_FFFF) as u32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedPage {
    pub wl_type: WlType,
    pub wl_idx: u32,
    pub page_offset: u8,
}

/// Rule-based segmented GPPA.PAGE -> (wl_type, wl_idx, page_offset) converter.
/// Replaces large PageTrans Tables using at most 32 segments per block type.
#[derive(Debug, Clone)]
pub struct Page2WlTable {
    pub blk_type_id: u8,
    pub seg_count: usize,
    pub page2wl_seg: [u32; MAX_PAGE2WL_SEGMENTS],
    pub wltype_seg: [u32; MAX_PAGE2WL_SEGMENTS],
    pub wltype_list: [u8; MAX_PAGE2WL_SEGMENTS],
}

impl Page2WlTable {
    pub fn from_config(cfg: &Page2WlRuleConfig) -> Result<Self> {
        let seg_count = cfg.page2wl_seg.len();
        if seg_count == 0 || seg_count > MAX_PAGE2WL_SEGMENTS {
            return Err(CoreError::Config(format!(
                "invalid page2wl segment count: {seg_count}"
            )));
        }

        let mut page2wl_seg = [0u32; MAX_PAGE2WL_SEGMENTS];
        let mut wltype_seg = [0u32; MAX_PAGE2WL_SEGMENTS];
        let mut wltype_list = [0u8; MAX_PAGE2WL_SEGMENTS];

        page2wl_seg[..seg_count].copy_from_slice(&cfg.page2wl_seg);
        wltype_seg[..seg_count].copy_from_slice(&cfg.wltype_seg);
        wltype_list[..seg_count].copy_from_slice(&cfg.wltype_list);

        Ok(Self {
            blk_type_id: cfg.blk_type_id,
            seg_count,
            page2wl_seg,
            wltype_seg,
            wltype_list,
        })
    }

    /// Resolve a linear block `page` index into `(wl_type, wl_idx, page_offset)`:
    /// 1. Locate `seg_idx` in `page2wl_seg` where `page_s = page2wl_seg[seg_idx] <= page`
    /// 2. `wl_type = wltype_list[seg_idx]`
    /// 3. `wl_idx = wltype_seg[seg_idx] + (page - page_s) / (wl_type + 1)`
    /// 4. `page_offset = (page - page_s) % (wl_type + 1)`
    #[inline]
    pub fn resolve(&self, page: u32) -> ResolvedPage {
        let pos = self.page2wl_seg[..self.seg_count].partition_point(|&s| s <= page);
        let seg_idx = pos.saturating_sub(1);
        let page_s = self.page2wl_seg[seg_idx];
        let wl_type_raw = self.wltype_list[seg_idx];
        let divisor = wl_type_raw as u32 + 1;
        let delta = page - page_s;

        let wl_idx = self.wltype_seg[seg_idx] + delta / divisor;
        let page_offset = (delta % divisor) as u8;
        let wl_type = match wl_type_raw {
            0 => WlType::Slc,
            1 => WlType::Mlc,
            2 => WlType::Tlc,
            _ => WlType::Qlc,
        };

        ResolvedPage {
            wl_type,
            wl_idx,
            page_offset,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PageTranslator {
    by_blk_type: HashMap<u8, Page2WlTable>,
    default_blk_type: u8,
}

impl PageTranslator {
    pub fn from_config(cfg: &SimConfig) -> Result<Self> {
        let mut by_blk_type = HashMap::new();
        for rule in cfg.nand.page2wl_rules.values() {
            let table = Page2WlTable::from_config(rule)?;
            by_blk_type.insert(table.blk_type_id, table);
        }
        Ok(Self {
            by_blk_type,
            default_blk_type: cfg.default_blk_type_id(),
        })
    }

    #[inline]
    pub fn resolve(&self, blk_type: u8, page: u32) -> ResolvedPage {
        let table = self
            .by_blk_type
            .get(&blk_type)
            .unwrap_or_else(|| &self.by_blk_type[&self.default_blk_type]);
        table.resolve(page)
    }
}
