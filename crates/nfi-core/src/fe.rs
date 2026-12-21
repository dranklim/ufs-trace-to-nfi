use std::collections::{HashMap, HashSet};

use crate::config::SimConfig;
use crate::parser::{HostEvent, HostIoCmd};

#[derive(Debug, Clone, PartialEq)]
pub enum FeRequest {
    Read {
        line_index: u64,
        send_time: Option<f64>,
        tag: Option<u32>,
        glpa_start: u64,
        glpa_count: u64,
    },
    Write {
        line_index: u64,
        send_time: Option<f64>,
        tag: Option<u32>,
        glpa_start: u64,
        glpa_count: u64,
    },
    Unmap {
        line_index: u64,
        send_time: Option<f64>,
        tag: Option<u32>,
        glpa_start: u64,
        glpa_count: u64,
    },
    SyncCache {
        line_index: u64,
        send_time: Option<f64>,
        tag: Option<u32>,
    },
}

pub struct Frontend {
    host_sector_size_bytes: u64,
    mapping_unit_bytes: u64,
    default_lun_stride_glpa: u64,
    lun_offsets: HashMap<u8, u64>,
    explicit_offsets: HashSet<u64>,
}

impl Frontend {
    pub fn new(cfg: &SimConfig) -> Self {
        let lun_offsets = cfg.parsed_lun_offsets();
        let explicit_offsets = lun_offsets.values().copied().collect();
        Self {
            host_sector_size_bytes: cfg.trace.host_sector_size_bytes,
            mapping_unit_bytes: cfg.nand.mapping_unit_kb as u64 * 1024,
            default_lun_stride_glpa: cfg.trace.default_lun_stride_glpa,
            lun_offsets,
            explicit_offsets,
        }
    }

    pub fn translate(&self, event: &HostEvent) -> Option<FeRequest> {
        match event {
            HostEvent::Read(cmd) => {
                let (glpa_start, glpa_count) = self.lba_to_glpa_range(cmd);
                Some(FeRequest::Read {
                    line_index: cmd.line_index,
                    send_time: cmd.send_time,
                    tag: cmd.tag,
                    glpa_start,
                    glpa_count,
                })
            }
            HostEvent::Write(cmd) => {
                let (glpa_start, glpa_count) = self.lba_to_glpa_range(cmd);
                Some(FeRequest::Write {
                    line_index: cmd.line_index,
                    send_time: cmd.send_time,
                    tag: cmd.tag,
                    glpa_start,
                    glpa_count,
                })
            }
            HostEvent::Unmap(cmd) => {
                let (glpa_start, glpa_count) = self.lba_to_glpa_range(cmd);
                Some(FeRequest::Unmap {
                    line_index: cmd.line_index,
                    send_time: cmd.send_time,
                    tag: cmd.tag,
                    glpa_start,
                    glpa_count,
                })
            }
            HostEvent::SyncCache {
                line_index,
                send_time,
                tag,
                ..
            } => Some(FeRequest::SyncCache {
                line_index: *line_index,
                send_time: *send_time,
                tag: *tag,
            }),
            HostEvent::Filtered { .. }
            | HostEvent::SkippedUnmatched
            | HostEvent::MalformedIo { .. } => None,
        }
    }

    /// Split and align [lba * sector_size, lba * sector_size + byte_size) to 4KB GLPA units
    /// and add the LUN base offset (using explicit `lun_offsets` or isolated `lun * default_lun_stride_glpa`).
    pub fn lba_to_glpa_range(&self, cmd: &HostIoCmd) -> (u64, u64) {
        let start_byte = cmd.lba.saturating_mul(self.host_sector_size_bytes);
        let end_byte = start_byte.saturating_add(cmd.byte_size);

        let start_unit = start_byte / self.mapping_unit_bytes;
        let end_unit = end_byte.div_ceil(self.mapping_unit_bytes);
        let count = end_unit.saturating_sub(start_unit).max(1);

        let lun_base = self.lun_offsets.get(&cmd.lun).copied().unwrap_or_else(|| {
            let candidate = (cmd.lun as u64).saturating_mul(self.default_lun_stride_glpa);
            // Avoid colliding with an explicit offset configured for a different LUN
            if self.explicit_offsets.contains(&candidate) {
                (256u64 + cmd.lun as u64).saturating_mul(self.default_lun_stride_glpa)
            } else {
                candidate
            }
        });
        (lun_base.saturating_add(start_unit), count)
    }
}
