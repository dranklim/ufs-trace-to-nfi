use std::collections::HashMap;

use crate::nfi::addr::Gppa;

const CHUNK_SHIFT: u32 = 12;
const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT; // 4096 entries (32 KiB per chunk)
const CHUNK_MASK: usize = CHUNK_SIZE - 1;

/// Compact two-level chunked L2P mapping table.
///
/// Allocates 32 KiB flat arrays on demand per 4096-GLPA region so huge sparse
/// LBA spaces remain memory-efficient while sequential runs stay cache-friendly.
#[derive(Debug, Default)]
pub struct L2pTable {
    chunks: HashMap<u64, Box<[Gppa; CHUNK_SIZE]>>,
}

impl L2pTable {
    pub fn new() -> Self {
        Self {
            chunks: HashMap::new(),
        }
    }

    #[inline]
    pub fn get(&self, glpa: u64) -> Gppa {
        let chunk_idx = glpa >> CHUNK_SHIFT;
        let offset = (glpa as usize) & CHUNK_MASK;
        self.chunks
            .get(&chunk_idx)
            .map(|c| c[offset])
            .unwrap_or(Gppa::INVALID)
    }

    #[inline]
    pub fn set(&mut self, glpa: u64, gppa: Gppa) {
        let chunk_idx = glpa >> CHUNK_SHIFT;
        let offset = (glpa as usize) & CHUNK_MASK;
        let chunk = self
            .chunks
            .entry(chunk_idx)
            .or_insert_with(|| Box::new([Gppa::INVALID; CHUNK_SIZE]));
        chunk[offset] = gppa;
    }

    #[inline]
    pub fn unmap(&mut self, glpa: u64) {
        let chunk_idx = glpa >> CHUNK_SHIFT;
        if let Some(chunk) = self.chunks.get_mut(&chunk_idx) {
            let offset = (glpa as usize) & CHUNK_MASK;
            chunk[offset] = Gppa::INVALID;
        }
    }

    /// Chunk-aware range UNMAP: skips unallocated chunks in O(1) and frees fully-covered chunks.
    /// Safe and fast even for multi-hundred-GB full-LUN discard commands.
    pub fn unmap_range(&mut self, glpa_start: u64, glpa_count: u64) {
        if glpa_count == 0 || self.chunks.is_empty() {
            return;
        }
        let glpa_end = glpa_start.saturating_add(glpa_count);
        let first_chunk = glpa_start >> CHUNK_SHIFT;
        let last_chunk = glpa_end.saturating_sub(1) >> CHUNK_SHIFT;
        let span_chunks = last_chunk.saturating_sub(first_chunk).saturating_add(1);

        // If range spans far more chunks than currently allocated, scan allocated keys instead
        if span_chunks > (self.chunks.len() as u64).saturating_mul(2) + 64 {
            let matching: Vec<u64> = self
                .chunks
                .keys()
                .copied()
                .filter(|&cid| cid >= first_chunk && cid <= last_chunk)
                .collect();
            for cid in matching {
                self.unmap_in_chunk(cid, glpa_start, glpa_end);
            }
        } else {
            for cid in first_chunk..=last_chunk {
                self.unmap_in_chunk(cid, glpa_start, glpa_end);
            }
        }
    }

    fn unmap_in_chunk(&mut self, chunk_idx: u64, glpa_start: u64, glpa_end: u64) {
        let chunk_base = chunk_idx << CHUNK_SHIFT;
        let chunk_end = chunk_base.saturating_add(CHUNK_SIZE as u64);

        if glpa_start <= chunk_base && glpa_end >= chunk_end {
            self.chunks.remove(&chunk_idx);
            return;
        }

        if let Some(chunk) = self.chunks.get_mut(&chunk_idx) {
            let from = glpa_start.saturating_sub(chunk_base) as usize;
            let to = (glpa_end.min(chunk_end) - chunk_base) as usize;
            chunk[from..to].fill(Gppa::INVALID);
        }
    }

    pub fn allocated_chunks(&self) -> usize {
        self.chunks.len()
    }
}
