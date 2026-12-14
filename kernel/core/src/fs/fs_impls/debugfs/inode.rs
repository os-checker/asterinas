// SPDX-License-Identifier: MPL-2.0

use super::{DebugFile, Directory, fs::DebugFs};
use crate::{
    fs::{
        file::{InodeMode, InodeType, StatusFlags},
        utils::systree_inode::{SysTreeInodeTy, SysTreeNodeKind},
        vfs::{
            file_system::FileSystem,
            inode::{Extension, FileOps, Inode, Metadata},
            path::Dentry,
        },
    },
    prelude::*,
};

/// An inode abstraction used in the debugfs file system.
pub(super) struct DebugFsInode {
    /// The corresponding node in the SysTree.
    node_kind: SysTreeNodeKind,
    metadata: Metadata,
    extension: Extension,
    mode: InodeMode,
    /// Weak reference to the parent inode.
    parent: Weak<DebugFsInode>,
    /// Weak self-reference for cyclic data structures.
    this: Weak<DebugFsInode>,
}

impl SysTreeInodeTy for DebugFsInode {
    fn new_arc(
        node_kind: SysTreeNodeKind,
        mut metadata: Metadata,
        mode: InodeMode,
        parent: Weak<Self>,
    ) -> Arc<Self>
    where
        Self: Sized,
    {
        // Ownership must not depend on who first looks up the inode.
        metadata.uid = crate::process::Uid::new(0);
        metadata.gid = crate::process::Gid::new(0);
        Arc::new_cyclic(|this| Self {
            node_kind,
            metadata,
            extension: Extension::new(),
            mode,
            parent,
            this: this.clone(),
        })
    }

    fn node_kind(&self) -> &SysTreeNodeKind {
        &self.node_kind
    }

    fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    fn mode(&self) -> Result<InodeMode> {
        Ok(self.mode)
    }

    fn set_mode(&self, _mode: InodeMode) -> Result<()> {
        Err(errno!(EPERM))
    }

    fn parent(&self) -> &Weak<Self> {
        &self.parent
    }

    fn this(&self) -> Arc<Self> {
        self.this
            .upgrade()
            .expect("invalid weak reference to `self`")
    }

    fn extension(&self) -> &Extension {
        &self.extension
    }
}

impl Inode for DebugFsInode {
    fn fs(&self) -> Arc<dyn FileSystem> {
        DebugFs::singleton().clone()
    }

    fn create(
        &self,
        _self_dentry: &Dentry,
        _name: &str,
        _type_: InodeType,
        _mode: InodeMode,
    ) -> Result<Arc<dyn Inode>> {
        Err(errno!(EPERM, "file creation under debugfs is not allowed",))
    }
}

impl DebugFsInode {
    fn file(&self) -> Result<&DebugFile> {
        let SysTreeNodeKind::Attr(attr, node) = &self.node_kind else {
            return Err(errno!(EISDIR));
        };
        let dir = node
            .as_any()
            .downcast_ref::<Directory>()
            .ok_or(errno!(EIO))?;
        dir.files
            .iter()
            .find(|file| file.name == attr.name())
            .ok_or(errno!(ENOENT))
    }
}

// Dispatch directly so that the original kernel errno reaches userspace.
impl FileOps for DebugFsInode {
    fn read_at(&self, offset: usize, writer: &mut VmWriter, _flags: StatusFlags) -> Result<usize> {
        (self.file()?.read_fn)(offset, writer)
    }

    fn write_at(&self, offset: usize, reader: &mut VmReader, _flags: StatusFlags) -> Result<usize> {
        (self.file()?.write_fn)(offset, reader)
    }
}
