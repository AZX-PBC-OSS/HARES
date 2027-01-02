//! Diagnostic process-memory bindings.

use hares_types::{ProcessMemory, process_memory};
use pyo3::prelude::*;

/// The process's resident memory at the time of a measurement.
#[pyclass(frozen, name = "ProcessMemory")]
#[derive(Debug, Clone, Copy)]
pub struct PyProcessMemory {
    inner: ProcessMemory,
}

impl PyProcessMemory {
    /// Wraps one diagnostic process-memory reading for a Python attribute.
    pub(crate) fn from_inner(inner: ProcessMemory) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyProcessMemory {
    /// Current resident set size in bytes, or `None` when unavailable.
    #[getter]
    fn rss_bytes(&self) -> Option<u64> {
        self.inner.rss_bytes
    }

    /// Peak resident set size in bytes, or `None` when unavailable.
    #[getter]
    fn peak_rss_bytes(&self) -> Option<u64> {
        self.inner.peak_rss_bytes
    }

    /// The measurement source: `"linux-proc-status"` or `"unavailable"`.
    #[getter]
    fn source(&self) -> &'static str {
        self.inner.source
    }

    fn __repr__(&self) -> String {
        format!(
            "ProcessMemory(rss_bytes={:?}, peak_rss_bytes={:?}, source={:?})",
            self.inner.rss_bytes, self.inner.peak_rss_bytes, self.inner.source
        )
    }
}

/// Reads the current process's resident memory for diagnostics.
#[pyfunction]
pub fn process_memory_usage() -> PyProcessMemory {
    PyProcessMemory::from_inner(process_memory())
}
