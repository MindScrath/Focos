//! 进程和 ELF 加载器共用同一 VFS。
use super::{Creds, error::*, filemap::FileMappings, shm::ShmTable};
use crate::fs::{
    FsCreds, FsError, Metadata, NodeKind, OpenFileDescription, OpenFlags, PathBase, Vfs,
};
use alloc::{collections::BTreeMap, rc::Rc, sync::Arc, vec::Vec};
use core::cell::RefCell;

#[derive(Clone, Copy)]
pub(super) struct RecordLock {
    pub pid: usize,
    pub write: bool,
    pub start: u64,
    pub end: u64, // 闭区间端点；u64::MAX 表示至文件尾
}

/// 跨进程共享的 POSIX 建议性字节范围锁（`fcntl(F_GETLK/F_SETLK/F_SETLKW)`）。
#[derive(Default)]
pub(super) struct FileLocks {
    entries: RefCell<BTreeMap<(usize, u64), Vec<RecordLock>>>,
}

impl FileLocks {
    pub fn find_conflict(
        &self,
        key: (usize, u64),
        pid: usize,
        write: bool,
        start: u64,
        end: u64,
    ) -> Option<RecordLock> {
        let map = self.entries.borrow();
        let list = map.get(&key)?;
        list.iter()
            .copied()
            .find(|l| l.pid != pid && (write || l.write) && l.start <= end && start <= l.end)
    }

    pub fn conflict_pids(
        &self,
        key: (usize, u64),
        pid: usize,
        write: bool,
        start: u64,
        end: u64,
    ) -> Vec<usize> {
        let map = self.entries.borrow();
        let Some(list) = map.get(&key) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for l in list {
            if l.pid != pid
                && (write || l.write)
                && l.start <= end
                && start <= l.end
                && !out.contains(&l.pid)
            {
                out.push(l.pid);
            }
        }
        out
    }

    pub fn set_lock(
        &self,
        key: (usize, u64),
        pid: usize,
        lock_type: i16,
        start: u64,
        end: u64,
    ) -> Result<()> {
        let write = lock_type == 1;
        if lock_type != 2 && self.find_conflict(key, pid, write, start, end).is_some() {
            return Err(EAGAIN);
        }
        let mut map = self.entries.borrow_mut();
        let list = map.entry(key).or_default();
        let mut next = Vec::with_capacity(list.len() + 2);
        for l in list.drain(..) {
            if l.pid != pid || l.end < start || l.start > end {
                next.push(l);
            } else {
                if l.start < start {
                    next.push(RecordLock {
                        end: start - 1,
                        ..l
                    });
                }
                if l.end > end {
                    next.push(RecordLock {
                        start: end + 1,
                        ..l
                    });
                }
            }
        }
        if lock_type != 2 {
            next.push(RecordLock {
                pid,
                write,
                start,
                end,
            });
        }
        // 合并同一进程、同类型的相邻/重叠锁区间，并按起始偏移升序排列以对齐 Linux F_GETLK 语义。
        next.sort_by_key(|l| (l.pid, l.start, l.end, l.write));
        let mut merged: Vec<RecordLock> = Vec::with_capacity(next.len());
        for l in next {
            if let Some(last) = merged.last_mut()
                && last.pid == l.pid
                && last.write == l.write
                && last.end.saturating_add(1) >= l.start
            {
                last.end = last.end.max(l.end);
            } else {
                merged.push(l);
            }
        }
        merged.sort_by_key(|l| (l.start, l.end, l.pid, l.write));
        if merged.is_empty() {
            map.remove(&key);
        } else {
            *list = merged;
        }
        Ok(())
    }

    pub fn release_inode(&self, pid: usize, key: (usize, u64)) {
        let mut map = self.entries.borrow_mut();
        if let Some(list) = map.get_mut(&key) {
            list.retain(|l| l.pid != pid);
            if list.is_empty() {
                map.remove(&key);
            }
        }
    }

    pub fn release_pid(&self, pid: usize) {
        let mut map = self.entries.borrow_mut();
        map.retain(|_, list| {
            list.retain(|l| l.pid != pid);
            !list.is_empty()
        });
    }

    pub fn clear_all(&self) {
        self.entries.borrow_mut().clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum FlockKey {
    Vfs(usize, u64),
    NonVfs(u8, u64),
}

#[derive(Clone, Copy)]
struct FlockEntry {
    ofd_id: u64,
    exclusive: bool,
}

/// 跨进程共享的 BSD 文件描述锁（`flock(2)`），按打开文件描述（OFD）持有并在最后引用释放时自动解锁。
#[derive(Default)]
pub(super) struct FlockTable {
    entries: RefCell<BTreeMap<FlockKey, Vec<FlockEntry>>>,
}

impl FlockTable {
    pub fn try_lock(&self, key: FlockKey, ofd_id: u64, exclusive: bool) -> Result<()> {
        let mut map = self.entries.borrow_mut();
        let list = map.entry(key).or_default();
        if let Some(existing) = list.iter().find(|e| e.ofd_id == ofd_id)
            && existing.exclusive == exclusive
        {
            return Ok(());
        }
        let conflict = if exclusive {
            list.iter().any(|e| e.ofd_id != ofd_id)
        } else {
            list.iter().any(|e| e.ofd_id != ofd_id && e.exclusive)
        };
        if conflict {
            // 对齐 Linux flock_lock_inode：共享锁升级互斥锁遇冲突时先释放原共享锁。
            list.retain(|e| e.ofd_id != ofd_id);
            if list.is_empty() {
                map.remove(&key);
            }
            return Err(EAGAIN);
        }
        if let Some(existing) = list.iter_mut().find(|e| e.ofd_id == ofd_id) {
            existing.exclusive = exclusive;
        } else {
            list.push(FlockEntry { ofd_id, exclusive });
        }
        Ok(())
    }

    pub fn unlock(&self, key: FlockKey, ofd_id: u64) {
        let mut map = self.entries.borrow_mut();
        if let Some(list) = map.get_mut(&key) {
            list.retain(|e| e.ofd_id != ofd_id);
            if list.is_empty() {
                map.remove(&key);
            }
        }
    }

    pub fn clear_all(&self) {
        self.entries.borrow_mut().clear();
    }
}

pub(super) struct BootVolume {
    pub(super) vfs: Vfs,
    pub(super) files: Rc<ProcessFiles>,
}

#[derive(Clone, Default)]
pub(super) struct ProcessFiles {
    pub(super) mappings: Rc<FileMappings>,
    pub(super) shm: Rc<ShmTable>,
    pub(super) locks: Rc<FileLocks>,
    pub(super) flocks: Rc<FlockTable>,
}

impl BootVolume {
    pub(super) fn new(vfs: Vfs) -> Self {
        Self {
            vfs,
            files: Rc::default(),
        }
    }

    pub(super) fn open(
        &self,
        path: &str,
        flags: OpenFlags,
        mode: u16,
    ) -> Result<Arc<OpenFileDescription>> {
        self.open_at_as(PathBase::Root, path, flags, mode, &FsCreds::root())
    }

    pub(super) fn open_at_as_fs_err(
        &self,
        base: PathBase<'_>,
        path: &str,
        flags: OpenFlags,
        mode: u16,
        creds: &FsCreds,
    ) -> core::result::Result<Arc<OpenFileDescription>, FsError> {
        let node = self.vfs.open_as(base, path, flags, mode, creds)?;
        if node.kind() == NodeKind::RegularFile
            && node.flags().contains(OpenFlags::TRUNC)
            && node.writable()
        {
            self.files.mappings.truncated(&node, 0);
        }
        Ok(node)
    }

    pub(super) fn open_at_as(
        &self,
        base: PathBase<'_>,
        path: &str,
        flags: OpenFlags,
        mode: u16,
        creds: &FsCreds,
    ) -> Result<Arc<OpenFileDescription>> {
        self.open_at_as_fs_err(base, path, flags, mode, creds)
            .map_err(FsError::to_errno)
    }

    pub(super) fn open_description_as(
        &self,
        desc: &Arc<OpenFileDescription>,
        flags: OpenFlags,
        creds: &FsCreds,
    ) -> Result<Arc<OpenFileDescription>> {
        let node = self
            .vfs
            .open_description_as(desc, flags, creds)
            .map_err(FsError::to_errno)?;
        if node.kind() == NodeKind::RegularFile
            && node.flags().contains(OpenFlags::TRUNC)
            && node.writable()
        {
            self.files.mappings.truncated(&node, 0);
        }
        Ok(node)
    }

    pub(super) fn executable_from_description(
        &self,
        desc: &Arc<OpenFileDescription>,
        creds: &Creds,
    ) -> Result<Executable> {
        let node = self
            .vfs
            .open_exec_description_as(desc, &creds.fs_creds())
            .map_err(FsError::to_errno)?;
        let info = node.stat().map_err(FsError::to_errno)?;
        Ok(Executable {
            node,
            info,
            mappings: self.files.mappings.clone(),
        })
    }

    pub(super) fn executable_at(
        &self,
        base: PathBase<'_>,
        path: &str,
        creds: &Creds,
    ) -> Result<Executable> {
        let node = self
            .vfs
            .open_exec_as(base, path, &creds.fs_creds())
            .map_err(|e| match e {
                FsError::ExternalFd(_, _) => EACCES,
                other => other.to_errno(),
            })?;
        let info = node.stat().map_err(FsError::to_errno)?;
        Ok(Executable {
            node,
            info,
            mappings: self.files.mappings.clone(),
        })
    }
}

/// 装载期间保持 inode 打开。定位读取不改变描述符偏移，并能看到尚未同步的共享页。
pub(super) struct Executable {
    node: Arc<OpenFileDescription>,
    pub info: Metadata,
    mappings: Rc<FileMappings>,
}

impl Executable {
    pub fn description(&self) -> Arc<OpenFileDescription> {
        self.node.clone()
    }

    pub fn is_nosuid(&self) -> bool {
        self.node.is_nosuid()
    }

    pub fn path_hint(&self) -> &str {
        self.node.path_hint()
    }

    pub fn check_range(&self, offset: u64, size: usize) -> Result<()> {
        offset
            .checked_add(size as u64)
            .filter(|end| *end <= self.info.size)
            .map(|_| ())
            .ok_or(ENOEXEC)
    }

    pub fn read_exact_at(&self, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
        self.check_range(offset, buf.len())?;
        while !buf.is_empty() {
            let n = self.node.read_at(offset, buf).map_err(FsError::to_errno)?;
            if n == 0 {
                return Err(EIO);
            }
            self.mappings
                .overlay_read(&self.node, offset, &mut buf[..n]);
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    pub fn read_bytes(&self, offset: u64, size: usize) -> Result<Vec<u8>> {
        self.check_range(offset, size)?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(size).map_err(|_| ENOMEM)?;
        buf.resize(size, 0);
        self.read_exact_at(offset, &mut buf)?;
        Ok(buf)
    }
}
