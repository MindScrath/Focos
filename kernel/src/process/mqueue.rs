//! POSIX 消息队列。名字归 IPC 空间，unlink 不影响已打开的队列。
use super::{
    Action, Scheduler, Task, Wait,
    abi::{self, nr},
    error::*,
    fd::{NONBLOCK, OpenFile},
    runtime, signal,
};
use alloc::{
    rc::{Rc, Weak},
    string::String,
    vec::Vec,
};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

pub(super) type Queue = Rc<RefCell<State>>;
static NEXT: AtomicU64 = AtomicU64::new(1);
static RESERVED: AtomicUsize = AtomicUsize::new(0);
const EMSGSIZE: isize = 90;
struct Notify {
    target: Weak<RefCell<signal::GroupSignals>>,
    sig: usize,
    value: usize,
}
pub(super) struct State {
    pub name: String,
    pub ino: u64,
    pub events: (u64, u64),
    uid: u32,
    gid: u32,
    mode: u16,
    max: usize,
    size: usize,
    entries: Vec<(u32, Vec<u8>)>,
    notify: Option<Notify>,
    charge: usize,
}
impl Drop for State {
    fn drop(&mut self) {
        RESERVED.fetch_sub(self.charge, Ordering::Relaxed);
    }
}
impl State {
    pub fn ready(&self, send: bool) -> bool {
        if send {
            self.entries.len() < self.max
        } else {
            !self.entries.is_empty()
        }
    }
    fn open(
        task: &Task,
        addr: usize,
        flags: usize,
        mode: usize,
        attr: usize,
        unlink: bool,
    ) -> Result<usize> {
        let name = task.memory.borrow().string(addr, 256)?;
        if name.is_empty() {
            return Err(if !unlink && flags & 0x40 != 0 {
                EINVAL
            } else {
                ENOENT
            });
        }
        if name.contains('/') {
            return Err(EACCES);
        }
        let mut ns = task.ipc_ns.borrow_mut();
        let uid = task.creds.fsuid;
        if unlink {
            let q = ns.queues.get(&name).ok_or(ENOENT)?;
            if uid != q.borrow().uid && uid != 0 {
                return Err(EPERM);
            }
            ns.queues.remove(&name);
            return Ok(0);
        }
        let access = match flags & 3 {
            0 => 4,
            1 => 2,
            2 => 6,
            _ => return Err(EINVAL),
        };
        let create = flags & 0x40 != 0;
        let q = if let Some(q) = ns.queues.get(&name) {
            if create && flags & 0x80 != 0 {
                return Err(EEXIST);
            }
            let st = q.borrow();
            let shift = if uid == st.uid {
                6
            } else if task.creds.in_fs_group(st.gid) {
                3
            } else {
                0
            };
            if uid != 0 && (st.mode >> shift) & access != access {
                return Err(EACCES);
            }
            q.clone()
        } else {
            if !create {
                return Err(ENOENT);
            }
            let (max, size) = if attr == 0 {
                (10, 8192)
            } else {
                let mut raw = [0; 64];
                task.memory.borrow().read(attr, &mut raw)?;
                (
                    usize::from_le_bytes(raw[8..16].try_into().unwrap()),
                    usize::from_le_bytes(raw[16..24].try_into().unwrap()),
                )
            };
            if !(1..=65536).contains(&max)
                || !(1..=16777216).contains(&size)
                || ((max > 10 || size > 8192) && !task.has_init_cap(abi::CAP_SYS_RESOURCE))
            {
                return Err(EINVAL);
            }
            if ns.queues.len() >= ns.queues_max.unwrap_or(256) {
                return Err(ENOSPC);
            }
            // 跨命名空间计入已 unlink 的队列，限制内核堆占用。
            let charge = 512 + max * (size.next_power_of_two() + 64);
            RESERVED
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n + charge <= 8 * 1024 * 1024).then_some(n + charge)
                })
                .map_err(|_| ENOSPC)?;
            Rc::new(RefCell::new(Self {
                name: name.clone(),
                ino: NEXT.fetch_add(1, Ordering::Relaxed),
                events: (0, 0),
                uid,
                gid: task.creds.fsgid,
                mode: ((mode & !task.fs_context.borrow().umask) & 0o777) as u16,
                max,
                size,
                entries: Vec::new(),
                notify: None,
                charge,
            }))
        };
        let fd = task
            .fds
            .install_existing(OpenFile::new_mq(q.clone(), q.borrow().mode, flags), true)?;
        ns.queues.entry(name).or_insert(q);
        Ok(fd)
    }
    fn attrs(&self, task: &Task, file: &OpenFile, new: usize, old: usize) -> Result<()> {
        let mem = task.memory.borrow();
        let mut raw = [0; 64];
        let flags = if new != 0 {
            mem.read(new, &mut raw)?;
            let flags = usize::from_le_bytes(raw[..8].try_into().unwrap());
            if flags & !NONBLOCK != 0 {
                return Err(EINVAL);
            }
            flags
        } else {
            0
        };
        if old != 0 {
            raw.fill(0);
            for (chunk, n) in raw.as_chunks_mut::<8>().0.iter_mut().zip([
                file.flags() & NONBLOCK,
                self.max,
                self.size,
                self.entries.len(),
            ]) {
                chunk.copy_from_slice(&n.to_le_bytes());
            }
            mem.write(old, &raw)?;
        }
        if new != 0 {
            file.set_flags(flags)
        }
        Ok(())
    }
    pub(super) fn cancel(&mut self, task: &Task) {
        if self
            .notify
            .as_ref()
            .is_some_and(|n| n.target.ptr_eq(&Rc::downgrade(&task.group_signals)))
        {
            self.notify = None
        }
    }
    fn notification(task: &Task, addr: usize) -> Result<Option<Notify>> {
        if addr == 0 {
            return Ok(None);
        }
        let mut raw = [0; 64];
        task.memory.borrow().read(addr, &mut raw)?;
        let value = usize::from_le_bytes(raw[..8].try_into().unwrap());
        let sig = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
        let sig = match u32::from_le_bytes(raw[12..16].try_into().unwrap()) {
            0 if (1..=64).contains(&sig) => sig,
            1 => 0,
            2 => return Err(EOPNOTSUPP),
            _ => return Err(EINVAL),
        };
        Ok(Some(Notify {
            target: Rc::downgrade(&task.group_signals),
            sig,
            value,
        }))
    }
}

impl Scheduler {
    pub(super) fn mqueue(
        &self,
        task: &Task,
        nr: usize,
        [fd, buf, len, prio, time, _]: [usize; 6],
    ) -> Result<Action> {
        if matches!(nr, nr::MQ_OPEN | nr::MQ_UNLINK) {
            return State::open(task, fd, buf, len, prio, nr == nr::MQ_UNLINK).map(Action::Return);
        }
        let notify = if nr == nr::MQ_NOTIFY {
            State::notification(task, buf)?
        } else {
            None
        };
        let file = task.fds.get(fd)?;
        let queue = file.mq()?;
        let mut q = queue.borrow_mut();
        match nr {
            nr::MQ_NOTIFY => {
                if notify.is_none() {
                    q.cancel(task)
                } else if q
                    .notify
                    .as_ref()
                    .is_some_and(|n| n.target.strong_count() != 0)
                {
                    return Err(EBUSY);
                } else {
                    q.notify = notify
                }
                return Ok(Action::Return(0));
            }
            nr::MQ_GETSETATTR => return q.attrs(task, &file, buf, len).map(|_| Action::Return(0)),
            nr::MQ_TIMEDSEND | nr::MQ_TIMEDRECEIVE => {}
            _ => return Err(ENOSYS),
        }
        let send = nr == nr::MQ_TIMEDSEND;
        if send && prio >= 32768 {
            return Err(EINVAL);
        }
        if (send && !file.can_write()) || (!send && !file.can_read()) {
            return Err(EBADF);
        }
        if (send && len > q.size) || (!send && len < q.size) {
            return Err(EMSGSIZE);
        }
        let deadline = if time == 0 {
            None
        } else {
            let mut raw = [0; 16];
            task.memory.borrow().read(time, &mut raw)?;
            let ns = abi::Timespec::from_bytes(&raw)
                .checked_nonneg_ns()
                .ok_or(EINVAL)?;
            let left = ns.saturating_sub(runtime::realtime_ns().ok_or(EIO)?);
            let ticks = (left as u128 * self.timer.frequency as u128).div_ceil(1_000_000_000);
            Some(crate::hal::read_time().saturating_add(ticks.min(u64::MAX as u128) as u64))
        };
        if !q.ready(send) {
            if file.flags() & NONBLOCK != 0 {
                return Err(EAGAIN);
            }
            if deadline.is_some_and(|d| crate::hal::read_time() >= d) {
                return Err(ETIMEDOUT);
            }
            drop(q);
            return Ok(Action::Block(Wait::Mq {
                queue,
                send,
                deadline,
            }));
        }
        let mem = task.memory.borrow();
        if send {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(len).map_err(|_| ENOMEM)?;
            bytes.resize(len, 0);
            mem.read(buf, &mut bytes)?;
            // 同优先级新消息排在旧消息之前，从尾部取最早的最高优先级消息。
            let index = q.entries.partition_point(|(p, _)| *p < prio as u32);
            q.entries.try_reserve(1).map_err(|_| ENOMEM)?;
            q.entries.insert(index, (prio as u32, bytes));
            q.events.0 = q.events.0.wrapping_add(1);
            if q.entries.len()==1 && !self.blocked.iter().any(|(_,w)|matches!(w,Wait::Mq{queue:other,send:false,..} if Rc::ptr_eq(other,&queue)))
                && let Some(n)=q.notify.take() && n.sig!=0 && let Some(group)=n.target.upgrade()
                && let Some(target)=self.live().chain(core::iter::once(task)).find(|t|Rc::ptr_eq(&group,&t.group_signals)){
                let _=target.queue_group_signal(signal::Info::message(n.sig,target.pid_ns.vpid_of(task.tgid),target.user_ns.kuid_to_ns(task.creds.uid),n.value));
            }
            Ok(Action::Return(0))
        } else {
            let (p, bytes) = q.entries.last().ok_or(EAGAIN)?;
            let size = bytes.len();
            if prio != 0 {
                mem.write(prio, &p.to_le_bytes())?
            }
            mem.write(buf, bytes)?;
            q.entries.pop();
            q.events.1 = q.events.1.wrapping_add(1);
            Ok(Action::Return(size))
        }
    }
}
