// SPDX-License-Identifier: MPL-2.0

//! Minimal runtime control for statically registered Debug log sites.
//!
//! Reading the control file lists the source location and flags of each Debug
//! site. Each write submits a batch of `selector value action` commands, with
//! newlines or semicolons as separators. The selector identifies the sites and
//! the action adds, removes, or replaces their flags.
//!
//! Commands run in input order. If one fails, the remaining commands still run,
//! and the write returns the last error. Successful updates are kept.

use aster_util::printer::VmPrinter;
use ostd::log::{DebugFlags, LogSite, sites, update_debug_flags};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selector<'a> {
    Module(&'a str),
    File(&'a str),
    Line(u32),
}

#[derive(Debug)]
struct Command<'a> {
    selector: Selector<'a>,
    clear: DebugFlags,
    set: DebugFlags,
}

impl<'a> Command<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self> {
        let cmd = core::str::from_utf8(bytes).map_err(|_| errno!(EINVAL, "invalid UTF-8"))?;
        // Stop at the first comment token so a command can have a trailing comment.
        let mut parts = cmd
            .split_ascii_whitespace()
            .take_while(|word| !word.starts_with('#'));
        let key = parts
            .next()
            .ok_or_else(|| errno!(EINVAL, "missing selector"))?;
        let value = parts
            .next()
            .ok_or_else(|| errno!(EINVAL, "missing value"))?;
        let action = parts
            .next()
            .ok_or_else(|| errno!(EINVAL, "missing action"))?;
        if parts.next().is_some() {
            return Err(errno!(EINVAL, "extra command tokens"));
        }

        let selector = match key {
            "module" => Selector::Module(value),
            "file" => Selector::File(value),
            "line" => Selector::Line(value.parse().map_err(|_| errno!(EINVAL, "invalid line"))?),
            _ => return Err(errno!(EINVAL, "invalid selector")),
        };
        let (operator, letters) = action
            .split_at_checked(1)
            .ok_or_else(|| errno!(EINVAL, "invalid action"))?;
        let flags = DebugFlags::from_letters(letters)
            .ok_or_else(|| errno!(EINVAL, "invalid dynamic debug flags"))?;
        let (clear, set) = match operator {
            "+" => (DebugFlags::empty(), flags),
            "-" => (flags, DebugFlags::empty()),
            "=" => (DebugFlags::all(), flags),
            _ => return Err(errno!(EINVAL, "invalid action")),
        };
        Ok(Self {
            selector,
            clear,
            set,
        })
    }

    fn apply(&self, catalog: &[LogSite]) -> Result<()> {
        let selected = select_sites(catalog, self.selector);
        if !selected.is_empty() && !update_debug_flags(&selected, self.clear, self.set) {
            return Err(errno!(EINVAL, "Debug logging is disabled by the log level"));
        }
        Ok(())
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

fn execute_commands(bytes: &[u8], mut apply: impl FnMut(Command<'_>) -> Result<()>) -> Result<()> {
    let mut result = Ok(());
    for command in bytes.split(|&byte| matches!(byte, b';' | b'\n')) {
        let command = command.trim_ascii_start();
        // Skip empty segments and segments that start with a comment.
        if command.is_empty() || command.starts_with(b"#") {
            continue;
        }

        // Apply commands in order. An error does not undo earlier commands
        // or prevent later ones from running.
        if let Err(err) = Command::parse(command).and_then(&mut apply) {
            result = Err(err);
        }
    }
    result
}

fn select_sites<'a>(catalog: &'a [LogSite], selector: Selector<'_>) -> Vec<&'a LogSite> {
    catalog
        .iter()
        .filter(|site| {
            site.is_debug()
                && match selector {
                    Selector::Module(value) => value
                        .strip_suffix('*')
                        .map_or(site.module() == value, |prefix| {
                            site.module().starts_with(prefix)
                        }),
                    Selector::File(value) => value.strip_suffix('*').map_or(
                        site.file() == value || site.file().rsplit('/').next() == Some(value),
                        |prefix| site.file().starts_with(prefix),
                    ),
                    Selector::Line(line) => site.line() == line,
                }
        })
        .collect()
}

struct ControlOps;
impl ControlOps {
    fn new_inode(parent: Weak<dyn Inode>) -> Arc<dyn Inode> {
        ProcFile::new(Self, parent, mkmod!(a+r, u+w))
    }
}
impl ProcFileOps for ControlOps {
    fn read_at(&self, offset: usize, writer: &mut VmWriter) -> Result<usize> {
        let mut out = VmPrinter::new_skip(writer, offset);
        for (id, site) in sites().iter().enumerate() {
            if site.is_debug() {
                let flags = site.flags();
                writeln!(
                    out,
                    "{id} {}:{} {} ={flags}",
                    site.file(),
                    site.line(),
                    site.module()
                )?;
            }
        }
        Ok(out.bytes_written())
    }

    fn write_at(&self, _offset: usize, reader: &mut VmReader) -> Result<usize> {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            current_thread!().as_posix_thread().unwrap(),
            CapSet::SYS_ADMIN,
        ))?;
        let bytes = read_command_bytes(reader)?;
        let sites = sites();
        execute_commands(&bytes, |command| command.apply(sites))?;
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
    use ostd::{log::Level, prelude::ktest};

    use super::*;

    #[ktest]
    fn parse_single_command() {
        let add = Command::parse(b"module aster_core::fs::* +pm\n").unwrap();
        assert_eq!(add.selector, Selector::Module("aster_core::fs::*"));
        assert_eq!(add.clear, DebugFlags::empty());
        assert_eq!(add.set, DebugFlags::PRINT | DebugFlags::MODULE);

        let remove = Command::parse(b"file\taccept.rs -p # comment").unwrap();
        assert_eq!(remove.selector, Selector::File("accept.rs"));
        assert_eq!(remove.clear, DebugFlags::PRINT);
        assert_eq!(remove.set, DebugFlags::empty());

        let replace = Command::parse(b"line 42 =_\r\n").unwrap();
        assert_eq!(replace.selector, Selector::Line(42));
        assert_eq!(replace.clear, DebugFlags::all());
        assert_eq!(replace.set, DebugFlags::empty());
    }

    #[ktest]
    fn reject_invalid_commands() {
        for input in [
            b"module a +p extra".as_slice(),
            b"module a",
            b"line 4294967296 +p",
            b"unknown a +p",
            b"file a +z",
            b"file a *p",
            b"file \xff +p",
        ] {
            assert_eq!(Command::parse(input).unwrap_err().error(), Errno::EINVAL);
        }
    }

    #[ktest]
    fn select_matching_sites() {
        let catalog = [
            LogSite::new("core::net", "src/net/accept.rs", 19, Level::Debug),
            LogSite::new("core::net", "src/net/accept.rs", 31, Level::Debug),
            LogSite::new("core::net::tcp", "src/net/tcp.rs", 19, Level::Debug),
            LogSite::new("core::net", "src/net/accept.rs", 19, Level::Info),
            LogSite::new("core::network", "src/network/accept.rs", 8, Level::Debug),
        ];

        for (selector, expected) in [
            (Selector::Module("core::net"), &[0, 1][..]),
            (Selector::Module("core::net::*"), &[2][..]),
            (Selector::File("src/net/accept.rs"), &[0, 1][..]),
            (Selector::File("accept.rs"), &[0, 1, 4][..]),
            (Selector::File("src/net/*"), &[0, 1, 2][..]),
            (Selector::Line(19), &[0, 2][..]),
        ] {
            let selected = select_sites(&catalog, selector);
            assert_eq!(selected.len(), expected.len());
            for (site, &index) in selected.into_iter().zip(expected) {
                assert!(core::ptr::eq(site, &catalog[index]));
            }
        }
        assert!(select_sites(&catalog, Selector::Module("missing")).is_empty());
        assert!(
            Command::parse(b"module missing +p")
                .unwrap()
                .apply(&catalog)
                .is_ok()
        );
    }

    #[ktest]
    fn execute_batch_in_order() {
        let mut flags = DebugFlags::empty();
        execute_commands(
            b"# start\nmodule net +pm;;\nfile accept.rs -p # turn off\n",
            |command| {
                flags = flags.difference(command.clear) | command.set;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(flags, DebugFlags::MODULE);
    }

    #[ktest]
    fn replace_flags_with_print_only() {
        let mut flags = DebugFlags::all();
        execute_commands(b"module net =p", |command| {
            assert_eq!(command.clear, DebugFlags::all());
            flags = flags.difference(command.clear) | command.set;
            Ok(())
        })
        .unwrap();
        assert_eq!(flags, DebugFlags::PRINT);
    }

    #[ktest]
    fn execute_batch_keeps_successful_updates() {
        // Start a separate batch: +p succeeds, then an invalid selector fails.
        // The valid line selector also fails to apply, and +f still runs.
        let mut flags = DebugFlags::empty();
        let result = execute_commands(
            b"module net +p;invalid x +p\nline 42 =_;file accept.rs +f",
            |command| {
                if command.selector == Selector::Line(42) {
                    // Simulate an application error before =_ can clear +p.
                    return Err(errno!(EPERM, "test update error"));
                }
                flags = flags.difference(command.clear) | command.set;
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().error(), Errno::EPERM);
        assert_eq!(flags, DebugFlags::PRINT | DebugFlags::FUNCTION);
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
