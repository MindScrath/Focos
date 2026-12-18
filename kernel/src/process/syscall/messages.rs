//! RV64 msghdr 占 56 字节，mmsghdr 的返回长度位于偏移 56，步长为 64。
use super::*;

const PEEK: usize = 2;
const TRUNC: usize = 0x20;
const EMSGSIZE: isize = 90;
const WAITFORONE: usize = 0x10000;

/// 保存打开文件和批次进度，阻塞重试时只访问下一条消息。
pub(crate) struct Messages {
    file: alloc::rc::Rc<OpenFile>,
    recv: bool,
    batch: bool,
    base: usize,
    flags: usize,
    limit: usize,
    time: usize,
    timeout: Option<u64>,
    pub(crate) deadline: Option<u64>,
    pub(crate) done: usize,
}

impl Scheduler {
    pub(super) fn socket_messages(
        &self,
        task: &mut Task,
        nr: usize,
        [fd, base, count, options, time, _]: [usize; 6],
    ) -> Result<Action> {
        let recv = matches!(nr, nr::RECVMSG | nr::RECVMMSG);
        let batch = matches!(nr, nr::SENDMMSG | nr::RECVMMSG);
        let flags = if batch { options } else { count };
        let file = task.fds.get(fd)?;
        let socket = if file.is_socket_pair() {
            None
        } else {
            Some(file.socket()?)
        };
        let freq = self.timer.frequency;
        let now = hal::read_time();
        let timeout = if nr == nr::RECVMMSG && time != 0 {
            let mem = task.memory.borrow();
            let ticks = super::super::signal::timespec(&mem, time, freq)?;
            mem.check(time, 16, true)?;
            Some(now.saturating_add(ticks))
        } else {
            None
        };
        let limit = if batch {
            (count as u32 as usize).min(1024)
        } else {
            1
        };
        let deadline = socket
            .filter(|_| recv)
            .and_then(|s| s.recv_timeout_ticks.get())
            .map(|ticks| now.saturating_add(ticks))
            .into_iter()
            .chain(timeout)
            .min();
        Pending::Messages(Messages {
            file,
            recv,
            batch,
            base,
            flags,
            limit,
            time,
            timeout,
            deadline,
            done: 0,
        })
        .start(task, freq)
    }
}

impl Messages {
    pub(crate) fn external_wakeup(&self) -> bool {
        self.deadline.is_some() || self.file.has_external_wakeup()
    }
    fn one(&self, mem: &Memory) -> Result<(usize, bool)> {
        let addr = self.base.checked_add(self.done * 64).ok_or(EFAULT)?;
        if self.batch {
            mem.check(addr.checked_add(56).ok_or(EFAULT)?, 4, true)?;
        }
        let (n, short_send) = transfer(&self.file, mem, addr, self.recv, self.flags)?;
        if self.batch {
            mem.write(addr + 56, &(n as u32).to_le_bytes())?;
        }
        Ok((n, short_send))
    }
    pub(crate) fn advance(&mut self, task: &mut Task, freq: u64) -> Result<Option<usize>> {
        let mem = task.memory.borrow();
        while self.done < self.limit {
            match self.one(&mem) {
                Ok((n, _)) if !self.batch => return Ok(Some(n)),
                Ok((n, short_send)) => {
                    self.done += 1;
                    // 流式短写后停止，不能把下一条消息插到尚未发送的尾部之前。
                    if short_send {
                        break;
                    }
                    if self.recv
                        && n == 0
                        && (self.file.is_socket_pair() || self.file.socket()?.is_tcp())
                    {
                        break;
                    }
                    if self.timeout.is_some_and(|d| hal::read_time() >= d) {
                        break;
                    }
                }
                Err(EAGAIN)
                    if self.flags & MSG_DONTWAIT == 0
                        && self.file.flags() & NONBLOCK == 0
                        && (self.done == 0 || (self.recv && self.flags & WAITFORONE == 0))
                        && self.deadline.is_none_or(|d| hal::read_time() < d)
                        && (self.recv
                            || self.file.is_socket_pair()
                            || self.file.socket()?.is_tcp()) =>
                {
                    return Ok(None);
                }
                Err(_) if self.done > 0 => break,
                Err(e) => return Err(e),
            }
        }
        if let Some(deadline) = self.timeout {
            let remaining = deadline.saturating_sub(hal::read_time());
            mem.write(
                self.time,
                &super::super::signal::pair(remaining, 1_000_000_000, freq),
            )?;
        }
        Ok(Some(self.done))
    }
}

fn transfer(
    file: &OpenFile,
    mem: &Memory,
    addr: usize,
    recv: bool,
    flags: usize,
) -> Result<(usize, bool)> {
    let mut hdr = [0; 56];
    mem.read(addr, &mut hdr)?;
    let word = |off: usize| usize::from_le_bytes(hdr[off..off + 8].try_into().unwrap());
    let (name, namelen, ptr, count, control) = (
        word(0),
        word(8) as u32 as usize,
        word(16),
        word(24),
        word(40),
    );
    if name != 0 && namelen > i32::MAX as usize {
        return Err(EINVAL);
    }
    if count > 1024 {
        return Err(EMSGSIZE);
    }
    if (!recv && control != 0) || flags & 1 != 0 {
        return Err(EOPNOTSUPP);
    }
    let vecs = read_iovecs(mem, ptr, count)?;
    let total = vecs.iter().try_fold(0usize, |sum, (_, len)| {
        sum.checked_add(*len)
            .filter(|v| *v <= isize::MAX as usize)
            .ok_or(EMSGSIZE)
    })?;
    let socket = if file.is_socket_pair() {
        None
    } else {
        Some(file.socket()?)
    };
    let datagram = socket.is_some_and(|s| !s.is_tcp());
    let limit = if datagram { 16384 } else { SOCKET_IO_MAX };
    if datagram && !recv && total > limit {
        return Err(EMSGSIZE);
    }
    let mut data = io_buffer(total.min(limit))?;
    if !recv {
        let mut used = 0;
        for (start, len) in vecs {
            let n = len.min(data.len() - used);
            if n > 0 {
                mem.read(start, &mut data[used..used + n])?;
                used += n;
            }
            if used == data.len() {
                break;
            }
        }
        let Some(s) = socket else {
            return file.write(&data).map(|n| (n, n < total));
        };
        let to = if name != 0 && namelen != 0 {
            let (ip, port) = sockaddr(mem, name, namelen)?;
            Some(crate::net::IpEndpoint::new(ip, port))
        } else {
            None
        };
        return s.write(&data, to).map(|n| (n, n < total));
    }
    mem.check(addr + 8, 4, true)?;
    mem.check(addr + 40, 12, true)?;
    check_iovecs_slice(mem, &vecs, 0, data.len())?;
    let peek = flags & PEEK != 0;
    let (n, from, full) = if let Some(s) = socket {
        if s.is_listener() {
            return Err(crate::net::ENOTCONN);
        }
        sockaddr_output(mem, name, addr + 8, s)?;
        s.recv_message(&mut data, peek)?
    } else {
        let n = if peek {
            file.peek_pair(&mut data)?
        } else {
            file.read(&mut data)?
        };
        (n, None, n)
    };
    write_iovecs_slice(mem, &vecs, 0, &data[..n])?;
    if name != 0
        && let Some(ep) = from
    {
        write_sockaddr(mem, name, namelen, addr + 8, ep)?;
    } else {
        mem.write(addr + 8, &[0; 4])?;
    }
    mem.write(addr + 40, &[0; 8])?;
    let out_flags = if n < full { TRUNC as u32 } else { 0 };
    mem.write(addr + 48, &out_flags.to_le_bytes())?;
    Ok((if flags & TRUNC != 0 { full } else { n }, false))
}
