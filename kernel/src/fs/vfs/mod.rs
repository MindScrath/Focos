//! VFS-001：统一虚拟文件系统（挂载表、路径解析、符号链接、孤儿 inode 延迟回收）与 FD 接口。
//!
//! 架构无关，不依赖具体硬件、页表或架构条件编译。

pub mod ext4_adapter;
pub mod fat32_adapter;
pub mod fd;
pub mod pseudo;
pub mod tmpfs;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use bitflags::bitflags;
use spin::Mutex;

use crate::block::SharedBlockDevice;
use crate::fs::error::FsError;
use crate::fs::ext4::FsClock;
pub use ext4_adapter::Ext4Filesystem;
pub use fat32_adapter::Fat32Filesystem;
pub use fd::{FdTable, OpenFileDescription};
pub use pseudo::{ConsoleIo, DevFs, NullConsole, ProcFs, ProcStateProvider};
pub use tmpfs::TmpFs;

const MAX_SYMLINK_DEPTH: usize = 40;

pub(crate) type FsKey = usize;
pub(crate) type MountId = u64;

fn fs_instance_key(fs: &Arc<dyn Filesystem>) -> FsKey {
    Arc::as_ptr(fs) as *const () as usize
}

/// 统一 VFS 节点类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    RegularFile,
    Directory,
    Symlink,
    CharDevice,
    BlockDevice,
    Fifo,
    Socket,
}

/// 统一 VFS 元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    pub dev: u64,
    pub ino: u64,
    pub kind: NodeKind,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u16,
    pub size: u64,
    pub blocks: u64,
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
}

/// 挂载实例的容量和 inode 计数。无块设备的伪文件系统没有可分配的磁盘块。
#[derive(Debug, Default)]
pub struct FsStats {
    pub magic: u64,
    pub block_size: u64,
    pub blocks: u64,
    pub free: u64,
    pub available: u64,
    pub inodes: u64,
    pub free_inodes: u64,
    pub id: u64,
    pub read_only: bool,
}

impl FsStats {
    pub fn devtmpfs() -> Self {
        Self::pseudo(0x0102_1994, 2, false)
    }

    pub fn pseudo(magic: u64, id: u64, read_only: bool) -> Self {
        Self {
            magic,
            block_size: 4096,
            id,
            read_only,
            ..Default::default()
        }
    }
}

/// 当前 VFS 以整秒表示文件时间；Now 由挂载时注入的时钟提供。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileTime {
    Set(i64),
    Now,
    Omit,
}

/// 统一 VFS 目录项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: u64,
    pub kind: NodeKind,
    pub name: String,
}

/// 文件偏移定位基准。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

bitflags! {
    /// 打开标志位（对齐 Linux/POSIX 语义）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct OpenFlags: u32 {
        const RDONLY    = 0;
        const WRONLY    = 1 << 0;
        const RDWR      = 1 << 1;
        const CREAT     = 1 << 2;
        const EXCL      = 1 << 3;
        const TRUNC     = 1 << 4;
        const APPEND    = 1 << 5;
        const DIRECTORY = 1 << 6;
        const NOFOLLOW  = 1 << 7;
        const CLOEXEC   = 1 << 8;
    }
}

/// 统一文件系统后端抽象（Ext4、FAT32、DevFs、ProcFs 均实现此接口）。
pub trait Filesystem: Send + Sync {
    /// 若节点是块设备，返回其共享块设备句柄供用户态 `mount` 打开。
    fn block_device(&self, _ino: u64) -> Option<Arc<dyn SharedBlockDevice>> {
        None
    }

    /// 串口输入来自外部设备，调度器等待时仍需检查新字节。
    fn console_io(&self, _ino: u64) -> Option<&dyn ConsoleIo> {
        None
    }

    /// 已完成的 512 字节读、写扇区数，供进程资源统计使用。
    fn io_sectors(&self) -> (u64, u64) {
        (0, 0)
    }
    fn name(&self) -> &'static str;
    fn is_read_only(&self) -> bool {
        false
    }
    fn stats(&self) -> Result<FsStats, FsError> {
        Err(FsError::Unsupported)
    }
    fn set_times(&self, _ino: u64, _times: [FileTime; 2]) -> Result<(), FsError> {
        Err(if self.is_read_only() {
            FsError::ReadOnly
        } else {
            FsError::Unsupported
        })
    }
    fn set_mode(&self, _ino: u64, _mode: u16) -> Result<(), FsError> {
        Err(if self.is_read_only() {
            FsError::ReadOnly
        } else {
            FsError::Unsupported
        })
    }
    fn set_owner(&self, _ino: u64, _uid: Option<u32>, _gid: Option<u32>) -> Result<(), FsError> {
        Err(if self.is_read_only() {
            FsError::ReadOnly
        } else {
            FsError::Unsupported
        })
    }
    /// 新建节点后初始化属主/属组（不触发 `chown(2)` 的 SUID/SGID 清除）。
    fn init_owner(&self, _ino: u64, _uid: u32, _gid: u32) -> Result<(), FsError> {
        Err(if self.is_read_only() {
            FsError::ReadOnly
        } else {
            FsError::Unsupported
        })
    }
    fn root_inode(&self) -> u64;
    fn stat(&self, ino: u64) -> Result<Metadata, FsError>;
    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError>;
    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError>;
    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError>;
    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError>;
    /// 原子追加写入文件末尾，返回 `(新文件末尾偏移, 写入字节数)`。
    fn append_at(&self, ino: u64, data: &[u8]) -> Result<(u64, usize), FsError> {
        let end = self.stat(ino)?.size;
        let n = self.write_at(ino, end, data)?;
        Ok((end.saturating_add(n as u64), n))
    }
    fn truncate(&self, ino: u64, size: u64) -> Result<(), FsError>;
    fn create_file(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError>;
    fn create_dir(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError>;
    fn create_symlink(&self, parent: u64, name: &str, target: &str) -> Result<Metadata, FsError>;
    fn read_symlink(&self, ino: u64) -> Result<String, FsError>;
    fn hard_link(&self, target: u64, parent: u64, name: &str) -> Result<Metadata, FsError>;
    /// 返回 `(unlinked_ino, requires_reap)`。
    fn unlink(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError>;
    /// 返回 `(removed_ino, requires_reap)`。
    fn rmdir(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError>;
    fn reap_unlinked(&self, ino: u64) -> Result<(), FsError>;
    /// 返回被替换目标的 `(replaced_ino, requires_reap)`。
    fn rename(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError>;
    fn sync(&self) -> Result<(), FsError>;
    /// 卸载后端前的持久化与清理；默认执行 `sync()`。
    fn unmount(&self) -> Result<(), FsError> {
        self.sync()
    }
}

struct MountEntry {
    id: MountId,
    mount_point: String,
    fs_key: FsKey,
    fs: Arc<dyn Filesystem>,
    backing_dev: Option<usize>,
    /// 若挂载在宿主文件系统的已有目录上，则记录 `(父挂载 ID, 宿主目录 inode)`，避免大小写/短名别名绕过挂载点。
    host_dir: Option<(MountId, u64)>,
    /// 该挂载点在宿主路径上经过的所有 `(fs_key, ino)`（含挂载点自身若已存在），用于跨重复挂载点保护 `rename`/`rmdir`。
    ancestor_inodes: Vec<(FsKey, u64)>,
}

#[derive(Default)]
struct OpenInodeState {
    open_count: usize,
    pending_reap: bool,
    pending_fs: Option<Arc<dyn Filesystem>>,
}

pub(crate) struct VfsInner {
    clock: FsClock,
    /// 串行化路径解析/打开引用登记、解除链接/回收以及挂载/卸载，避免并发窗口导致节点提前回收。
    namespace_lock: Mutex<()>,
    mounts: Mutex<Vec<MountEntry>>,
    next_mount_id: Mutex<MountId>,
    /// 按挂载点统计打开句柄数，确保 `umount` 拒绝仍有活跃句柄的挂载点。
    mount_open_counts: Mutex<BTreeMap<MountId, usize>>,
    /// 按 `(文件系统实例键, inode)` 共享打开引用与待回收状态，同一后端多处挂载共享生命周期。
    open_inodes: Mutex<BTreeMap<(FsKey, u64), OpenInodeState>>,
}

impl VfsInner {
    fn acquire_open_inode(&self, mount_id: MountId, fs_key: FsKey, ino: u64) {
        {
            let mut mcounts = self.mount_open_counts.lock();
            let c = mcounts.entry(mount_id).or_insert(0);
            *c = c.saturating_add(1);
        }
        let mut map = self.open_inodes.lock();
        let state = map.entry((fs_key, ino)).or_default();
        state.open_count = state.open_count.saturating_add(1);
    }

    pub(crate) fn release_open_inode(
        &self,
        mount_id: MountId,
        fs_key: FsKey,
        ino: u64,
        fs: &Arc<dyn Filesystem>,
    ) {
        let _ns = self.namespace_lock.lock();
        {
            let mut mcounts = self.mount_open_counts.lock();
            if let Some(c) = mcounts.get_mut(&mount_id) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    mcounts.remove(&mount_id);
                }
            }
        }
        let should_reap = {
            let mut map = self.open_inodes.lock();
            if let Some(state) = map.get_mut(&(fs_key, ino)) {
                state.open_count = state.open_count.saturating_sub(1);
                if state.open_count == 0 {
                    if state.pending_reap {
                        state.pending_fs = Some(fs.clone());
                        true
                    } else {
                        map.remove(&(fs_key, ino));
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        };
        if should_reap && fs.reap_unlinked(ino).is_ok() {
            let mut map = self.open_inodes.lock();
            if let Some(state) = map.get(&(fs_key, ino))
                && state.open_count == 0
                && state.pending_reap
            {
                map.remove(&(fs_key, ino));
            }
        }
        // 若 `reap_unlinked` 因临时 I/O 失败，保留 `open_count == 0, pending_reap == true`，
        // 由后续 `sync_all()` / `umount()` 重试并向上传播错误。
    }

    fn handle_unlinked_inode(
        &self,
        fs_key: FsKey,
        ino: u64,
        requires_reap: bool,
        fs: &Arc<dyn Filesystem>,
    ) -> Result<(), FsError> {
        if !requires_reap {
            return Ok(());
        }
        let reap_now = {
            let mut map = self.open_inodes.lock();
            let state = map.entry((fs_key, ino)).or_default();
            state.pending_reap = true;
            state.pending_fs = Some(fs.clone());
            state.open_count == 0
        };
        if reap_now {
            fs.reap_unlinked(ino)?;
            let mut map = self.open_inodes.lock();
            if let Some(state) = map.get(&(fs_key, ino))
                && state.open_count == 0
                && state.pending_reap
            {
                map.remove(&(fs_key, ino));
            }
        }
        Ok(())
    }

    /// 重试所有尚待回收且无打开引用的孤儿 inode（可按 `filter_fs_key` 限定后端）。
    fn reap_pending_locked(&self, filter_fs_key: Option<FsKey>) -> Result<(), FsError> {
        let candidates: Vec<(FsKey, u64, Arc<dyn Filesystem>)> = {
            let map = self.open_inodes.lock();
            map.iter()
                .filter_map(|(&(k, ino), st)| {
                    if st.open_count == 0
                        && st.pending_reap
                        && filter_fs_key.is_none_or(|target| target == k)
                    {
                        st.pending_fs.as_ref().map(|fs| (k, ino, fs.clone()))
                    } else {
                        None
                    }
                })
                .collect()
        };

        let mut first_err: Option<FsError> = None;
        for (k, ino, fs) in candidates {
            match fs.reap_unlinked(ino) {
                Ok(()) => {
                    let mut map = self.open_inodes.lock();
                    if let Some(st) = map.get(&(k, ino))
                        && st.open_count == 0
                        && st.pending_reap
                    {
                        map.remove(&(k, ino));
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            Err(err)
        } else {
            Ok(())
        }
    }
    /// 将 `dir_abs` 下的直接子挂载点补入目录枚举结果（如未在根盘建目录的 `/dev`、`/proc`），并替换已有宿主挂载目录的 inode。
    pub(crate) fn augment_dir_with_mounts(
        &self,
        dir_mount_id: MountId,
        dir_abs: &str,
        entries: &mut Vec<DirEntry>,
    ) {
        let mounts = self.mounts.lock();
        for m in mounts.iter() {
            if m.mount_point == "/" {
                continue;
            }
            if let Some((parent_mount_id, host_ino)) = m.host_dir {
                if parent_mount_id == dir_mount_id {
                    let root_ino = m.fs.root_inode();
                    for entry in entries.iter_mut() {
                        if entry.ino == host_ino {
                            entry.ino = root_ino;
                        }
                    }
                }
                continue;
            }
            let child_name = if dir_abs == "/" {
                let rest = m.mount_point.trim_start_matches('/');
                if !rest.is_empty() && !rest.contains('/') {
                    Some(rest)
                } else {
                    None
                }
            } else {
                m.mount_point
                    .strip_prefix(dir_abs)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .filter(|rest| !rest.is_empty() && !rest.contains('/'))
            };
            if let Some(name) = child_name
                && !entries.iter().any(|e| e.name == name)
            {
                entries.push(DirEntry {
                    ino: m.fs.root_inode(),
                    kind: NodeKind::Directory,
                    name: name.to_string(),
                });
            }
        }
    }
}

struct ResolvedNode {
    mount_id: MountId,
    fs_key: FsKey,
    fs: Arc<dyn Filesystem>,
    meta: Metadata,
    abs_path: String,
}

enum WalkOutcome {
    Found(ResolvedNode),
    MissingLeaf {
        parent: ResolvedNode,
        name: String,
        trailing_slash: bool,
    },
}

/// 统一 VFS 入口，管理挂载表、路径解析、文件打开与生命周期。
#[derive(Clone)]
pub struct Vfs {
    inner: Arc<VfsInner>,
}

impl Vfs {
    pub fn new(root_fs: Arc<dyn Filesystem>) -> Self {
        Self::with_clock(root_fs, FsClock::default())
    }

    pub fn with_clock(root_fs: Arc<dyn Filesystem>, clock: FsClock) -> Self {
        let root = MountEntry {
            id: 1,
            mount_point: "/".to_string(),
            fs_key: fs_instance_key(&root_fs),
            fs: root_fs,
            backing_dev: None,
            host_dir: None,
            ancestor_inodes: Vec::new(),
        };
        Self {
            inner: Arc::new(VfsInner {
                clock,
                namespace_lock: Mutex::new(()),
                mounts: Mutex::new(alloc::vec![root]),
                next_mount_id: Mutex::new(2),
                mount_open_counts: Mutex::new(BTreeMap::new()),
                open_inodes: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    pub fn clock(&self) -> FsClock {
        self.inner.clock
    }

    /// 挂载子文件系统到绝对路径（先解析父目录并校验已有目标为目录，避免覆盖普通文件或绕过符号链接）。
    pub fn mount(&self, mount_point: &str, fs: Arc<dyn Filesystem>) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        if !mount_point.starts_with('/') {
            return Err(FsError::InvalidInput);
        }
        let trimmed = mount_point.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(FsError::Busy);
        }
        let (parent, name) = self.resolve_parent_and_name("/", mount_point)?;
        let canonical_mp = child_abs_path(&parent.abs_path, &name);
        if canonical_mp == "/" {
            return Err(FsError::Busy);
        }
        let existing_target = parent.fs.lookup(parent.meta.ino, &name)?;
        if let Some(existing) = existing_target {
            if existing.kind != NodeKind::Directory {
                return Err(FsError::NotADirectory);
            }
            if self
                .find_mount_on_host(parent.mount_id, existing.ino)
                .is_some()
                || self.has_mount_on_node(parent.fs_key, existing.ino)
            {
                return Err(FsError::Busy);
            }
        }
        // 拒绝重复挂载以及覆盖已有活动子挂载（保留原挂载树）。
        if self.has_mount_at_or_under(&canonical_mp) {
            return Err(FsError::Busy);
        }
        let mut ancestor_inodes = self.collect_path_inodes(&parent.abs_path)?;
        if let Some(existing) = existing_target {
            ancestor_inodes.push((parent.fs_key, existing.ino));
        }
        let mut mounts = self.inner.mounts.lock();
        let mut next_id = self.inner.next_mount_id.lock();
        let id = *next_id;
        *next_id += 1;
        let fs_key = fs_instance_key(&fs);
        mounts.push(MountEntry {
            id,
            mount_point: canonical_mp,
            fs_key,
            fs,
            backing_dev: None,
            host_dir: existing_target.map(|e| (parent.mount_id, e.ino)),
            ancestor_inodes,
        });
        Ok(())
    }

    /// 解析 `/dev/...` 块设备节点，供用户态 `mount` 使用。
    pub fn open_block_device(
        &self,
        cwd: &str,
        path: &str,
    ) -> Result<Arc<dyn SharedBlockDevice>, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let node = self.resolve_existing(cwd, path, true)?;
        if node.meta.kind != NodeKind::BlockDevice {
            return Err(FsError::NotBlockDevice);
        }
        node.fs.block_device(node.meta.ino).ok_or(FsError::NoDevice)
    }

    /// 用户态 `mount`：先校验挂载点目录与底层设备可用性，再构造文件系统实例并登记挂载表。
    pub fn mount_existing_with<F>(
        &self,
        cwd: &str,
        target: &str,
        backing_dev: Option<usize>,
        build_fs: F,
    ) -> Result<(), isize>
    where
        F: FnOnce() -> Result<Arc<dyn Filesystem>, isize>,
    {
        let _ns = self.inner.namespace_lock.lock();
        let target_node = self
            .resolve_existing(cwd, target, true)
            .map_err(FsError::to_errno)?;
        if target_node.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory.to_errno());
        }
        if target_node.abs_path == "/"
            || self.has_mount_at_or_under(&target_node.abs_path)
            || self.has_mount_on_node(target_node.fs_key, target_node.meta.ino)
        {
            return Err(FsError::Busy.to_errno());
        }
        let mut ancestor_inodes = self
            .collect_path_inodes(&target_node.abs_path)
            .map_err(FsError::to_errno)?;
        let last = (target_node.fs_key, target_node.meta.ino);
        if ancestor_inodes.last().copied() != Some(last) {
            ancestor_inodes.push(last);
        }
        if let Some(dev_key) = backing_dev {
            let mounts = self.inner.mounts.lock();
            if mounts.iter().any(|m| m.backing_dev == Some(dev_key)) {
                return Err(FsError::Busy.to_errno());
            }
        }
        let fs = build_fs()?;
        let mut mounts = self.inner.mounts.lock();
        let mut next_id = self.inner.next_mount_id.lock();
        let id = *next_id;
        *next_id += 1;
        let fs_key = fs_instance_key(&fs);
        mounts.push(MountEntry {
            id,
            mount_point: target_node.abs_path,
            fs_key,
            fs,
            backing_dev,
            host_dir: Some((target_node.mount_id, target_node.meta.ino)),
            ancestor_inodes,
        });
        Ok(())
    }

    /// 卸载非根挂载点：检查子挂载与本挂载点活跃句柄，重试待回收节点并执行后端同步/卸载，失败时保留挂载。
    pub fn umount(&self, mount_point: &str) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        if !mount_point.starts_with('/') {
            return Err(FsError::InvalidInput);
        }
        let trimmed = mount_point.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(FsError::Busy);
        }
        let (parent, name) = self.resolve_parent_and_name("/", mount_point)?;
        let norm = child_abs_path(&parent.abs_path, &name);
        let target_id = if let Some((id, _, _, _)) = self.find_virtual_mount(&norm) {
            id
        } else if let Some(child) = parent.fs.lookup(parent.meta.ino, &name)?
            && let Some((id, _, _, _)) = self.find_mount_on_host(parent.mount_id, child.ino)
        {
            id
        } else {
            let mounts = self.inner.mounts.lock();
            mounts
                .iter()
                .find(|m| m.mount_point == norm)
                .map(|m| m.id)
                .ok_or(FsError::NotFound)?
        };
        self.umount_by_id(target_id)
    }

    /// 用户态 `umount2`：目标路径不存在返回 `NotFound`，存在但非挂载点返回 `InvalidInput`。
    pub fn umount_existing(&self, cwd: &str, target: &str, nofollow: bool) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let node = self.resolve_existing(cwd, target, !nofollow)?;
        if nofollow && node.meta.kind == NodeKind::Symlink {
            return Err(FsError::InvalidInput);
        }
        if node.abs_path == "/" {
            return Err(FsError::Busy);
        }
        let mount_id = {
            let mounts = self.inner.mounts.lock();
            mounts
                .iter()
                .find(|m| m.id == node.mount_id && m.mount_point == node.abs_path)
                .map(|m| m.id)
                .ok_or(FsError::InvalidInput)?
        };
        self.umount_by_id(mount_id)
    }

    /// 关机前按逆序卸载全部非根挂载点（忽略单个临时错误并继续回收后续挂载）。
    pub fn umount_all_non_root(&self) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let mut first_err = None;
        loop {
            let next_id = {
                let mounts = self.inner.mounts.lock();
                if mounts.len() <= 1 {
                    None
                } else {
                    Some(mounts[mounts.len() - 1].id)
                }
            };
            let Some(id) = next_id else {
                break;
            };
            if let Err(err) = self.umount_by_id(id) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
                let mut mounts = self.inner.mounts.lock();
                if let Some(pos) = mounts.iter().position(|m| m.id == id) {
                    mounts.remove(pos);
                }
            }
        }
        if let Some(err) = first_err {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// 按逆序卸载除 `keep` 列表及根挂载点之外的全部挂载点，供测试组间清理使用。
    pub fn umount_mounts_except(&self, keep: &[&str]) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let ids: Vec<_> = self
            .inner
            .mounts
            .lock()
            .iter()
            .rev()
            .filter(|m| m.id != 1 && !keep.contains(&m.mount_point.as_str()))
            .map(|m| m.id)
            .collect();
        let mut result = Ok(());
        for id in ids {
            if let Err(err) = self.umount_by_id(id) {
                result = result.and(Err(err));
            }
        }
        result
    }

    fn umount_by_id(&self, target_id: MountId) -> Result<(), FsError> {
        if target_id == 1 {
            return Err(FsError::Busy);
        }
        let (mount_id, fs_key, fs, is_last_mount) = {
            let mounts = self.inner.mounts.lock();
            let pos = mounts
                .iter()
                .position(|m| m.id == target_id)
                .ok_or(FsError::NotFound)?;
            let target_mp = mounts[pos].mount_point.as_str();
            // 若存在活动子挂载，拒绝卸载父挂载点。
            if mounts.iter().any(|m| {
                m.id != target_id
                    && (m.host_dir.is_some_and(|(pmid, _)| pmid == target_id)
                        || m.mount_point
                            .strip_prefix(target_mp)
                            .is_some_and(|rest| rest.starts_with('/')))
            }) {
                return Err(FsError::Busy);
            }
            let id = mounts[pos].id;
            let key = mounts[pos].fs_key;
            let count = mounts.iter().filter(|m| m.fs_key == key).count();
            (id, key, mounts[pos].fs.clone(), count == 1)
        };

        // 按挂载点检查是否有未关闭句柄。
        {
            let mcounts = self.inner.mount_open_counts.lock();
            if mcounts.get(&mount_id).copied().unwrap_or(0) > 0 {
                return Err(FsError::Busy);
            }
        }

        if is_last_mount {
            {
                let open = self.inner.open_inodes.lock();
                if open
                    .iter()
                    .any(|((k, _), st)| *k == fs_key && st.open_count > 0)
                {
                    return Err(FsError::Busy);
                }
            }
            self.inner.reap_pending_locked(Some(fs_key))?;
            fs.unmount()?;
        } else {
            fs.sync()?;
        }

        let mut mounts = self.inner.mounts.lock();
        if let Some(pos) = mounts.iter().position(|m| m.id == mount_id) {
            mounts.remove(pos);
        }
        Ok(())
    }

    /// 格式化当前挂载表，供 `/proc/mounts` 使用（按后端实际只读状态输出 `ro`/`rw`）。
    pub fn mounts_text(&self) -> String {
        let mounts = self.inner.mounts.lock();
        let mut out = String::new();
        for m in mounts.iter() {
            let fs_name = m.fs.name();
            let opts = if m.fs.is_read_only() { "ro" } else { "rw" };
            out.push_str(&format!(
                "{fs_name} {} {fs_name} {opts} 0 0\n",
                m.mount_point
            ));
        }
        out
    }

    /// 打开文件或目录，返回可供 `FdTable` 安装的 `Arc<OpenFileDescription>`。
    pub fn open(
        &self,
        cwd: &str,
        path: &str,
        flags: OpenFlags,
        mode: u16,
    ) -> Result<Arc<OpenFileDescription>, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let creat_excl = flags.contains(OpenFlags::CREAT | OpenFlags::EXCL);
        let follow_last = !flags.contains(OpenFlags::NOFOLLOW) && !creat_excl;

        let resolved = match self.walk_path(cwd, path, follow_last)? {
            WalkOutcome::Found(node) => {
                if creat_excl {
                    return Err(FsError::AlreadyExists);
                }
                if flags.contains(OpenFlags::NOFOLLOW) && node.meta.kind == NodeKind::Symlink {
                    return Err(FsError::TooManySymlinks);
                }
                node
            }
            WalkOutcome::MissingLeaf {
                parent,
                name,
                trailing_slash,
            } => {
                if !flags.contains(OpenFlags::CREAT) {
                    return Err(FsError::NotFound);
                }
                if flags.contains(OpenFlags::DIRECTORY) {
                    return Err(FsError::InvalidInput);
                }
                if trailing_slash {
                    return Err(FsError::IsADirectory);
                }
                if parent.fs.is_read_only() {
                    return Err(FsError::ReadOnly);
                }
                let meta = parent.fs.create_file(parent.meta.ino, &name, mode)?;
                let abs_path = child_abs_path(&parent.abs_path, &name);
                ResolvedNode {
                    mount_id: parent.mount_id,
                    fs_key: parent.fs_key,
                    fs: parent.fs,
                    meta,
                    abs_path,
                }
            }
        };

        if flags.contains(OpenFlags::DIRECTORY) && resolved.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        let writable = flags.contains(OpenFlags::WRONLY) || flags.contains(OpenFlags::RDWR);
        if resolved.meta.kind == NodeKind::Directory && writable {
            return Err(FsError::IsADirectory);
        }
        if (writable || flags.contains(OpenFlags::TRUNC))
            && (resolved.fs.is_read_only()
                || (resolved.meta.kind == NodeKind::BlockDevice
                    && resolved
                        .fs
                        .block_device(resolved.meta.ino)
                        .is_some_and(|d| d.read_only())))
            && resolved.meta.kind != NodeKind::CharDevice
        {
            return Err(FsError::ReadOnly);
        }
        if flags.contains(OpenFlags::TRUNC)
            && writable
            && resolved.meta.kind == NodeKind::RegularFile
        {
            resolved.fs.truncate(resolved.meta.ino, 0)?;
        }

        self.inner
            .acquire_open_inode(resolved.mount_id, resolved.fs_key, resolved.meta.ino);
        Ok(Arc::new(OpenFileDescription::new(
            resolved.fs,
            resolved.mount_id,
            resolved.fs_key,
            resolved.meta.ino,
            resolved.meta.kind,
            flags,
            resolved.abs_path,
            Arc::downgrade(&self.inner),
        )))
    }

    pub fn canonical(&self, cwd: &str, path: &str) -> Result<String, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        Ok(self.resolve_existing(cwd, path, true)?.abs_path)
    }

    pub fn read_only(&self, path: &str) -> Result<bool, FsError> {
        self.read_only_with_follow(path, true)
    }

    pub fn read_only_with_follow(&self, path: &str, follow: bool) -> Result<bool, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        Ok(self.resolve_existing("/", path, follow)?.fs.is_read_only())
    }

    pub fn io_sectors(&self) -> (u64, u64) {
        let mounts = self.inner.mounts.lock();
        let (mut read, mut written) = (0u64, 0u64);
        for (i, mount) in mounts.iter().enumerate() {
            if !mounts[..i].iter().any(|other| other.fs_key == mount.fs_key) {
                let (r, w) = mount.fs.io_sectors();
                read = read.saturating_add(r);
                written = written.saturating_add(w);
            }
        }
        (read, written)
    }

    pub fn stats(&self, cwd: &str, path: &str) -> Result<FsStats, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        self.resolve_existing(cwd, path, true)?.fs.stats()
    }

    pub fn set_times(
        &self,
        cwd: &str,
        path: &str,
        follow: bool,
        times: [FileTime; 2],
    ) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let node = self.resolve_existing(cwd, path, follow)?;
        node.fs.set_times(node.meta.ino, times)
    }

    pub fn set_mode(&self, cwd: &str, path: &str, follow: bool, mode: u16) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let node = self.resolve_existing(cwd, path, follow)?;
        if node.meta.kind == NodeKind::Symlink {
            return Err(FsError::Unsupported);
        }
        node.fs.set_mode(node.meta.ino, mode & 0o7777)
    }

    pub fn set_owner(
        &self,
        cwd: &str,
        path: &str,
        follow: bool,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let node = self.resolve_existing(cwd, path, follow)?;
        node.fs.set_owner(node.meta.ino, uid, gid)
    }

    pub fn init_owner(
        &self,
        cwd: &str,
        path: &str,
        follow: bool,
        uid: u32,
        gid: u32,
    ) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let node = self.resolve_existing(cwd, path, follow)?;
        node.fs.init_owner(node.meta.ino, uid, gid)
    }

    pub fn stat(&self, cwd: &str, path: &str, follow_last: bool) -> Result<Metadata, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        Ok(self.resolve_existing(cwd, path, follow_last)?.meta)
    }

    pub fn read_dir(&self, cwd: &str, path: &str) -> Result<Vec<DirEntry>, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let node = self.resolve_existing(cwd, path, true)?;
        if node.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        let mut entries = node.fs.read_dir(node.meta.ino)?;
        self.inner
            .augment_dir_with_mounts(node.mount_id, &node.abs_path, &mut entries);
        Ok(entries)
    }

    pub fn mkdir(&self, cwd: &str, path: &str, mode: u16) -> Result<Metadata, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let (parent, name) = self.vacant_entry(cwd, path, true)?;
        parent.fs.create_dir(parent.meta.ino, &name, mode)
    }

    pub fn symlink(&self, cwd: &str, target: &str, linkpath: &str) -> Result<Metadata, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        if target.is_empty() {
            return Err(FsError::NotFound);
        }
        let (parent, name) = self.vacant_entry(cwd, linkpath, false)?;
        parent.fs.create_symlink(parent.meta.ino, &name, target)
    }

    pub fn readlink(&self, cwd: &str, path: &str) -> Result<String, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let node = self.resolve_existing(cwd, path, false)?;
        if node.meta.kind != NodeKind::Symlink {
            return Err(FsError::InvalidInput);
        }
        node.fs.read_symlink(node.meta.ino)
    }

    pub fn hard_link(&self, cwd: &str, oldpath: &str, newpath: &str) -> Result<Metadata, FsError> {
        self.link_at(cwd, oldpath, newpath, false)
    }

    pub fn link_at(
        &self,
        cwd: &str,
        oldpath: &str,
        newpath: &str,
        follow_source: bool,
    ) -> Result<Metadata, FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let target = self.resolve_existing(cwd, oldpath, follow_source)?;
        let (new_parent, new_name) = self.vacant_entry(cwd, newpath, false)?;
        if target.mount_id != new_parent.mount_id {
            return Err(FsError::CrossDevice);
        }
        new_parent
            .fs
            .hard_link(target.meta.ino, new_parent.meta.ino, &new_name)
    }

    pub fn unlink(&self, cwd: &str, path: &str) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        if path.ends_with('/') {
            let trimmed = path.trim_end_matches('/');
            if trimmed.is_empty() {
                return Err(FsError::IsADirectory);
            }
            let target = self.resolve_existing(cwd, trimmed, true)?;
            return if target.meta.kind == NodeKind::Directory {
                Err(FsError::IsADirectory)
            } else {
                Err(FsError::NotADirectory)
            };
        }
        let (parent, name) = self.resolve_parent_and_name(cwd, path)?;
        let target_abs = child_abs_path(&parent.abs_path, &name);
        if self.is_active_mount_point(&target_abs)
            || parent
                .fs
                .lookup(parent.meta.ino, &name)?
                .is_some_and(|t| self.find_mount_on_host(parent.mount_id, t.ino).is_some())
        {
            return Err(FsError::Busy);
        }
        let (ino, requires_reap) = parent.fs.unlink(parent.meta.ino, &name)?;
        self.inner
            .handle_unlinked_inode(parent.fs_key, ino, requires_reap, &parent.fs)
    }

    pub fn rmdir(&self, cwd: &str, path: &str) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let (parent, name) = self.resolve_parent_and_name(cwd, path)?;
        let target_abs = child_abs_path(&parent.abs_path, &name);
        if self.has_mount_at_or_under(&target_abs) {
            return Err(FsError::Busy);
        }
        if let Some(target) = parent.fs.lookup(parent.meta.ino, &name)?
            && self.has_mount_on_node(parent.fs_key, target.ino)
        {
            return Err(FsError::Busy);
        }
        let (ino, requires_reap) = parent.fs.rmdir(parent.meta.ino, &name)?;
        self.inner
            .handle_unlinked_inode(parent.fs_key, ino, requires_reap, &parent.fs)
    }

    pub fn rename(&self, cwd: &str, oldpath: &str, newpath: &str) -> Result<(), FsError> {
        self.rename_with_flags(cwd, oldpath, newpath, false)
    }

    pub fn rename_with_flags(
        &self,
        cwd: &str,
        oldpath: &str,
        newpath: &str,
        noreplace: bool,
    ) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        let (old_parent, old_name) = self.resolve_parent_and_name(cwd, oldpath)?;
        let (new_parent, new_name) = self.resolve_parent_and_name(cwd, newpath)?;
        let old_abs = child_abs_path(&old_parent.abs_path, &old_name);
        let new_abs = child_abs_path(&new_parent.abs_path, &new_name);
        if self.has_mount_at_or_under(&old_abs) || self.has_mount_at_or_under(&new_abs) {
            return Err(FsError::Busy);
        }
        let old_meta = old_parent
            .fs
            .lookup(old_parent.meta.ino, &old_name)?
            .ok_or(FsError::NotFound)?;
        if self.has_mount_on_node(old_parent.fs_key, old_meta.ino) {
            return Err(FsError::Busy);
        }
        let new_meta = new_parent.fs.lookup(new_parent.meta.ino, &new_name)?;
        if let Some(ref meta) = new_meta
            && self.has_mount_on_node(new_parent.fs_key, meta.ino)
        {
            return Err(FsError::Busy);
        }
        if old_parent.mount_id != new_parent.mount_id {
            return Err(FsError::CrossDevice);
        }
        if oldpath.ends_with('/') && old_meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        if newpath.ends_with('/') {
            if old_meta.kind != NodeKind::Directory {
                return Err(FsError::NotADirectory);
            }
            if let Some(ref meta) = new_meta
                && meta.kind != NodeKind::Directory
            {
                return Err(FsError::NotADirectory);
            }
        }
        if noreplace && new_meta.is_some() {
            return Err(FsError::AlreadyExists);
        }
        let replaced = old_parent.fs.rename(
            old_parent.meta.ino,
            &old_name,
            new_parent.meta.ino,
            &new_name,
        )?;
        if let Some((ino, requires_reap)) = replaced {
            self.inner.handle_unlinked_inode(
                old_parent.fs_key,
                ino,
                requires_reap,
                &old_parent.fs,
            )?;
        }
        Ok(())
    }

    /// 重试所有延迟回收失败的孤儿 inode，并同步所有已挂载文件系统（按实例去重）。
    pub fn sync_all(&self) -> Result<(), FsError> {
        let _ns = self.inner.namespace_lock.lock();
        self.inner.reap_pending_locked(None)?;
        let mut seen: Vec<FsKey> = Vec::new();
        let filesystems: Vec<Arc<dyn Filesystem>> = {
            let mounts = self.inner.mounts.lock();
            mounts
                .iter()
                .filter_map(|m| {
                    if seen.contains(&m.fs_key) {
                        None
                    } else {
                        seen.push(m.fs_key);
                        Some(m.fs.clone())
                    }
                })
                .collect()
        };
        for fs in filesystems {
            fs.sync()?;
        }
        Ok(())
    }

    fn is_active_mount_point(&self, abs_path: &str) -> bool {
        let mounts = self.inner.mounts.lock();
        mounts.iter().any(|m| m.mount_point == abs_path)
    }

    fn has_mount_at_or_under(&self, abs_path: &str) -> bool {
        if abs_path == "/" {
            return true;
        }
        let mounts = self.inner.mounts.lock();
        mounts.iter().any(|m| {
            m.mount_point == abs_path
                || m.mount_point
                    .strip_prefix(abs_path)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    fn has_mount_on_node(&self, fs_key: FsKey, ino: u64) -> bool {
        let mounts = self.inner.mounts.lock();
        mounts
            .iter()
            .any(|m| m.ancestor_inodes.contains(&(fs_key, ino)))
    }

    fn collect_path_inodes(&self, abs_path: &str) -> Result<Vec<(FsKey, u64)>, FsError> {
        let parts: Vec<String> = abs_path
            .split('/')
            .filter(|c| !c.is_empty())
            .map(ToString::to_string)
            .collect();
        let mut out = Vec::new();
        for len in 0..=parts.len() {
            let node = self.resolve_real_parts(&parts[..len])?;
            out.push((node.fs_key, node.meta.ino));
        }
        Ok(out)
    }

    fn find_virtual_mount(
        &self,
        abs_path: &str,
    ) -> Option<(MountId, FsKey, Arc<dyn Filesystem>, String)> {
        let mounts = self.inner.mounts.lock();
        mounts
            .iter()
            .find(|m| m.host_dir.is_none() && m.mount_point == abs_path)
            .map(|m| (m.id, m.fs_key, m.fs.clone(), m.mount_point.clone()))
    }

    fn find_mount_on_host(
        &self,
        parent_mount_id: MountId,
        host_ino: u64,
    ) -> Option<(MountId, FsKey, Arc<dyn Filesystem>, String)> {
        let mounts = self.inner.mounts.lock();
        mounts
            .iter()
            .find(|m| m.host_dir == Some((parent_mount_id, host_ino)))
            .map(|m| (m.id, m.fs_key, m.fs.clone(), m.mount_point.clone()))
    }

    /// 根据已展开符号链接的真实路径组件列表定位挂载点与节点。
    fn resolve_real_parts(&self, real_parts: &[String]) -> Result<ResolvedNode, FsError> {
        let mut cur = {
            let mounts = self.inner.mounts.lock();
            let root = mounts
                .iter()
                .find(|m| m.id == 1)
                .expect("root mount missing");
            let root_ino = root.fs.root_inode();
            let root_meta = root.fs.stat(root_ino)?;
            ResolvedNode {
                mount_id: root.id,
                fs_key: root.fs_key,
                fs: root.fs.clone(),
                meta: root_meta,
                abs_path: "/".to_string(),
            }
        };
        for comp in real_parts {
            if cur.meta.kind != NodeKind::Directory {
                return Err(FsError::NotADirectory);
            }
            let candidate_abs = child_abs_path(&cur.abs_path, comp);
            if let Some((mid, fkey, mfs, mp)) = self.find_virtual_mount(&candidate_abs) {
                let root_ino = mfs.root_inode();
                let root_meta = mfs.stat(root_ino)?;
                cur = ResolvedNode {
                    mount_id: mid,
                    fs_key: fkey,
                    fs: mfs,
                    meta: root_meta,
                    abs_path: mp,
                };
                continue;
            }
            let next_meta = cur
                .fs
                .lookup(cur.meta.ino, comp)?
                .ok_or(FsError::NotFound)?;
            if let Some((mid, fkey, mfs, mp)) = self.find_mount_on_host(cur.mount_id, next_meta.ino)
            {
                let root_ino = mfs.root_inode();
                let root_meta = mfs.stat(root_ino)?;
                cur = ResolvedNode {
                    mount_id: mid,
                    fs_key: fkey,
                    fs: mfs,
                    meta: root_meta,
                    abs_path: mp,
                };
            } else {
                cur.meta = next_meta;
                cur.abs_path = candidate_abs;
            }
        }
        Ok(cur)
    }

    fn resolve_existing(
        &self,
        cwd: &str,
        path: &str,
        follow_last: bool,
    ) -> Result<ResolvedNode, FsError> {
        match self.walk_path(cwd, path, follow_last)? {
            WalkOutcome::Found(node) => Ok(node),
            WalkOutcome::MissingLeaf { .. } => Err(FsError::NotFound),
        }
    }

    /// 逐组件解析路径：先展开符号链接再处理 `..`，保留末尾 `/` 的目录约束，并支持跨挂载点回退与悬空链接末级创建定位。
    fn walk_path(&self, cwd: &str, path: &str, follow_last: bool) -> Result<WalkOutcome, FsError> {
        if path.is_empty() {
            return Err(FsError::NotFound);
        }
        let mut trailing_slash = path.len() > 1 && path.ends_with('/');
        let mut effective_follow_last = follow_last || trailing_slash;

        let mut queue: VecDeque<String> = VecDeque::new();
        if !path.starts_with('/') {
            for comp in cwd.split('/').filter(|c| !c.is_empty()) {
                queue.push_back(comp.to_string());
            }
        }
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            queue.push_back(comp.to_string());
        }

        let mut real_parts: Vec<String> = Vec::new();
        let mut cur = self.resolve_real_parts(&real_parts)?;
        let mut symlink_depth = 0usize;

        while let Some(comp) = queue.pop_front() {
            let is_last = queue.is_empty();
            if comp == "." {
                if cur.meta.kind != NodeKind::Directory {
                    return Err(FsError::NotADirectory);
                }
                continue;
            }
            if comp == ".." {
                if cur.meta.kind != NodeKind::Directory {
                    return Err(FsError::NotADirectory);
                }
                real_parts.pop();
                cur = self.resolve_real_parts(&real_parts)?;
                continue;
            }

            if cur.meta.kind != NodeKind::Directory {
                return Err(FsError::NotADirectory);
            }

            // 优先匹配虚拟挂载点（允许 `/dev`、`/proc` 等在根盘上不存在空目录时直接挂载）。
            real_parts.push(comp.clone());
            let candidate_abs = join_parts(&real_parts);
            if let Some((mount_id, mount_fs_key, mount_fs, mount_point)) =
                self.find_virtual_mount(&candidate_abs)
            {
                let root_ino = mount_fs.root_inode();
                let root_meta = mount_fs.stat(root_ino)?;
                cur = ResolvedNode {
                    mount_id,
                    fs_key: mount_fs_key,
                    fs: mount_fs,
                    meta: root_meta,
                    abs_path: mount_point,
                };
                continue;
            }
            real_parts.pop();

            match cur.fs.lookup(cur.meta.ino, &comp)? {
                None => {
                    if is_last {
                        return Ok(WalkOutcome::MissingLeaf {
                            parent: cur,
                            name: comp,
                            trailing_slash,
                        });
                    }
                    return Err(FsError::NotFound);
                }
                Some(next_meta) => {
                    if next_meta.kind == NodeKind::Symlink && (!is_last || effective_follow_last) {
                        symlink_depth += 1;
                        if symlink_depth > MAX_SYMLINK_DEPTH {
                            return Err(FsError::TooManySymlinks);
                        }
                        let target = cur.fs.read_symlink(next_meta.ino)?;
                        if target.is_empty() {
                            return Err(FsError::NotFound);
                        }
                        if is_last && target.ends_with('/') {
                            trailing_slash = true;
                            effective_follow_last = true;
                        }
                        if target.starts_with('/') {
                            real_parts.clear();
                            cur = self.resolve_real_parts(&real_parts)?;
                        }
                        let target_parts: Vec<String> = target
                            .split('/')
                            .filter(|c| !c.is_empty())
                            .map(ToString::to_string)
                            .collect();
                        for part in target_parts.into_iter().rev() {
                            queue.push_front(part);
                        }
                    } else if let Some((mount_id, mount_fs_key, mount_fs, mount_point)) =
                        self.find_mount_on_host(cur.mount_id, next_meta.ino)
                    {
                        let root_ino = mount_fs.root_inode();
                        let root_meta = mount_fs.stat(root_ino)?;
                        real_parts = split_parts(&mount_point);
                        cur = ResolvedNode {
                            mount_id,
                            fs_key: mount_fs_key,
                            fs: mount_fs,
                            meta: root_meta,
                            abs_path: mount_point,
                        };
                    } else {
                        real_parts.push(comp);
                        cur.meta = next_meta;
                        cur.abs_path = join_parts(&real_parts);
                    }
                }
            }
        }

        if trailing_slash && cur.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }

        Ok(WalkOutcome::Found(cur))
    }

    /// 创建目录项时，已存在的末级链接占用该名字。只有 mkdir 能在尾斜杠下创建新名字。
    fn vacant_entry(
        &self,
        cwd: &str,
        path: &str,
        directory: bool,
    ) -> Result<(ResolvedNode, String), FsError> {
        let trimmed = path.trim_end_matches('/');
        let lookup = if trimmed.is_empty() { path } else { trimmed };
        match self.walk_path(cwd, lookup, false)? {
            WalkOutcome::Found(_) => Err(FsError::AlreadyExists),
            WalkOutcome::MissingLeaf { .. } if !directory && path.ends_with('/') => {
                Err(FsError::NotFound)
            }
            WalkOutcome::MissingLeaf { parent, name, .. } => Ok((parent, name)),
        }
    }

    /// 逐组件解析父目录（展开父路径中的所有符号链接后再处理 `..`），返回 `(父目录节点, 末级名)`。
    fn resolve_parent_and_name(
        &self,
        cwd: &str,
        path: &str,
    ) -> Result<(ResolvedNode, String), FsError> {
        if path.is_empty() {
            return Err(FsError::NotFound);
        }
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(FsError::InvalidInput);
        }
        let (parent_spec, name) = match trimmed.rsplit_once('/') {
            Some(("", n)) => ("/", n),
            Some((p, n)) => (p, n),
            None => (".", trimmed),
        };
        if name.is_empty() || name == "." || name == ".." {
            return Err(FsError::InvalidInput);
        }
        let parent = self.resolve_existing(cwd, parent_spec, true)?;
        if parent.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        Ok((parent, name.to_string()))
    }
}

fn child_abs_path(parent_abs: &str, name: &str) -> String {
    if parent_abs == "/" {
        format!("/{name}")
    } else {
        format!("{parent_abs}/{name}")
    }
}

fn split_parts(abs_path: &str) -> Vec<String> {
    abs_path
        .split('/')
        .filter(|c| !c.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn join_parts(parts: &[String]) -> String {
    if parts.is_empty() {
        "/".to_string()
    } else {
        let mut out = String::new();
        for p in parts {
            out.push('/');
            out.push_str(p);
        }
        out
    }
}

#[cfg(test)]
mod tests;

#[test]
fn umount_mounts_except_keeps_system_mounts() {
    let clock = FsClock::new(|| (0, 0));
    let tmpfs = |dev| Arc::new(TmpFs::with_clock(dev, clock));
    let vfs = Vfs::new(tmpfs(1));
    let keep = ["/", "/dev", "/proc", "/tmp", "/dev/shm"];
    let user_mounts = ["/tmp/user", "/tmp/user/nested", "/extra"];
    for (i, path) in keep[1..].iter().chain(&user_mounts).enumerate() {
        vfs.mount(path, tmpfs(i as u64 + 2)).unwrap();
    }

    vfs.umount_mounts_except(&keep).unwrap();

    for (dev, path) in keep.iter().enumerate() {
        assert_eq!(vfs.stat("/", path, true).unwrap().dev, dev as u64 + 1);
    }
    for path in user_mounts {
        assert!(matches!(vfs.stat("/", path, true), Err(FsError::NotFound)));
    }
}
