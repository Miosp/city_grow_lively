//! Tracy profiling hooks. All no-ops unless the `profiling` cargo feature is enabled.
//!
//! Build with `--features profiling` to produce a binary Tracy can connect to
//! (download the free Tracy profiler GUI from https://github.com/wolfpld/tracy).
//! The non-profiling build is completely unaffected: macros expand to nothing
//! and no dependency is pulled in.

#[cfg(feature = "profiling")]
macro_rules! profile_zone {
    ($name:expr) => {
        let _tracy_zone = ::tracy_client::span!($name);
    };
}

#[cfg(not(feature = "profiling"))]
macro_rules! profile_zone {
    ($name:expr) => {};
}

#[cfg(feature = "profiling")]
macro_rules! profile_frame {
    () => {
        ::tracy_client::frame_mark();
    };
}

#[cfg(not(feature = "profiling"))]
macro_rules! profile_frame {
    () => {};
}

/// Initialize profiling. The returned value must outlive all instrumented code
/// (bind it in `main` for the whole program).
#[cfg(feature = "profiling")]
pub fn init() -> tracy_client::Client {
    ::tracy_client::Client::start()
}

#[cfg(not(feature = "profiling"))]
pub fn init() {}
