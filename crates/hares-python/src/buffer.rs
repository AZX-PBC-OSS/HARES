//! Shared float64 buffer-protocol seam for the Python bindings.
//!
//! [`F64Buffer`] is a validated export of a C-contiguous `float64` buffer
//! (a numpy array, a stdlib `array.array('d')`, ...): construction enforces
//! format, item size, C-contiguity, and (when non-empty) non-null alignment.
//! [`buffers_overlap`] compares two contiguous exports' byte ranges so a batch
//! that reads one buffer while writing another refuses an aliased pair instead
//! of racing them.

use pyo3::buffer::{Element, PyUntypedBuffer};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

/// A validated C-contiguous `float64` Python buffer export.
///
/// Wraps [`PyUntypedBuffer`] directly instead of `PyBuffer<f64>` because
/// `PyUntypedBuffer::into_typed::<f64>` rejects misaligned base pointers even
/// when `item_count() == 0`, while CPython's empty `array.array("d")` exports
/// a static 1-byte dummy pointer whose alignment is linker-dependent.
/// Every export is required to be C-contiguous, and non-empty buffers are
/// required to be non-null and `f64`-aligned.
pub(crate) struct F64Buffer(PyUntypedBuffer);

impl F64Buffer {
    pub(crate) fn get(
        obj: &Bound<'_, PyAny>,
        format_err: &'static str,
        align_err: &'static str,
        contig_err: &'static str,
    ) -> PyResult<Self> {
        let buffer = PyUntypedBuffer::get(obj).map_err(|_| PyValueError::new_err(format_err))?;
        if buffer.item_size() != std::mem::size_of::<f64>()
            || !f64::is_compatible_format(buffer.format())
        {
            return Err(PyValueError::new_err(format_err));
        }
        if !buffer.is_c_contiguous() {
            return Err(PyValueError::new_err(contig_err));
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

    pub(crate) fn buf_ptr(&self) -> *mut std::ffi::c_void {
        self.0.buf_ptr()
    }

    /// The buffer's byte length, the exact memory block a contiguous export
    /// spans.
    pub(crate) fn len_bytes(&self) -> usize {
        self.0.len_bytes()
    }
}

/// Whether two C-contiguous buffer exports share any byte, so a batch that
/// reads one while writing the other must refuse the pair rather than race
/// them.
///
/// Because [`F64Buffer::get`] enforces C-contiguity on every export, each
/// non-empty buffer spans `[buf_ptr, buf_ptr + len_bytes)` exactly. The ends
/// use `checked_add`, and an overflowing end (or any unexpected non-contiguous
/// view) fails closed as overlapping. An empty buffer spans no bytes and never
/// overlaps.
pub(crate) fn buffers_overlap(a: &F64Buffer, b: &F64Buffer) -> bool {
    if a.len_bytes() == 0 || b.len_bytes() == 0 {
        return false;
    }
    if !a.0.is_c_contiguous() || !b.0.is_c_contiguous() {
        return true;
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
            let a =
                F64Buffer::get(array.as_any(), "f64", "aligned", "contiguous").expect("f64 buffer");
            let b =
                F64Buffer::get(array.as_any(), "f64", "aligned", "contiguous").expect("f64 buffer");
            assert!(buffers_overlap(&a, &b));
        });
    }

    #[test]
    fn distinct_arrays_do_not_overlap() {
        Python::attach(|py| {
            let first = numpy::PyArray1::<f64>::zeros(py, 4, false);
            let second = numpy::PyArray1::<f64>::zeros(py, 4, false);
            let a =
                F64Buffer::get(first.as_any(), "f64", "aligned", "contiguous").expect("f64 buffer");
            let b = F64Buffer::get(second.as_any(), "f64", "aligned", "contiguous")
                .expect("f64 buffer");
            assert!(!buffers_overlap(&a, &b));
        });
    }

    #[test]
    fn an_empty_buffer_never_overlaps() {
        Python::attach(|py| {
            let empty = numpy::PyArray1::<f64>::zeros(py, 0, false);
            let full = numpy::PyArray1::<f64>::zeros(py, 4, false);
            let a =
                F64Buffer::get(empty.as_any(), "f64", "aligned", "contiguous").expect("f64 buffer");
            let b =
                F64Buffer::get(full.as_any(), "f64", "aligned", "contiguous").expect("f64 buffer");
            assert!(!buffers_overlap(&a, &b));
        });
    }

    #[test]
    fn strided_and_fortran_views_are_refused() {
        Python::attach(|py| {
            let builtins = py.import("builtins").expect("builtins");
            let slice_ty = builtins.getattr("slice").expect("slice");
            let step_two = slice_ty.call1((py.None(), py.None(), 2)).expect("slice");

            let array = numpy::PyArray1::<f64>::zeros(py, 6, false);
            let strided = array.as_any().get_item(step_two).expect("strided view");
            let err = match F64Buffer::get(&strided, "f64", "aligned", "must be C-contiguous") {
                Ok(_) => panic!("strided view must be refused"),
                Err(err) => err,
            };
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(
                err.value(py).to_string().contains("must be C-contiguous"),
                "unexpected error: {}",
                err.value(py)
            );

            let fortran = numpy::PyArray2::<f64>::zeros(py, [2, 3], true);
            let err =
                match F64Buffer::get(fortran.as_any(), "f64", "aligned", "must be C-contiguous") {
                    Ok(_) => panic!("Fortran-ordered 2D array must be refused"),
                    Err(err) => err,
                };
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(
                err.value(py).to_string().contains("must be C-contiguous"),
                "unexpected error: {}",
                err.value(py)
            );
        });
    }
}
