//! VFS 打开文件描述（OpenFileDescription）与进程级文件描述符表（FdTable）。
//!
//! 满足 POSIX 语义：
//! - `dup`/`dup3`/`fork` 共享同一份 `OpenFileDescription`（共享偏移量与访问标志）；
//! - `FD_CLOEXEC` 按 FD 槽位独立保存；
//! - 最后一个指向已 unlink inode 的 `OpenFileDescription` 释放时自动触发孤儿 inode 回收。

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use spin::Mutex;

use super::{
    DirEntry, FileTime, FsCreds, IN_ACCESS, IN_ATTRIB, IN_CLOSE_NOWRITE, IN_CLOSE_WRITE, IN_MODIFY,
    Metadata, Mount, MountAttachment, MountId, MountNamespace, NodeKind, OpenFlags, SeekFrom,
    SharedVfsCore, parent_inode,
};
use crate::fs::error::FsError;

impl MountNamespace {
    pub fn rebind_cwd(
        &self,
        old_ns: &Self,
        cwd: &Arc<OpenFileDescription>,
    ) -> Arc<OpenFileDescription> {
        let _op = self.core.op_lock.lock();
        if let Some((source_id, ids)) = &self.cloned_from
            && *source_id == old_ns.id
            && Arc::ptr_eq(&self.core, &old_ns.core)
            && Arc::ptr_eq(&self.core, &cwd.core)
            && let Some(id) = ids.get(&cwd.mount.id)
            && let Ok(mount) = self.mount_by_id(*id)
        {
            return cwd.rebind_mount(mount);
        }
        cwd.clone()
    }
}

/// 打开文件描述（对应 Linux `struct file`），由 `FdTable` 通过 `Arc` 共享。
pub struct OpenFileDescription {
    pub(super) mount: Arc<Mount>,
    ino: u64,
    kind: NodeKind,
    flags: OpenFlags,
    offset: Mutex<u64>,
    path_hint: String,
    parent_entry: Option<(u64, String)>,
    silent_inotify: bool,
    // 历史 fd 让核心活到 mount 完成注销和 inode 回收。
    pub(super) core: Arc<SharedVfsCore>,
}

impl OpenFileDescription {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        mount: Arc<Mount>,
        ino: u64,
        kind: NodeKind,
        flags: OpenFlags,
        path_hint: String,
        parent_entry: Option<(u64, String)>,
        silent_inotify: bool,
        core: &Arc<SharedVfsCore>,
    ) -> Self {
        if !flags.contains(OpenFlags::PATH)
            && flags.intersects(OpenFlags::WRONLY | OpenFlags::RDWR)
            && matches!(kind, NodeKind::RegularFile | NodeKind::Symlink)
        {
            mount.writable_files.fetch_add(1, Ordering::Relaxed);
        }
        Self {
            mount,
            ino,
            kind,
            flags,
            offset: Mutex::new(0),
            path_hint,
            parent_entry,
            silent_inotify,
            core: core.clone(),
        }
    }

    /// 为已通过访问检查的命名空间句柄创建独立打开描述，保留原始 ProcFs inode。
    pub fn reopen_proc_namespace(&self, path_only: bool) -> Result<Arc<Self>, FsError> {
        if self.stats()?.magic != super::pseudo::PROC_SUPER_MAGIC
            || super::pseudo::namespace_handle(self.ino).is_none()
        {
            return Err(FsError::InvalidInput);
        }
        self.core.acquire_open_inode(self.mount.fs_key, self.ino);
        let flags = if path_only {
            OpenFlags::PATH
        } else {
            OpenFlags::RDONLY
        };
        let opened = Arc::new(Self::new(
            self.mount.clone(),
            self.ino,
            self.kind,
            flags,
            self.path_hint.clone(),
            self.parent_entry.clone(),
            false,
            &self.core,
        ));
        if !path_only {
            opened.notify_self_and_parent(super::IN_OPEN);
        }
        Ok(opened)
    }

    pub fn notify_access(&self) {
        self.notify_self_and_parent(IN_ACCESS);
    }

    pub fn notify_modify(&self) {
        self.notify_self_and_parent(IN_MODIFY);
    }

    fn notify_self_and_parent(&self, mask: u32) {
        let parent = self.parent_entry.as_ref().map(|(p, n)| (*p, n.as_str()));
        self.core.notify_inode_and_parent(
            self.mount.fs_key,
            self.ino,
            parent,
            mask,
            0,
            self.kind == NodeKind::Directory,
        );
    }

    /// 标识同一个后端 inode，多个挂载别名共享映射页和文件锁。
    pub fn identity(&self) -> (usize, u64) {
        (self.mount.fs_key, self.ino)
    }

    pub fn mount_identity(&self) -> (MountId, u64) {
        (self.mount.id, self.ino)
    }

    /// 创建专供 `cwd`/`root` 锚定使用的静默目录描述符副本（固定 `OpenFlags::PATH`、`silent_inotify: true`），
    /// 避免拖延原 fd 关闭时的 `IN_CLOSE_NOWRITE` 或在销毁时多发未配对关闭事件。
    pub fn clone_anchor(&self) -> Arc<Self> {
        self.rebind_mount(self.mount.clone())
    }

    pub(crate) fn rebind_mount(&self, new_mount: Arc<Mount>) -> Arc<Self> {
        debug_assert_eq!(self.kind, NodeKind::Directory);
        // self 保证原 inode 的打开引用在登记新句柄期间仍然存在。
        debug_assert_eq!(self.mount.fs_key, new_mount.fs_key);
        self.core.acquire_open_inode(new_mount.fs_key, self.ino);
        Arc::new(Self {
            mount: new_mount,
            ino: self.ino,
            kind: self.kind,
            flags: OpenFlags::PATH,
            offset: Mutex::new(0),
            path_hint: self.path_hint.clone(),
            parent_entry: self.parent_entry.clone(),
            silent_inotify: true,
            core: self.core.clone(),
        })
    }

    /// 打开的目录被重命名后，从 inode 沿挂载拓扑重建路径。
    pub fn directory_path(&self, ns: &MountNamespace) -> Result<String, FsError> {
        let _origin = self.mount.namespace.upgrade();
        let _op = self.core.op_lock.lock();
        let path = self.directory_path_locked(ns, None)?;
        if self.belongs_to(ns) {
            Ok(path)
        } else {
            Ok(alloc::format!("(unreachable){path}"))
        }
    }

    /// 相对于可选 `chroot` 根目录重建当前目录路径；若当前目录不在 `root` 子树内则返回 `(unreachable)` 前缀路径。
    pub fn directory_path_relative_to(
        &self,
        ns: &MountNamespace,
        root: Option<&OpenFileDescription>,
    ) -> Result<String, FsError> {
        let Some(root) = root else {
            return self.directory_path(ns);
        };
        let _origin = self.mount.namespace.upgrade();
        let _root_origin = root.mount.namespace.upgrade();
        let _op = self.core.op_lock.lock();
        self.directory_path_locked(ns, Some(root))
    }

    /// 相对于可选 `chroot` 根目录重建文件或目录的可显示路径（供 `/proc/*/{exe,fd/*}` 使用，不附加 `(unreachable)` 前缀）。
    pub fn path_relative_to(
        &self,
        ns: &MountNamespace,
        root: Option<&OpenFileDescription>,
    ) -> String {
        if !self.belongs_to(ns) {
            return self.path_hint().into();
        }
        // `ProcFs::read_symlink` 在 `Vfs::readlink_as` 持锁期间重入此路径，用 `try_lock` 避免自死锁。
        let _origin = self.mount.namespace.upgrade();
        let _root_origin = root.and_then(|r| r.mount.namespace.upgrade());
        let _op = self.core.op_lock.try_lock();
        if self.kind == NodeKind::Directory
            && let Ok(path) = self.directory_path_locked(ns, root)
        {
            return path.strip_prefix("(unreachable)").unwrap_or(&path).into();
        }
        let full = self.path_hint();
        if let Some(root) = root
            && root.belongs_to(ns)
            && let Ok(root_path) = root.directory_path_locked(ns, None)
            && root_path != "/"
            && !root_path.starts_with("(unreachable)")
        {
            if full == root_path {
                return "/".into();
            }
            if let Some(rest) = full.strip_prefix(&root_path)
                && rest.starts_with('/')
            {
                return rest.into();
            }
        }
        full.into()
    }

    fn directory_path_locked(
        &self,
        ns: &MountNamespace,
        stop_root: Option<&OpenFileDescription>,
    ) -> Result<String, FsError> {
        if self.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        if self.core.is_pending_reap(self.mount.fs_key, self.ino) {
            return Err(FsError::NotFound);
        }
        let origin = self.mount.active_namespace();
        let ns = if self.belongs_to(ns) {
            Some(ns)
        } else {
            origin.as_deref()
        };
        let mut mount = self.mount.clone();
        let mut ino = self.ino;
        let mut components = Vec::new();
        let mut length = 0;
        let mut push = |name: String| {
            length += 1 + name.len();
            if length > 4096 {
                return Err(FsError::NameTooLong);
            }
            components.push(name);
            Ok(())
        };
        let mut hints = self.path_hint.rsplit('/').filter(|name| !name.is_empty());
        let mut reached_stop = false;
        loop {
            if let Some(root) = stop_root
                && Arc::ptr_eq(&mount, &root.mount)
                && ino == root.ino
            {
                reached_stop = true;
                break;
            }
            while ino != mount.root_ino {
                if let Some(root) = stop_root
                    && Arc::ptr_eq(&mount, &root.mount)
                    && ino == root.ino
                {
                    reached_stop = true;
                    break;
                }
                let parent = parent_inode(&mount, ino)?;
                let name = mount
                    .fs
                    .read_dir(parent)?
                    .into_iter()
                    .find(|e| e.ino == ino && e.name != "." && e.name != "..")
                    .map(|entry| entry.name);
                let hint = hints.next();
                let name = match name {
                    Some(name) => name,
                    None => {
                        // /proc 可按 PID 查找目录，但根目录枚举不列出 PID。
                        let hint = hint.ok_or(FsError::NotFound)?;
                        let found = mount.fs.lookup(parent, hint)?.ok_or(FsError::NotFound)?;
                        if found.ino != ino {
                            return Err(FsError::NotFound);
                        }
                        hint.to_string()
                    }
                };
                push(name)?;
                ino = parent;
            }
            if reached_stop {
                break;
            }
            if let Some(root) = stop_root
                && Arc::ptr_eq(&mount, &root.mount)
                && ino == root.ino
            {
                reached_stop = true;
                break;
            }
            let Some(ns) = ns else { break };
            match &mount.attachment {
                MountAttachment::Root => break,
                MountAttachment::HostNode {
                    parent_mount_id,
                    host_ino,
                } => {
                    ino = *host_ino;
                    mount = ns.mount_by_id(*parent_mount_id)?;
                }
                MountAttachment::VirtualChild {
                    parent_mount_id,
                    name,
                } => {
                    push(name.clone())?;
                    hints.next();
                    let parent = ns.mount_by_id(*parent_mount_id)?;
                    ino = mount.attachment_parent_ino.unwrap_or(parent.root_ino);
                    mount = parent;
                }
            }
        }
        let unreachable = stop_root.is_some() && !reached_stop;
        if components.is_empty() {
            return Ok(if unreachable {
                "(unreachable)/".into()
            } else {
                "/".into()
            });
        }
        let prefix = if unreachable { "(unreachable)" } else { "" };
        let mut path = String::with_capacity(prefix.len() + length);
        path.push_str(prefix);
        for name in components.into_iter().rev() {
            path.push('/');
            path.push_str(&name);
        }
        Ok(path)
    }

    pub fn belongs_to(&self, ns: &MountNamespace) -> bool {
        Arc::ptr_eq(&self.core, ns.core()) && ns.contains_mount(self.mount.id)
    }

    pub fn is_mounted(&self) -> bool {
        self.core.fs_has_live_mounts(self.mount.fs_key)
    }

    // 路径提示用于显示。目录已删除时，仍可从打开的 inode 开始查找。
    pub(super) fn path_hint_in(&self, ns: &MountNamespace) -> String {
        self.directory_path_locked(ns, None)
            .unwrap_or_else(|_| self.path_hint.clone())
    }

    /// 打开时的路径，只供报告和显示使用。
    pub fn path_hint(&self) -> &str {
        &self.path_hint
    }

    /// 若打开节点是块设备，返回其共享块设备句柄。
    pub fn block_device(&self) -> Option<Arc<dyn crate::block::SharedBlockDevice>> {
        self.mount.fs.block_device(self.ino)
    }

    /// 若打开节点是 `/dev/loop<n>`，返回其回环设备句柄。
    pub fn loop_device(&self) -> Option<Arc<super::LoopDevice>> {
        self.mount.fs.loop_device(self.ino)
    }

    /// 若打开节点是 `/dev/loop-control`，返回控制器句柄。
    pub fn loop_control(&self) -> Option<&super::LoopControl> {
        self.mount.fs.loop_control(self.ino)
    }

    pub fn readlink(&self) -> Result<String, FsError> {
        if self.kind != NodeKind::Symlink {
            return Err(FsError::InvalidInput);
        }
        self.mount.fs.read_symlink(self.ino)
    }

    pub fn check_open(&self, flags: OpenFlags) -> Result<(), FsError> {
        self.mount.fs.on_open(self.ino, flags)
    }

    /// 定位读写供文件映射使用，保持文件描述符共享偏移不变。
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        if !self.readable() {
            return Err(FsError::BadFd);
        }
        self.mount.fs.read_at(self.ino, offset, buf)
    }

    pub fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if !self.writable() {
            return Err(FsError::BadFd);
        }
        if self.kind.writes_filesystem_data() {
            self.mount.check_inode_writable(self.ino)?;
        }
        self.mount.fs.write_at(self.ino, offset, data)
    }

    pub fn fallocate(&self, mode: u32, offset: u64, len: u64) -> Result<(), FsError> {
        if !self.writable() {
            return Err(FsError::BadFd);
        }
        if self.kind.writes_filesystem_data() {
            self.mount.check_writable()?;
        }
        self.mount.fs.fallocate(self.ino, mode, offset, len)
    }

    pub fn ino(&self) -> u64 {
        self.ino
    }

    pub fn kind(&self) -> NodeKind {
        self.kind
    }

    pub fn flags(&self) -> OpenFlags {
        self.flags
    }

    pub fn offset(&self) -> u64 {
        *self.offset.lock()
    }

    pub(crate) fn console_io(&self) -> Option<&dyn super::ConsoleIo> {
        self.mount.fs.console_io(self.ino)
    }

    pub(crate) fn readable(&self) -> bool {
        !self.flags.contains(OpenFlags::PATH)
            && (!self.flags.contains(OpenFlags::WRONLY) || self.flags.contains(OpenFlags::RDWR))
    }

    pub(crate) fn writable(&self) -> bool {
        !self.flags.contains(OpenFlags::PATH)
            && self.flags.intersects(OpenFlags::WRONLY | OpenFlags::RDWR)
    }

    pub fn read(&self, buf: &mut [u8]) -> Result<usize, FsError> {
        if !self.readable() {
            return Err(FsError::BadFd);
        }
        if self.kind == NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        let mut off = self.offset.lock();
        let n = self.mount.fs.read_at(self.ino, *off, buf)?;
        *off = off.saturating_add(n as u64);
        drop(off);
        if n > 0 {
            self.notify_self_and_parent(IN_ACCESS);
        }
        Ok(n)
    }

    pub fn write(&self, data: &[u8]) -> Result<usize, FsError> {
        self.write_with_append(data, self.flags.contains(OpenFlags::APPEND))
    }

    pub fn write_with_append(&self, data: &[u8], append: bool) -> Result<usize, FsError> {
        if !self.writable() {
            return Err(FsError::BadFd);
        }
        if self.kind == NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        if self.kind.writes_filesystem_data() {
            self.mount.check_inode_writable(self.ino)?;
        }
        let mut off = self.offset.lock();
        let n = if append && self.kind == NodeKind::RegularFile {
            let (new_end, n) = self.mount.fs.append_at(self.ino, data)?;
            *off = new_end;
            n
        } else {
            let n = self.mount.fs.write_at(self.ino, *off, data)?;
            *off = off.saturating_add(n as u64);
            n
        };
        drop(off);
        if n > 0 {
            self.notify_self_and_parent(IN_MODIFY);
        }
        Ok(n)
    }

    pub fn seek(&self, pos: SeekFrom) -> Result<u64, FsError> {
        if matches!(self.kind, NodeKind::Fifo | NodeKind::Socket) || self.console_io().is_some() {
            return Err(FsError::IllegalSeek);
        }
        let mut off = self.offset.lock();
        let next: i128 = match pos {
            SeekFrom::Start(v) => i128::from(v),
            SeekFrom::Current(delta) => i128::from(*off) + i128::from(delta),
            SeekFrom::End(delta) => {
                let st = self.mount.fs.stat(self.ino)?;
                i128::from(st.size) + i128::from(delta)
            }
        };
        if next < 0 || next > i128::from(i64::MAX) {
            return Err(FsError::InvalidInput);
        }
        *off = next as u64;
        Ok(*off)
    }

    pub fn is_nosuid(&self) -> bool {
        self.mount.is_nosuid()
    }

    pub fn stats(&self) -> Result<super::FsStats, FsError> {
        self.mount.stats()
    }

    pub fn is_read_only(&self) -> bool {
        self.mount.effective_read_only()
    }

    pub fn set_times(&self, times: [FileTime; 2]) -> Result<(), FsError> {
        self.set_times_as(times, &FsCreds::root())
    }

    pub fn set_times_as(&self, times: [FileTime; 2], creds: &FsCreds) -> Result<(), FsError> {
        let _op = self.core.op_lock.lock();
        self.mount.set_times_as(self.ino, times, creds)?;
        self.notify_self_and_parent(IN_ATTRIB);
        Ok(())
    }

    pub fn set_mode(&self, mode: u16) -> Result<(), FsError> {
        self.mount.check_writable()?;
        self.mount.fs.set_mode(self.ino, mode & 0o7777)?;
        self.notify_self_and_parent(IN_ATTRIB);
        Ok(())
    }

    pub fn clear_suid_sgid_if_unprivileged(&self, creds: &FsCreds) -> Result<(), FsError> {
        self.mount
            .clear_suid_sgid_if_unprivileged(self.ino, self.kind, creds)
    }

    pub fn set_owner(&self, uid: Option<u32>, gid: Option<u32>) -> Result<(), FsError> {
        self.set_owner_as(uid, gid, &FsCreds::root())
    }

    pub fn set_owner_as(
        &self,
        uid: Option<u32>,
        gid: Option<u32>,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        self.mount.check_writable()?;
        self.mount.fs.set_owner_as(self.ino, uid, gid, creds)?;
        self.notify_self_and_parent(IN_ATTRIB);
        Ok(())
    }

    pub fn init_owner(&self, uid: u32, gid: u32) -> Result<(), FsError> {
        self.mount.check_writable()?;
        self.mount.fs.init_owner(self.ino, uid, gid)
    }

    pub fn inode_flags(&self) -> Result<Option<u32>, FsError> {
        self.mount.fs.inode_flags(self.ino)
    }

    pub fn set_inode_flags(&self, flags: u32) -> Result<(), FsError> {
        let _guard = self.core.op_lock.lock();
        self.mount.check_writable()?;
        self.mount.fs.set_inode_flags(self.ino, flags)?;
        self.notify_self_and_parent(IN_ATTRIB);
        Ok(())
    }

    pub fn stat(&self) -> Result<Metadata, FsError> {
        self.mount.fs.stat(self.ino)
    }

    pub fn read_dir(&self) -> Result<Vec<DirEntry>, FsError> {
        self.read_dir_with_namespace(self.mount.active_namespace().as_deref())
    }

    pub fn read_dir_in(&self, ns: &MountNamespace) -> Result<Vec<DirEntry>, FsError> {
        self.read_dir_with_namespace(Some(ns))
    }

    fn read_dir_with_namespace(
        &self,
        ns: Option<&MountNamespace>,
    ) -> Result<Vec<DirEntry>, FsError> {
        if self.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        let _op = self.core.op_lock.lock();
        let mut entries = self.mount.fs.read_dir(self.ino)?;
        if let Some(ns) = ns
            && self.belongs_to(ns)
        {
            ns.augment_dir_with_mounts(&self.mount, self.ino, &mut entries);
        }
        Ok(entries)
    }

    pub fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.mount.check_inode_writable(self.ino)?;
        if self.kind != NodeKind::RegularFile || !self.writable() {
            return Err(FsError::InvalidInput);
        }
        self.mount.fs.truncate(self.ino, size)?;
        self.notify_self_and_parent(IN_MODIFY);
        Ok(())
    }

    pub fn sync(&self) -> Result<(), FsError> {
        if self.kind == NodeKind::BlockDevice {
            if let Some(dev) = self.mount.fs.block_device(self.ino) {
                if dev.read_only() {
                    return Ok(());
                }
                return match dev.flush() {
                    Ok(()) | Err(crate::block::BlockError::Unsupported) => Ok(()),
                    Err(err) => Err(FsError::from(err)),
                };
            }
            return Err(FsError::InvalidInput);
        }
        if !matches!(self.kind, NodeKind::RegularFile | NodeKind::Directory) {
            return Err(FsError::InvalidInput);
        }
        self.mount.fs.sync()
    }
}

impl Drop for OpenFileDescription {
    fn drop(&mut self) {
        if !self.silent_inotify && !self.flags.contains(OpenFlags::PATH) {
            let mask = if self.writable() {
                IN_CLOSE_WRITE
            } else {
                IN_CLOSE_NOWRITE
            };
            self.notify_self_and_parent(mask);
        }
        self.core
            .release_open_inode(self.mount.fs_key, self.ino, &self.mount.fs);
        if self.writable() && matches!(self.kind, NodeKind::RegularFile | NodeKind::Symlink) {
            self.mount.writable_files.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// 单个文件描述符槽位（按 FD 独立保存 `cloexec`）。
#[derive(Clone)]
struct FdSlot<F> {
    file: F,
    cloexec: bool,
}

/// 进程级文件描述符表。
#[derive(Clone)]
pub struct FdTable<F = Arc<OpenFileDescription>> {
    slots: BTreeMap<usize, FdSlot<F>>,
}

impl<F: Clone> Default for FdTable<F> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F: Clone> FdTable<F> {
    pub const fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
        }
    }

    /// 分配最小可用 FD 编号并安装打开文件描述。
    pub fn alloc(&mut self, file: F, cloexec: bool) -> usize {
        let fd = self
            .free_from(0, usize::MAX)
            .expect("descriptor space exhausted");
        self.slots.insert(fd, FdSlot { file, cloexec });
        fd
    }

    pub fn free_from(&self, from: usize, limit: usize) -> Option<usize> {
        (from..limit).find(|fd| !self.slots.contains_key(fd))
    }

    /// 在指定 FD 编号处安装打开文件描述（若原位置已占用则自动替换并释放旧引用）。
    pub fn install(&mut self, fd: usize, file: F, cloexec: bool) {
        self.slots.insert(fd, FdSlot { file, cloexec });
    }

    pub fn get_ref(&self, fd: usize) -> Result<&F, FsError> {
        self.slots.get(&fd).map(|s| &s.file).ok_or(FsError::BadFd)
    }

    pub fn get(&self, fd: usize) -> Result<F, FsError> {
        self.get_ref(fd).cloned()
    }

    pub fn open_fds(&self) -> alloc::vec::Vec<usize> {
        self.slots.keys().copied().collect()
    }

    pub fn is_cloexec(&self, fd: usize) -> Result<bool, FsError> {
        self.slots
            .get(&fd)
            .map(|slot| slot.cloexec)
            .ok_or(FsError::BadFd)
    }

    pub fn set_cloexec(&mut self, fd: usize, cloexec: bool) -> Result<(), FsError> {
        let slot = self.slots.get_mut(&fd).ok_or(FsError::BadFd)?;
        slot.cloexec = cloexec;
        Ok(())
    }

    pub fn close(&mut self, fd: usize) -> Result<(), FsError> {
        self.slots.remove(&fd).map(|_| ()).ok_or(FsError::BadFd)
    }

    /// 复制 FD 到最小可用编号；新 FD 共享偏移与文件描述，但 `cloexec` 清零。
    pub fn dup(&mut self, old_fd: usize) -> Result<usize, FsError> {
        let file = self.get(old_fd)?;
        Ok(self.alloc(file, false))
    }

    /// 对应 Linux `dup3`：若 `old_fd == new_fd` 返回 `EINVAL`；否则覆盖安装并设置独立 `cloexec`。
    pub fn dup3(&mut self, old_fd: usize, new_fd: usize, cloexec: bool) -> Result<usize, FsError> {
        if old_fd == new_fd {
            return Err(FsError::InvalidInput);
        }
        let file = self.get(old_fd)?;
        self.slots.insert(new_fd, FdSlot { file, cloexec });
        Ok(new_fd)
    }

    /// 对应 `fork`：克隆 FD 表，父子进程共享每一份 `OpenFileDescription`（共享偏移与引用计数）。
    pub fn fork_clone(&self) -> Self {
        Self {
            slots: self.slots.clone(),
        }
    }

    /// 对应 `execve`：关闭所有带 `FD_CLOEXEC` 标志的描述符并返回被关闭的文件句柄。
    pub fn take_cloexec(&mut self) -> Vec<F> {
        let keys: Vec<usize> = self
            .slots
            .iter()
            .filter_map(|(&fd, slot)| slot.cloexec.then_some(fd))
            .collect();
        let mut closed = Vec::with_capacity(keys.len());
        for fd in keys {
            if let Some(slot) = self.slots.remove(&fd) {
                closed.push(slot.file);
            }
        }
        closed
    }

    /// 对应 `execve`：关闭所有带 `FD_CLOEXEC` 标志的描述符。
    pub fn close_cloexec(&mut self) {
        self.slots.retain(|_, slot| !slot.cloexec);
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

impl OpenFileDescription {
    pub fn xattr(
        &self,
        op: super::Xattr,
        creds: &FsCreds,
        admin: bool,
    ) -> Result<Vec<u8>, FsError> {
        let _guard = self.core.op_lock.lock();
        let write = op.writes();
        let result = self
            .mount
            .xattr(&self.mount.fs.stat(self.ino)?, op, creds, admin)?;
        if write {
            self.notify_self_and_parent(IN_ATTRIB);
        }
        Ok(result)
    }
}
