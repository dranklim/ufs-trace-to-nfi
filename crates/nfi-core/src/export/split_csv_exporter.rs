use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::export::csv_exporter::{write_csv_header, write_csv_row, CsvExporter};
use crate::export::NfiExporter;
use crate::nfi::cmd_gen::NfiCommand;

const MAX_OPEN_SEGMENT_FILES: usize = 32;

/// Primary streaming CSV exporter that optionally also fans out per-segment CSV files
/// (`<stem>_seg_000.csv`, `<stem>_seg_001.csv`, ...) with bounded open file descriptors.
pub struct SplitCsvExporter {
    primary: CsvExporter<File>,
    base_dir: PathBuf,
    file_stem: String,
    extension: String,
    enabled: bool,
    include_fc: bool,
    created_segments: HashSet<usize>,
    open_writers: HashMap<usize, BufWriter<File>>,
    open_order: VecDeque<usize>,
    pub segment_files: Vec<PathBuf>,
}

impl SplitCsvExporter {
    pub fn create(primary_path: impl AsRef<Path>, split_files: bool) -> Result<Self> {
        Self::create_with_fc(primary_path, split_files, false)
    }

    pub fn create_with_fc(
        primary_path: impl AsRef<Path>,
        split_files: bool,
        include_fc: bool,
    ) -> Result<Self> {
        let p = primary_path.as_ref();
        let primary = CsvExporter::create_with_fc(p, include_fc)?;
        let base_dir = p
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let file_stem = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("out_nfi_cmds")
            .to_string();
        let extension = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("csv")
            .to_string();

        Ok(Self {
            primary,
            base_dir,
            file_stem,
            extension,
            enabled: split_files,
            include_fc,
            created_segments: HashSet::new(),
            open_writers: HashMap::new(),
            open_order: VecDeque::new(),
            segment_files: Vec::new(),
        })
    }

    fn segment_path(&self, seg_id: usize) -> PathBuf {
        self.base_dir
            .join(format!("{}_seg_{:03}.{}", self.file_stem, seg_id, self.extension))
    }

    fn write_to_segment(&mut self, seg_id: usize, cmd: &NfiCommand) -> Result<()> {
        if !self.open_writers.contains_key(&seg_id) {
            if self.open_writers.len() >= MAX_OPEN_SEGMENT_FILES {
                if let Some(evict_id) = self.open_order.pop_front() {
                    if let Some(mut w) = self.open_writers.remove(&evict_id) {
                        w.flush()?;
                    }
                }
            }
            let path = self.segment_path(seg_id);
            let is_new = self.created_segments.insert(seg_id);
            let file = if is_new {
                self.segment_files.push(path.clone());
                File::create(&path)?
            } else {
                OpenOptions::new().append(true).open(&path)?
            };
            let mut writer = BufWriter::with_capacity(64 * 1024, file);
            if is_new {
                write_csv_header(&mut writer, self.include_fc)?;
            }
            self.open_writers.insert(seg_id, writer);
            self.open_order.push_back(seg_id);
        }

        if let Some(w) = self.open_writers.get_mut(&seg_id) {
            write_csv_row(w, cmd, self.include_fc)?;
        }
        Ok(())
    }
}

impl NfiExporter for SplitCsvExporter {
    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()> {
        self.primary.write_cmd(cmd)?;
        if self.enabled {
            if let Some(seg_id) = cmd.segment_id {
                self.write_to_segment(seg_id, cmd)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.primary.finish()?;
        for w in self.open_writers.values_mut() {
            w.flush()?;
        }
        self.open_writers.clear();
        self.open_order.clear();
        self.segment_files.sort();
        Ok(())
    }
}
