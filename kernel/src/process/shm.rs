//! 单 hart System V 共享内存（shmget/shmat/shmdt/shmctl），复用共享匿名物理帧。
use super::Creds;
use super::error::*;
use super::memory::Memory;
use super::sysv_ipc::IpcPerm;
use crate::mm::{self, FrameTracker, PAGE_SIZE};
use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::RefCell;

const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: usize = 0o1000;
const IPC_EXCL: usize = 0o2000;
const IPC_RMID: usize = 0;
const IPC_SET: usize = 1;
const IPC_STAT: usize = 2;
const IPC_INFO: usize = 3;
const SHM_LOCK: usize = 11;
const SHM_UNLOCK: usize = 12;
const SHM_STAT: usize = 13;
const SHM_INFO: usize = 14;
const SHM_STAT_ANY: usize = 15;
const SHM_LOCKED: u16 = 0o2000;
const SHM_RDONLY: usize = 0o10000;
const SHM_RND: usize = 0o20000;
const MAX_SHM_BYTES: usize = 64 * 1024 * 1024;
const SHMMNI: u64 = 4096;

struct ShmSegment {
    id: i32,
    perm: IpcPerm,
    size: usize,
    frames: Vec<Rc<FrameTracker>>,
    nattach: usize,
    marked_remove: bool,
    cpid: usize,
    lpid: usize,
    atime: i64,
    dtime: i64,
    ctime: i64,
}

fn now_secs() -> i64 {
    let ns = super::runtime::realtime_ns().unwrap_or_else(super::runtime::monotonic_ns);
    (ns / 1_000_000_000) as i64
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
    pub fn shmget(
        &self,
        key: i32,
        size: usize,
        shmflg: usize,
        creds: &Creds,
        pid: usize,
    ) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        if key != IPC_PRIVATE
            && let Some(seg) = inner
                .segments
                .values()
                .find(|s| !s.marked_remove && s.perm.key == key)
        {
            if shmflg & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(EEXIST);
            }
            if size > seg.size {
                return Err(EINVAL);
            }
            let req = (((shmflg & 0o600) >> 6) | ((shmflg & 0o060) >> 3) | (shmflg & 0o006)) as u16;
            if req != 0 {
                seg.perm.check_perm(creds, req)?;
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
                perm: IpcPerm {
                    key,
                    uid: creds.euid,
                    gid: creds.egid,
                    cuid: creds.euid,
                    cgid: creds.egid,
                    mode: (shmflg & 0o777) as u16,
                    seq: (id as u16) & 0x7fff,
                },
                size,
                frames,
                nattach: 0,
                marked_remove: false,
                cpid: pid,
                lpid: 0,
                atime: 0,
                dtime: 0,
                ctime: now_secs(),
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
        creds: &Creds,
        pid: usize,
    ) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
        let writable = shmflg & SHM_RDONLY == 0;
        seg.perm
            .check_perm(creds, if writable { 0o6 } else { 0o4 })?;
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
        let start = memory
            .map_shared_frames(addr_hint, shmaddr != 0, writable, &seg.frames)
            .map_err(|e| if e == EEXIST { EINVAL } else { e })?;
        memory.record_shm_attach(start, seg.frames.len() * PAGE_SIZE, shmid);
        seg.nattach = seg.nattach.saturating_add(1);
        seg.lpid = pid;
        seg.atime = now_secs();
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
            seg.dtime = now_secs();
            seg.marked_remove && seg.nattach == 0
        } else {
            false
        };
        if remove {
            inner.segments.remove(&shmid);
        }
        Ok(())
    }

    pub fn shmctl(
        &self,
        memory: &Memory,
        shmid: i32,
        cmd: usize,
        buf: usize,
        creds: &Creds,
        memlock_limit: usize,
    ) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        let cmd = cmd & !0x100; // 忽略 IPC_64 兼容标志
        match cmd {
            IPC_RMID => {
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                if !seg.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                seg.marked_remove = true;
                if seg.nattach == 0 {
                    inner.segments.remove(&shmid);
                }
                Ok(0)
            }
            IPC_STAT => {
                let seg = inner.segments.get(&shmid).ok_or(EINVAL)?;
                seg.perm.check_perm(creds, 0o4)?;
                Self::write_shmid_ds(memory, buf, seg)?;
                Ok(0)
            }
            SHM_STAT | SHM_STAT_ANY => {
                let idx = usize::try_from(shmid).map_err(|_| EINVAL)?;
                let seg = inner.segments.values().nth(idx).ok_or(EINVAL)?;
                if cmd == SHM_STAT {
                    seg.perm.check_perm(creds, 0o4)?;
                }
                Self::write_shmid_ds(memory, buf, seg)?;
                Ok(seg.id as usize)
            }
            IPC_INFO => {
                // Linux RV64 struct shminfo (64 bytes)
                let mut raw = [0u8; 64];
                raw[0..8].copy_from_slice(&(MAX_SHM_BYTES as u64).to_le_bytes()); // shmmax
                raw[8..16].copy_from_slice(&1u64.to_le_bytes()); // shmmin
                raw[16..24].copy_from_slice(&SHMMNI.to_le_bytes()); // shmmni
                raw[24..32].copy_from_slice(&SHMMNI.to_le_bytes()); // shmseg
                raw[32..40].copy_from_slice(&((MAX_SHM_BYTES / PAGE_SIZE) as u64).to_le_bytes()); // shmall
                memory.write(buf, &raw)?;
                Ok(inner.segments.len().saturating_sub(1))
            }
            SHM_INFO => {
                // Linux RV64 struct shm_info (48 bytes)
                let used_ids = inner.segments.len() as i32;
                let tot_pages: u64 = inner.segments.values().map(|s| s.frames.len() as u64).sum();
                let mut raw = [0u8; 48];
                raw[0..4].copy_from_slice(&used_ids.to_le_bytes());
                raw[8..16].copy_from_slice(&tot_pages.to_le_bytes()); // shm_tot
                raw[16..24].copy_from_slice(&tot_pages.to_le_bytes()); // shm_rss
                memory.write(buf, &raw)?;
                Ok(inner.segments.len().saturating_sub(1))
            }
            SHM_LOCK => {
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                if !seg.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                if creds.euid != 0 {
                    if memlock_limit == 0 {
                        return Err(EPERM);
                    }
                    let bytes = seg.frames.len().saturating_mul(PAGE_SIZE);
                    if bytes > memlock_limit {
                        return Err(ENOMEM);
                    }
                }
                seg.perm.mode |= SHM_LOCKED;
                Ok(0)
            }
            SHM_UNLOCK => {
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                if !seg.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                seg.perm.mode &= !SHM_LOCKED;
                Ok(0)
            }
            IPC_SET => {
                let mut perm = [0u8; 48];
                memory.read(buf, &mut perm)?;
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                if !seg.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                seg.perm.uid = u32::from_le_bytes(perm[4..8].try_into().unwrap());
                seg.perm.gid = u32::from_le_bytes(perm[8..12].try_into().unwrap());
                let mode = u32::from_le_bytes(perm[20..24].try_into().unwrap()) as u16;
                seg.perm.mode = (seg.perm.mode & !0o777) | (mode & 0o777);
                seg.ctime = now_secs();
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }

    fn write_shmid_ds(memory: &Memory, buf: usize, seg: &ShmSegment) -> Result<()> {
        // Linux RV64 struct shmid_ds (112 bytes)
        let mut raw = [0u8; 112];
        seg.perm.encode(&mut raw[0..48]);
        raw[48..56].copy_from_slice(&(seg.size as u64).to_le_bytes());
        raw[56..64].copy_from_slice(&seg.atime.to_le_bytes());
        raw[64..72].copy_from_slice(&seg.dtime.to_le_bytes());
        raw[72..80].copy_from_slice(&seg.ctime.to_le_bytes());
        raw[80..84].copy_from_slice(&(seg.cpid as i32).to_le_bytes());
        raw[84..88].copy_from_slice(&(seg.lpid as i32).to_le_bytes());
        raw[88..96].copy_from_slice(&(seg.nattach as u64).to_le_bytes());
        memory.write(buf, &raw)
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
