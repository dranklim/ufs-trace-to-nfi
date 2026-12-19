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
/// 5. After `wl_idx + 1 >= wls_per_block`, rolls over to `superblock + 1` at `current_page_start = 0`.
pub struct SuperblockAllocator {
    die_slots: Vec<DieSlot>,
    erased_in_current_sb: Vec<bool>,
    current_sb: u32,
    current_page_start: u32,
    next_die_idx: usize,
    max_write_blocks: u32,
    wls_per_block: u32,
    planes_per_die: u16,
    units_per_page: usize,
    wl_layouts: Vec<WlPageLayout>,
    cold_nominal_pages_per_wl: u64,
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
        let wl_layouts = build_wl_layouts(&translator, blk_type, cfg.nand.wls_per_block);
        let cold_nominal_pages_per_wl = wl_layouts
            .iter()
            .map(|w| w.pages_in_wl as u64)
            .max()
            .unwrap_or(3);

        Self {
            die_slots,
            erased_in_current_sb,
            current_sb: 0,
            current_page_start: 0,
            next_die_idx: 0,
            max_write_blocks,
            wls_per_block: cfg.nand.wls_per_block,
            planes_per_die: cfg.nand.planes_per_die,
            units_per_page: cfg.units_per_page(),
            wl_layouts,
            cold_nominal_pages_per_wl,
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
            if wl + 1 >= self.wls_per_block {
                self.current_page_start = 0;
                self.current_sb += 1;
                self.erased_in_current_sb.fill(false);
            } else {
                self.current_page_start += pages_in_wl as u32;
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
    /// layout as FTL writes:
    /// 4KB offset -> LP/MP/UP within Plane (48KB) -> Plane 0..5 (288KB/Die) -> parallel Die -> WL -> Block.
    pub fn deterministic_cold_gppa(&self, glpa: u64) -> Gppa {
        let offset_4k = (glpa % self.units_per_page as u64) as u8;
        let page_unit = glpa / self.units_per_page as u64;

        let page_in_wl_raw = (page_unit % self.cold_nominal_pages_per_wl) as u32;
        let plane_unit = page_unit / self.cold_nominal_pages_per_wl;

        let plane = (plane_unit % self.planes_per_die as u64) as u16;
        let die_unit = plane_unit / self.planes_per_die as u64;

        let die_idx = (die_unit % self.die_slots.len() as u64) as usize;
        let slot = self.die_slots[die_idx];
        let wl_unit = die_unit / self.die_slots.len() as u64;

        let wl_idx = (wl_unit % self.wls_per_block as u64) as usize;
        let wl_layout = self.wl_layouts[wl_idx];
        let page = wl_layout.base_page + (page_in_wl_raw % wl_layout.pages_in_wl);

        let block_off = ((wl_unit / self.wls_per_block as u64) % self.cold_block_count as u64) as u32;
        let block = self.cold_block_base + block_off;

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
    wls_per_block: u32,
) -> Vec<WlPageLayout> {
    let mut layouts = Vec::with_capacity(wls_per_block as usize);
    let mut page = 0u32;
    for _ in 0..wls_per_block {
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
