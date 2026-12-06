//! 单 hart System V 消息队列（msgget/msgsnd/msgrcv/msgctl）与信号量（semget/semop/semtimedop/semctl）。

use super::error::*;
use super::memory::Memory;
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec,
    vec::Vec,
};
use core::cell::RefCell;

const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: usize = 0o1000;
const IPC_EXCL: usize = 0o2000;
const IPC_NOWAIT: usize = 0o4000;
const IPC_RMID: usize = 0;
const IPC_SET: usize = 1;
const IPC_STAT: usize = 2;
const IPC_INFO: usize = 3;

const MSG_NOERROR: usize = 0o10000;
const MSG_EXCEPT: usize = 0o20000;
const MSG_STAT: usize = 11;
const MSG_INFO: usize = 12;
const MSG_STAT_ANY: usize = 13;

const MSGMAX: usize = 8192;
const MSGMNB: usize = 16384;
const MSGMNI: usize = 1024;

const SEM_UNDO: i16 = 0x1000;
const SEM_GETPID: usize = 11;
const SEM_GETVAL: usize = 12;
const SEM_GETALL: usize = 13;
const SEM_GETNCNT: usize = 14;
const SEM_GETZCNT: usize = 15;
const SEM_SETVAL: usize = 16;
const SEM_SETALL: usize = 17;
const SEM_STAT: usize = 18;
const SEM_INFO: usize = 19;
const SEM_STAT_ANY: usize = 20;

const SEMVMX: i32 = 32767;
const SEMMSL: usize = 250;
const SEMMNI: usize = 1024;
const SEMMNS: usize = 32000;
const SEMOPM: usize = 500;

fn now_secs() -> i64 {
    let ns = super::runtime::realtime_ns().unwrap_or_else(super::runtime::monotonic_ns);
    (ns / 1_000_000_000) as i64
}

#[derive(Clone, Copy)]
struct IpcPerm {
    key: i32,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u16,
    seq: u16,
}

impl IpcPerm {
    fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.key.to_le_bytes());
        dst[4..8].copy_from_slice(&self.uid.to_le_bytes());
        dst[8..12].copy_from_slice(&self.gid.to_le_bytes());
        dst[12..16].copy_from_slice(&self.cuid.to_le_bytes());
        dst[16..20].copy_from_slice(&self.cgid.to_le_bytes());
        dst[20..24].copy_from_slice(&u32::from(self.mode).to_le_bytes());
        dst[24..26].copy_from_slice(&self.seq.to_le_bytes());
    }

    fn check_perm(&self, euid: u32, egid: u32, req_bits: u16) -> Result<()> {
        if euid == 0 {
            return Ok(());
        }
        let shift = if euid == self.uid || euid == self.cuid {
            6
        } else if egid == self.gid || egid == self.cgid {
            3
        } else {
            0
        };
        if ((self.mode >> shift) & req_bits) == req_bits {
            Ok(())
        } else {
            Err(EACCES)
        }
    }

    fn is_owner(&self, euid: u32) -> bool {
        euid == 0 || euid == self.uid || euid == self.cuid
    }
}

struct MsgEntry {
    mtype: i64,
    data: Vec<u8>,
}

struct MsgQueue {
    id: i32,
    perm: IpcPerm,
    stime: i64,
    rtime: i64,
    ctime: i64,
    cbytes: usize,
    qbytes: usize,
    lspid: i32,
    lrpid: i32,
    messages: VecDeque<MsgEntry>,
}

impl MsgQueue {
    fn encode_ds(&self) -> [u8; 120] {
        let mut raw = [0u8; 120];
        self.perm.encode(&mut raw[0..48]);
        raw[48..56].copy_from_slice(&self.stime.to_le_bytes());
        raw[56..64].copy_from_slice(&self.rtime.to_le_bytes());
        raw[64..72].copy_from_slice(&self.ctime.to_le_bytes());
        raw[72..80].copy_from_slice(&(self.cbytes as u64).to_le_bytes());
        raw[80..88].copy_from_slice(&(self.messages.len() as u64).to_le_bytes());
        raw[88..96].copy_from_slice(&(self.qbytes as u64).to_le_bytes());
        raw[96..100].copy_from_slice(&self.lspid.to_le_bytes());
        raw[100..104].copy_from_slice(&self.lrpid.to_le_bytes());
        raw
    }

    fn find_msg_index(&self, msgtyp: i64, msgflg: usize) -> Option<usize> {
        if msgtyp == 0 {
            return (!self.messages.is_empty()).then_some(0);
        }
        if msgtyp > 0 {
            let except = msgflg & MSG_EXCEPT != 0;
            return self.messages.iter().position(|m| {
                if except {
                    m.mtype != msgtyp
                } else {
                    m.mtype == msgtyp
                }
            });
        }
        let limit = msgtyp.saturating_abs();
        let mut best: Option<(usize, i64)> = None;
        for (idx, m) in self.messages.iter().enumerate() {
            if m.mtype <= limit && best.is_none_or(|(_, bt)| m.mtype < bt) {
                best = Some((idx, m.mtype));
            }
        }
        best.map(|(idx, _)| idx)
    }
}

#[derive(Clone, Copy)]
pub(super) struct SemOp {
    pub num: u16,
    pub op: i16,
    pub flg: i16,
}

#[derive(Clone, Copy, Default)]
struct SemEntry {
    val: i32,
    pid: i32,
}

struct SemSet {
    id: i32,
    perm: IpcPerm,
    otime: i64,
    ctime: i64,
    sems: Vec<SemEntry>,
    /// 按进程 TGID 记录每个信号量的 SEM_UNDO 累计调整值。
    undo: BTreeMap<usize, Vec<i32>>,
}

impl SemSet {
    fn encode_ds(&self) -> [u8; 104] {
        let mut raw = [0u8; 104];
        self.perm.encode(&mut raw[0..48]);
        raw[48..56].copy_from_slice(&self.otime.to_le_bytes());
        raw[56..64].copy_from_slice(&self.ctime.to_le_bytes());
        raw[64..72].copy_from_slice(&(self.sems.len() as u64).to_le_bytes());
        raw
    }
}

#[derive(Default)]
struct SysvInner {
    next_msg_id: i32,
    msg_queues: BTreeMap<i32, MsgQueue>,
    next_sem_id: i32,
    sem_sets: BTreeMap<i32, SemSet>,
}

/// 阻塞在 `msgsnd` 上的状态。
pub(super) struct PendingMsgSend {
    pub msqid: i32,
    pub mtype: i64,
    pub data: Vec<u8>,
}

/// 阻塞在 `msgrcv` 上的状态。
pub(super) struct PendingMsgRecv {
    pub msqid: i32,
    pub msgp: usize,
    pub msgsz: usize,
    pub msgtyp: i64,
    pub msgflg: usize,
}

/// 阻塞在 `semop`/`semtimedop` 上的状态。
pub(super) struct PendingSemOp {
    pub semid: i32,
    pub ops: Vec<SemOp>,
    pub deadline: Option<u64>,
}

/// 进程组间共享的 System V 消息队列与信号量表。
#[derive(Default)]
pub(super) struct SysvIpcTable {
    inner: RefCell<SysvInner>,
}

impl SysvIpcTable {
    pub fn msgget(&self, key: i32, msgflg: usize, euid: u32, egid: u32) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        if key != IPC_PRIVATE
            && let Some(q) = inner.msg_queues.values().find(|q| q.perm.key == key)
        {
            if msgflg & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(EEXIST);
            }
            let req = (((msgflg & 0o600) >> 6) | ((msgflg & 0o060) >> 3) | (msgflg & 0o006)) as u16;
            if req != 0 {
                q.perm.check_perm(euid, egid, req)?;
            }
            return Ok(q.id as usize);
        }
        if key != IPC_PRIVATE && msgflg & IPC_CREAT == 0 {
            return Err(ENOENT);
        }
        if inner.msg_queues.len() >= MSGMNI {
            return Err(ENOSPC);
        }
        inner.next_msg_id = inner.next_msg_id.checked_add(1).ok_or(ENOSPC)?;
        let id = inner.next_msg_id;
        let now = now_secs();
        inner.msg_queues.insert(
            id,
            MsgQueue {
                id,
                perm: IpcPerm {
                    key,
                    uid: euid,
                    gid: egid,
                    cuid: euid,
                    cgid: egid,
                    mode: (msgflg & 0o777) as u16,
                    seq: (id as u16) & 0x7fff,
                },
                stime: 0,
                rtime: 0,
                ctime: now,
                cbytes: 0,
                qbytes: MSGMNB,
                lspid: 0,
                lrpid: 0,
                messages: VecDeque::new(),
            },
        );
        Ok(id as usize)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_msgsnd(
        &self,
        msqid: i32,
        mtype: i64,
        data: &[u8],
        euid: u32,
        egid: u32,
        pid: usize,
        from_wait: bool,
    ) -> Result<bool> {
        let mut inner = self.inner.borrow_mut();
        let q = inner
            .msg_queues
            .get_mut(&msqid)
            .ok_or(if from_wait { EIDRM } else { EINVAL })?;
        q.perm.check_perm(euid, egid, 0o2)?;
        if data.len() > q.qbytes && !q.messages.is_empty() {
            return Ok(false);
        }
        if q.cbytes.saturating_add(data.len()) > q.qbytes
            && !(q.messages.is_empty() && data.len() <= q.qbytes)
        {
            return Ok(false);
        }
        let mut owned = Vec::new();
        owned.try_reserve_exact(data.len()).map_err(|_| ENOMEM)?;
        owned.extend_from_slice(data);
        q.cbytes += owned.len();
        q.messages.push_back(MsgEntry { mtype, data: owned });
        q.stime = now_secs();
        q.lspid = pid as i32;
        Ok(true)
    }

    pub fn msgsnd_prepare(
        &self,
        memory: &Memory,
        msqid: i32,
        msgp: usize,
        msgsz: usize,
    ) -> Result<(i64, Vec<u8>)> {
        if msqid < 0 || msgsz > MSGMAX {
            return Err(EINVAL);
        }
        let mut hdr = [0u8; 8];
        memory.read(msgp, &mut hdr)?;
        let mtype = i64::from_le_bytes(hdr);
        if mtype <= 0 {
            return Err(EINVAL);
        }
        let mut data = Vec::new();
        data.try_reserve_exact(msgsz).map_err(|_| ENOMEM)?;
        data.resize(msgsz, 0);
        if msgsz > 0 {
            memory.read(msgp.checked_add(8).ok_or(EFAULT)?, &mut data)?;
        }
        Ok((mtype, data))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_msgrcv(
        &self,
        memory: &Memory,
        msqid: i32,
        msgp: usize,
        msgsz: usize,
        msgtyp: i64,
        msgflg: usize,
        euid: u32,
        egid: u32,
        pid: usize,
        from_wait: bool,
    ) -> Result<Option<usize>> {
        if msqid < 0 || msgsz > isize::MAX as usize {
            return Err(EINVAL);
        }
        let mut inner = self.inner.borrow_mut();
        let q = inner
            .msg_queues
            .get_mut(&msqid)
            .ok_or(if from_wait { EIDRM } else { EINVAL })?;
        q.perm.check_perm(euid, egid, 0o4)?;
        let Some(idx) = q.find_msg_index(msgtyp, msgflg) else {
            return Ok(None);
        };
        let msg_len = q.messages[idx].data.len();
        if msg_len > msgsz && msgflg & MSG_NOERROR == 0 {
            return Err(E2BIG);
        }
        let copy_len = msg_len.min(msgsz);
        let mtype = q.messages[idx].mtype;
        // 先验证并写入用户缓冲，失败时不消耗队列消息。
        memory.write(msgp, &mtype.to_le_bytes())?;
        if copy_len > 0 {
            memory.write(
                msgp.checked_add(8).ok_or(EFAULT)?,
                &q.messages[idx].data[..copy_len],
            )?;
        }
        let removed = q.messages.remove(idx).unwrap();
        q.cbytes = q.cbytes.saturating_sub(removed.data.len());
        q.rtime = now_secs();
        q.lrpid = pid as i32;
        Ok(Some(copy_len))
    }

    pub fn msgctl(
        &self,
        memory: &Memory,
        msqid: i32,
        cmd: usize,
        buf: usize,
        euid: u32,
        egid: u32,
    ) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        let cmd = cmd & !0x100;
        match cmd {
            IPC_RMID => {
                let q = inner.msg_queues.get(&msqid).ok_or(EINVAL)?;
                if !q.perm.is_owner(euid) {
                    return Err(EPERM);
                }
                inner.msg_queues.remove(&msqid);
                Ok(0)
            }
            IPC_STAT => {
                let q = inner.msg_queues.get(&msqid).ok_or(EINVAL)?;
                q.perm.check_perm(euid, egid, 0o4)?;
                memory.write(buf, &q.encode_ds())?;
                Ok(0)
            }
            MSG_STAT | MSG_STAT_ANY => {
                let idx = usize::try_from(msqid).map_err(|_| EINVAL)?;
                let q = inner.msg_queues.values().nth(idx).ok_or(EINVAL)?;
                if cmd == MSG_STAT {
                    q.perm.check_perm(euid, egid, 0o4)?;
                }
                memory.write(buf, &q.encode_ds())?;
                Ok(q.id as usize)
            }
            IPC_SET => {
                let mut raw = [0u8; 120];
                memory.read(buf, &mut raw)?;
                let q = inner.msg_queues.get_mut(&msqid).ok_or(EINVAL)?;
                if !q.perm.is_owner(euid) {
                    return Err(EPERM);
                }
                let new_qbytes = u64::from_le_bytes(raw[88..96].try_into().unwrap()) as usize;
                if new_qbytes > MSGMNB && euid != 0 {
                    return Err(EPERM);
                }
                q.perm.uid = u32::from_le_bytes(raw[4..8].try_into().unwrap());
                q.perm.gid = u32::from_le_bytes(raw[8..12].try_into().unwrap());
                q.perm.mode = u32::from_le_bytes(raw[20..24].try_into().unwrap()) as u16 & 0o777;
                q.qbytes = new_qbytes;
                q.ctime = now_secs();
                Ok(0)
            }
            IPC_INFO | MSG_INFO => {
                let mut raw = [0u8; 32];
                let (pool, map, tql) = if cmd == MSG_INFO {
                    let queues = inner.msg_queues.len() as i32;
                    let msgs: i32 = inner
                        .msg_queues
                        .values()
                        .map(|q| q.messages.len() as i32)
                        .sum();
                    let bytes: i32 = inner.msg_queues.values().map(|q| q.cbytes as i32).sum();
                    (queues, msgs, bytes)
                } else {
                    (
                        (MSGMNI * MSGMNB / 1024) as i32,
                        MSGMNB as i32,
                        MSGMNI as i32,
                    )
                };
                raw[0..4].copy_from_slice(&pool.to_le_bytes());
                raw[4..8].copy_from_slice(&map.to_le_bytes());
                raw[8..12].copy_from_slice(&(MSGMAX as i32).to_le_bytes());
                raw[12..16].copy_from_slice(&(MSGMNB as i32).to_le_bytes());
                raw[16..20].copy_from_slice(&(MSGMNI as i32).to_le_bytes());
                raw[20..24].copy_from_slice(&16i32.to_le_bytes());
                raw[24..28].copy_from_slice(&tql.to_le_bytes());
                raw[28..30].copy_from_slice(&0xffffu16.to_le_bytes());
                memory.write(buf, &raw)?;
                Ok(inner.msg_queues.len().saturating_sub(1))
            }
            _ => Err(EINVAL),
        }
    }

    pub fn semget(
        &self,
        key: i32,
        nsems: i32,
        semflg: usize,
        euid: u32,
        egid: u32,
    ) -> Result<usize> {
        if nsems < 0 || nsems as usize > SEMMSL {
            return Err(EINVAL);
        }
        let mut inner = self.inner.borrow_mut();
        if key != IPC_PRIVATE
            && let Some(set) = inner.sem_sets.values().find(|s| s.perm.key == key)
        {
            if semflg & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(EEXIST);
            }
            if nsems as usize > set.sems.len() {
                return Err(EINVAL);
            }
            let req = (((semflg & 0o600) >> 6) | ((semflg & 0o060) >> 3) | (semflg & 0o006)) as u16;
            if req != 0 {
                set.perm.check_perm(euid, egid, req)?;
            }
            return Ok(set.id as usize);
        }
        if key != IPC_PRIVATE && semflg & IPC_CREAT == 0 {
            return Err(ENOENT);
        }
        if nsems == 0 {
            return Err(EINVAL);
        }
        if inner.sem_sets.len() >= SEMMNI {
            return Err(ENOSPC);
        }
        let total_sems: usize = inner.sem_sets.values().map(|s| s.sems.len()).sum();
        if total_sems + nsems as usize > SEMMNS {
            return Err(ENOSPC);
        }
        inner.next_sem_id = inner.next_sem_id.checked_add(1).ok_or(ENOSPC)?;
        let id = inner.next_sem_id;
        let now = now_secs();
        inner.sem_sets.insert(
            id,
            SemSet {
                id,
                perm: IpcPerm {
                    key,
                    uid: euid,
                    gid: egid,
                    cuid: euid,
                    cgid: egid,
                    mode: (semflg & 0o777) as u16,
                    seq: (id as u16) & 0x7fff,
                },
                otime: 0,
                ctime: now,
                sems: vec![SemEntry::default(); nsems as usize],
                undo: BTreeMap::new(),
            },
        );
        Ok(id as usize)
    }

    pub fn read_semops(&self, memory: &Memory, sops: usize, nsops: usize) -> Result<Vec<SemOp>> {
        if nsops == 0 {
            return Err(EINVAL);
        }
        if nsops > SEMOPM {
            return Err(E2BIG);
        }
        let mut raw = Vec::new();
        raw.try_reserve_exact(nsops * 6).map_err(|_| ENOMEM)?;
        raw.resize(nsops * 6, 0);
        memory.read(sops, &mut raw)?;
        let mut ops = Vec::with_capacity(nsops);
        for chunk in raw.as_chunks::<6>().0 {
            ops.push(SemOp {
                num: u16::from_le_bytes([chunk[0], chunk[1]]),
                op: i16::from_le_bytes([chunk[2], chunk[3]]),
                flg: i16::from_le_bytes([chunk[4], chunk[5]]),
            });
        }
        Ok(ops)
    }

    /// 原子尝试执行 `semop`；返回 `Ok(true)` 表示已完成，`Ok(false)` 表示需要阻塞（且未设 `IPC_NOWAIT`）。
    pub fn try_semop(
        &self,
        semid: i32,
        ops: &[SemOp],
        euid: u32,
        egid: u32,
        tgid: usize,
        from_wait: bool,
    ) -> Result<bool> {
        let mut inner = self.inner.borrow_mut();
        let set = inner
            .sem_sets
            .get_mut(&semid)
            .ok_or(if from_wait { EIDRM } else { EINVAL })?;
        let mut need_write = false;
        let mut need_read = false;
        for op in ops {
            if usize::from(op.num) >= set.sems.len() {
                return Err(EFBIG);
            }
            if op.op != 0 {
                need_write = true;
            } else {
                need_read = true;
            }
        }
        let mut req = 0u16;
        if need_read {
            req |= 0o4;
        }
        if need_write {
            req |= 0o2;
        }
        if req != 0 {
            set.perm.check_perm(euid, egid, req)?;
        }

        // 先在临时副本上验证全部操作，保证原子性。
        let mut vals: Vec<i32> = set.sems.iter().map(|s| s.val).collect();
        let mut undo_delta: Vec<i32> = vec![0; set.sems.len()];
        let existing_undo = set.undo.get(&tgid);
        for op in ops {
            let idx = usize::from(op.num);
            let cur = vals[idx];
            if op.op > 0 {
                let next = cur + i32::from(op.op);
                if next > SEMVMX {
                    return Err(ERANGE);
                }
                vals[idx] = next;
                if op.flg & SEM_UNDO != 0 {
                    undo_delta[idx] -= i32::from(op.op);
                }
            } else if op.op == 0 {
                if cur != 0 {
                    if op.flg as usize & IPC_NOWAIT != 0 {
                        return Err(EAGAIN);
                    }
                    return Ok(false);
                }
            } else {
                let dec = -i32::from(op.op);
                if cur < dec {
                    if op.flg as usize & IPC_NOWAIT != 0 {
                        return Err(EAGAIN);
                    }
                    return Ok(false);
                }
                vals[idx] = cur - dec;
                if op.flg & SEM_UNDO != 0 {
                    undo_delta[idx] += dec;
                }
            }
        }
        // 校验 SEM_UNDO 累计调整值不越界。
        for (idx, &delta) in undo_delta.iter().enumerate() {
            if delta != 0 {
                let base = existing_undo.map_or(0, |v| v[idx]);
                let next_adj = base + delta;
                if !(-SEMVMX..=SEMVMX).contains(&next_adj) {
                    return Err(ERANGE);
                }
            }
        }
        // 提交更新。
        for (idx, val) in vals.into_iter().enumerate() {
            if set.sems[idx].val != val || ops.iter().any(|o| usize::from(o.num) == idx) {
                set.sems[idx].val = val;
                set.sems[idx].pid = tgid as i32;
            }
        }
        if undo_delta.iter().any(|&d| d != 0) {
            let entry = set
                .undo
                .entry(tgid)
                .or_insert_with(|| vec![0; set.sems.len()]);
            for (slot, delta) in entry.iter_mut().zip(undo_delta) {
                *slot += delta;
            }
        }
        set.otime = now_secs();
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn semctl(
        &self,
        memory: &Memory,
        semid: i32,
        semnum: i32,
        cmd: usize,
        arg: usize,
        euid: u32,
        egid: u32,
        tgid: usize,
        ncnt: usize,
        zcnt: usize,
    ) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        let cmd = cmd & !0x100;
        match cmd {
            IPC_RMID => {
                let set = inner.sem_sets.get(&semid).ok_or(EINVAL)?;
                if !set.perm.is_owner(euid) {
                    return Err(EPERM);
                }
                inner.sem_sets.remove(&semid);
                Ok(0)
            }
            IPC_STAT => {
                let set = inner.sem_sets.get(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(euid, egid, 0o4)?;
                memory.write(arg, &set.encode_ds())?;
                Ok(0)
            }
            SEM_STAT | SEM_STAT_ANY => {
                let idx = usize::try_from(semid).map_err(|_| EINVAL)?;
                let set = inner.sem_sets.values().nth(idx).ok_or(EINVAL)?;
                if cmd == SEM_STAT {
                    set.perm.check_perm(euid, egid, 0o4)?;
                }
                memory.write(arg, &set.encode_ds())?;
                Ok(set.id as usize)
            }
            IPC_SET => {
                let mut raw = [0u8; 48];
                memory.read(arg, &mut raw)?;
                let set = inner.sem_sets.get_mut(&semid).ok_or(EINVAL)?;
                if !set.perm.is_owner(euid) {
                    return Err(EPERM);
                }
                set.perm.uid = u32::from_le_bytes(raw[4..8].try_into().unwrap());
                set.perm.gid = u32::from_le_bytes(raw[8..12].try_into().unwrap());
                set.perm.mode = u32::from_le_bytes(raw[20..24].try_into().unwrap()) as u16 & 0o777;
                set.ctime = now_secs();
                Ok(0)
            }
            IPC_INFO | SEM_INFO => {
                let mut raw = [0u8; 40];
                let (usz, aem) = if cmd == SEM_INFO {
                    let sets = inner.sem_sets.len() as i32;
                    let total: i32 = inner.sem_sets.values().map(|s| s.sems.len() as i32).sum();
                    (sets, total)
                } else {
                    (20, SEMVMX)
                };
                raw[0..4].copy_from_slice(&(SEMMNI as i32).to_le_bytes()); // semmap
                raw[4..8].copy_from_slice(&(SEMMNI as i32).to_le_bytes()); // semmni
                raw[8..12].copy_from_slice(&(SEMMNS as i32).to_le_bytes()); // semmns
                raw[12..16].copy_from_slice(&(SEMMNS as i32).to_le_bytes()); // semmnu
                raw[16..20].copy_from_slice(&(SEMMSL as i32).to_le_bytes()); // semmsl
                raw[20..24].copy_from_slice(&(SEMOPM as i32).to_le_bytes()); // semopm
                raw[24..28].copy_from_slice(&(SEMOPM as i32).to_le_bytes()); // semume
                raw[28..32].copy_from_slice(&usz.to_le_bytes()); // semusz
                raw[32..36].copy_from_slice(&SEMVMX.to_le_bytes()); // semvmx
                raw[36..40].copy_from_slice(&aem.to_le_bytes()); // semaem
                memory.write(arg, &raw)?;
                Ok(inner.sem_sets.len().saturating_sub(1))
            }
            SEM_GETVAL | SEM_GETPID | SEM_GETNCNT | SEM_GETZCNT => {
                let set = inner.sem_sets.get(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(euid, egid, 0o4)?;
                let idx = usize::try_from(semnum).map_err(|_| EINVAL)?;
                let sem = set.sems.get(idx).ok_or(EINVAL)?;
                Ok(match cmd {
                    SEM_GETVAL => sem.val as usize,
                    SEM_GETPID => sem.pid as usize,
                    SEM_GETNCNT => ncnt,
                    _ => zcnt,
                })
            }
            SEM_SETVAL => {
                let val = arg as i32;
                if !(0..=SEMVMX).contains(&val) {
                    return Err(ERANGE);
                }
                let set = inner.sem_sets.get_mut(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(euid, egid, 0o2)?;
                let idx = usize::try_from(semnum).map_err(|_| EINVAL)?;
                let sem = set.sems.get_mut(idx).ok_or(EINVAL)?;
                sem.val = val;
                sem.pid = tgid as i32;
                for u in set.undo.values_mut() {
                    u[idx] = 0;
                }
                set.ctime = now_secs();
                Ok(0)
            }
            SEM_GETALL => {
                let set = inner.sem_sets.get(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(euid, egid, 0o4)?;
                let mut out = Vec::with_capacity(set.sems.len() * 2);
                for s in &set.sems {
                    out.extend_from_slice(&(s.val as u16).to_le_bytes());
                }
                memory.write(arg, &out)?;
                Ok(0)
            }
            SEM_SETALL => {
                let set = inner.sem_sets.get_mut(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(euid, egid, 0o2)?;
                let mut raw = vec![0u8; set.sems.len() * 2];
                memory.read(arg, &mut raw)?;
                let mut vals = Vec::with_capacity(set.sems.len());
                for chunk in raw.as_chunks::<2>().0 {
                    let v = u16::from_le_bytes([chunk[0], chunk[1]]) as i32;
                    if v > SEMVMX {
                        return Err(ERANGE);
                    }
                    vals.push(v);
                }
                for (sem, val) in set.sems.iter_mut().zip(vals) {
                    sem.val = val;
                    sem.pid = tgid as i32;
                }
                set.undo.clear();
                set.ctime = now_secs();
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }

    /// 进程退出时应用其登记的所有 `SEM_UNDO` 调整值。
    pub fn on_process_exit(&self, tgid: usize) {
        let mut inner = self.inner.borrow_mut();
        for set in inner.sem_sets.values_mut() {
            if let Some(adjusts) = set.undo.remove(&tgid) {
                for (sem, adj) in set.sems.iter_mut().zip(adjusts) {
                    if adj != 0 {
                        sem.val = (sem.val + adj).clamp(0, SEMVMX);
                    }
                }
            }
        }
    }
}
