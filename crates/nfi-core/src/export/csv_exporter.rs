use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::error::Result;
use crate::export::NfiExporter;
use crate::nfi::cmd_gen::NfiCommand;

pub struct CsvExporter<W: Write> {
    writer: BufWriter<W>,
    include_fc: bool,
}

pub(crate) fn write_csv_header<W: Write>(writer: &mut W, include_fc: bool) -> Result<()> {
    if include_fc {
        writeln!(
            writer,
            "seq_id,host_line,host_tag,op_type,mp_group_id,ch,ce,die,plane,block,gppa_page,wl_type,wl_idx,page_offset,sector_mask,nand_cmd,glpa_start,glpa_count,is_cold_read,is_dummy,segment_id,cmd_source,issue_us,done_us,fc_wait_us"
        )?;
    } else {
        writeln!(
            writer,
            "seq_id,host_line,host_tag,op_type,mp_group_id,ch,ce,die,plane,block,gppa_page,wl_type,wl_idx,page_offset,sector_mask,nand_cmd,glpa_start,glpa_count,is_cold_read,is_dummy,segment_id,cmd_source"
        )?;
    }
    Ok(())
}

pub(crate) fn write_csv_row<W: Write>(
    writer: &mut W,
    cmd: &NfiCommand,
    include_fc: bool,
) -> Result<()> {
    let tag_str = cmd.host_tag.map(|t| t.to_string()).unwrap_or_default();
    let glpa_str = cmd.glpa_start.map(|g| g.to_string()).unwrap_or_default();
    let seg_str = cmd.segment_id.map(|s| s.to_string()).unwrap_or_default();

    write!(
        writer,
        "{},{},{},{},{},{},{},{},{},{},{},{},{},{},0x{:X},{},{},{},{},{},{},{}",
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
        seg_str,
        cmd.cmd_source.as_str(),
    )?;
    if include_fc {
        let fmt_opt = |v: Option<f64>| v.map(|x| format!("{x:.2}")).unwrap_or_default();
        write!(
            writer,
            ",{},{},{}",
            fmt_opt(cmd.issue_us),
            fmt_opt(cmd.done_us),
            fmt_opt(cmd.fc_wait_us)
        )?;
    }
    writeln!(writer)?;
    Ok(())
}

impl CsvExporter<File> {
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        Self::create_with_fc(path, false)
    }

    pub fn create_with_fc(path: impl AsRef<Path>, include_fc: bool) -> Result<Self> {
        let file = File::create(path)?;
        Self::new_with_fc(file, include_fc)
    }
}

impl<W: Write> CsvExporter<W> {
    pub fn new(inner: W) -> Result<Self> {
        Self::new_with_fc(inner, false)
    }

    pub fn new_with_fc(inner: W, include_fc: bool) -> Result<Self> {
        let mut writer = BufWriter::with_capacity(256 * 1024, inner);
        write_csv_header(&mut writer, include_fc)?;
        Ok(Self { writer, include_fc })
    }
}

impl<W: Write> NfiExporter for CsvExporter<W> {
    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()> {
        write_csv_row(&mut self.writer, cmd, self.include_fc)
    }

    fn finish(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}
