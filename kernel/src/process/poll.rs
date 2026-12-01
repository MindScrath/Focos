//! ppoll/pselect6 共享文件就绪状态。阻塞时保存兴趣集合和绝对期限。
use super::{
    Action, Pending, Task,
    error::*,
    fd::{FD_LIMIT, Fds},
    memory::Memory,
};
use crate::hal;
use alloc::vec::Vec;

pub(super) const IN: i16 = 1;
const PRI: i16 = 2;
pub(super) const OUT: i16 = 4;
pub(super) const ERR: i16 = 8;
pub(super) const HUP: i16 = 16;
const NVAL: i16 = 32;
pub(super) const RDNORM: i16 = 64;
pub(super) const WRNORM: i16 = 256;
const SET_EVENTS: [i16; 3] = [IN, OUT, PRI];
const EMPTY_SET: [u8; FD_LIMIT / 8] = [0; FD_LIMIT / 8];

struct Interest {
    fd: i32,
    events: i16,
    returned: i16,
}

enum Output {
    Poll(usize),
    Select { addresses: [usize; 3], bytes: usize },
}

pub(super) struct WaitSet {
    entries: Vec<Interest>,
    output: Output,
    timeout: Option<(usize, u64)>,
    saved_mask: Option<u64>,
}

pub(super) fn start(
    task: &mut Task,
    number: usize,
    args: [usize; 6],
    frequency: u64,
) -> Result<Action> {
    let [a, b, c, d, e, f] = args;
    let mem = task.memory.borrow();
    let (entries, output, time, mask_ptr, mask_len) = if number == super::abi::nr::PPOLL {
        (poll_fds(&mem, a, b)?, Output::Poll(a), c, d, e)
    } else {
        let (entries, output) = select_fds(&mem, a, [b, c, d])?;
        let mut packed = [0; 16];
        if f != 0 {
            mem.read(f, &mut packed)?;
        }
        (
            entries,
            output,
            e,
            usize::from_le_bytes(packed[..8].try_into().unwrap()),
            usize::from_le_bytes(packed[8..].try_into().unwrap()),
        )
    };
    let timeout = if time == 0 {
        None
    } else {
        let mut buf = [0; 16];
        mem.read(time, &mut buf)?;
        let sec = i64::from_le_bytes(buf[..8].try_into().unwrap());
        let ns = i64::from_le_bytes(buf[8..].try_into().unwrap());
        if sec < 0 || !(0..1_000_000_000).contains(&ns) {
            return Err(EINVAL);
        }
        let ticks = sec as u128 * u128::from(frequency)
            + (ns as u128 * u128::from(frequency)).div_ceil(1_000_000_000);
        Some((
            time,
            hal::read_time().saturating_add(u64::try_from(ticks).unwrap_or(u64::MAX)),
        ))
    };
    let mut saved_mask = None;
    if mask_ptr != 0 {
        if mask_len != 8 {
            return Err(EINVAL);
        }
        let mut buf = [0; 8];
        mem.read(mask_ptr, &mut buf)?;
        let mask = u64::from_le_bytes(buf) & !super::abi::UNMASKABLE_SIGNALS;
        saved_mask = Some(core::mem::replace(&mut task.signal_mask, mask));
    }
    drop(mem);
    Pending::Poll(WaitSet {
        entries,
        output,
        timeout,
        saved_mask,
    })
    .start(task, frequency)
}

fn poll_fds(mem: &Memory, base: usize, count: usize) -> Result<Vec<Interest>> {
    if count > FD_LIMIT {
        return Err(EINVAL);
    }
    mem.check(base, count * 8, true)?;
    let mut entries = Vec::new();
    entries.try_reserve_exact(count).map_err(|_| ENOMEM)?;
    for i in 0..count {
        let mut buf = [0; 8];
        mem.read(base + i * 8, &mut buf)?;
        entries.push(Interest {
            fd: i32::from_le_bytes(buf[..4].try_into().unwrap()),
            events: i16::from_le_bytes(buf[4..6].try_into().unwrap()),
            returned: 0,
        });
    }
    Ok(entries)
}

fn select_fds(
    mem: &Memory,
    count: usize,
    addresses: [usize; 3],
) -> Result<(Vec<Interest>, Output)> {
    if count > FD_LIMIT {
        return Err(EINVAL);
    }
    let bytes = count.div_ceil(64) * 8;
    let mut sets = [EMPTY_SET; 3];
    for (set, base) in sets.iter_mut().zip(addresses) {
        if base != 0 {
            mem.check(base, bytes, true)?;
            mem.read(base, &mut set[..bytes])?;
        }
    }
    let mut entries = Vec::new();
    for fd in 0..count {
        let mut events = 0;
        for (set, flag) in sets.iter().zip(SET_EVENTS) {
            if set[fd / 8] & (1 << (fd % 8)) != 0 {
                events |= flag;
            }
        }
        if events != 0 {
            entries.try_reserve(1).map_err(|_| ENOMEM)?;
            entries.push(Interest {
                fd: fd as i32,
                events,
                returned: 0,
            });
        }
    }
    Ok((entries, Output::Select { addresses, bytes }))
}

impl WaitSet {
    pub(super) fn external_wakeup(&self, fds: &Fds) -> bool {
        self.deadline().is_some()
            || self.entries.iter().any(|e| {
                e.events & (IN | RDNORM) != 0
                    && fds.get(e.fd as usize).is_ok_and(|f| f.is_console_input())
            })
    }
    fn write_timeout(&self, mem: &Memory, now: u64, frequency: u64) -> Result<()> {
        if let Some((addr, deadline)) = self.timeout {
            let left = deadline.saturating_sub(now);
            let ns = u128::from(left % frequency) * 1_000_000_000 / u128::from(frequency);
            let words = [(left / frequency).to_le_bytes(), (ns as u64).to_le_bytes()];
            // Linux 原始系统调用尽可能写回剩余时长；只读的 timeout 仍可作为输入。
            if mem.check(addr, 16, true).is_ok() {
                mem.write(addr, words.as_flattened())?;
            }
        }
        Ok(())
    }

    pub(super) fn interrupt(&mut self, task: &mut Task, frequency: u64) -> Result<()> {
        task.restore_mask = self.saved_mask.take();
        self.write_timeout(&task.memory.borrow(), hal::read_time(), frequency)
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.timeout.map(|(_, d)| d)
    }

    fn scan(&mut self, fds: &Fds) -> Result<usize> {
        let mut count = 0;
        for entry in &mut self.entries {
            let ready = if entry.fd < 0 {
                0
            } else {
                fds.get(entry.fd as usize)
                    .map_or(NVAL, |f| f.poll_events(entry.events))
            };
            match self.output {
                Output::Poll(_) => {
                    entry.returned = ready;
                    count += usize::from(ready != 0);
                }
                Output::Select { .. } => {
                    if ready & NVAL != 0 {
                        return Err(EBADF);
                    }
                    let mut sets = ready & (IN | OUT | PRI);
                    if ready & (HUP | ERR) != 0 {
                        sets |= IN;
                    }
                    if ready & ERR != 0 {
                        sets |= OUT;
                    }
                    entry.returned = sets & entry.events;
                    count += entry.returned.count_ones() as usize;
                }
            }
        }
        Ok(count)
    }

    fn copy_result(&self, mem: &Memory) -> Result<()> {
        match self.output {
            Output::Poll(base) => {
                for (i, entry) in self.entries.iter().enumerate() {
                    mem.write(base + i * 8 + 6, &entry.returned.to_le_bytes())?;
                }
            }
            Output::Select { addresses, bytes } => {
                let mut sets = [EMPTY_SET; 3];
                for entry in &self.entries {
                    let fd = entry.fd as usize;
                    for (set, flag) in sets.iter_mut().zip(SET_EVENTS) {
                        if entry.returned & flag != 0 {
                            set[fd / 8] |= 1 << (fd % 8);
                        }
                    }
                }
                for (set, base) in sets.iter().zip(addresses) {
                    if base != 0 {
                        mem.write(base, &set[..bytes])?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn advance(&mut self, task: &mut Task, frequency: u64) -> Result<Option<usize>> {
        let count = self.scan(&task.fds);
        let now = hal::read_time();
        if count == Ok(0) && self.deadline().is_none_or(|d| now < d) {
            return Ok(None);
        }
        if let Some(mask) = self.saved_mask {
            task.signal_mask = mask;
        }
        let mem = task.memory.borrow();
        self.write_timeout(&mem, now, frequency)?;
        let count = count?;
        self.copy_result(&mem)?;
        Ok(Some(count))
    }
}
