use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::error::Result;
use crate::export::NfiExporter;
use crate::nfi::cmd_gen::NfiCommand;

pub struct CsvExporter<W: Write> {
    writer: BufWriter<W>,
}

impl CsvExporter<File> {
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::create(path)?;
        Self::new(file)
    }
}

impl<W: Write> CsvExporter<W> {
    pub fn new(inner: W) -> Result<Self> {
        let mut writer = BufWriter::with_capacity(256 * 1024, inner);
        writeln!(
            writer,
            "seq_id,host_line,host_tag,op_type,mp_group_id,ch,ce,die,plane,block,gppa_page,wl_type,wl_idx,page_offset,sector_mask,nand_cmd,glpa_start,glpa_count,is_cold_read,is_dummy"
        )?;
        Ok(Self { writer })
    }
}

impl<W: Write> NfiExporter for CsvExporter<W> {
    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()> {
        let tag_str = cmd
            .host_tag
            .map(|t| t.to_string())
            .unwrap_or_default();
        let glpa_str = cmd
            .glpa_start
            .map(|g| g.to_string())
            .unwrap_or_default();

        writeln!(
            self.writer,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},0x{:X},{},{},{},{},{}",
            cmd.seq_id,
            cmd.host_line,
            tag_str,
            cmd.op_type.as_str(),
            cmd.mp_group_id,
            cmd.ch,
            cmd.ce,
            cmd.die,
            cmd.plane,
            cmd.block,
            cmd.gppa_page,
            cmd.wl_type.as_str(),
            cmd.wl_idx,
            cmd.page_offset,
            cmd.sector_mask,
            cmd.nand_cmd,
            glpa_str,
            cmd.glpa_count,
            cmd.is_cold_read,
            cmd.is_dummy,
        )?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}
