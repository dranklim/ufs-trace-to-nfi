use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::flow_control::FlowControlConfig;
use crate::segment::SegmentationConfig;

pub const MAX_PAGE2WL_SEGMENTS: usize = 32;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SimConfig {
    pub profile: ProfileMeta,
    pub trace: TraceConfig,
    pub nand: NandConfig,
    pub ftl: FtlConfig,
    pub nfi: NfiConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProfileMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraceConfig {
    #[serde(default = "default_host_sector_size")]
    pub host_sector_size_bytes: u64,
    #[serde(default = "default_true")]
    pub skip_unmatched: bool,
    #[serde(default = "default_lun_stride_glpa")]
    pub default_lun_stride_glpa: u64,
    #[serde(default)]
    pub lun_offsets: HashMap<String, u64>,
    #[serde(default)]
    pub segmentation: SegmentationConfig,
}

fn default_host_sector_size() -> u64 {
    4096
}

fn default_lun_stride_glpa() -> u64 {
    1u64 << 32
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NandConfig {
    pub channels: u16,
    pub ces_per_channel: u16,
    pub dies_per_ce: u16,
    pub planes_per_die: u16,
    pub blocks_per_plane: u32,
    /// Exact total linear pages per block (single source of truth; replaces fixed `wls_per_block`).
    pub pages_per_block: u32,
    pub page_size_kb: u16,
    pub mapping_unit_kb: u16,
    #[serde(default = "default_blk_type_name")]
    pub default_blk_type: String,
    pub page2wl_rules: HashMap<String, Page2WlRuleConfig>,
}

fn default_blk_type_name() -> String {
    "tlc_default".to_string()
}

/// WL density type accepted in TOML `segments` (string `"SLC"|"MLC"|"TLC"|"QLC"` or integer `0..=3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum WlTypeSpec {
    Code(u8),
    Name(WlTypeName),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum WlTypeName {
    #[serde(alias = "slc", alias = "Slc")]
    SLC,
    #[serde(alias = "mlc", alias = "Mlc")]
    MLC,
    #[serde(alias = "tlc", alias = "Tlc")]
    TLC,
    #[serde(alias = "qlc", alias = "Qlc")]
    QLC,
}

impl WlTypeSpec {
    pub fn to_code(self) -> Result<u8> {
        let code = match self {
            Self::Code(v) => v,
            Self::Name(WlTypeName::SLC) => 0,
            Self::Name(WlTypeName::MLC) => 1,
            Self::Name(WlTypeName::TLC) => 2,
            Self::Name(WlTypeName::QLC) => 3,
        };
        if code > 3 {
            return Err(CoreError::Config(format!(
                "invalid wl_type {code} (expected 0=SLC, 1=MLC, 2=TLC, 3=QLC)"
            )));
        }
        Ok(code)
    }
}

/// Intuitive half-open page range `[start_page, end_page)` mapped to one WL density type.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PageRangeSegment {
    pub start_page: u32,
    pub end_page: u32,
    pub wl_type: WlTypeSpec,
}

/// Block page-to-WL mapping rule. Supports two mutually exclusive configuration styles:
/// 1. Explicit page ranges (`segments = [{ start_page = 0, end_page = 12, wl_type = "TLC" }, ...]`)
/// 2. Firmware-style arrays (`page2wl_seg`, `wltype_seg`, `wltype_list`)
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Page2WlRuleConfig {
    pub blk_type_id: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<PageRangeSegment>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page2wl_seg: Option<Vec<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wltype_seg: Option<Vec<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wltype_list: Option<Vec<u8>>,
}

/// Compiled, validated 32-segment page-to-WL mapping arrays.
#[derive(Debug, Clone)]
pub struct CompiledPage2WlRule {
    pub page2wl_seg: Vec<u32>,
    pub wltype_seg: Vec<u32>,
    pub wltype_list: Vec<u8>,
    pub total_wls: u32,
}

impl Page2WlRuleConfig {
    /// Compile either `segments` or `(page2wl_seg, wltype_seg, wltype_list)` into validated
    /// parallel rule arrays and derived `total_wls`.
    pub fn compile(&self, name: &str, pages_per_block: u32) -> Result<CompiledPage2WlRule> {
        let has_segments = self.segments.is_some();
        let has_arrays =
            self.page2wl_seg.is_some() || self.wltype_seg.is_some() || self.wltype_list.is_some();

        if has_segments && has_arrays {
            return Err(CoreError::Config(format!(
                "page2wl_rules.{name}: specify either 'segments' or 'page2wl_seg/wltype_seg/wltype_list', not both"
            )));
        }

        let (p_seg, w_seg, w_list) = if let Some(ref segs) = self.segments {
            if segs.is_empty() || segs.len() > MAX_PAGE2WL_SEGMENTS {
                return Err(CoreError::Config(format!(
                    "page2wl_rules.{name}: segment count {} must be in 1..={MAX_PAGE2WL_SEGMENTS}",
                    segs.len()
                )));
            }
            let mut p_seg = Vec::with_capacity(segs.len());
            let mut w_seg = Vec::with_capacity(segs.len());
            let mut w_list = Vec::with_capacity(segs.len());
            let mut expected_page = 0u32;
            let mut cur_wl = 0u32;

            for (i, seg) in segs.iter().enumerate() {
                if seg.start_page != expected_page {
                    return Err(CoreError::Config(format!(
                        "page2wl_rules.{name}.segments[{i}]: start_page ({}) must equal {expected_page} (contiguous starting from 0)",
                        seg.start_page
                    )));
                }
                if seg.end_page <= seg.start_page {
                    return Err(CoreError::Config(format!(
                        "page2wl_rules.{name}.segments[{i}]: end_page ({}) must be > start_page ({})",
                        seg.end_page, seg.start_page
                    )));
                }
                let wt = seg.wl_type.to_code()?;
                let span = seg.end_page - seg.start_page;
                let ppw = wt as u32 + 1;
                if !span.is_multiple_of(ppw) {
                    return Err(CoreError::Config(format!(
                        "page2wl_rules.{name}.segments[{i}]: page span ({span}) is not divisible by wl_type+1 ({ppw})"
                    )));
                }
                p_seg.push(seg.start_page);
                w_seg.push(cur_wl);
                w_list.push(wt);
                expected_page = seg.end_page;
                cur_wl += span / ppw;
            }

            if expected_page != pages_per_block {
                return Err(CoreError::Config(format!(
                    "page2wl_rules.{name}: final segment end_page ({expected_page}) must equal nand.pages_per_block ({pages_per_block})"
                )));
            }
            return Ok(CompiledPage2WlRule {
                page2wl_seg: p_seg,
                wltype_seg: w_seg,
                wltype_list: w_list,
                total_wls: cur_wl,
            });
        } else {
            let p = self.page2wl_seg.clone().ok_or_else(|| {
                CoreError::Config(format!(
                    "page2wl_rules.{name}: missing 'segments' or 'page2wl_seg'"
                ))
            })?;
            let w = self.wltype_seg.clone().ok_or_else(|| {
                CoreError::Config(format!(
                    "page2wl_rules.{name}: missing 'wltype_seg'"
                ))
            })?;
            let l = self.wltype_list.clone().ok_or_else(|| {
                CoreError::Config(format!(
                    "page2wl_rules.{name}: missing 'wltype_list'"
                ))
            })?;
            (p, w, l)
        };

        let total_wls = validate_page2wl_arrays(name, &p_seg, &w_seg, &w_list, pages_per_block)?;
        Ok(CompiledPage2WlRule {
            page2wl_seg: p_seg,
            wltype_seg: w_seg,
            wltype_list: w_list,
            total_wls,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColdReadPolicy {
    DeterministicMap,
    SkipUnmapped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadMode {
    Aipr,
    Multiplane,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParallelDim {
    Channel,
    Ce,
    Die,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FtlConfig {
    #[serde(default = "default_ftl_mode")]
    pub mode: String,
    #[serde(default = "default_cold_read_policy")]
    pub cold_read_policy: ColdReadPolicy,
    #[serde(default = "default_read_mode")]
    pub read_mode: ReadMode,
    #[serde(default = "default_parallel_order")]
    pub parallel_order: Vec<ParallelDim>,
    #[serde(default = "default_true")]
    pub erase_on_new_block: bool,
    #[serde(default = "default_true")]
    pub flush_pad_dummy: bool,
    #[serde(default)]
    pub emit_read_data_out: bool,
    /// Enable Partial Read (`PARTIAL_READ`) when reading 4KB or 8KB inside a 16KB page.
    #[serde(default)]
    pub enable_partial_read: bool,
    /// Enable Cache Program (`8015` / `MP_PROG_CACHE`) for consecutive chainable MP writes on the same Die.
    #[serde(default)]
    pub enable_cache_program: bool,
}

fn default_ftl_mode() -> String {
    "tlc_only".to_string()
}

fn default_cold_read_policy() -> ColdReadPolicy {
    ColdReadPolicy::DeterministicMap
}

fn default_read_mode() -> ReadMode {
    ReadMode::Aipr
}

fn default_parallel_order() -> Vec<ParallelDim> {
    vec![ParallelDim::Channel, ParallelDim::Ce, ParallelDim::Die]
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NfiConfig {
    pub opcodes: OpcodeConfig,
    #[serde(default)]
    pub flow_control: FlowControlConfig,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TlcPrefixConfig {
    #[serde(default)]
    pub lower: String,
    #[serde(default)]
    pub middle: String,
    #[serde(default)]
    pub upper: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OpcodeConfig {
    #[serde(default)]
    pub tlc_program_prefix: TlcPrefixConfig,
    #[serde(default)]
    pub tlc_read_prefix: TlcPrefixConfig,

    pub program_single: String,
    pub program_multiplane_mid: String,
    #[serde(default = "default_mp_page_end")]
    pub program_multiplane_page_end: String,
    #[serde(default = "default_mp_prog_cache")]
    pub program_multiplane_cache: String,
    pub program_multiplane_last: String,
    #[serde(default = "default_read_aipr")]
    pub read_aipr: String,
    #[serde(default = "default_read_partial")]
    pub read_partial: String,
    pub read_single: String,
    pub read_multiplane_mid: String,
    pub read_multiplane_last: String,
    pub read_data_out: String,
    pub erase_single: String,
    pub erase_multiplane_mid: String,
    pub erase_multiplane_last: String,
}

fn default_mp_page_end() -> String {
    "801A".to_string()
}

fn default_mp_prog_cache() -> String {
    "8015".to_string()
}

fn default_read_aipr() -> String {
    "0030".to_string()
}

fn default_read_partial() -> String {
    "0030".to_string()
}

impl SimConfig {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        Self::from_toml_str(&raw)
    }

    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.trace.host_sector_size_bytes == 0
            || !self.trace.host_sector_size_bytes.is_power_of_two()
        {
            return Err(CoreError::Config(
                "trace.host_sector_size_bytes must be a non-zero power of two".into(),
            ));
        }
        if self.trace.default_lun_stride_glpa == 0 {
            return Err(CoreError::Config(
                "trace.default_lun_stride_glpa must be > 0 to isolate LUN GLPA spaces".into(),
            ));
        }
        self.trace.segmentation.validate()?;
        self.nfi.flow_control.validate()?;

        // Validate LUN keys parse cleanly and no two distinct LUNs share the exact same base offset
        let mut seen_luns = HashSet::new();
        let mut seen_offsets = HashSet::new();
        for (k, &off) in &self.trace.lun_offsets {
            let lun = parse_u8_hex_or_dec(k).ok_or_else(|| {
                CoreError::Config(format!("invalid LUN key in trace.lun_offsets: '{k}'"))
            })?;
            if !seen_luns.insert(lun) {
                return Err(CoreError::Config(format!(
                    "duplicate LUN {lun} in trace.lun_offsets"
                )));
            }
            if !seen_offsets.insert(off) {
                return Err(CoreError::Config(format!(
                    "duplicate GLPA base offset {off} across multiple LUNs in trace.lun_offsets"
                )));
            }
        }

        let n = &self.nand;
        if n.channels == 0
            || n.ces_per_channel == 0
            || n.dies_per_ce == 0
            || n.planes_per_die == 0
            || n.blocks_per_plane == 0
            || n.pages_per_block == 0
        {
            return Err(CoreError::Config(
                "all NAND geometry counts must be > 0".into(),
            ));
        }
        // Validate against 64-bit GPPA bit-field limits
        if n.channels > 32
            || n.ces_per_channel > 16
            || n.dies_per_ce > 16
            || n.planes_per_die > 16
            || n.blocks_per_plane > (1 << 18)
        {
            return Err(CoreError::Config(
                "NAND geometry exceeds 64-bit GPPA field limits (max: CH<=32, CE<=16, Die<=16, Plane<=16, Blocks<=262144)".into(),
            ));
        }
        if n.page_size_kb == 0 || n.mapping_unit_kb == 0 {
            return Err(CoreError::Config(
                "page_size_kb and mapping_unit_kb must be > 0".into(),
            ));
        }
        if !n.page_size_kb.is_multiple_of(n.mapping_unit_kb) {
            return Err(CoreError::Config(format!(
                "page_size_kb ({}) must be divisible by mapping_unit_kb ({})",
                n.page_size_kb, n.mapping_unit_kb
            )));
        }
        if self.units_per_page() > 16 {
            return Err(CoreError::Config(format!(
                "mapping units per page ({}) exceeds 16-bit sector_mask limit",
                self.units_per_page()
            )));
        }
        if n.pages_per_block > (1 << 20) {
            return Err(CoreError::Config(
                "pages_per_block exceeds 20-bit GPPA page address space (max 1048576)".into(),
            ));
        }

        if !n.page2wl_rules.contains_key(&n.default_blk_type) {
            return Err(CoreError::Config(format!(
                "default_blk_type '{}' not found in nand.page2wl_rules",
                n.default_blk_type
            )));
        }

        let mut seen_blk_ids = HashSet::new();
        for (rule_name, rule) in &n.page2wl_rules {
            if rule.blk_type_id >= 16 {
                return Err(CoreError::Config(format!(
                    "page2wl_rules.{rule_name}: blk_type_id {} exceeds 4-bit GPPA limit (0..15)",
                    rule.blk_type_id
                )));
            }
            if !seen_blk_ids.insert(rule.blk_type_id) {
                return Err(CoreError::Config(format!(
                    "duplicate blk_type_id {} in page2wl_rules '{}'",
                    rule.blk_type_id, rule_name
                )));
            }
            validate_page2wl_rule(rule_name, rule, n.pages_per_block)?;
        }

        // Validate required NAND opcode templates are non-empty
        let op = &self.nfi.opcodes;
        for (field, val) in [
            ("program_single", &op.program_single),
            ("program_multiplane_mid", &op.program_multiplane_mid),
            ("program_multiplane_page_end", &op.program_multiplane_page_end),
            ("program_multiplane_cache", &op.program_multiplane_cache),
            ("program_multiplane_last", &op.program_multiplane_last),
            ("read_aipr", &op.read_aipr),
            ("read_partial", &op.read_partial),
            ("read_single", &op.read_single),
            ("read_multiplane_mid", &op.read_multiplane_mid),
            ("read_multiplane_last", &op.read_multiplane_last),
            ("read_data_out", &op.read_data_out),
            ("erase_single", &op.erase_single),
            ("erase_multiplane_mid", &op.erase_multiplane_mid),
            ("erase_multiplane_last", &op.erase_multiplane_last),
        ] {
            if val.trim().is_empty() {
                return Err(CoreError::Config(format!(
                    "nfi.opcodes.{field} must not be empty"
                )));
            }
        }

        // Validate parallel_order is a permutation of [Channel, Ce, Die]
        if self.ftl.parallel_order.len() != 3 {
            return Err(CoreError::Config(
                "ftl.parallel_order must contain exactly 3 items: channel, ce, die".into(),
            ));
        }
        let dim_set: HashSet<ParallelDim> = self.ftl.parallel_order.iter().copied().collect();
        if dim_set.len() != 3 {
            return Err(CoreError::Config(
                "ftl.parallel_order must not contain duplicate dimensions".into(),
            ));
        }

        Ok(())
    }

    pub fn parsed_lun_offsets(&self) -> HashMap<u8, u64> {
        self.trace
            .lun_offsets
            .iter()
            .filter_map(|(k, v)| parse_u8_hex_or_dec(k).map(|lun| (lun, *v)))
            .collect()
    }

    pub fn units_per_page(&self) -> usize {
        (self.nand.page_size_kb / self.nand.mapping_unit_kb) as usize
    }

    pub fn total_dies(&self) -> usize {
        self.nand.channels as usize
            * self.nand.ces_per_channel as usize
            * self.nand.dies_per_ce as usize
    }

    pub fn default_blk_type_id(&self) -> u8 {
        self.nand.page2wl_rules[&self.nand.default_blk_type].blk_type_id
    }

    /// Total logical WLs in a block derived from the default `page2wl_rules` entry.
    pub fn default_total_wls(&self) -> Result<u32> {
        let name = &self.nand.default_blk_type;
        let rule = self.nand.page2wl_rules.get(name).ok_or_else(|| {
            CoreError::Config(format!("default_blk_type '{name}' not found"))
        })?;
        Ok(rule.compile(name, self.nand.pages_per_block)?.total_wls)
    }
}

pub fn validate_page2wl_rule(
    name: &str,
    rule: &Page2WlRuleConfig,
    pages_per_block: u32,
) -> Result<()> {
    let _ = rule.compile(name, pages_per_block)?;
    Ok(())
}

pub fn validate_page2wl_arrays(
    name: &str,
    page2wl_seg: &[u32],
    wltype_seg: &[u32],
    wltype_list: &[u8],
    pages_per_block: u32,
) -> Result<u32> {
    let n = page2wl_seg.len();
    if n == 0 || n > MAX_PAGE2WL_SEGMENTS {
        return Err(CoreError::Config(format!(
            "page2wl_rules.{name}: segment count {n} must be in 1..={MAX_PAGE2WL_SEGMENTS}"
        )));
    }
    if wltype_seg.len() != n || wltype_list.len() != n {
        return Err(CoreError::Config(format!(
            "page2wl_rules.{name}: page2wl_seg, wltype_seg, wltype_list must have equal length"
        )));
    }
    if page2wl_seg[0] != 0 || wltype_seg[0] != 0 {
        return Err(CoreError::Config(format!(
            "page2wl_rules.{name}: first segment must start at page 0 and wl 0"
        )));
    }
    for (i, &wt) in wltype_list.iter().enumerate() {
        if wt > 3 {
            return Err(CoreError::Config(format!(
                "page2wl_rules.{name}: invalid wl_type {wt} at seg {i} (expected 0=SLC..3=QLC)"
            )));
        }
        if page2wl_seg[i] >= pages_per_block {
            return Err(CoreError::Config(format!(
                "page2wl_rules.{name}: page2wl_seg[{i}] ({}) must be < pages_per_block ({pages_per_block})",
                page2wl_seg[i]
            )));
        }
    }
    for i in 0..(n - 1) {
        let p_cur = page2wl_seg[i];
        let p_next = page2wl_seg[i + 1];
        if p_next <= p_cur {
            return Err(CoreError::Config(format!(
                "page2wl_rules.{name}: page2wl_seg must be strictly increasing at index {i}"
            )));
        }
        let delta_pages = p_next - p_cur;
        let pages_per_wl = wltype_list[i] as u32 + 1;
        if !delta_pages.is_multiple_of(pages_per_wl) {
            return Err(CoreError::Config(format!(
                "page2wl_rules.{name}: segment {i} page span ({delta_pages}) not divisible by wl_type+1 ({pages_per_wl})"
            )));
        }
        let expected_next_wl = wltype_seg[i] + delta_pages / pages_per_wl;
        if wltype_seg[i + 1] != expected_next_wl {
            return Err(CoreError::Config(format!(
                "page2wl_rules.{name}: wltype_seg[{}] is {}, expected {}",
                i + 1,
                wltype_seg[i + 1],
                expected_next_wl
            )));
        }
    }

    // Validate the tail segment [page2wl_seg[last], pages_per_block)
    let last = n - 1;
    let tail_pages = pages_per_block - page2wl_seg[last];
    let tail_ppw = wltype_list[last] as u32 + 1;
    if !tail_pages.is_multiple_of(tail_ppw) {
        return Err(CoreError::Config(format!(
            "page2wl_rules.{name}: final segment page span ({tail_pages}) up to pages_per_block ({pages_per_block}) not divisible by wl_type+1 ({tail_ppw})"
        )));
    }
    Ok(wltype_seg[last] + tail_pages / tail_ppw)
}

pub fn parse_u8_hex_or_dec(s: &str) -> Option<u8> {
    let trimmed = s.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u8::from_str_radix(hex, 16).ok()
    } else if let Some(hex) = trimmed
        .strip_suffix('h')
        .or_else(|| trimmed.strip_suffix('H'))
    {
        u8::from_str_radix(hex.trim(), 16).ok()
    } else {
        trimmed.parse::<u8>().ok()
    }
}
