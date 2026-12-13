// SPDX-License-Identifier: MPL-2.0

//! Minimal runtime control for statically registered Debug log sites.
//!
//! Reading the control file lists the source location and flags of each Debug
//! site. Each write submits a batch of `[selector value]... action` commands, with
//! newlines or semicolons as separators. The selector identifies the sites and
//! the action adds, removes, or replaces their flags. Bare `+p` and `-p`
//! enable and disable every registered Debug site, respectively.
//!
//! Commands run in input order. If one fails, the remaining commands still run,
//! and the write returns the last error. Successful updates are kept.

use aster_util::printer::VmPrinter;
use ostd::log::{self, DebugFlags, FlagUpdate, LogSite};

use crate::{
    fs::{
        file::{InodeType, mkmod},
        procfs::{
            ProcDir, StaticEntry,
            template::{
                ProcDirOps, ProcFile, ProcFileOps, ReaddirEntry, listed_entries_from_table,
                lookup_child_from_table, visit_listed_entries,
            },
        },
        vfs::inode::Inode,
    },
    prelude::*,
    process::{UserNamespace, credentials::capabilities::CapSet, posix_thread::AsPosixThread},
    security::lsm::hooks as lsm_hooks,
};

const MAX_WRITE_BYTES: usize = 4095;

// Keep the same order for parsing and catalog output as Linux dynamic_debug.c.
const FLAGS: &[(char, DebugFlags)] = &[
    ('p', DebugFlags::PRINT),
    ('m', DebugFlags::MODULE),
    ('f', DebugFlags::FUNCTION),
    ('s', DebugFlags::SOURCE),
    ('l', DebugFlags::LINE),
    ('t', DebugFlags::THREAD),
    ('d', DebugFlags::STACK),
];

fn parse_action(action: &str) -> Result<FlagUpdate> {
    let mut chars = action.chars();
    let op = chars.next();
    if chars.as_str().is_empty() {
        return Err(errno!(EINVAL, "missing flags"));
    }
    let mut flags = DebugFlags::empty();
    for letter in chars {
        if letter == '_' {
            continue;
        }
        let (_, flag) = FLAGS
            .iter()
            .find(|(ch, _)| *ch == letter)
            .ok_or_else(|| errno!(EINVAL, "unknown debug flag"))?;
        flags.insert(*flag);
    }
    match op {
        Some('+') => Ok(FlagUpdate::Add(flags)),
        Some('-') => Ok(FlagUpdate::Remove(flags)),
        Some('=') => Ok(FlagUpdate::Replace(flags)),
        _ => Err(errno!(EINVAL, "invalid action")),
    }
}

struct DisplayFlags(DebugFlags);

impl core::fmt::Display for DisplayFlags {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0.is_empty() {
            return f.write_str("_");
        }
        for &(letter, flag) in FLAGS {
            if self.0.contains(flag) {
                write!(f, "{letter}")?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Command<'a> {
    module: Option<&'a str>,
    file: Option<&'a str>,
    line: Option<u32>,
    update: FlagUpdate,
}

impl<'a> Command<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self> {
        let command_text =
            core::str::from_utf8(bytes).map_err(|_| errno!(EINVAL, "invalid UTF-8"))?;
        let mut parts = command_text
            .split_ascii_whitespace()
            .take_while(|word| !word.starts_with('#'));
        let (mut module, mut file, mut line) = (None, None, None);

        loop {
            let key = parts
                .next()
                .ok_or_else(|| errno!(EINVAL, "missing action"))?;
            let Some(value) = parts.next() else {
                return Ok(Self {
                    module,
                    file,
                    line,
                    update: parse_action(key)?,
                });
            };
            match key {
                "module" if module.is_none() => module = Some(value),
                "file" if file.is_none() => file = Some(value),
                "line" if line.is_none() => {
                    let number = value
                        .parse::<u32>()
                        .map_err(|_| errno!(EINVAL, "invalid line"))?;
                    if number == 0 || value.starts_with('+') {
                        return Err(errno!(EINVAL, "invalid line"));
                    }
                    line = Some(number);
                }
                _ => return Err(errno!(EINVAL, "unknown or repeated selector")),
            }
        }
    }

    fn matches(&self, site: &LogSite) -> bool {
        self.line.is_none_or(|line| site.line() == line)
            && self.module.is_none_or(|value| {
                value.strip_suffix('*').map_or_else(
                    || site.module() == value,
                    |prefix| site.module().starts_with(prefix),
                )
            })
            && self.file.is_none_or(|value| {
                let path = site.file();
                value.strip_suffix('*').map_or_else(
                    || path == value || path.rsplit('/').next() == Some(value),
                    |prefix| path.starts_with(prefix),
                )
            })
    }

    fn apply(&self) -> Result<()> {
        if self.module.is_none() && self.file.is_none() && self.line.is_none() {
            // Avoid building a temporary list of every site for global commands.
            log::update_all_flags(self.update)
        } else {
            let selected: Vec<_> = log::sites().filter(|site| self.matches(site)).collect();
            log::update_flags(&selected, self.update)
        }
        .map_err(|_| errno!(EPERM, "logging is off"))
    }
}

fn read_command_bytes(reader: &mut VmReader) -> Result<Vec<u8>> {
    let len = match reader.remain() {
        0 => return Ok(Vec::new()),
        len @ 1..=MAX_WRITE_BYTES => len,
        _ => return Err(errno!(E2BIG, "dynamic debug write exceeds 4095 bytes")),
    };

    // Copy the whole write before applying commands so a user-memory fault
    // cannot leave earlier commands applied. Size the buffer to the input
    // instead of reserving a full page on the kernel stack.
    let mut bytes = vec![0; len];
    let mut dst = VmWriter::from(bytes.as_mut_slice()).to_fallible();
    reader.read_fallible(&mut dst)?;
    Ok(bytes)
}

fn execute_commands(
    bytes: &[u8],
    mut apply_fn: impl FnMut(Command<'_>) -> Result<()>,
) -> Result<()> {
    let mut result = Ok(());
    for command in bytes.split(|&byte| matches!(byte, b';' | b'\n')) {
        let command = command.trim_ascii_start();
        // Skip empty segments and segments that start with a comment.
        if command.is_empty() || command.starts_with(b"#") {
            continue;
        }

        // Apply commands in order. An error does not undo earlier commands
        // or prevent later ones from running.
        if let Err(err) = Command::parse(command).and_then(&mut apply_fn) {
            result = Err(err);
        }
    }
    result
}

struct ControlOps;

impl ControlOps {
    fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}

impl ProcFileOps for ControlOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let capacity = writer.avail();
        let mut out = VmPrinter::new_skip(writer, offset);
        for (id, site) in log::sites().enumerate() {
            if out.bytes_written() == capacity {
                break;
            }
            let flags = DisplayFlags(site.flags());
            writeln!(
                out,
                "{id} {}:{} {} ={flags}",
                site.file(),
                site.line(),
                site.module()
            )?;
        }
        Ok(out.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            current_thread!()
                .as_posix_thread()
                .ok_or_else(|| errno!(EPERM, "a POSIX thread is required"))?,
            CapSet::SYS_ADMIN,
        ))?;
        let bytes = read_command_bytes(reader)?;
        execute_commands(&bytes, |command| command.apply())?;
        Ok(bytes.len())
    }
}

pub(super) struct DynamicDebugDirOps;

impl DynamicDebugDirOps {
    pub(super) fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcDir::new(Self, parent, mkmod!(a+rx))
    }

    const ENTRIES: &'static [StaticEntry] = &[("control", InodeType::File, ControlOps::new_inode)];
}

impl ProcDirOps for DynamicDebugDirOps {
    fn lookup_child(&self, dir: &ProcDir<Self>, name: &str) -> Result<Arc<dyn Inode>> {
        lookup_child_from_table(name, Self::ENTRIES, |f| f(dir.this_weak().clone()))
            .ok_or_else(|| errno!(ENOENT, "no such dynamic debug entry"))
    }

    fn visit_entries_from_offset<'a, F>(&'a self, offset: usize, visitor: F) -> Result<()>
    where
        F: FnMut(ReaddirEntry<'a>) -> Result<()>,
    {
        visit_listed_entries(offset, listed_entries_from_table(Self::ENTRIES), visitor)
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn parse_actions_without_selectors() {
        for (action, expected) in [("+p", true), ("-p", false), ("=p", true), ("=_", false)] {
            let command = Command::parse(action.as_bytes()).unwrap();
            assert_eq!(
                command
                    .update
                    .apply(DebugFlags::empty())
                    .contains(DebugFlags::PRINT),
                expected
            );
            assert!(command.module.is_none() && command.file.is_none() && command.line.is_none());
        }
    }

    #[ktest]
    fn select_matching_sites() {
        let site = LogSite::new("core::net", "src/net/accept.rs", 19);
        for (cmd, expected) in [
            ("+p", true),
            ("line 19 module core::* file accept.rs +p", true),
            ("file src/net/* line 19 =_", true),
            ("file src/net/accept.rs line 20 -p", false),
            ("module core::network line 19 +p", false),
            ("file other.rs module core::net +p", false),
        ] {
            assert_eq!(
                Command::parse(cmd.as_bytes()).unwrap().matches(&site),
                expected
            );
        }
    }

    #[ktest]
    fn reject_invalid_commands() {
        for input in [
            b"module a +p extra".as_slice(),
            b"module a",
            b"line 4294967296 +p",
            b"line 0 +p",
            b"line +1 +p",
            b"line 1 line 2 +p",
            b"module a module b -p",
            b"file a file b +p",
            b"unknown a +p",
            b"file a +px",
            b"file a +",
            b"file a -m +p",
            b"file a *p",
            b"file \xff +p",
        ] {
            assert_eq!(Command::parse(input).unwrap_err().error(), Errno::EINVAL);
        }
    }

    #[ktest]
    fn execute_batch_keeps_successful_updates() {
        let mut updates = Vec::new();
        let result = execute_commands(
            b"module net +p;invalid x +p\nline 42 =_;file accept.rs -p # done",
            |command| {
                if command.line == Some(42) {
                    return Err(errno!(EPERM, "test update error"));
                }
                updates.push(
                    command
                        .update
                        .apply(DebugFlags::empty())
                        .contains(DebugFlags::PRINT),
                );
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().error(), Errno::EPERM);
        assert_eq!(updates, [true, false]);
    }

    #[ktest]
    fn skip_empty_and_comment_only_batches() {
        for empty in [b"".as_slice(), b" ;\n # comment\n"] {
            assert!(execute_commands(empty, |_| panic!("unexpected command")).is_ok());
        }
    }

    #[ktest]
    fn write_size_limit() {
        let input = vec![b' '; MAX_WRITE_BYTES + 1];
        for len in [0, 256, MAX_WRITE_BYTES] {
            let mut reader = VmReader::from(&input[..len]).to_fallible();
            assert_eq!(read_command_bytes(&mut reader).unwrap(), &input[..len]);
            assert_eq!(reader.remain(), 0);
        }
        let mut reader = VmReader::from(input.as_slice()).to_fallible();
        assert_eq!(
            read_command_bytes(&mut reader).unwrap_err().error(),
            Errno::E2BIG
        );
        assert_eq!(reader.remain(), input.len());
    }
}
