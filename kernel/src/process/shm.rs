//! 单 hart System V 共享内存（shmget/shmat/shmdt/shmctl），复用共享匿名物理帧。
use super::error::*;
use super::memory::Memory;
use crate::mm::{self, FrameTracker, PAGE_SIZE};
use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::RefCell;

const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: usize = 0o1000;
const IPC_EXCL: usize = 0o2000;
const IPC_RMID: usize = 0;
const IPC_SET: usize = 1;
const IPC_STAT: usize = 2;
const SHM_RDONLY: usize = 0o10000;
const SHM_RND: usize = 0o20000;
const MAX_SHM_BYTES: usize = 64 * 1024 * 1024;

struct ShmSegment {
    id: i32,
    key: i32,
    size: usize,
    mode: u16,
    frames: Vec<Rc<FrameTracker>>,
    nattach: usize,
    marked_remove: bool,
    cpid: usize,
    lpid: usize,
}

#[derive(Default)]
struct ShmInner {
    next_id: i32,
    segments: BTreeMap<i32, ShmSegment>,
}

/// 进程组间共享的 System V 共享内存表。
#[derive(Default)]
pub(super) struct ShmTable {
    inner: RefCell<ShmInner>,
}

impl ShmTable {
    pub fn shmget(&self, key: i32, size: usize, shmflg: usize, pid: usize) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        if key != IPC_PRIVATE
            && let Some(seg) = inner
                .segments
                .values()
                .find(|s| !s.marked_remove && s.key == key)
        {
            if shmflg & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(EEXIST);
            }
            if size > seg.size {
                return Err(EINVAL);
            }
            return Ok(seg.id as usize);
        }
        if key != IPC_PRIVATE && shmflg & IPC_CREAT == 0 {
            return Err(ENOENT);
        }
        if size == 0 || size > MAX_SHM_BYTES {
            return Err(EINVAL);
        }
        let pages = size.div_ceil(PAGE_SIZE);
        if pages > mm::available_frames() {
            return Err(ENOMEM);
        }
        let mut frames = Vec::new();
        frames.try_reserve_exact(pages).map_err(|_| ENOMEM)?;
        for _ in 0..pages {
            frames.push(Rc::new(mm::alloc_frame().ok_or(ENOMEM)?));
        }
        inner.next_id = inner.next_id.checked_add(1).ok_or(ENOSPC)?;
        let id = inner.next_id;
        inner.segments.insert(
            id,
            ShmSegment {
                id,
                key,
                size,
                mode: (shmflg & 0o777) as u16,
                frames,
                nattach: 0,
                marked_remove: false,
                cpid: pid,
                lpid: 0,
            },
        );
        Ok(id as usize)
    }

    pub fn shmat(
        &self,
        memory: &mut Memory,
        shmid: i32,
        shmaddr: usize,
        shmflg: usize,
        pid: usize,
    ) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
        let addr_hint = if shmaddr != 0 {
            if shmflg & SHM_RND != 0 {
                shmaddr & !(PAGE_SIZE - 1)
            } else if !shmaddr.is_multiple_of(PAGE_SIZE) {
                return Err(EINVAL);
            } else {
                shmaddr
            }
        } else {
            0
        };
        let writable = shmflg & SHM_RDONLY == 0;
        let start = memory
            .map_shared_frames(addr_hint, shmaddr != 0, writable, &seg.frames)
            .map_err(|e| if e == EEXIST { EINVAL } else { e })?;
        memory.record_shm_attach(start, seg.frames.len() * PAGE_SIZE, shmid);
        seg.nattach = seg.nattach.saturating_add(1);
        seg.lpid = pid;
        Ok(start)
    }

    pub fn shmdt(&self, memory: &mut Memory, shmaddr: usize, pid: usize) -> Result<()> {
        let Some((ranges, shmid)) = memory.take_shm_attach(shmaddr) else {
            return Err(EINVAL);
        };
        memory.unmap_shm_ranges(&ranges);
        let extra = memory.take_detached_shm();
        self.release_ids(&extra);
        let mut inner = self.inner.borrow_mut();
        let remove = if let Some(seg) = inner.segments.get_mut(&shmid) {
            seg.nattach = seg.nattach.saturating_sub(1);
            seg.lpid = pid;
            seg.marked_remove && seg.nattach == 0
        } else {
            false
        };
        if remove {
            inner.segments.remove(&shmid);
        }
        Ok(())
    }

    pub fn shmctl(&self, memory: &Memory, shmid: i32, cmd: usize, buf: usize) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        let cmd = cmd & !0x100; // 忽略 IPC_64 兼容标志
        match cmd {
            IPC_RMID => {
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                seg.marked_remove = true;
                if seg.nattach == 0 {
                    inner.segments.remove(&shmid);
                }
                Ok(0)
            }
            IPC_STAT => {
                let seg = inner.segments.get(&shmid).ok_or(EINVAL)?;
                // Linux RV64 struct shmid_ds (112 bytes)
                let mut raw = [0u8; 112];
                raw[0..4].copy_from_slice(&seg.key.to_le_bytes());
                raw[20..24].copy_from_slice(&u32::from(seg.mode).to_le_bytes());
                raw[48..56].copy_from_slice(&(seg.size as u64).to_le_bytes());
                raw[80..84].copy_from_slice(&(seg.cpid as i32).to_le_bytes());
                raw[84..88].copy_from_slice(&(seg.lpid as i32).to_le_bytes());
                raw[88..96].copy_from_slice(&(seg.nattach as u64).to_le_bytes());
                memory.write(buf, &raw)?;
                Ok(0)
            }
            IPC_SET => {
                let mut perm = [0u8; 24];
                memory.read(buf, &mut perm)?;
                let mode = u32::from_le_bytes(perm[20..24].try_into().unwrap()) as u16;
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                seg.mode = mode & 0o777;
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }

    pub fn on_fork(&self, memory: &Memory) {
        let mut inner = self.inner.borrow_mut();
        for shmid in memory.shm_attached_ids() {
            if let Some(seg) = inner.segments.get_mut(&shmid) {
                seg.nattach = seg.nattach.saturating_add(1);
            }
        }
    }

    pub fn release_ids(&self, shmids: &[i32]) {
        if shmids.is_empty() {
            return;
        }
        let mut inner = self.inner.borrow_mut();
        for &shmid in shmids {
            let remove = if let Some(seg) = inner.segments.get_mut(&shmid) {
                seg.nattach = seg.nattach.saturating_sub(1);
                seg.marked_remove && seg.nattach == 0
            } else {
                false
            };
            if remove {
                inner.segments.remove(&shmid);
            }
        }
    }

    pub fn detach_all(&self, memory: &mut Memory) {
        let mut shmids = memory.take_detached_shm();
        shmids.extend(memory.drain_shm_attachments());
        self.release_ids(&shmids);
    }

    pub fn clear_all(&self) {
        self.inner.borrow_mut().segments.clear();
    }
}
