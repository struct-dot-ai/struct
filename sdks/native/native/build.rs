//! Turns on PyO3's `Py_3_*` version flags for this crate, so `src/cpython/mod.rs` can compile the
//! one CPython version's table that matches the interpreter the wheel is built for.

fn main() {
    pyo3_build_config::use_pyo3_cfgs();
}
