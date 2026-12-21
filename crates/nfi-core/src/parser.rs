use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use crate::config::{parse_u8_hex_or_dec, SimConfig};
use crate::error::{CoreError, Result};

/// Standard SCSI / UFS opcodes handled on the data path.
pub const OP_READ_10: u8 = 0x28;
pub const OP_READ_16: u8 = 0x88;
pub const OP_WRITE_10: u8 = 0x2A;
pub const OP_WRITE_16: u8 = 0x8A;
pub const OP_UNMAP: u8 = 0x42;
pub const OP_SYNC_CACHE_10: u8 = 0x35;
pub const OP_SYNC_CACHE_16: u8 = 0x91;

#[derive(Debug, Clone, PartialEq)]
pub struct HostIoCmd {
    pub line_index: u64,
    pub send_time: Option<f64>,
    pub tag: Option<u32>,
    pub lun: u8,
    pub opcode: u8,
    pub lba: u64,
    pub byte_size: u64,
    pub chunk_raw: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    Read(HostIoCmd),
    Write(HostIoCmd),
    Unmap(HostIoCmd),
    SyncCache {
        line_index: u64,
        send_time: Option<f64>,
        tag: Option<u32>,
        lun: u8,
    },
    Filtered {
        send_time: Option<f64>,
        opcode: String,
        command: String,
    },
    SkippedUnmatched,
    MalformedIo {
        line_index: u64,
        opcode: String,
        command: String,
    },
}

#[derive(Debug, Clone, Copy)]
struct ColMap {
    match_col: Option<usize>,
    send_line_index: Option<usize>,
    send_time: Option<usize>,
    tag: Option<usize>,
    lun: Option<usize>,
    opcode: usize,
    command: Option<usize>,
    lba: usize,
    byte_sizes: usize,
    chunksize_raw: Option<usize>,
}

pub struct TraceParser<R: Read> {
    reader: csv::Reader<std::io::Chain<std::io::Cursor<Vec<u8>>, R>>,
    cols: ColMap,
    record: csv::StringRecord,
    row_seq: u64,
    host_sector_size_bytes: u64,
    skip_unmatched: bool,
}

impl TraceParser<BufReader<File>> {
    pub fn from_path(path: impl AsRef<Path>, cfg: &SimConfig) -> Result<Self> {
        let file = File::open(path)?;
        let buf = BufReader::with_capacity(256 * 1024, file);
        Self::from_reader_with_config(buf, cfg)
    }
}

impl<R: Read> TraceParser<R> {
    pub fn from_reader_with_config(reader: R, cfg: &SimConfig) -> Result<Self> {
        Self::from_reader_opts(
            reader,
            cfg.trace.host_sector_size_bytes,
            cfg.trace.skip_unmatched,
        )
    }

    pub fn from_reader(reader: R) -> Result<Self> {
        Self::from_reader_opts(reader, 4096, true)
    }

    pub fn from_reader_opts(
        mut reader: R,
        host_sector_size_bytes: u64,
        skip_unmatched: bool,
    ) -> Result<Self> {
        // Peek up to 4 KiB to auto-detect comma (CSV) vs tab (TSV/TXT) delimiter.
        let mut first_line = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        while first_line.len() < 4096 {
            let n = reader.read(&mut byte)?;
            if n == 0 {
                break;
            }
            first_line.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        let delimiter = if !first_line.contains(&b',') && first_line.contains(&b'\t') {
            b'\t'
        } else {
            b','
        };
        let chained = std::io::Cursor::new(first_line).chain(reader);

        let mut csv_reader = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .has_headers(true)
            .flexible(true)
            .trim(csv::Trim::All)
            .from_reader(chained);

        let headers = csv_reader.headers()?.clone();
        let mut map = HashMap::new();
        for (idx, h) in headers.iter().enumerate() {
            map.insert(h.trim().to_ascii_lowercase(), idx);
        }

        let opcode = *map
            .get("opcode")
            .ok_or_else(|| CoreError::Config("trace CSV missing 'opcode' column".into()))?;
        let lba = *map
            .get("lba")
            .ok_or_else(|| CoreError::Config("trace CSV missing 'LBA' column".into()))?;
        let byte_sizes = *map
            .get("byte_sizes")
            .or_else(|| map.get("byte_size"))
            .or_else(|| map.get("size"))
            .ok_or_else(|| CoreError::Config("trace CSV missing 'byte_sizes' column".into()))?;

        let cols = ColMap {
            match_col: map.get("match").copied(),
            send_line_index: map
                .get("send_line_index")
                .or_else(|| map.get("line_index"))
                .copied(),
            send_time: map
                .get("send_time")
                .or_else(|| map.get("timestamp"))
                .or_else(|| map.get("time"))
                .copied(),
            tag: map.get("tag").copied(),
            lun: map.get("lun").copied(),
            opcode,
            command: map.get("command").copied(),
            lba,
            byte_sizes,
            chunksize_raw: map.get("chunksize_raw").copied(),
        };

        Ok(Self {
            reader: csv_reader,
            cols,
            record: csv::StringRecord::new(),
            row_seq: 0,
            host_sector_size_bytes,
            skip_unmatched,
        })
    }

    pub fn next_event(&mut self) -> Result<Option<HostEvent>> {
        loop {
            if !self.reader.read_record(&mut self.record)? {
                return Ok(None);
            }
            self.row_seq += 1;

            if self.skip_unmatched {
                if let Some(col) = self.cols.match_col {
                    if let Some(m) = self.record.get(col) {
                        if m.trim().eq_ignore_ascii_case("false") {
                            return Ok(Some(HostEvent::SkippedUnmatched));
                        }
                    }
                }
            }

            let opcode_raw = self.record.get(self.cols.opcode).unwrap_or("").trim();
            if opcode_raw.is_empty() {
                continue;
            }
            let command_name = self
                .cols
                .command
                .and_then(|i| self.record.get(i))
                .unwrap_or("")
                .trim();

            let send_time = self
                .cols
                .send_time
                .and_then(|i| self.record.get(i))
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite());

            let Some(opcode) = parse_u8_hex_or_dec(opcode_raw) else {
                return Ok(Some(HostEvent::Filtered {
                    send_time,
                    opcode: opcode_raw.to_string(),
                    command: command_name.to_string(),
                }));
            };

            let line_index = self
                .cols
                .send_line_index
                .and_then(|i| self.record.get(i))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(self.row_seq);

            let tag = self
                .cols
                .tag
                .and_then(|i| self.record.get(i))
                .and_then(|s| s.parse::<u32>().ok());

            let lun_opt = self
                .cols
                .lun
                .and_then(|i| self.record.get(i))
                .and_then(parse_u8_hex_or_dec);

            match opcode {
                OP_READ_10 | OP_READ_16 => {
                    if let Some(cmd) = self.parse_io_cmd(line_index, send_time, tag, lun_opt, opcode) {
                        return Ok(Some(HostEvent::Read(cmd)));
                    }
                    return Ok(Some(HostEvent::MalformedIo {
                        line_index,
                        opcode: opcode_raw.to_string(),
                        command: command_name.to_string(),
                    }));
                }
                OP_WRITE_10 | OP_WRITE_16 => {
                    if let Some(cmd) = self.parse_io_cmd(line_index, send_time, tag, lun_opt, opcode) {
                        return Ok(Some(HostEvent::Write(cmd)));
                    }
                    return Ok(Some(HostEvent::MalformedIo {
                        line_index,
                        opcode: opcode_raw.to_string(),
                        command: command_name.to_string(),
                    }));
                }
                OP_UNMAP => {
                    if let Some(cmd) = self.parse_io_cmd(line_index, send_time, tag, lun_opt, opcode) {
                        return Ok(Some(HostEvent::Unmap(cmd)));
                    }
                    return Ok(Some(HostEvent::MalformedIo {
                        line_index,
                        opcode: opcode_raw.to_string(),
                        command: command_name.to_string(),
                    }));
                }
                OP_SYNC_CACHE_10 | OP_SYNC_CACHE_16 => {
                    // Distinguish SCSI SYNCHRONIZE CACHE from UIC/Query commands that lack LUN
                    if let Some(lun) = lun_opt {
                        return Ok(Some(HostEvent::SyncCache {
                            line_index,
                            send_time,
                            tag,
                            lun,
                        }));
                    }
                    return Ok(Some(HostEvent::Filtered {
                        send_time,
                        opcode: opcode_raw.to_string(),
                        command: command_name.to_string(),
                    }));
                }
                _ => {
                    return Ok(Some(HostEvent::Filtered {
                        send_time,
                        opcode: opcode_raw.to_string(),
                        command: command_name.to_string(),
                    }));
                }
            }
        }
    }

    fn parse_io_cmd(
        &self,
        line_index: u64,
        send_time: Option<f64>,
        tag: Option<u32>,
        lun_opt: Option<u8>,
        opcode: u8,
    ) -> Option<HostIoCmd> {
        let lun = lun_opt?;
        let lba = self.record.get(self.cols.lba)?.parse::<u64>().ok()?;
        let chunk_raw = self
            .cols
            .chunksize_raw
            .and_then(|i| self.record.get(i))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        let byte_size = match self
            .record
            .get(self.cols.byte_sizes)
            .and_then(|s| s.parse::<i64>().ok())
        {
            Some(v) if v > 0 => v as u64,
            // Fallback for UNMAP/IO rows where byte_sizes is -1/0 but chunksize_raw holds valid block count
            _ if chunk_raw > 0 => chunk_raw.saturating_mul(self.host_sector_size_bytes),
            _ => return None,
        };

        Some(HostIoCmd {
            line_index,
            send_time,
            tag,
            lun,
            opcode,
            lba,
            byte_size,
            chunk_raw,
        })
    }
}
