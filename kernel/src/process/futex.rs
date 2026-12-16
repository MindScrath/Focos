//! 单 hart 上，比较用户字与加入等待队列之间不会运行另一个用户线程。
use super::{Action, Scheduler, Task, Wait, error::*, filemap::FilePage, runtime, signal};
use crate::{hal, mm::FrameTracker};
use alloc::rc::Rc;

#[derive(Clone)]
pub(super) enum Key {
    Local(usize, usize),
    File(Rc<FilePage>, usize),
    Anonymous(Rc<FrameTracker>, usize),
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local(a, x), Self::Local(b, y)) => a == b && x == y,
            (Self::File(a, x), Self::File(b, y)) => Rc::ptr_eq(a, b) && x == y,
            (Self::Anonymous(a, x), Self::Anonymous(b, y)) => Rc::ptr_eq(a, b) && x == y,
            _ => false,
        }
    }
}

pub(super) struct FutexWait {
    key: Key,
    bits: u32,
    pub deadline: Option<u64>,
}

fn word(task: &Task, addr: usize) -> Result<u32> {
    let mut buf = [0; 4];
    task.memory.borrow().read(addr, &mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

impl Scheduler {
    fn wake_futex(&mut self, key: &Key, bits: u32, limit: usize) -> usize {
        let mut count = 0;
        let mut i = 0;
        while i < self.blocked.len() && count < limit {
            if matches!(&self.blocked[i].1, Wait::Futex(f) if &f.key==key && f.bits & bits !=0) {
                let (mut task, _) = self.blocked.remove(i);
                task.finish(0);
                self.enqueue_woken(task);
                count += 1;
            } else {
                i += 1;
            }
        }
        count
    }

    pub(super) fn futex(&mut self, task: &Task, args: [usize; 6]) -> Result<Action> {
        const PRIVATE: usize = 128;
        const REALTIME: usize = 256;
        let [addr, op, value, arg4, addr2, value3] = args;
        let command = (op as u32 as usize) & !(PRIVATE | REALTIME);
        let private = op & PRIVATE != 0;
        let realtime = op & REALTIME != 0;
        let mask = if matches!(command, 9 | 10) {
            value3 as u32
        } else {
            u32::MAX
        };
        if realtime && command != 9 {
            return Err(ENOSYS);
        }
        if mask == 0 {
            return Err(EINVAL);
        }
        let m = task.memory.borrow();
        let key = m.futex_key(addr, private)?;
        match command {
            0 | 9 => {
                let now = hal::read_time();
                let deadline = if arg4 == 0 {
                    None
                } else {
                    let ticks = signal::timespec(&m, arg4, self.timer.frequency)?;
                    Some(if command == 0 {
                        now.saturating_add(ticks)
                    } else if realtime {
                        let epoch = runtime::realtime_ns().ok_or(ENOSYS)?;
                        let now_real =
                            (epoch as u128 * self.timer.frequency as u128 / 1_000_000_000) as u64;
                        now.saturating_add(ticks.saturating_sub(now_real))
                    } else {
                        ticks
                    })
                };
                if word(task, addr)? != value as u32 {
                    return Err(EAGAIN);
                }
                if deadline.is_some_and(|t| t <= now) {
                    return Err(ETIMEDOUT);
                }
                Ok(Action::Block(Wait::Futex(FutexWait {
                    key,
                    bits: mask,
                    deadline,
                })))
            }
            1 | 10 => {
                let limit = usize::try_from(value as i32).map_err(|_| EINVAL)?;
                Ok(Action::Return(self.wake_futex(&key, mask, limit)))
            }
            3 | 4 => {
                let limit = usize::try_from(value as i32).map_err(|_| EINVAL)?;
                let max_move = usize::try_from(arg4 as i32).map_err(|_| EINVAL)?;
                let dest = m.futex_key(addr2, private)?;
                if command == 4 && word(task, addr)? != value3 as u32 {
                    return Err(EAGAIN);
                }
                let woke = self.wake_futex(&key, u32::MAX, limit);
                let mut moved = 0;
                for (_, w) in &mut self.blocked {
                    if moved == max_move {
                        break;
                    }
                    if let Wait::Futex(f) = w
                        && f.key == key
                    {
                        f.key = dest.clone();
                        moved += 1;
                    }
                }
                Ok(Action::Return(woke + moved))
            }
            _ => Err(ENOSYS),
        }
    }

    fn wake_word(&mut self, task: &Task, addr: usize) {
        let m = task.memory.borrow();
        if let Ok(key) = m.futex_key(addr, false) {
            let woke = self.wake_futex(&key, u32::MAX, 1);
            if woke == 0
                && let Ok(local) = m.futex_key(addr, true)
                && key != local
            {
                self.wake_futex(&local, u32::MAX, 1);
            }
        }
    }

    pub(super) fn release_thread_words(&mut self, task: &Task) {
        const OWNER_DIED: u32 = 1 << 30;
        const WAITERS: u32 = 1 << 31;
        let m = task.memory.borrow();
        let load = |p| -> Result<usize> {
            let mut b = [0; 8];
            m.read(p, &mut b)?;
            Ok(usize::from_le_bytes(b))
        };
        if task.robust_list != 0 {
            let head = task.robust_list;
            if let Some(offset_addr) = head.checked_add(8)
                && let Some(pending_addr) = head.checked_add(16)
                && let (Ok(mut next), Ok(offset), Ok(pending)) =
                    (load(head), load(offset_addr), load(pending_addr))
            {
                let mut release = |node: usize| {
                    // 带 PI 标记的锁由单独的优先级继承协议处理。
                    if node == 0 || node & 1 != 0 {
                        return;
                    }
                    if let Some(addr) = node.checked_add_signed(offset as isize)
                        && addr.is_multiple_of(4)
                        && let Ok(old) = word(task, addr)
                        && old & !(OWNER_DIED | WAITERS) == task.pid_ns.vpid_of(task.pid) as u32
                        && m.write(addr, &((old & WAITERS) | OWNER_DIED).to_le_bytes())
                            .is_ok()
                        && old & WAITERS != 0
                    {
                        self.wake_word(task, addr);
                    }
                };
                for _ in 0..2048 {
                    if next & !1 == head || next == 0 {
                        break;
                    }
                    let node = next;
                    let Ok(link) = load(node & !1) else {
                        break;
                    };
                    next = link;
                    if node != pending {
                        release(node);
                    }
                }
                release(pending);
            }
        }
        if task.clear_tid != 0 && m.write(task.clear_tid, &0u32.to_le_bytes()).is_ok() {
            self.wake_word(task, task.clear_tid);
        }
    }
}
