// SPDX-License-Identifier: MPL-2.0

//! Minimal runtime control for statically registered Debug log sites.

use aster_util::printer::VmPrinter;
use ostd::log::{DebugFlags, sites, update_debug_flags};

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

    fn write_at(&self, offset: usize, reader: &mut VmReader) -> Result<usize> {
        lsm_hooks::on_capable(lsm_hooks::CapableContext::new(
            UserNamespace::get_init_singleton().as_ref(),
            current_thread!().as_posix_thread().unwrap(),
            CapSet::SYS_ADMIN,
        ))?;
        let len = reader.remain();
        if offset != 0 || len == 0 || len > 256 {
            return Err(errno!(
                EINVAL,
                "invalid dynamic debug command length or offset"
            ));
        }
        let mut bytes = [0u8; 256];
        let mut dst = VmWriter::from(&mut bytes[..len]).to_fallible();
        reader.read_fallible(&mut dst)?;
        let cmd =
            core::str::from_utf8(&bytes[..len]).map_err(|_| errno!(EINVAL, "invalid UTF-8"))?;
        let mut parts = cmd.split_ascii_whitespace();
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
        if !matches!(key, "module" | "file" | "line") {
            return Err(errno!(EINVAL, "invalid selector"));
        }
        let line = if key == "line" {
            Some(
                value
                    .parse::<u32>()
                    .map_err(|_| errno!(EINVAL, "invalid line"))?,
            )
        } else {
            None
        };
        let matches = |site: &ostd::log::LogSite| {
            site.is_debug()
                && match key {
                    "module" => value
                        .strip_suffix('*')
                        .map_or(site.module() == value, |prefix| {
                            site.module().starts_with(prefix)
                        }),
                    "file" => value.strip_suffix('*').map_or(
                        site.file() == value || site.file().rsplit('/').next() == Some(value),
                        |prefix| site.file().starts_with(prefix),
                    ),
                    _ => Some(site.line()) == line,
                }
        };
        let selected: Vec<_> = sites().iter().filter(|site| matches(site)).collect();
        if selected.is_empty() {
            return Err(errno!(ENOENT, "no matching log sites"));
        }
        if !update_debug_flags(&selected, clear, set) {
            return Err(errno!(EINVAL, "Debug logging is disabled by the log level"));
        }
        Ok(len)
    }
}
