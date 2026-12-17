//! Shared float64 buffer-protocol seam for the Python bindings.
//!
//! [`F64Buffer`] is a validated export of a C-contiguous `float64` buffer
//! (a numpy array, a stdlib `array.array('d')`, ...). [`buffers_overlap`]
//! compares two exports' byte ranges so a batch that reads one buffer while
//! writing another refuses an aliased pair instead of racing them.

use pyo3::buffer::{Element, PyUntypedBuffer};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

/// A validated `float64` Python buffer export.
///
/// Wraps [`PyUntypedBuffer`] directly instead of `PyBuffer<f64>` because
/// `PyUntypedBuffer::into_typed::<f64>` rejects misaligned base pointers even
/// when `item_count() == 0`, while CPython's empty `array.array("d")` exports
/// a static 1-byte dummy pointer whose alignment is linker-dependent.
/// Non-empty buffers are still required to be non-null and `f64`-aligned.
pub(crate) struct F64Buffer(PyUntypedBuffer);

impl F64Buffer {
    pub(crate) fn get(
        obj: &Bound<'_, PyAny>,
        format_err: &'static str,
        align_err: &'static str,
    ) -> PyResult<Self> {
        let buffer = PyUntypedBuffer::get(obj).map_err(|_| PyValueError::new_err(format_err))?;
        if buffer.item_size() != std::mem::size_of::<f64>()
            || !f64::is_compatible_format(buffer.format())
        {
            return Err(PyValueError::new_err(format_err));
        }
        if buffer.item_count() > 0
            && (buffer.buf_ptr().is_null()
                || buffer.buf_ptr().align_offset(std::mem::align_of::<f64>()) != 0)
        {
            return Err(PyValueError::new_err(align_err));
        }
        Ok(Self(buffer))
    }

    pub(crate) fn readonly(&self) -> bool {
        self.0.readonly()
    }

    pub(crate) fn item_count(&self) -> usize {
        self.0.item_count()
    }

    pub(crate) fn dimensions(&self) -> usize {
        self.0.dimensions()
    }

    pub(crate) fn shape(&self) -> &[usize] {
        self.0.shape()
    }

    pub(crate) fn strides(&self) -> &[isize] {
        self.0.strides()
    }

    pub(crate) fn is_c_contiguous(&self) -> bool {
        self.0.is_c_contiguous()
    }

    pub(crate) fn buf_ptr(&self) -> *mut std::ffi::c_void {
        self.0.buf_ptr()
    }

    /// The buffer's byte length, the exact memory block a contiguous export
    /// spans.
    pub(crate) fn len_bytes(&self) -> usize {
        self.0.len_bytes()
    }
}

/// Whether two buffer exports share any byte, so a batch that reads one
/// while writing the other must refuse the pair rather than race them.
///
/// The ranges are the base pointer and [`F64Buffer::len_bytes`]; the ends
/// use `checked_add`, and an overflowing end is treated as overlapping so an
/// impossible size fails closed. An empty buffer spans no bytes and never
/// overlaps.
pub(crate) fn buffers_overlap(a: &F64Buffer, b: &F64Buffer) -> bool {
    if a.len_bytes() == 0 || b.len_bytes() == 0 {
        return false;
    }
    fn range(buffer: &F64Buffer) -> Option<(usize, usize)> {
        let start = buffer.buf_ptr() as usize;
        let end = start.checked_add(buffer.len_bytes())?;
        Some((start, end))
    }
    let (Some((a_start, a_end)), Some((b_start, b_end))) = (range(a), range(b)) else {
        // An overflowing range cannot be reasoned about; refuse the pair.
        return true;
    };
    a_start < b_end && b_start < a_end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_exports_of_one_array_overlap() {
        Python::attach(|py| {
            let array = numpy::PyArray1::<f64>::zeros(py, 4, false);
            let a = F64Buffer::get(array.as_any(), "f64", "aligned").expect("f64 buffer");
            let b = F64Buffer::get(array.as_any(), "f64", "aligned").expect("f64 buffer");
            assert!(buffers_overlap(&a, &b));
        });
    }

    #[test]
    fn distinct_arrays_do_not_overlap() {
        Python::attach(|py| {
            let first = numpy::PyArray1::<f64>::zeros(py, 4, false);
            let second = numpy::PyArray1::<f64>::zeros(py, 4, false);
            let a = F64Buffer::get(first.as_any(), "f64", "aligned").expect("f64 buffer");
            let b = F64Buffer::get(second.as_any(), "f64", "aligned").expect("f64 buffer");
            assert!(!buffers_overlap(&a, &b));
        });
    }

    #[test]
    fn an_empty_buffer_never_overlaps() {
        Python::attach(|py| {
            let empty = numpy::PyArray1::<f64>::zeros(py, 0, false);
            let full = numpy::PyArray1::<f64>::zeros(py, 4, false);
            let a = F64Buffer::get(empty.as_any(), "f64", "aligned").expect("f64 buffer");
            let b = F64Buffer::get(full.as_any(), "f64", "aligned").expect("f64 buffer");
            assert!(!buffers_overlap(&a, &b));
        });
    }
}
