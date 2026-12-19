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

    pub fn allocated_chunks(&self) -> usize {
        self.chunks.len()
    }
}
