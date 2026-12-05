//! Raw FFI bindings for the Cronet C API.
//!
//! These live in the separate [`libcronet-sys`] crate (which also owns native
//! library resolution and the optional prebuilt-binary download). This module
//! re-exports them under `libcronet::sys`.
//!
//! [`libcronet-sys`]: https://crates.io/crates/libcronet-sys
pub use libcronet_sys::*;
