use crate::config::{ParallelDim, SimConfig};
use crate::error::{CoreError, Result};
use crate::nfi::addr::{Gppa, PageTranslator, WlType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DieSlot {
    pub ch: u16,
    pub ce: u16,
    pub die: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocatedPu {
    pub die_slot_idx: usize,
    pub slot: DieSlot,
    pub superblock: u32,
    pub wl: u32,
    pub wl_type: WlType,
    pub base_gppa_page: u32,
    pub pages_in_wl: u16,
    pub needs_erase: bool,
}

#[derive(Debug, Clone, Copy)]
struct WlPageLayout {
    base_page: u32,
    pages_in_wl: u32,
}

/// Sequential Superblock allocator unified with the 32-segment `Page2WlTable`:
/// 1. Queries `PageTranslator` at `current_page_start` to determine current `(wl_type, wl_idx, pages_in_wl)`
///    — automatically supporting both pure TLC and hybrid SLC/MLC/TLC/QLC blocks.
/// 2. Packs 1 Die's full Multi-plane PU (`planes_per_die * pages_in_wl * units_per_page`).
/// 3. Advances to the next parallel DieSlot according to `ftl.parallel_order`.
/// 4. After all Dies in the Superblock finish this WL, advances `current_page_start += pages_in_wl`.
/// 5. After `current_page_start >= pages_per_block`, rolls over to `superblock + 1` at `current_page_start = 0`.
pub struct SuperblockAllocator {
    die_slots: Vec<DieSlot>,
    erased_in_current_sb: Vec<bool>,
    current_sb: u32,
    current_page_start: u32,
    next_die_idx: usize,
    max_write_blocks: u32,
    pages_per_block: u32,
    planes_per_die: u16,
    units_per_page: usize,
    wl_layouts: Vec<WlPageLayout>,
    /// Cumulative logical pages per Superblock WL (`wl_idx` -> total pages across all dies/planes before `wl_idx`).
    /// Enables exact bijective (zero-aliasing) cold-read mapping on BOTH uniform and hybrid SLC/MLC/TLC/QLC blocks.
    sb_wl_cum_pages: Vec<u64>,
    sb_total_pages: u64,
    cold_uniform_pages_per_wl: Option<u64>,
    cold_block_base: u32,
    cold_block_count: u32,
    default_blk_type: u8,
    erase_on_new_block: bool,
    superblocks_opened: u32,
    translator: PageTranslator,
}

impl SuperblockAllocator {
    pub fn new(cfg: &SimConfig, translator: PageTranslator) -> Self {
        let die_slots = build_die_slots(cfg);
        let erased_in_current_sb = vec![false; die_slots.len()];
        let blocks_per_plane = cfg.nand.blocks_per_plane;

        // Reserve upper half of blocks for deterministic cold-read pre-mapping when possible
        // so cold reads don't collide with freshly written sequential superblocks starting at 0.
        let (max_write_blocks, cold_block_base, cold_block_count) = if blocks_per_plane >= 2 {
            let split = blocks_per_plane / 2;
            (split, split, blocks_per_plane - split)
        } else {
            (blocks_per_plane, 0, blocks_per_plane)
        };

        let blk_type = cfg.default_blk_type_id();
        let wl_layouts = build_wl_layouts(&translator, blk_type, cfg.nand.pages_per_block);
        let first_p_per_wl = wl_layouts.first().map(|w| w.pages_in_wl).unwrap_or(3);
        let is_uniform = wl_layouts.iter().all(|w| w.pages_in_wl == first_p_per_wl);
        let cold_uniform_pages_per_wl = if is_uniform {
            Some(first_p_per_wl as u64)
        } else {
            None
        };

        let planes = cfg.nand.planes_per_die as u64;
        let dies = die_slots.len() as u64;
        let mut sb_wl_cum_pages = Vec::with_capacity(wl_layouts.len() + 1);
        let mut acc = 0u64;
        sb_wl_cum_pages.push(0);
        for layout in &wl_layouts {
            acc += dies * planes * layout.pages_in_wl as u64;
            sb_wl_cum_pages.push(acc);
        }
        let sb_total_pages = acc.max(1);

        Self {
            die_slots,
            erased_in_current_sb,
            current_sb: 0,
            current_page_start: 0,
            next_die_idx: 0,
            max_write_blocks,
            pages_per_block: cfg.nand.pages_per_block,
            planes_per_die: cfg.nand.planes_per_die,
            units_per_page: cfg.units_per_page(),
            wl_layouts,
            sb_wl_cum_pages,
            sb_total_pages,
            cold_uniform_pages_per_wl,
            cold_block_base,
            cold_block_count,
            default_blk_type: blk_type,
            erase_on_new_block: cfg.ftl.erase_on_new_block,
            superblocks_opened: 0,
            translator,
        }
    }

    /// Number of 4KB mapping units needed for the next Die Multi-plane PU.
    /// Automatically reflects the current WL's `wl_type + 1` (e.g., 1 for SLC, 3 for TLC).
    pub fn next_pu_units(&self) -> usize {
        let resolved = self
            .translator
            .resolve(self.default_blk_type, self.current_page_start);
        let pages_in_wl = resolved.wl_type.pages_per_wl() as usize;
        self.planes_per_die as usize * pages_in_wl * self.units_per_page
    }

    pub fn alloc_die_pu(&mut self) -> Result<AllocatedPu> {
        if self.current_sb >= self.max_write_blocks {
            return Err(CoreError::Capacity(format!(
                "write superblock exhausted (max_write_blocks = {}); increase nand.blocks_per_plane in profile",
                self.max_write_blocks
            )));
        }

        if self.superblocks_opened <= self.current_sb {
            self.superblocks_opened = self.current_sb + 1;
        }

        let die_idx = self.next_die_idx;
        let slot = self.die_slots[die_idx];
        let sb = self.current_sb;
        let base_gppa_page = self.current_page_start;
        let resolved = self
            .translator
            .resolve(self.default_blk_type, base_gppa_page);
        let pages_in_wl = resolved.wl_type.pages_per_wl() as u16;
        let wl = resolved.wl_idx;

        let needs_erase = if self.erase_on_new_block && !self.erased_in_current_sb[die_idx] {
            self.erased_in_current_sb[die_idx] = true;
            true
        } else {
            false
        };

        // Advance cursor: Die -> next WL (via current_page_start += pages_in_wl) -> Superblock
        self.next_die_idx += 1;
        if self.next_die_idx >= self.die_slots.len() {
            self.next_die_idx = 0;
            let next_page = self.current_page_start + pages_in_wl as u32;
            if next_page >= self.pages_per_block {
                self.current_page_start = 0;
                self.current_sb += 1;
                self.erased_in_current_sb.fill(false);
            } else {
                self.current_page_start = next_page;
            }
        }

        Ok(AllocatedPu {
            die_slot_idx: die_idx,
            slot,
            superblock: sb,
            wl,
            wl_type: resolved.wl_type,
            base_gppa_page,
            pages_in_wl,
            needs_erase,
        })
    }

    /// Deterministically map a cold (unwritten) GLPA using the exact same Plane-major vertical
    /// layout as FTL writes (4KB offset -> LP/MP/UP -> Plane -> parallel Die -> WL -> Block).
    ///
    /// Strictly bijective (zero page aliasing) on both uniform TLC blocks and hybrid
    /// SLC/MLC/TLC/QLC blocks via cumulative WL page prefix sums.
    pub fn deterministic_cold_gppa(&self, glpa: u64) -> Gppa {
        let offset_4k = (glpa % self.units_per_page as u64) as u8;
        let page_unit = glpa / self.units_per_page as u64;

        let planes = self.planes_per_die as u64;
        let dies = self.die_slots.len() as u64;

        let (slot, plane, block, page) = if let Some(p_per_wl) = self.cold_uniform_pages_per_wl {
            // Fast O(1) path for uniform blocks (e.g. pure TLC: p_per_wl = 3)
            let page_in_wl = (page_unit % p_per_wl) as u32;
            let plane_unit = page_unit / p_per_wl;

            let plane = (plane_unit % planes) as u16;
            let die_unit = plane_unit / planes;

            let die_idx = (die_unit % dies) as usize;
            let slot = self.die_slots[die_idx];
            let wl_unit = die_unit / dies;

            let total_wls = self.wl_layouts.len() as u64;
            let wl_idx = (wl_unit % total_wls) as usize;
            let page = self.wl_layouts[wl_idx].base_page + page_in_wl;

            let block_off = ((wl_unit / total_wls) % self.cold_block_count as u64) as u32;
            (slot, plane, self.cold_block_base + block_off, page)
        } else {
            // Exact O(log WLs) bijective path for hybrid SLC/MLC/TLC/QLC blocks
            let block_off =
                ((page_unit / self.sb_total_pages) % self.cold_block_count as u64) as u32;
            let sb_page_idx = page_unit % self.sb_total_pages;

            let pos = self.sb_wl_cum_pages.partition_point(|&c| c <= sb_page_idx);
            let wl_idx = pos.saturating_sub(1).min(self.wl_layouts.len() - 1);
            let offset_in_sb_wl = sb_page_idx - self.sb_wl_cum_pages[wl_idx];

            let wl_layout = self.wl_layouts[wl_idx];
            let p_per_wl = wl_layout.pages_in_wl as u64;
            let die_stride = planes * p_per_wl;

            let die_idx = (offset_in_sb_wl / die_stride) as usize;
            let rem = offset_in_sb_wl % die_stride;
            let plane = (rem / p_per_wl) as u16;
            let page_in_wl = (rem % p_per_wl) as u32;
            let page = wl_layout.base_page + page_in_wl;

            (self.die_slots[die_idx], plane, self.cold_block_base + block_off, page)
        };

        Gppa::encode(
            self.default_blk_type,
            slot.ch,
            slot.ce,
            slot.die,
            plane,
            block,
            page,
            offset_4k,
        )
    }

    pub fn superblocks_opened(&self) -> u32 {
        self.superblocks_opened
    }

    pub fn current_sb(&self) -> u32 {
        self.current_sb
    }

    pub fn current_wl(&self) -> u32 {
        self.translator
            .resolve(self.default_blk_type, self.current_page_start)
            .wl_idx
    }
}

fn build_wl_layouts(
    translator: &PageTranslator,
    blk_type: u8,
    pages_per_block: u32,
) -> Vec<WlPageLayout> {
    let mut layouts = Vec::new();
    let mut page = 0u32;
    while page < pages_per_block {
        let resolved = translator.resolve(blk_type, page);
        let pages_in_wl = resolved.wl_type.pages_per_wl();
        layouts.push(WlPageLayout {
            base_page: page,
            pages_in_wl,
        });
        page += pages_in_wl;
    }
    layouts
}

fn build_die_slots(cfg: &SimConfig) -> Vec<DieSlot> {
    let dims = &cfg.ftl.parallel_order;
    let limit = |d: ParallelDim| -> u16 {
        match d {
            ParallelDim::Channel => cfg.nand.channels,
            ParallelDim::Ce => cfg.nand.ces_per_channel,
            ParallelDim::Die => cfg.nand.dies_per_ce,
        }
    };

    let mut slots = Vec::with_capacity(cfg.total_dies());
    // dims[0] varies fastest (innermost), dims[2] varies slowest (outermost)
    for d2 in 0..limit(dims[2]) {
        for d1 in 0..limit(dims[1]) {
            for d0 in 0..limit(dims[0]) {
                let mut ch = 0;
                let mut ce = 0;
                let mut die = 0;
                for &(dim, val) in &[(dims[0], d0), (dims[1], d1), (dims[2], d2)] {
                    match dim {
                        ParallelDim::Channel => ch = val,
                        ParallelDim::Ce => ce = val,
                        ParallelDim::Die => die = val,
                    }
                }
                slots.push(DieSlot { ch, ce, die });
            }
        }
    }
    slots
}
