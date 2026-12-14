// SPDX-License-Identifier: MPL-2.0

//! Mountable debugging files registered by kernel subsystems at boot.
//! The tree persists across mounts. Only the callbacks own file contents.

mod fs;
mod inode;

use aster_systree::{
    BranchNodeFields, EmptyNode, SysAttrSetBuilder, SysObj, SysPerms, inherit_sys_branch_node,
};
use spin::Once;

use crate::{fs::vfs::registry, prelude::*};

pub(super) fn init() {
    super::sysfs::register_kernel_sysnode(EmptyNode::new("debug".into())).unwrap();
    registry::register(&fs::DebugFsType).unwrap();
}

/// A permanent file whose callbacks implement the subsystem's own protocol.
#[derive(Debug)]
pub(crate) struct DebugFile {
    pub name: &'static str,
    pub perms: SysPerms,
    pub read_fn: fn(usize, &mut VmWriter) -> Result<usize>,
    pub write_fn: fn(usize, &mut VmReader) -> Result<usize>,
}

/// Publishes one complete directory before userspace can mount debugfs.
pub(crate) fn register_dir(name: &'static str, files: &'static [DebugFile]) -> Result<()> {
    let dir = Directory::new(name, files, false)?;
    root().fields.add_child(dir)?;
    Ok(())
}

fn root() -> &'static Arc<Directory> {
    static ROOT: Once<Arc<Directory>> = Once::new();
    ROOT.call_once(|| Directory::new("debug", &[], true).unwrap())
}

#[derive(Debug)]
struct Directory {
    fields: BranchNodeFields<dyn SysObj, Self>,
    files: &'static [DebugFile],
    is_root: bool,
}

impl Directory {
    fn new(name: &'static str, files: &'static [DebugFile], is_root: bool) -> Result<Arc<Self>> {
        let mut builder = SysAttrSetBuilder::new();
        for file in files {
            builder.add(file.name.into(), file.perms);
        }
        let attrs = builder.build()?;
        Ok(Arc::new_cyclic(|this| Self {
            fields: BranchNodeFields::new(name.into(), attrs, this.clone()),
            files,
            is_root,
        }))
    }
}

inherit_sys_branch_node!(Directory, fields, {
    fn is_root(&self) -> bool {
        self.is_root
    }

    fn perms(&self) -> SysPerms {
        if self.is_root {
            SysPerms::OWNER_R | SysPerms::OWNER_W | SysPerms::OWNER_X
        } else {
            SysPerms::DEFAULT_RW_PERMS
        }
    }
});
