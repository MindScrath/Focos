//! 扩展属性以原始字节保存。路径与已打开的文件共用权限检查。
use super::*;

pub enum Xattr {
    Get(Vec<u8>),
    List,
    Set(Vec<u8>, Vec<u8>, u32),
    Remove(Vec<u8>),
}

impl Xattr {
    pub(super) fn writes(&self) -> bool {
        matches!(self, Self::Set(..) | Self::Remove(_))
    }
}

impl Mount {
    pub(super) fn xattr(
        &self,
        meta: &Metadata,
        op: Xattr,
        creds: &FsCreds,
        admin: bool,
    ) -> Result<Vec<u8>, FsError> {
        let write = op.writes();
        if write {
            self.check_writable()?;
        }
        let name = match &op {
            Xattr::Get(n) | Xattr::Remove(n) | Xattr::Set(n, ..) => n,
            Xattr::List => return self.fs.xattr(meta.ino, op, admin),
        };
        let Some(dot) = name.iter().position(|&c| c == b'.') else {
            return Err(FsError::NotSupported);
        };
        if dot + 1 == name.len() {
            return Err(FsError::InvalidInput);
        }
        match &name[..dot] {
            b"user" => {
                if !matches!(meta.kind, NodeKind::RegularFile | NodeKind::Directory) {
                    return Err(if write {
                        FsError::NotPermitted
                    } else {
                        FsError::NoData
                    });
                }
                if write
                    && meta.kind == NodeKind::Directory
                    && meta.mode & 0o1000 != 0
                    && creds.uid != meta.uid
                    && !admin
                {
                    return Err(FsError::NotPermitted);
                }
                creds.check_access(meta, if write { MAY_WRITE } else { MAY_READ })?;
            }
            b"trusted" if !admin => {
                return Err(if write {
                    FsError::NotPermitted
                } else {
                    FsError::NoData
                });
            }
            b"security" if name == b"security.capability" => return Err(FsError::NotSupported),
            b"security" if write && !admin => return Err(FsError::NotPermitted),
            b"trusted" | b"security" => {}
            _ => return Err(FsError::NotSupported),
        }
        self.fs.xattr(meta.ino, op, admin)
    }
}

impl Vfs {
    pub fn xattr_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        op: Xattr,
        creds: &FsCreds,
        admin: bool,
    ) -> Result<Vec<u8>, FsError> {
        let cwd = cwd.into();
        let _guard = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, follow, creds)?;
        let write = op.writes();
        let result = node.mount.xattr(&node.meta, op, creds, admin)?;
        if write {
            let parent = node
                .parent_ino
                .and_then(|p| leaf_name_from_path(&node.abs_path).map(|n| (p, n)));
            self.ns.core.notify_inode_and_parent(
                node.mount.fs_key,
                node.meta.ino,
                parent,
                IN_ATTRIB,
                0,
                node.meta.kind == NodeKind::Directory,
            );
        }
        Ok(result)
    }
}
