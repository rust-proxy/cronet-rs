//! Integration tests for Engine and EngineParams.
//!
//! Tests that do NOT require libcronet:
//!   - Builder defaults and chaining
//!   - Error type conversions
//!   - Type safety checks
//!   - HttpCacheMode discriminants
//!
//! Tests requiring libcronet are #[ignore]'d.
//!
//! NOTE: In dynamic mode even EngineParams::new() calls FFI (dlopen),
//! so all tests creating Engine/EngineParams require libcronet.

use libcronet::engine::{Dialer, UdpDialer};
use libcronet::engine_params::HttpCacheMode;

// ---------------------------------------------------------------------------
// Tests that don't need libcronet (pure Rust type checks)
// ---------------------------------------------------------------------------

#[test]
fn test_http_cache_mode_discriminants() {
    // Discriminants must match Cronet_EngineParams_HTTP_CACHE_MODE in cronet.idl_c.h:
    //   DISABLED=0, IN_MEMORY=1, DISK_NO_HTTP=2, DISK=3.
    assert_eq!(HttpCacheMode::Disabled as i32, 0);
    assert_eq!(HttpCacheMode::InMemory as i32, 1);
    assert_eq!(HttpCacheMode::DiskNoHttp as i32, 2);
    assert_eq!(HttpCacheMode::Disk as i32, 3);
}

#[test]
fn test_dialer_type_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<Dialer>();
    assert_send::<UdpDialer>();
}

// ---------------------------------------------------------------------------
// Tests requiring libcronet — must be manually enabled
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires libcronet shared library; set CRONET_LIB_DIR or LD_LIBRARY_PATH"]
fn test_builder_default() {
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let mut params = libcronet::engine_params::EngineParamsBuilder::new()
        .build()
        .unwrap();
    params.destroy();
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_builder_with_quic() {
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let mut params = libcronet::engine_params::EngineParamsBuilder::new()
        .quic(true)
        .http2(false)
        .build()
        .unwrap();
    params.destroy();
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_builder_with_all_options() {
    use libcronet::engine_params::{EngineParamsBuilder, HttpCacheMode};
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let mut params = EngineParamsBuilder::new()
        .quic(true)
        .http2(true)
        .brotli(true)
        .user_agent("libcronet-test/0.1")
        .experimental_options(r#"{"QUIC":{"connection_options":"TBBR"}}"#)
        .http_cache_mode(HttpCacheMode::InMemory)
        .http_cache_max_size(50_000_000)
        .build()
        .unwrap();
    params.destroy();
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_builder_cache_disk() {
    use libcronet::engine_params::{EngineParamsBuilder, HttpCacheMode};
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let mut params = EngineParamsBuilder::new()
        .http2(true)
        .http_cache_mode(HttpCacheMode::Disk)
        .http_cache_max_size(100_000_000)
        .build()
        .unwrap();
    params.destroy();
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_builder_custom_user_agent() {
    use libcronet::engine_params::EngineParamsBuilder;
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let mut params = EngineParamsBuilder::new()
        .user_agent("TestApp/1.0")
        .build()
        .unwrap();
    params.destroy();
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_engine_params_drop_safety() {
    use libcronet::engine_params::EngineParamsBuilder;
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let params = EngineParamsBuilder::new().build().unwrap();
    drop(params);
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_engine_params_double_destroy() {
    use libcronet::engine_params::EngineParamsBuilder;
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let mut params = EngineParamsBuilder::new().build().unwrap();
    params.destroy();
    params.destroy();
}

#[test]
#[ignore = "requires libcronet shared library; set CRONET_LIB_DIR or LD_LIBRARY_PATH"]
fn test_engine_lifecycle_dynamic() {
    use libcronet::Engine;
    use libcronet::engine_params::EngineParamsBuilder;
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let mut engine = Engine::new();
    let mut params = EngineParamsBuilder::new().http2(true).build().unwrap();
    engine.start_with_params(&params).unwrap();
    params.destroy();

    assert!(!engine.version().is_empty());
    assert!(!engine.default_user_agent().is_empty());

    let _stream_engine = engine.stream_engine();
    engine.close_all_connections();
    engine.shutdown().unwrap();
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_engine_version_string() {
    use libcronet::Engine;
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let engine = Engine::new();
    let version = engine.version();
    assert!(
        version.contains("."),
        "version should contain dots: {}",
        version
    );
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_engine_default_user_agent() {
    use libcronet::Engine;
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let engine = Engine::new();
    let ua = engine.default_user_agent();
    let version = engine.version();
    assert!(!version.is_empty());
    assert!(
        ua.contains(&version),
        "expected version {version} in user agent {ua:?}"
    );
}

#[test]
#[ignore = "requires libcronet shared library"]
fn test_set_dialer_disable() {
    use libcronet::Engine;
    unsafe {
        libcronet::sys::load_library("libcronet.so.119").unwrap();
    }
    let mut engine = Engine::new();
    engine.set_dialer(None);
    engine.set_udp_dialer(None);
}
