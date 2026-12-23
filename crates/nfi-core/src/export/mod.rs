pub mod csv_exporter;
pub mod split_csv_exporter;

use crate::error::Result;
use crate::nfi::cmd_gen::NfiCommand;

/// Pluggable backend stimulus exporter interface.
/// Implement this trait to emit custom RTL / simulator / hardware tester formats.
pub trait NfiExporter {
    /// Optionally notify the exporter of the current host command arrival timestamp (microseconds).
    #[inline]
    fn set_arrival_time_us(&mut self, _us: f64) {}
    /// Optional flush barrier (e.g. invoked on `SYNCHRONIZE CACHE`) to finalize staged command groups.
    #[inline]
    fn flush_barrier(&mut self) -> Result<()> {
        Ok(())
    }
    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()>;
    fn finish(&mut self) -> Result<()>;
}

impl<E: NfiExporter + ?Sized> NfiExporter for &mut E {
    #[inline]
    fn set_arrival_time_us(&mut self, us: f64) {
        (**self).set_arrival_time_us(us);
    }

    #[inline]
    fn flush_barrier(&mut self) -> Result<()> {
        (**self).flush_barrier()
    }

    #[inline]
    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()> {
        (**self).write_cmd(cmd)
    }

    fn finish(&mut self) -> Result<()> {
        (**self).finish()
    }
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

/// Wraps any `NfiExporter` and captures up to `limit` commands in memory for GUI preview
/// while streaming all commands through to the inner exporter with O(1) memory beyond `limit`.
pub struct PreviewTeeExporter<E: NfiExporter> {
    inner: E,
    limit: usize,
    pub preview: Vec<NfiCommand>,
}

impl<E: NfiExporter> PreviewTeeExporter<E> {
    pub fn new(inner: E, limit: usize) -> Self {
        Self {
            inner,
            limit,
            preview: Vec::with_capacity(limit.min(4096)),
        }
    }

    pub fn into_inner(self) -> (E, Vec<NfiCommand>) {
        (self.inner, self.preview)
    }
}

impl<E: NfiExporter> NfiExporter for PreviewTeeExporter<E> {
    #[inline]
    fn set_arrival_time_us(&mut self, us: f64) {
        self.inner.set_arrival_time_us(us);
    }

    #[inline]
    fn flush_barrier(&mut self) -> Result<()> {
        self.inner.flush_barrier()
    }

    #[inline]
    fn write_cmd(&mut self, cmd: &NfiCommand) -> Result<()> {
        if self.preview.len() < self.limit {
            self.preview.push(cmd.clone());
        }
        self.inner.write_cmd(cmd)
    }

    fn finish(&mut self) -> Result<()> {
        self.inner.finish()
    }
}
