pub mod csv_exporter;

use crate::error::Result;
use crate::nfi::cmd_gen::NfiCommand;

/// Pluggable backend stimulus exporter interface.
/// Implement this trait to emit custom RTL / simulator / hardware tester formats.
pub trait NfiExporter {
    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()>;
    fn finish(&mut self) -> Result<()>;
}

/// In-memory collector useful for unit tests and GUI preview windows.
#[derive(Debug, Default)]
pub struct VecExporter {
    pub commands: Vec<NfiCommand>,
}

impl NfiExporter for VecExporter {
    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()> {
        self.commands.push(cmd.clone());
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Zero-I/O exporter for ultra-fast stats-only analysis on massive traces.
#[derive(Debug, Default)]
pub struct NullExporter;

impl NfiExporter for NullExporter {
    #[inline]
    fn write_cmd(&mut self, _cmd: &NfiCommand) -> Result<()> {
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}
