//! Shared float64 buffer-protocol seam for the Python bindings.
//!
//! [`F64Buffer`] is a validated export of a C-contiguous `float64` buffer
//! (a numpy array, a stdlib `array.array('d')`, ...): construction enforces
//! format, item size, C-contiguity, and (when non-empty) non-null alignment.
//! [`buffers_overlap`] compares two contiguous exports' byte ranges so a batch
//! that reads one buffer while writing another refuses an aliased pair instead
//! of racing them.

use pyo3::buffer::PyUntypedBuffer;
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
        format_err: &str,
        align_err: &str,
        contig_err: &str,
    ) -> PyResult<Self> {
        let buffer =
            PyUntypedBuffer::get(obj).map_err(|_| PyValueError::new_err(format_err.to_string()))?;
        // A typed slice reinterprets the export's bytes, so the format must
        // name both float64 and this target's byte order. Spell out the
        // single-value PEP 3118 formats rather than inheriting the buffer
        // dependency's endian-screening behavior.
        let native_float64 = match buffer.format().to_bytes() {
            [b'd'] | [b'@', b'd'] | [b'=', b'd'] => true,
            [b'<', b'd'] => cfg!(target_endian = "little"),
            [b'>', b'd'] | [b'!', b'd'] => cfg!(target_endian = "big"),
            _ => false,
        };
        if buffer.item_size() != std::mem::size_of::<f64>() || !native_float64 {
            return Err(PyValueError::new_err(format_err.to_string()));
        }
        if !buffer.is_c_contiguous() {
            return Err(PyValueError::new_err(contig_err.to_string()));
        }
        if buffer.item_count() > 0
            && (buffer.buf_ptr().is_null()
                || buffer.buf_ptr().align_offset(std::mem::align_of::<f64>()) != 0)
        {
            return Err(PyValueError::new_err(align_err.to_string()));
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

    /// The exported values as a shared slice. A zero-item export yields an
    /// empty slice without touching its base pointer.
    ///
    /// The slice borrows this export, so the Python buffer stays held for as
    /// long as the slice is used. The caller guarantees no other thread reads
    /// or writes the underlying memory while the slice is live.
    pub(crate) fn as_slice(&self) -> &[f64] {
        let count = self.item_count();
        if count == 0 {
            return &[];
        }
        #[expect(
            unsafe_code,
            reason = "F64Buffer::get verified float64 format, C-contiguity, non-null pointer and f64 alignment for a non-empty export; the borrow keeps the export alive and the caller guarantees no concurrent mutation"
        )]
        let slice = unsafe { std::slice::from_raw_parts(self.buf_ptr().cast::<f64>(), count) };
        slice
    }

    /// The exported values as a mutable slice, refusing a read-only export. A
    /// zero-item export yields an empty slice without touching its base
    /// pointer.
    ///
    /// The slice borrows this export, so the Python buffer stays held for as
    /// long as the slice is used. The caller guarantees no other thread reads
    /// or writes the underlying memory while the slice is live, and that the
    /// export does not alias another buffer in use.
    pub(crate) fn as_mut_slice(&mut self, readonly_error: &'static str) -> PyResult<&mut [f64]> {
        if self.readonly() {
            return Err(PyValueError::new_err(readonly_error));
        }
        let count = self.item_count();
        if count == 0 {
            return Ok(&mut []);
        }
        #[expect(
            unsafe_code,
            reason = "the export is writable (checked above) and F64Buffer::get verified float64 format, C-contiguity, non-null pointer and f64 alignment for a non-empty export; the mutable borrow keeps the export alive and the caller guarantees no aliasing or concurrent access"
        )]
        let slice = unsafe { std::slice::from_raw_parts_mut(self.buf_ptr().cast::<f64>(), count) };
        Ok(slice)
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
    fn slices_expose_the_exported_values_and_writes_reach_python() {
        Python::attach(|py| {
            let array = numpy::PyArray1::<f64>::from_slice(py, &[1.0, 2.0, 3.0]);
            let mut buffer =
                F64Buffer::get(array.as_any(), "f64", "aligned", "contiguous").expect("f64 buffer");
            assert_eq!(buffer.as_slice(), &[1.0, 2.0, 3.0]);
            buffer
                .as_mut_slice("writable")
                .expect("writable export")
                .copy_from_slice(&[4.0, 5.0, 6.0]);
            assert_eq!(buffer.as_slice(), &[4.0, 5.0, 6.0]);
            let read_back: Vec<f64> = array
                .as_any()
                .call_method0("tolist")
                .expect("tolist")
                .extract()
                .expect("float list");
            assert_eq!(read_back, vec![4.0, 5.0, 6.0]);
        });
    }

    #[test]
    fn empty_buffer_slices_are_empty() {
        Python::attach(|py| {
            let array = numpy::PyArray1::<f64>::zeros(py, 0, false);
            let mut buffer =
                F64Buffer::get(array.as_any(), "f64", "aligned", "contiguous").expect("f64 buffer");
            assert!(buffer.as_slice().is_empty());
            assert!(
                buffer
                    .as_mut_slice("writable")
                    .expect("empty export is writable")
                    .is_empty()
            );
        });
    }

    #[test]
    fn read_only_export_refuses_a_mutable_slice() {
        Python::attach(|py| {
            let array = numpy::PyArray1::<f64>::from_slice(py, &[1.0, 2.0]);
            array
                .as_any()
                .call_method1("setflags", (false,))
                .expect("the array becomes read-only");
            let mut buffer =
                F64Buffer::get(array.as_any(), "f64", "aligned", "contiguous").expect("f64 buffer");
            assert!(buffer.readonly());
            assert_eq!(buffer.as_slice(), &[1.0, 2.0]);
            let err = match buffer.as_mut_slice("the row must be writable") {
                Ok(_) => panic!("a read-only export must refuse a mutable slice"),
                Err(err) => err,
            };
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(
                err.value(py).to_string().contains("must be writable"),
                "unexpected error: {}",
                err.value(py)
            );
        });
    }

    #[test]
    fn partially_overlapping_views_overlap() {
        Python::attach(|py| {
            let builtins = py.import("builtins").expect("builtins");
            let slice_ty = builtins.getattr("slice").expect("slice");
            let array = numpy::PyArray1::<f64>::from_slice(py, &[0.0, 1.0, 2.0, 3.0]);
            let first = array
                .as_any()
                .get_item(slice_ty.call1((py.None(), 3)).expect("slice"))
                .expect("first view");
            let second = array
                .as_any()
                .get_item(slice_ty.call1((2, py.None())).expect("slice"))
                .expect("second view");
            let a = F64Buffer::get(&first, "f64", "aligned", "contiguous").expect("f64 buffer");
            let b = F64Buffer::get(&second, "f64", "aligned", "contiguous").expect("f64 buffer");
            assert_eq!(a.as_slice(), &[0.0, 1.0, 2.0]);
            assert_eq!(b.as_slice(), &[2.0, 3.0]);
            assert!(buffers_overlap(&a, &b));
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
