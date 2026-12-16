//! Build script: add an rpath for the interpreter's shared library only on
//! targets that link libpython (the `auto-initialize` test/dev binaries).
//! `cargo test -p hares-python` and `cargo bench` then load `libpython`
//! without `LD_LIBRARY_PATH` gymnastics; without this they abort at startup
//! with `error while loading shared libraries: libpython3.XX.so.1.0`.
//!
//! Maturin's extension builds set `PYO3_BUILD_EXTENSION_MODULE=1`, so the
//! pyo3 helpers emit no rpath there and the shipped `.so` carries no host
//! path. `add_python_framework_link_args` covers the macOS framework case.

fn main() {
    pyo3_build_config::add_libpython_rpath_link_args();
    pyo3_build_config::add_python_framework_link_args();
}
