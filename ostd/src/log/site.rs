// SPDX-License-Identifier: MPL-2.0

//! Static Debug call-site catalog and per-site flags.

use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicU8, Ordering},
};

use bitflags::bitflags;

use super::{Level, STATIC_MAX_LEVEL, max_level};

bitflags! {
    /// Dynamic Debug flags stored at a log site.
    ///
    /// Only `PRINT` affects output today. The other bits are stored and displayed
    /// for control-file compatibility.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct DebugFlags: u8 {
        /// Prints the message.
        const PRINT = 1 << 0;
        /// Requests the module name.
        const MODULE = 1 << 1;
        /// Requests the function name.
        const FUNCTION = 1 << 2;
        /// Requests the source line.
        const LINE = 1 << 3;
        /// Requests the thread ID.
        const THREAD = 1 << 4;
        /// Requests the source filename.
        const SOURCE = 1 << 5;
        /// Requests a stack trace.
        const STACK = 1 << 6;
    }
}

const FLAG_LETTERS: [(u8, DebugFlags); 7] = [
    (b'p', DebugFlags::PRINT),
    (b'm', DebugFlags::MODULE),
    (b'f', DebugFlags::FUNCTION),
    (b's', DebugFlags::SOURCE),
    (b'l', DebugFlags::LINE),
    (b't', DebugFlags::THREAD),
    (b'd', DebugFlags::STACK),
];

impl DebugFlags {
    /// Parses Linux Dynamic Debug flag letters. An underscore contributes no bits.
    pub fn from_letters(letters: &str) -> Option<Self> {
        let mut flags = Self::empty();
        for byte in letters.bytes().filter(|&byte| byte != b'_') {
            let (_, flag) = FLAG_LETTERS.iter().find(|&&(letter, _)| letter == byte)?;
            flags.insert(*flag);
        }
        Some(flags)
    }
}

impl fmt::Display for DebugFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_char('_');
        }
        for (letter, flag) in FLAG_LETTERS {
            if self.contains(flag) {
                f.write_char(char::from(letter))?;
            }
        }
        Ok(())
    }
}

/// A compiled logging call site with independent Dynamic Debug flags.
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
    /// Returns the site's current Dynamic Debug flags.
    #[inline]
    pub fn flags(&self) -> DebugFlags {
        DebugFlags::from_bits_truncate(self.state.load(Ordering::Relaxed))
    }

    pub(super) fn set_flags(&self, flags: DebugFlags) {
        self.state.store(flags.bits(), Ordering::Relaxed);
    }

    /// Returns whether the call site currently permits emission.
    #[inline]
    pub fn enabled(&self) -> bool {
        STATIC_MAX_LEVEL.is_enabled(self.level)
            && if self.is_debug() {
                self.flags().contains(DebugFlags::PRINT)
            } else {
                max_level().is_enabled(self.level)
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
