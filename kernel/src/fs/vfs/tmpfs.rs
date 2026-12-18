//! 架构无关、无 unsafe 的稀疏内存临时文件系统（用于 `/tmp` 与 `/dev/shm`）。

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use crate::fs::error::FsError;
use crate::fs::ext4::FsClock;
use crate::fs::vfs::{DirEntry, FileTime, Filesystem, FsCreds, FsStats, Metadata, NodeKind};

pub const PAGE_BYTES: usize = 4096;
const ROOT_INO: u64 = 1;
const TMPFS_MAGIC: u64 = 0x0102_1994;
/// 默认堆页后端每个 TmpFs 实例受控的页数上限（8 MiB），避免宿主测试或未注入页帧后端时耗尽内核堆。
const DEFAULT_HEAP_MAX_PAGES: usize = 2048;
/// 每个 TmpFs 实例受控的 inode 数量上限，与 `stats()` 一致。
const MAX_INODES: usize = 4096;

/// 架构无关、`0 unsafe` 的 `TmpFs` 页存储后端接口。
///
/// 每次调用均在 `TmpFs` 内部互斥锁保护下执行；页句柄仅由本 `TmpPageStore` 实例解释。
pub trait TmpPageStore: Send + Sync {
    /// 批量分配 `count` 页前的堆/预算预检（默认无额外限制）。
    fn check_batch_budget(&self, _count: usize) -> Result<(), FsError> {
        Ok(())
    }
    /// 分配一个 4 KiB 已清零页，返回不透明页句柄。
    fn alloc_zero_page(&self) -> Result<u64, FsError>;
    /// 释放一个已分配的页句柄。
    fn free_page(&self, handle: u64);
    /// 读取页内 `[offset..offset + dst.len()]`。
    fn read_page(&self, handle: u64, offset: usize, dst: &mut [u8]);
    /// 写入页内 `[offset..offset + src.len()]`。
    fn write_page(&self, handle: u64, offset: usize, src: &[u8]);
    /// 将页内 `[offset..offset + len]` 填充为 0。
    fn zero_range(&self, handle: u64, offset: usize, len: usize);
    /// 本后端允许的最大页数（`None` 表示无实例上限，对应 `size=0`）。
    fn max_pages(&self) -> Option<usize>;
    /// 动态调整本后端的最大页数（用于 `MS_REMOUNT` 的 `size=`/`nr_blocks=`）。
    fn set_max_pages(&self, _max_pages: Option<usize>) -> Result<(), FsError> {
        Err(FsError::Unsupported)
    }
    /// 估算当前可用页数（默认按 `max_pages - used_pages`）。
    fn free_pages(&self, used_pages: usize) -> usize {
        self.max_pages()
            .map_or(0, |limit| limit.saturating_sub(used_pages))
    }
}

/// 默认基于内核堆 `Box<[u8; 4096]>` 的 `TmpPageStore` 实现（用于宿主单测与小容量 initramfs）。
pub struct HeapPageStore {
    max_pages: Mutex<Option<usize>>,
    next_id: AtomicU64,
    pages: Mutex<BTreeMap<u64, Box<[u8; PAGE_BYTES]>>>,
}

impl HeapPageStore {
    pub fn new(max_pages: usize) -> Self {
        Self {
            max_pages: Mutex::new(Some(max_pages)),
            next_id: AtomicU64::new(1),
            pages: Mutex::new(BTreeMap::new()),
        }
    }
}

impl Default for HeapPageStore {
    fn default() -> Self {
        Self::new(DEFAULT_HEAP_MAX_PAGES)
    }
}

impl TmpPageStore for HeapPageStore {
    fn alloc_zero_page(&self) -> Result<u64, FsError> {
        let mut raw = Vec::new();
        raw.try_reserve_exact(PAGE_BYTES)
            .map_err(|_| FsError::NoSpace)?;
        raw.resize(PAGE_BYTES, 0);
        let boxed: Box<[u8; PAGE_BYTES]> = raw
            .into_boxed_slice()
            .try_into()
            .map_err(|_| FsError::NoSpace)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pages.lock().insert(id, boxed);
        Ok(id)
    }

    fn free_page(&self, handle: u64) {
        self.pages.lock().remove(&handle);
    }

    fn read_page(&self, handle: u64, offset: usize, dst: &mut [u8]) {
        if let Some(page) = self.pages.lock().get(&handle) {
            dst.copy_from_slice(&page[offset..offset + dst.len()]);
        } else {
            dst.fill(0);
        }
    }

    fn write_page(&self, handle: u64, offset: usize, src: &[u8]) {
        if let Some(page) = self.pages.lock().get_mut(&handle) {
            page[offset..offset + src.len()].copy_from_slice(src);
        }
    }

    fn zero_range(&self, handle: u64, offset: usize, len: usize) {
        if let Some(page) = self.pages.lock().get_mut(&handle) {
            page[offset..offset + len].fill(0);
        }
    }

    fn max_pages(&self) -> Option<usize> {
        *self.max_pages.lock()
    }

    fn set_max_pages(&self, max_pages: Option<usize>) -> Result<(), FsError> {
        *self.max_pages.lock() = max_pages;
        Ok(())
    }
}

enum TmpData {
    File {
        size: u64,
        pages: BTreeMap<u64, u64>,
    },
    Dir {
        parent: u64,
        entries: BTreeMap<String, u64>,
    },
    Symlink(String),
    Special(NodeKind),
}

// 全部 tmpfs 实例共享上限，避免反复挂载绕开内核堆预算。最后一个 inode 引用释放时退还。
static XATTR_BYTES: AtomicU64 = AtomicU64::new(0);
const XATTR_BUDGET: u64 = 4 * 1024 * 1024;
struct Attribute {
    name: Vec<u8>,
    value: Vec<u8>,
}
impl Attribute {
    fn charge(&self) -> u64 {
        (self.name.capacity() + self.value.capacity() + 64) as u64
    }
}
impl Drop for Attribute {
    fn drop(&mut self) {
        XATTR_BYTES.fetch_sub(self.charge(), Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Attributes(Vec<Attribute>);
impl Attributes {
    fn apply(&mut self, op: super::Xattr, admin: bool) -> Result<Vec<u8>, FsError> {
        use super::Xattr;
        let mut out = Vec::new();
        match op {
            Xattr::List => {
                for attr in &self.0 {
                    if !admin && attr.name.starts_with(b"trusted.") {
                        continue;
                    }
                    out.try_reserve(attr.name.len() + 1)
                        .map_err(|_| FsError::NoMemory)?;
                    out.extend_from_slice(&attr.name);
                    out.push(0);
                }
            }
            Xattr::Get(key) => {
                let a = self
                    .0
                    .iter()
                    .find(|a| a.name == key)
                    .ok_or(FsError::NoData)?;
                out.try_reserve_exact(a.value.len())
                    .map_err(|_| FsError::NoMemory)?;
                out.extend_from_slice(&a.value);
            }
            Xattr::Remove(key) => {
                let idx = self
                    .0
                    .iter()
                    .position(|a| a.name == key)
                    .ok_or(FsError::NoData)?;
                self.0.swap_remove(idx);
                if self.0.is_empty() {
                    self.0 = Vec::new();
                } else if self.0.len() < self.0.capacity() / 4 {
                    self.0.shrink_to_fit();
                }
            }
            Xattr::Set(name, value, flags) => {
                let idx = self.0.iter().position(|a| a.name == name);
                if idx.is_some() && flags & 1 != 0 {
                    return Err(FsError::AlreadyExists);
                }
                if idx.is_none() {
                    if flags & 2 != 0 {
                        return Err(FsError::NoData);
                    }
                    let len: usize = self.0.iter().map(|a| a.name.len() + 1).sum();
                    if len + name.len() + 1 > 65536 {
                        return Err(FsError::NoSpace);
                    }
                    self.0.try_reserve(1).map_err(|_| FsError::NoMemory)?;
                }
                let charge = (name.capacity() + value.capacity() + 64) as u64;
                let old = idx.map_or(0, |i| self.0[i].charge());
                XATTR_BYTES
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                        (used + charge - old <= XATTR_BUDGET).then_some(used + charge)
                    })
                    .map_err(|_| FsError::NoSpace)?;
                let attr = Attribute { name, value };
                if let Some(i) = idx {
                    self.0[i] = attr;
                } else {
                    self.0.push(attr);
                }
            }
        }
        Ok(out)
    }
}

struct TmpNode {
    inode_flags: u32,
    attrs: Attributes,
    ino: u64,
    mode: u16,
    uid: u32,
    gid: u32,
    nlink: u16,
    atime: i64,
    mtime: i64,
    ctime: i64,
    data: TmpData,
}

impl TmpNode {
    // 追加目录允许新增条目，删除、重命名与修改元数据仍受限。
    fn permit_change(&self, append: bool) -> Result<(), FsError> {
        if self.inode_flags & super::FS_IMMUTABLE_FL != 0
            || (!append && self.inode_flags & super::FS_APPEND_FL != 0)
        {
            Err(FsError::NotPermitted)
        } else {
            Ok(())
        }
    }

    fn kind(&self) -> NodeKind {
        match self.data {
            TmpData::File { .. } => NodeKind::RegularFile,
            TmpData::Dir { .. } => NodeKind::Directory,
            TmpData::Symlink(_) => NodeKind::Symlink,
            TmpData::Special(kind) => kind,
        }
    }

    fn size(&self) -> u64 {
        match &self.data {
            TmpData::File { size, .. } => *size,
            TmpData::Dir { .. } | TmpData::Special(_) => 0,
            TmpData::Symlink(target) => target.len() as u64,
        }
    }

    fn blocks(&self) -> u64 {
        match &self.data {
            TmpData::File { pages, .. } => (pages.len() as u64) * ((PAGE_BYTES / 512) as u64),
            _ => 0,
        }
    }

    fn metadata(&self, dev: u64) -> Metadata {
        Metadata {
            dev,
            ino: self.ino,
            kind: self.kind(),
            mode: self.mode,
            rdev: 0,
            uid: self.uid,
            gid: self.gid,
            nlink: self.nlink,
            size: self.size(),
            blocks: self.blocks(),
            atime: self.atime,
            mtime: self.mtime,
            ctime: self.ctime,
        }
    }
}

struct TmpInner {
    dev: u64,
    clock: FsClock,
    store: Arc<dyn TmpPageStore>,
    next_ino: u64,
    used_pages: usize,
    nodes: BTreeMap<u64, TmpNode>,
}

impl Drop for TmpInner {
    fn drop(&mut self) {
        for node in self.nodes.values_mut() {
            if let TmpData::File { pages, .. } = &mut node.data {
                for (_, handle) in core::mem::take(pages) {
                    self.store.free_page(handle);
                }
            }
        }
        self.used_pages = 0;
    }
}

impl TmpInner {
    fn now_sec(&self) -> i64 {
        self.clock.now_sec_ns().0
    }

    fn node(&self, ino: u64) -> Result<&TmpNode, FsError> {
        self.nodes.get(&ino).ok_or(FsError::NotFound)
    }

    fn node_mut(&mut self, ino: u64) -> Result<&mut TmpNode, FsError> {
        self.nodes.get_mut(&ino).ok_or(FsError::NotFound)
    }

    fn write_at_locked(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if data.is_empty() {
            let n = self.node(ino)?;
            if n.kind() == NodeKind::Directory {
                return Err(FsError::IsADirectory);
            }
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(FsError::FileTooLarge)?;
        if end > i64::MAX as u64 {
            return Err(FsError::FileTooLarge);
        }
        let now = self.now_sec();
        // 第一阶段：只读扫描缺失的非零页并校验配额，全部预分配成功后再提交，避免部分写入污染。
        let mut missing = Vec::new();
        {
            let node = self.node(ino)?;
            let TmpData::File { pages, .. } = &node.data else {
                return Err(match node.kind() {
                    NodeKind::Directory => FsError::IsADirectory,
                    _ => FsError::InvalidInput,
                });
            };
            let mut scan = 0usize;
            while scan < data.len() {
                let pos = offset + scan as u64;
                let page_idx = pos / PAGE_BYTES as u64;
                let page_off = (pos % PAGE_BYTES as u64) as usize;
                let take = (PAGE_BYTES - page_off).min(data.len() - scan);
                let chunk = &data[scan..scan + take];
                if !pages.contains_key(&page_idx) && chunk.iter().any(|&b| b != 0) {
                    missing.try_reserve(1).map_err(|_| FsError::NoSpace)?;
                    missing.push(page_idx);
                }
                scan += take;
            }
        }
        if let Some(max_pages) = self.store.max_pages()
            && self
                .used_pages
                .checked_add(missing.len())
                .is_none_or(|n| n > max_pages)
        {
            return Err(FsError::NoSpace);
        }
        self.store.check_batch_budget(missing.len())?;
        let mut staged: Vec<(u64, u64)> = Vec::new();
        staged
            .try_reserve_exact(missing.len())
            .map_err(|_| FsError::NoSpace)?;
        for page_idx in missing {
            match self.store.alloc_zero_page() {
                Ok(handle) => staged.push((page_idx, handle)),
                Err(err) => {
                    for (_, h) in staged {
                        self.store.free_page(h);
                    }
                    return Err(err);
                }
            }
        }
        // 第二阶段：提交新页与数据，此阶段不再可能因空间不足失败。
        let added = staged.len();
        let store = self.store.clone();
        let node = self.node_mut(ino)?;
        let TmpData::File { size, pages } = &mut node.data else {
            for (_, h) in staged {
                store.free_page(h);
            }
            return Err(FsError::InvalidInput);
        };
        for (page_idx, handle) in staged {
            pages.insert(page_idx, handle);
        }
        let mut done = 0usize;
        while done < data.len() {
            let pos = offset + done as u64;
            let page_idx = pos / PAGE_BYTES as u64;
            let page_off = (pos % PAGE_BYTES as u64) as usize;
            let take = (PAGE_BYTES - page_off).min(data.len() - done);
            if let Some(&handle) = pages.get(&page_idx) {
                store.write_page(handle, page_off, &data[done..done + take]);
            }
            done += take;
        }
        if end > *size {
            *size = end;
        }
        node.mtime = now;
        node.ctime = now;
        self.used_pages += added;
        Ok(done)
    }
}

/// 稀疏内存临时文件系统。
pub struct TmpFs {
    read_only: bool,
    inner: Mutex<TmpInner>,
}

impl TmpFs {
    pub fn with_clock(dev: u64, clock: FsClock) -> Self {
        Self::with_clock_ro_store(dev, clock, false, Arc::new(HeapPageStore::default()))
    }

    pub fn with_clock_ro(dev: u64, clock: FsClock, read_only: bool) -> Self {
        Self::with_clock_ro_store(dev, clock, read_only, Arc::new(HeapPageStore::default()))
    }

    pub fn with_clock_store(dev: u64, clock: FsClock, store: Arc<dyn TmpPageStore>) -> Self {
        Self::with_clock_ro_store(dev, clock, false, store)
    }

    pub fn with_clock_ro_store(
        dev: u64,
        clock: FsClock,
        read_only: bool,
        store: Arc<dyn TmpPageStore>,
    ) -> Self {
        let now = clock.now_sec_ns().0;
        let mut nodes = BTreeMap::new();
        nodes.insert(
            ROOT_INO,
            TmpNode {
                ino: ROOT_INO,
                mode: 0o041777,
                uid: 0,
                gid: 0,
                nlink: 2,
                atime: now,
                mtime: now,
                ctime: now,
                inode_flags: 0,
                attrs: Attributes::default(),
                data: TmpData::Dir {
                    parent: ROOT_INO,
                    entries: BTreeMap::new(),
                },
            },
        );
        Self {
            read_only,
            inner: Mutex::new(TmpInner {
                dev,
                clock,
                store,
                next_ino: ROOT_INO + 1,
                used_pages: 0,
                nodes,
            }),
        }
    }
}

fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(FsError::InvalidInput);
    }
    if name.len() > 255 {
        return Err(FsError::NameTooLong);
    }
    Ok(())
}

impl Filesystem for TmpFs {
    fn name(&self) -> &'static str {
        "tmpfs"
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn stats(&self) -> Result<FsStats, FsError> {
        let inner = self.inner.lock();
        let (total_blocks, free) = match inner.store.max_pages() {
            None => (0u64, 0u64),
            Some(max_pages) => (
                max_pages as u64,
                inner.store.free_pages(inner.used_pages) as u64,
            ),
        };
        Ok(FsStats {
            magic: TMPFS_MAGIC,
            block_size: PAGE_BYTES as u64,
            blocks: total_blocks,
            free,
            available: free,
            inodes: MAX_INODES as u64,
            free_inodes: (MAX_INODES as u64).saturating_sub(inner.nodes.len() as u64),
            id: inner.dev,
            read_only: self.read_only,
            nosuid: false,
        })
    }

    fn reconfigure_max_pages(&self, max_pages: Option<usize>) -> Result<(), FsError> {
        let inner = self.inner.lock();
        if let Some(limit) = max_pages
            && limit < inner.used_pages
        {
            return Err(FsError::InvalidInput);
        }
        inner.store.set_max_pages(max_pages)
    }

    fn inode_flags(&self, ino: u64) -> Result<Option<u32>, FsError> {
        let inner = self.inner.lock();
        let node = inner.node(ino)?;
        Ok(
            matches!(node.kind(), NodeKind::RegularFile | NodeKind::Directory)
                .then_some(node.inode_flags),
        )
    }
    fn set_inode_flags(&self, ino: u64, flags: u32) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        if flags & !(super::FS_IMMUTABLE_FL | super::FS_APPEND_FL) != 0 {
            return Err(FsError::NotSupported);
        }
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        if !matches!(node.kind(), NodeKind::RegularFile | NodeKind::Directory) {
            return Err(FsError::NotSupported);
        }
        node.inode_flags = flags;
        node.ctime = now;
        Ok(())
    }

    fn set_times(&self, ino: u64, times: [FileTime; 2]) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        inner.node(ino)?.permit_change(false)?;
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        match times[0] {
            FileTime::Omit => {}
            FileTime::Now => node.atime = now,
            FileTime::Set(s) => node.atime = s,
        }
        match times[1] {
            FileTime::Omit => {}
            FileTime::Now => node.mtime = now,
            FileTime::Set(s) => node.mtime = s,
        }
        node.ctime = now;
        Ok(())
    }

    fn xattr(&self, ino: u64, op: super::Xattr, admin: bool) -> Result<Vec<u8>, FsError> {
        let write = op.writes();
        if write && self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        if write {
            inner.node(ino)?.permit_change(false)?;
        }
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        let result = node.attrs.apply(op, admin)?;
        if write {
            node.ctime = now;
        }
        Ok(result)
    }

    fn set_mode(&self, ino: u64, mode: u16) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        inner.node(ino)?.permit_change(false)?;
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        node.mode = (node.mode & !0o7777) | (mode & 0o7777);
        node.ctime = now;
        Ok(())
    }

    fn set_owner_as(
        &self,
        ino: u64,
        uid: Option<u32>,
        gid: Option<u32>,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        inner.node(ino)?.permit_change(false)?;
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        let mode = if node.kind() == NodeKind::RegularFile {
            creds.mode_without_setid(node.mode, node.gid)
        } else {
            node.mode
        };
        if uid.is_none() && gid.is_none() && mode == node.mode {
            return Ok(());
        }
        if let Some(u) = uid {
            node.uid = u;
        }
        if let Some(g) = gid {
            node.gid = g;
        }
        node.mode = mode;
        node.ctime = now;
        Ok(())
    }

    fn init_owner(&self, ino: u64, uid: u32, gid: u32) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        let node = inner.node_mut(ino)?;
        node.uid = uid;
        node.gid = gid;
        Ok(())
    }

    fn root_inode(&self) -> u64 {
        ROOT_INO
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        let inner = self.inner.lock();
        Ok(inner.node(ino)?.metadata(inner.dev))
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        let inner = self.inner.lock();
        let dir = inner.node(parent)?;
        let TmpData::Dir {
            parent: up,
            entries,
        } = &dir.data
        else {
            return Err(FsError::NotADirectory);
        };
        let target_ino = match name {
            "." => Some(parent),
            ".." => Some(*up),
            _ => entries.get(name).copied(),
        };
        match target_ino {
            Some(ino) => Ok(Some(inner.node(ino)?.metadata(inner.dev))),
            None => Ok(None),
        }
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        let inner = self.inner.lock();
        let dir = inner.node(dir_ino)?;
        let TmpData::Dir { parent, entries } = &dir.data else {
            return Err(FsError::NotADirectory);
        };
        let mut out = Vec::with_capacity(entries.len() + 2);
        out.push(DirEntry {
            ino: dir_ino,
            kind: NodeKind::Directory,
            name: ".".to_string(),
        });
        out.push(DirEntry {
            ino: *parent,
            kind: NodeKind::Directory,
            name: "..".to_string(),
        });
        for (name, &ino) in entries {
            if let Some(node) = inner.nodes.get(&ino) {
                out.push(DirEntry {
                    ino,
                    kind: node.kind(),
                    name: name.clone(),
                });
            }
        }
        Ok(out)
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let inner = self.inner.lock();
        let node = inner.node(ino)?;
        let TmpData::File { size, pages } = &node.data else {
            return Err(match node.kind() {
                NodeKind::Directory => FsError::IsADirectory,
                _ => FsError::InvalidInput,
            });
        };
        if buf.is_empty() || offset >= *size {
            return Ok(0);
        }
        let to_read = (*size - offset).min(buf.len() as u64) as usize;
        let mut done = 0usize;
        while done < to_read {
            let pos = offset + done as u64;
            let page_idx = pos / PAGE_BYTES as u64;
            let page_off = (pos % PAGE_BYTES as u64) as usize;
            let take = (PAGE_BYTES - page_off).min(to_read - done);
            if let Some(&handle) = pages.get(&page_idx) {
                inner
                    .store
                    .read_page(handle, page_off, &mut buf[done..done + take]);
            } else {
                buf[done..done + take].fill(0);
            }
            done += take;
        }
        Ok(to_read)
    }

    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        inner.node(ino)?.permit_change(false)?;
        inner.write_at_locked(ino, offset, data)
    }

    fn append_at(&self, ino: u64, data: &[u8]) -> Result<(u64, usize), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        inner.node(ino)?.permit_change(true)?;
        let end = inner.node(ino)?.size();
        let n = inner.write_at_locked(ino, end, data)?;
        Ok((end.saturating_add(n as u64), n))
    }

    fn truncate(&self, ino: u64, new_size: u64) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        if new_size > i64::MAX as u64 {
            return Err(FsError::FileTooLarge);
        }
        let mut inner = self.inner.lock();
        inner.node(ino)?.permit_change(false)?;
        let now = inner.now_sec();
        let store = inner.store.clone();
        let node = inner.node_mut(ino)?;
        let TmpData::File { size, pages } = &mut node.data else {
            return Err(match node.kind() {
                NodeKind::Directory => FsError::IsADirectory,
                _ => FsError::InvalidInput,
            });
        };
        let mut freed = 0usize;
        if new_size < *size {
            let keep_pages = new_size.div_ceil(PAGE_BYTES as u64);
            let before = pages.len();
            pages.retain(|&idx, &mut handle| {
                if idx < keep_pages {
                    true
                } else {
                    store.free_page(handle);
                    false
                }
            });
            freed = before - pages.len();
            let rem = (new_size % PAGE_BYTES as u64) as usize;
            if rem != 0
                && let Some(&tail) = pages.get(&(new_size / PAGE_BYTES as u64))
            {
                store.zero_range(tail, rem, PAGE_BYTES - rem);
            }
        }
        *size = new_size;
        node.mtime = now;
        node.ctime = now;
        inner.used_pages = inner.used_pages.saturating_sub(freed);
        Ok(())
    }

    fn fallocate(&self, ino: u64, mode: u32, offset: u64, len: u64) -> Result<(), FsError> {
        const FALLOC_FL_KEEP_SIZE: u32 = 1;
        const FALLOC_FL_PUNCH_HOLE: u32 = 2;
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let end = offset.checked_add(len).ok_or(FsError::FileTooLarge)?;
        if end > i64::MAX as u64 {
            return Err(FsError::FileTooLarge);
        }
        let mut inner = self.inner.lock();
        inner.node(ino)?.permit_change(false)?;
        let now = inner.now_sec();
        match mode {
            0 => {
                // 两阶段预分配缺失页并校验配额，确保 st_blocks 真实增长且失败无部分污染。
                let first_page = offset / PAGE_BYTES as u64;
                let last_page = end.div_ceil(PAGE_BYTES as u64);
                let mut missing = Vec::new();
                {
                    let node = inner.node(ino)?;
                    let TmpData::File { pages, .. } = &node.data else {
                        return Err(match node.kind() {
                            NodeKind::Directory => FsError::IsADirectory,
                            _ => FsError::InvalidInput,
                        });
                    };
                    for page_idx in first_page..last_page {
                        if !pages.contains_key(&page_idx) {
                            missing.try_reserve(1).map_err(|_| FsError::NoSpace)?;
                            missing.push(page_idx);
                        }
                    }
                }
                if let Some(max_pages) = inner.store.max_pages()
                    && inner
                        .used_pages
                        .checked_add(missing.len())
                        .is_none_or(|n| n > max_pages)
                {
                    return Err(FsError::NoSpace);
                }
                inner.store.check_batch_budget(missing.len())?;
                let mut staged: Vec<(u64, u64)> = Vec::new();
                staged
                    .try_reserve_exact(missing.len())
                    .map_err(|_| FsError::NoSpace)?;
                for page_idx in missing {
                    match inner.store.alloc_zero_page() {
                        Ok(handle) => staged.push((page_idx, handle)),
                        Err(err) => {
                            for (_, h) in staged {
                                inner.store.free_page(h);
                            }
                            return Err(err);
                        }
                    }
                }
                let added = staged.len();
                let node = inner.node_mut(ino)?;
                if let TmpData::File { size, pages } = &mut node.data {
                    for (page_idx, handle) in staged {
                        pages.insert(page_idx, handle);
                    }
                    if end > *size {
                        *size = end;
                    }
                }
                node.mtime = now;
                node.ctime = now;
                inner.used_pages += added;
                Ok(())
            }
            m if m == (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE) => {
                let mut freed = 0usize;
                let store = inner.store.clone();
                let node = inner.node_mut(ino)?;
                let TmpData::File { size, pages } = &mut node.data else {
                    return Err(match node.kind() {
                        NodeKind::Directory => FsError::IsADirectory,
                        _ => FsError::InvalidInput,
                    });
                };
                let hole_end = end.min(*size);
                if offset < hole_end {
                    let first_page = offset / PAGE_BYTES as u64;
                    let last_page = (hole_end - 1) / PAGE_BYTES as u64;
                    let start_in = (offset % PAGE_BYTES as u64) as usize;
                    let end_in = ((hole_end - 1) % PAGE_BYTES as u64) as usize + 1;
                    if first_page == last_page {
                        if start_in == 0 && end_in == PAGE_BYTES {
                            if let Some(h) = pages.remove(&first_page) {
                                store.free_page(h);
                                freed += 1;
                            }
                        } else if let Some(&h) = pages.get(&first_page) {
                            store.zero_range(h, start_in, end_in - start_in);
                        }
                    } else {
                        if start_in == 0 {
                            if let Some(h) = pages.remove(&first_page) {
                                store.free_page(h);
                                freed += 1;
                            }
                        } else if let Some(&h) = pages.get(&first_page) {
                            store.zero_range(h, start_in, PAGE_BYTES - start_in);
                        }
                        if end_in == PAGE_BYTES {
                            if let Some(h) = pages.remove(&last_page) {
                                store.free_page(h);
                                freed += 1;
                            }
                        } else if let Some(&h) = pages.get(&last_page) {
                            store.zero_range(h, 0, end_in);
                        }
                        let before = pages.len();
                        pages.retain(|&idx, &mut h| {
                            if idx <= first_page || idx >= last_page {
                                true
                            } else {
                                store.free_page(h);
                                false
                            }
                        });
                        freed += before - pages.len();
                    }
                    node.mtime = now;
                    node.ctime = now;
                }
                inner.used_pages = inner.used_pages.saturating_sub(freed);
                Ok(())
            }
            _ => Err(FsError::Unsupported),
        }
    }

    fn create_file(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        inner.node(parent)?.permit_change(true)?;
        if inner.nodes.len() >= MAX_INODES {
            return Err(FsError::NoSpace);
        }
        let now = inner.now_sec();
        let ino = inner.next_ino;
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        inner.next_ino += 1;
        let node = TmpNode {
            ino,
            mode: 0o100000 | (mode & 0o7777),
            uid: 0,
            gid: 0,
            nlink: 1,
            atime: now,
            mtime: now,
            ctime: now,
            inode_flags: 0,
            attrs: Attributes::default(),
            data: TmpData::File {
                size: 0,
                pages: BTreeMap::new(),
            },
        };
        let meta = node.metadata(inner.dev);
        inner.nodes.insert(ino, node);
        if let TmpData::Dir { entries, .. } = &mut inner.node_mut(parent)?.data {
            entries.insert(name.to_string(), ino);
        }
        let dir = inner.node_mut(parent)?;
        dir.mtime = now;
        dir.ctime = now;
        Ok(meta)
    }

    fn create_special(
        &self,
        parent: u64,
        name: &str,
        kind: NodeKind,
        mode: u16,
    ) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let type_bits = match kind {
            NodeKind::Fifo => 0o010000,
            NodeKind::CharDevice => 0o020000,
            NodeKind::BlockDevice => 0o060000,
            NodeKind::Socket => 0o140000,
            _ => return Err(FsError::InvalidInput),
        };
        validate_name(name)?;
        let mut inner = self.inner.lock();
        inner.node(parent)?.permit_change(true)?;
        if inner.nodes.len() >= MAX_INODES {
            return Err(FsError::NoSpace);
        }
        let now = inner.now_sec();
        let ino = inner.next_ino;
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        inner.next_ino += 1;
        let node = TmpNode {
            ino,
            mode: type_bits | (mode & 0o7777),
            uid: 0,
            gid: 0,
            nlink: 1,
            atime: now,
            mtime: now,
            ctime: now,
            inode_flags: 0,
            attrs: Attributes::default(),
            data: TmpData::Special(kind),
        };
        let meta = node.metadata(inner.dev);
        inner.nodes.insert(ino, node);
        if let TmpData::Dir { entries, .. } = &mut inner.node_mut(parent)?.data {
            entries.insert(name.to_string(), ino);
        }
        let dir = inner.node_mut(parent)?;
        dir.mtime = now;
        dir.ctime = now;
        Ok(meta)
    }

    fn create_dir(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        inner.node(parent)?.permit_change(true)?;
        if inner.nodes.len() >= MAX_INODES {
            return Err(FsError::NoSpace);
        }
        let now = inner.now_sec();
        let ino = inner.next_ino;
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        inner.next_ino += 1;
        let node = TmpNode {
            ino,
            mode: 0o040000 | (mode & 0o7777),
            uid: 0,
            gid: 0,
            nlink: 2,
            atime: now,
            mtime: now,
            ctime: now,
            inode_flags: 0,
            attrs: Attributes::default(),
            data: TmpData::Dir {
                parent,
                entries: BTreeMap::new(),
            },
        };
        let meta = node.metadata(inner.dev);
        inner.nodes.insert(ino, node);
        let dir = inner.node_mut(parent)?;
        if let TmpData::Dir { entries, .. } = &mut dir.data {
            entries.insert(name.to_string(), ino);
        }
        dir.nlink = dir.nlink.saturating_add(1);
        dir.mtime = now;
        dir.ctime = now;
        Ok(meta)
    }

    fn create_symlink(&self, parent: u64, name: &str, target: &str) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        inner.node(parent)?.permit_change(true)?;
        if inner.nodes.len() >= MAX_INODES {
            return Err(FsError::NoSpace);
        }
        let now = inner.now_sec();
        let ino = inner.next_ino;
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        inner.next_ino += 1;
        let node = TmpNode {
            ino,
            mode: 0o120777,
            uid: 0,
            gid: 0,
            nlink: 1,
            atime: now,
            mtime: now,
            ctime: now,
            inode_flags: 0,
            attrs: Attributes::default(),
            data: TmpData::Symlink(target.to_string()),
        };
        let meta = node.metadata(inner.dev);
        inner.nodes.insert(ino, node);
        let dir = inner.node_mut(parent)?;
        if let TmpData::Dir { entries, .. } = &mut dir.data {
            entries.insert(name.to_string(), ino);
        }
        dir.mtime = now;
        dir.ctime = now;
        Ok(meta)
    }

    fn read_symlink(&self, ino: u64) -> Result<String, FsError> {
        let inner = self.inner.lock();
        match &inner.node(ino)?.data {
            TmpData::Symlink(target) => Ok(target.clone()),
            _ => Err(FsError::InvalidInput),
        }
    }

    fn hard_link(&self, target: u64, parent: u64, name: &str) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        inner.node(parent)?.permit_change(true)?;
        inner.node(target)?.permit_change(false)?;
        let now = inner.now_sec();
        if inner.node(target)?.kind() == NodeKind::Directory {
            return Err(FsError::PermissionDenied);
        }
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        {
            let dir = inner.node_mut(parent)?;
            if let TmpData::Dir { entries, .. } = &mut dir.data {
                entries.insert(name.to_string(), target);
            }
            dir.mtime = now;
            dir.ctime = now;
        }
        let dev = inner.dev;
        let node = inner.node_mut(target)?;
        node.nlink = node.nlink.saturating_add(1);
        node.ctime = now;
        Ok(node.metadata(dev))
    }

    fn unlink(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        inner.node(parent)?.permit_change(false)?;
        let now = inner.now_sec();
        let ino = {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            *entries.get(name).ok_or(FsError::NotFound)?
        };
        inner.node(ino)?.permit_change(false)?;
        if inner.node(ino)?.kind() == NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        let dir = inner.node_mut(parent)?;
        if let TmpData::Dir { entries, .. } = &mut dir.data {
            entries.remove(name);
        }
        dir.mtime = now;
        dir.ctime = now;
        let node = inner.node_mut(ino)?;
        node.nlink = node.nlink.saturating_sub(1);
        node.ctime = now;
        Ok((ino, node.nlink == 0))
    }

    fn rmdir(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        inner.node(parent)?.permit_change(false)?;
        let now = inner.now_sec();
        let ino = {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            *entries.get(name).ok_or(FsError::NotFound)?
        };
        inner.node(ino)?.permit_change(false)?;
        match &inner.node(ino)?.data {
            TmpData::Dir { entries, .. } if !entries.is_empty() => return Err(FsError::NotEmpty),
            TmpData::Dir { .. } => {}
            _ => return Err(FsError::NotADirectory),
        }
        let dir = inner.node_mut(parent)?;
        if let TmpData::Dir { entries, .. } = &mut dir.data {
            entries.remove(name);
        }
        dir.nlink = dir.nlink.saturating_sub(1);
        dir.mtime = now;
        dir.ctime = now;
        let node = inner.node_mut(ino)?;
        node.nlink = 0;
        node.ctime = now;
        Ok((ino, true))
    }

    fn reap_unlinked(&self, ino: u64) -> Result<(), FsError> {
        let mut inner = self.inner.lock();
        if inner.nodes.get(&ino).is_some_and(|n| n.nlink == 0)
            && let Some(removed) = inner.nodes.remove(&ino)
            && let TmpData::File { pages, .. } = removed.data
        {
            let count = pages.len();
            for (_, handle) in pages {
                inner.store.free_page(handle);
            }
            inner.used_pages = inner.used_pages.saturating_sub(count);
        }
        Ok(())
    }

    fn rename(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(old_name)?;
        validate_name(new_name)?;
        let mut inner = self.inner.lock();
        inner.node(old_parent)?.permit_change(false)?;
        inner.node(new_parent)?.permit_change(true)?;
        let now = inner.now_sec();
        let src_ino = {
            let dir = inner.node(old_parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            *entries.get(old_name).ok_or(FsError::NotFound)?
        };
        let dst_ino = {
            let dir = inner.node(new_parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            entries.get(new_name).copied()
        };
        if dst_ino == Some(src_ino) {
            return Ok(None);
        }
        inner.node(src_ino)?.permit_change(false)?;
        if let Some(dst) = dst_ino {
            inner.node(new_parent)?.permit_change(false)?;
            inner.node(dst)?.permit_change(false)?;
        }
        let src_is_dir = inner.node(src_ino)?.kind() == NodeKind::Directory;
        if src_is_dir {
            let mut cur = new_parent;
            loop {
                if cur == src_ino {
                    return Err(FsError::InvalidInput);
                }
                if cur == ROOT_INO {
                    break;
                }
                match &inner.node(cur)?.data {
                    TmpData::Dir { parent, .. } => cur = *parent,
                    _ => break,
                }
            }
        }
        let mut replaced = None;
        if let Some(di) = dst_ino {
            let dst_node = inner.node(di)?;
            let dst_is_dir = dst_node.kind() == NodeKind::Directory;
            if src_is_dir && !dst_is_dir {
                return Err(FsError::NotADirectory);
            }
            if !src_is_dir && dst_is_dir {
                return Err(FsError::IsADirectory);
            }
            if let TmpData::Dir { entries, .. } = &dst_node.data
                && !entries.is_empty()
            {
                return Err(FsError::NotEmpty);
            }
            let dn = inner.node_mut(di)?;
            dn.nlink = if dst_is_dir {
                0
            } else {
                dn.nlink.saturating_sub(1)
            };
            dn.ctime = now;
            replaced = Some((di, dn.nlink == 0));
        }
        {
            let old_dir = inner.node_mut(old_parent)?;
            if let TmpData::Dir { entries, .. } = &mut old_dir.data {
                entries.remove(old_name);
            }
            if src_is_dir && (old_parent != new_parent || dst_ino.is_some()) {
                old_dir.nlink = old_dir.nlink.saturating_sub(1);
            }
            old_dir.mtime = now;
            old_dir.ctime = now;
        }
        {
            let new_dir = inner.node_mut(new_parent)?;
            if let TmpData::Dir { entries, .. } = &mut new_dir.data {
                entries.insert(new_name.to_string(), src_ino);
            }
            if src_is_dir && old_parent != new_parent && dst_ino.is_none() {
                new_dir.nlink = new_dir.nlink.saturating_add(1);
            }
            new_dir.mtime = now;
            new_dir.ctime = now;
        }
        if src_is_dir && let TmpData::Dir { parent, .. } = &mut inner.node_mut(src_ino)?.data {
            *parent = new_parent;
        }
        Ok(replaced)
    }

    fn sync(&self) -> Result<(), FsError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicI64, Ordering};

    #[test]
    fn tmpfs_set_owner_and_init_owner_semantics() {
        static CLOCK_SEC: AtomicI64 = AtomicI64::new(100);
        CLOCK_SEC.store(100, Ordering::SeqCst);
        let fs = TmpFs::with_clock(50, FsClock::new(|| (CLOCK_SEC.load(Ordering::SeqCst), 0)));
        let root = fs.root_inode();

        let f = fs.create_file(root, "f", 0o0644).unwrap();
        let suid = fs.create_file(root, "suid", 0o4644).unwrap();
        let setid = fs.create_file(root, "setid", 0o6755).unwrap();
        CLOCK_SEC.store(200, Ordering::SeqCst);
        for (ino, expected_mode, expected_ctime) in [
            (f.ino, 0o0644, 100),
            (suid.ino, 0o0644, 200),
            (setid.ino, 0o0755, 200),
        ] {
            fs.set_owner(ino, None, None).unwrap();
            let stat = fs.stat(ino).unwrap();
            assert_eq!(
                (stat.mode & 0o7777, stat.uid, stat.gid, stat.ctime),
                (expected_mode, 0, 0, expected_ctime),
            );
        }

        fs.set_owner(f.ino, Some(500), Some(501)).unwrap();
        let st1 = fs.stat(f.ino).unwrap();
        assert_eq!(
            (st1.mode & 0o7777, st1.uid, st1.gid, st1.ctime),
            (0o0644, 500, 501, 200)
        );

        // root 修改属主时，按组执行位决定是否清除 S_ISGID。
        fs.set_mode(f.ino, 0o2644).unwrap();
        fs.set_owner(f.ino, Some(500), Some(502)).unwrap();
        assert_eq!(fs.stat(f.ino).unwrap().mode & 0o7777, 0o2644);
        fs.set_mode(f.ino, 0o2654).unwrap();
        fs.set_owner(f.ino, Some(500), Some(503)).unwrap();
        assert_eq!(fs.stat(f.ino).unwrap().mode & 0o7777, 0o0654);

        // init_owner 保留新建文件的 S_ISUID/S_ISGID。
        let f2 = fs.create_file(root, "f2", 0o6755).unwrap();
        fs.init_owner(f2.ino, 600, 601).unwrap();
        let st2 = fs.stat(f2.ino).unwrap();
        assert_eq!((st2.mode & 0o7777, st2.uid, st2.gid), (0o6755, 600, 601));
    }

    #[test]
    fn tmpfs_custom_page_store_frees_all_pages_on_rollback_punch_truncate_reap_and_drop() {
        use core::sync::atomic::AtomicUsize;

        struct CountingStore {
            inner: HeapPageStore,
            live: AtomicUsize,
            fail_after: AtomicUsize,
        }

        impl TmpPageStore for CountingStore {
            fn alloc_zero_page(&self) -> Result<u64, FsError> {
                let live = self.live.load(Ordering::SeqCst);
                if live >= self.fail_after.load(Ordering::SeqCst) {
                    return Err(FsError::NoSpace);
                }
                let h = self.inner.alloc_zero_page()?;
                self.live.fetch_add(1, Ordering::SeqCst);
                Ok(h)
            }
            fn free_page(&self, handle: u64) {
                self.inner.free_page(handle);
                self.live.fetch_sub(1, Ordering::SeqCst);
            }
            fn read_page(&self, handle: u64, offset: usize, dst: &mut [u8]) {
                self.inner.read_page(handle, offset, dst);
            }
            fn write_page(&self, handle: u64, offset: usize, src: &[u8]) {
                self.inner.write_page(handle, offset, src);
            }
            fn zero_range(&self, handle: u64, offset: usize, len: usize) {
                self.inner.zero_range(handle, offset, len);
            }
            fn max_pages(&self) -> Option<usize> {
                self.inner.max_pages()
            }
        }

        let store = Arc::new(CountingStore {
            inner: HeapPageStore::new(16),
            live: AtomicUsize::new(0),
            fail_after: AtomicUsize::new(4),
        });
        {
            let fs = TmpFs::with_clock_store(51, FsClock::default(), store.clone());
            assert_eq!(fs.stats().unwrap().blocks, 16);
            let root = fs.root_inode();
            let f = fs.create_file(root, "big", 0o644).unwrap();

            // 预分配 6 页中途在第 4 页失败时，已分配的 4 页必须完整回滚释放。
            assert_eq!(
                fs.fallocate(f.ino, 0, 0, (6 * PAGE_BYTES) as u64),
                Err(FsError::NoSpace)
            );
            assert_eq!(store.live.load(Ordering::SeqCst), 0);

            store.fail_after.store(16, Ordering::SeqCst);
            fs.fallocate(f.ino, 0, 0, (4 * PAGE_BYTES) as u64).unwrap();
            assert_eq!(store.live.load(Ordering::SeqCst), 4);
            fs.write_at(f.ino, PAGE_BYTES as u64, b"tmpfs-ok").unwrap();
            let mut buf = [0u8; 8];
            assert_eq!(fs.read_at(f.ino, PAGE_BYTES as u64, &mut buf).unwrap(), 8);
            assert_eq!(&buf, b"tmpfs-ok");

            // 打洞释放第 1 页，truncate 释放第 2..3 页。
            fs.fallocate(f.ino, 3, PAGE_BYTES as u64, PAGE_BYTES as u64)
                .unwrap();
            assert_eq!(store.live.load(Ordering::SeqCst), 3);
            fs.truncate(f.ino, PAGE_BYTES as u64).unwrap();
            assert_eq!(store.live.load(Ordering::SeqCst), 1);

            // 另一个未删除文件在 TmpFs Drop 时也应自动释放全部页。
            let f2 = fs.create_file(root, "keep", 0o644).unwrap();
            fs.write_at(f2.ino, 0, b"xy").unwrap();
            assert_eq!(store.live.load(Ordering::SeqCst), 2);

            let (ino, reap) = fs.unlink(root, "big").unwrap();
            assert!(reap);
            fs.reap_unlinked(ino).unwrap();
            assert_eq!(store.live.load(Ordering::SeqCst), 1);
        }
        assert_eq!(store.live.load(Ordering::SeqCst), 0);
    }
}
