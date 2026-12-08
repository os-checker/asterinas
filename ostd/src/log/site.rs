// SPDX-License-Identifier: MPL-2.0

//! Static Debug call-site catalog and atomic override state.

use core::sync::atomic::{AtomicU8, Ordering};

use super::{Level, LevelFilter, STATIC_MAX_LEVEL, max_level};

/// A compiled logging call site. State 0 inherits the global level,
/// 1 forces Debug on, and 2 forces it off.
#[repr(C)]
pub struct LogSite {
    module: &'static str,
    file: &'static str,
    line: u32,
    level: Level,
    state: AtomicU8,
}

impl LogSite {
    #[doc(hidden)]
    pub const fn new(module: &'static str, file: &'static str, line: u32, level: Level) -> Self {
        Self {
            module,
            file,
            line,
            level,
            state: AtomicU8::new(0),
        }
    }

    /// Returns the Rust module path.
    pub fn module(&self) -> &'static str {
        self.module
    }
    /// Returns the source file path.
    pub fn file(&self) -> &'static str {
        self.file
    }
    /// Returns the source line.
    pub fn line(&self) -> u32 {
        self.line
    }
    /// Returns whether this is a Debug site.
    pub fn is_debug(&self) -> bool {
        self.level == Level::Debug
    }
    /// Returns the override state.
    pub fn state(&self) -> u8 {
        self.state.load(Ordering::Relaxed)
    }
    /// Sets the override state (0 inherit, 1 on, 2 off).
    pub fn set_state(&self, state: u8) {
        self.state.store(state, Ordering::Relaxed);
    }

    #[inline]
    /// Returns whether the call site currently permits emission.
    pub fn enabled(&self) -> bool {
        STATIC_MAX_LEVEL.is_enabled(self.level)
            && max_level() != LevelFilter::Off
            && match self.state() {
                1 if self.is_debug() => true,
                2 if self.is_debug() => false,
                _ => max_level().is_enabled(self.level),
            }
    }
}

/// Returns all statically registered call sites, including sites never executed.
pub fn sites() -> &'static [LogSite] {
    unsafe extern "C" {
        fn __log_sites_start();
        fn __log_sites_end();
    }
    let start = __log_sites_start as *const () as *const LogSite;
    let end = __log_sites_end as *const () as *const LogSite;
    // SAFETY: The linker script keeps a contiguous section of LogSite values.
    let len = unsafe { end.offset_from(start) as usize };
    // SAFETY: All entries are initialized static LogSite values and live forever.
    unsafe { core::slice::from_raw_parts(start, len) }
}
