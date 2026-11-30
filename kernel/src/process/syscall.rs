//! RISC-V Linux 系统调用分派。阻塞时保留 ecall，唤醒后重新验证参数与资源。
use super::{
    Action, Pending, Scheduler, Task, Wait,
    abi::{self, nr},
    error::*,
    fd::{NONBLOCK, OpenFile, PIPE_BUF},
    files::Info,
    load_program,
};
use crate::hal;
use alloc::{borrow::Cow, rc::Rc, vec::Vec};
use core::cell::RefCell;

impl Scheduler {
    pub(super) fn syscall(
        &mut self,
        task: &mut Task,
        number: usize,
        args: [usize; 6],
    ) -> Result<Action> {
        let [a, b, c, d, e, f] = args;
        let result = match number {
            nr::GETCWD => {
                // getcwd
                let len = task.cwd.len() + 1;
                if len > b {
                    return Err(ERANGE);
                }
                let mem = task.memory.borrow();
                mem.check(a, len, true)?;
                mem.write(a, task.cwd.as_bytes())?;
                mem.write(a + len - 1, &[0])?;
                len
            }
            nr::DUP => task.fds.dup(a, 0, false)?,
            nr::DUP3 => task.fds.dup3(a, b, c)?,
            nr::FCNTL => task.fds.fcntl(a, b, c)?,
            nr::IOCTL => {
                task.fds.get(a)?;
                return Err(ENOTTY);
            }
            nr::MKDIRAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                task.files.mkdir(&path, c)?;
                0
            }
            nr::FACCESSAT | nr::FACCESSAT2 => {
                // faccessat / faccessat2
                if c & !7 != 0 || (number == nr::FACCESSAT2 && d != 0) {
                    return Err(EINVAL);
                }
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let info = task.files.info(&path)?;
                if c & 2 != 0 {
                    return Err(EROFS);
                }
                if c & 1 != 0 && info.mode & 0o111 == 0 {
                    return Err(EACCES);
                }
                0
            }
            nr::CHDIR => {
                let path =
                    task.path((-100isize) as usize, &task.memory.borrow().string(a, 4096)?)?;
                if !task.files.info(&path)?.directory() {
                    return Err(ENOTDIR);
                }
                task.cwd = task.files.canonical(&path)?;
                0
            }
            nr::OPENAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                task.fds.open(task.files.as_ref(), &path, c)?
            }
            nr::CLOSE => {
                task.fds.close(a)?;
                0
            }
            nr::PIPE2 => {
                let mem = task.memory.borrow();
                mem.check(a, 8, true)?;
                let [read, write] = task.fds.pipe(b)?;
                mem.write(a, &read.to_le_bytes())?;
                mem.write(a + 4, &write.to_le_bytes())?;
                0
            }
            nr::GETDENTS64 => {
                // getdents64 需要每个目录项的 inode 编号，由完整 VFS 提供。
                task.fds.get(a)?.path()?;
                return Err(EOPNOTSUPP);
            }
            nr::LSEEK => task.fds.get(a)?.seek(b as i64, c)?,
            nr::READ | nr::WRITE => {
                return io(
                    task,
                    a,
                    Cow::Borrowed(&[(b, c)]),
                    number == nr::WRITE,
                    self.timer.frequency,
                );
            }
            nr::READV | nr::WRITEV => {
                task.fds.get(a)?;
                if c > 1024 {
                    return Err(EINVAL);
                }
                let mut vectors = Vec::new();
                vectors.try_reserve_exact(c).map_err(|_| ENOMEM)?;
                for idx in 0..c {
                    let mut pair = [0u8; 16];
                    let ptr = b.checked_add(idx * 16).ok_or(EFAULT)?;
                    task.memory.borrow().read(ptr, &mut pair)?;
                    let addr = usize::from_le_bytes(pair[..8].try_into().unwrap());
                    let len = usize::from_le_bytes(pair[8..].try_into().unwrap());
                    vectors.push((addr, len));
                }
                return io(
                    task,
                    a,
                    Cow::Owned(vectors),
                    number == nr::WRITEV,
                    self.timer.frequency,
                );
            }
            nr::PSELECT6 | nr::PPOLL => {
                return super::poll::start(task, number, args, self.timer.frequency);
            }
            nr::NEWFSTATAT => {
                self.info_at(task, a, b, d)?;
                return Err(EOPNOTSUPP);
            }
            nr::FSTAT => {
                task.fds.get(a)?;
                // fstat 的旧 ABI 无法标记缺失字段；不要伪造磁盘 inode 或链接数。
                return Err(EOPNOTSUPP);
            }
            nr::EXIT | nr::EXIT_GROUP => return Ok(Action::Exit(((a as i32) & 255) << 8)),
            nr::SET_TID_ADDRESS => {
                task.clear_tid = a;
                task.pid
            }
            nr::NANOSLEEP => {
                let mut time = [0u8; 16];
                task.memory.borrow().read(a, &mut time)?;
                let sec = i64::from_le_bytes(time[..8].try_into().unwrap());
                let ns = i64::from_le_bytes(time[8..].try_into().unwrap());
                if sec < 0 || !(0..1_000_000_000).contains(&ns) {
                    return Err(EINVAL);
                }
                let ticks = ((sec as u128 * 1_000_000_000 + ns as u128)
                    * u128::from(self.timer.frequency))
                .div_ceil(1_000_000_000);
                let until =
                    hal::read_time().saturating_add(u64::try_from(ticks).map_err(|_| EINVAL)?);
                return Ok(Action::Block(Wait::Until(until)));
            }
            nr::CLOCK_GETTIME => {
                if matches!(a, 0 | 5) {
                    let ns = super::runtime::realtime_ns().ok_or(ENOSYS)?;
                    time_pair(task, b, ns / 1_000_000_000, ns % 1_000_000_000)?;
                    return Ok(Action::Return(0));
                }
                // CLOCK_MONOTONIC, MONOTONIC_RAW, MONOTONIC_COARSE, BOOTTIME
                let ticks = match a {
                    1 | 4 | 6 | 7 => hal::read_time(),
                    2 | 3 => task.usage.user.saturating_add(task.usage.system),
                    _ => return Err(EINVAL),
                };
                self.write_time(task, b, ticks, 1_000_000_000)?;
                0
            }
            nr::SCHED_YIELD => return Ok(Action::Yield),
            nr::RT_SIGACTION => {
                signal_action(task, a, b, c, d)?;
                0
            }
            nr::RT_SIGPROCMASK => {
                if d != 8 {
                    return Err(EINVAL);
                }
                let mem = task.memory.borrow();
                let old = task.signal_mask;
                let mut new = old;
                if b != 0 {
                    let mut buf = [0u8; 8];
                    mem.read(b, &mut buf)?;
                    let bits = u64::from_le_bytes(buf);
                    new = match a {
                        0 => old | bits,
                        1 => old & !bits,
                        2 => bits,
                        _ => return Err(EINVAL),
                    };
                    new &= !abi::UNMASKABLE_SIGNALS;
                }
                if c != 0 {
                    mem.check(c, 8, true)?;
                    mem.write(c, &old.to_le_bytes())?;
                }
                task.signal_mask = new;
                0
            }
            nr::TIMES => {
                let clock = |ticks: u64| {
                    (u128::from(ticks) * 100 / u128::from(self.timer.frequency)) as u64
                };
                if a != 0 {
                    let times = [
                        task.usage.user,
                        task.usage.system,
                        task.children_usage.user,
                        task.children_usage.system,
                    ]
                    .map(|ticks| clock(ticks).to_le_bytes());
                    task.memory.borrow().write(a, times.as_flattened())?;
                }
                clock(hal::read_time()) as usize
            }
            nr::SETPGID => {
                self.set_group(task, a, b)?;
                0
            }
            nr::GETPGID => {
                let a = usize::try_from(a as i32).map_err(|_| ESRCH)?;
                if a == 0 || a == task.pid {
                    task.group
                } else {
                    self.live()
                        .find(|t| t.pid == a)
                        .map(|t| t.group)
                        .or_else(|| self.zombies.iter().find(|z| z.pid == a).map(|z| z.group))
                        .ok_or(ESRCH)?
                }
            }
            nr::UNAME => {
                let mut data = [0u8; 65 * 6];
                // release 表示 RISC-V Linux 用户 ABI 目标，version 保留 FocOS 自身版本。
                for (i, text) in [
                    "FocOS",
                    "focos",
                    "4.15.0-focos",
                    "FocOS 0.1",
                    hal::MACHINE_NAME,
                    "",
                ]
                .iter()
                .enumerate()
                {
                    data[i * 65..i * 65 + text.len()].copy_from_slice(text.as_bytes());
                }
                task.memory.borrow().write(a, &data)?;
                0
            }
            nr::GETRUSAGE => {
                let usage = match a as isize {
                    0 | 1 => &task.usage,
                    -1 => &task.children_usage,
                    _ => return Err(EINVAL),
                };
                usage.write(&task.memory.borrow(), b, self.timer.frequency)?;
                0
            }
            nr::GETTIMEOFDAY => {
                if a != 0 {
                    let ns = super::runtime::realtime_ns().ok_or(ENOSYS)?;
                    time_pair(task, a, ns / 1_000_000_000, (ns % 1_000_000_000) / 1000)?;
                }
                if b != 0 {
                    task.memory.borrow().write(b, &[0; 8])?;
                }
                0
            }
            nr::GETPID | nr::GETTID => task.pid,
            nr::GETPPID => task.parent,
            nr::GETUID | nr::GETEUID | nr::GETGID | nr::GETEGID => 0, // 启动进程与子进程使用同一组 root UID/GID。
            nr::BRK => task.memory.borrow_mut().brk(a),
            nr::MUNMAP => {
                task.memory.borrow_mut().munmap(a, b)?;
                0
            }
            nr::CLONE => return self.fork(task, args),
            nr::EXECVE => {
                let mem = task.memory.borrow();
                let path = task.path((-100isize) as usize, &mem.string(a, 4096)?)?;
                let mut budget = 0;
                let argv = mem.strings(b, &mut budget)?;
                let env = mem.strings(c, &mut budget)?;
                drop(mem);
                let program = load_program(task.files.clone(), &path, argv, &env)?;
                task.memory = Rc::new(RefCell::new(program.memory));
                task.context = program.context;
                task.files = program.files;
                task.clear_tid = 0;
                task.did_exec = true;
                task.exit_signal = super::SIGCHLD;
                task.signal_actions.retain(|_, action| {
                    action.flags = 0;
                    action.mask = 0;
                    action.handler == 1
                });
                task.fds.on_exec();
                return Ok(Action::Exec);
            }
            nr::MMAP => {
                // 当前支持私有匿名映射。文件映射与共享写回交给完整 VFS。
                if d & abi::MAP_TYPE != abi::MAP_PRIVATE
                    || d & abi::MAP_ANONYMOUS == 0
                    || d & !(abi::MAP_PRIVATE
                        | abi::MAP_ANONYMOUS
                        | abi::MAP_STACK
                        | abi::MAP_NORESERVE)
                        != 0
                    || f != 0
                {
                    return Err(ENOSYS);
                }
                task.memory.borrow_mut().anonymous(a, b, c)?
            }
            nr::MPROTECT => {
                task.memory.borrow_mut().protect(a, b, c)?;
                0
            }
            nr::WAIT4 => return self.wait4(task, args),
            nr::GETRANDOM => {
                if c & !3 != 0 {
                    return Err(EINVAL);
                }
                let mut buffer = [0; 256];
                let n = b.min(buffer.len());
                let mem = task.memory.borrow();
                mem.check(a, n, true)?;
                if n != 0 && !super::runtime::random(&mut buffer[..n]) {
                    return Err(ENOSYS);
                }
                mem.write(a, &buffer[..n])?;
                n
            }
            nr::STATX => {
                // statx 的结果掩码可准确标记启动文件源已提供的字段。
                if d & 0x8000_0000 != 0 || c & 0x6000 == 0x6000 {
                    return Err(EINVAL);
                }
                let info = self.info_at(task, a, b, c & !0x6000)?;
                statx(task, e, info)?;
                0
            }
            _ => return Err(ENOSYS),
        };
        Ok(Action::Return(result))
    }

    fn info_at(&self, task: &Task, dirfd: usize, address: usize, flags: usize) -> Result<Info> {
        const NOFOLLOW: usize = 0x100;
        const EMPTY_PATH: usize = 0x1000;
        if flags & !(NOFOLLOW | 0x800 | EMPTY_PATH) != 0 {
            return Err(EINVAL);
        }
        let name = task.memory.borrow().string(address, 4096)?;
        if name.is_empty() && flags & EMPTY_PATH != 0 {
            return if dirfd as isize == -100 {
                task.files.info(&task.cwd)
            } else {
                Ok(task.fds.get(dirfd)?.info)
            };
        }
        let path = task.path(dirfd, &name)?;
        if flags & NOFOLLOW != 0 {
            task.files.symlink_info(&path)
        } else {
            task.files.info(&path)
        }
    }

    fn set_group(&mut self, task: &mut Task, pid: usize, pgid: usize) -> Result<()> {
        let pid = usize::try_from(pid as i32).map_err(|_| ESRCH)?;
        let pgid = usize::try_from(pgid as i32).map_err(|_| EINVAL)?;
        let pid = if pid == 0 { task.pid } else { pid };
        let group = if pgid == 0 { pid } else { pgid };
        let exists = group == pid
            || group == task.group
            || self.live().any(|t| t.group == group)
            || self.zombies.iter().any(|z| z.group == group);
        let target = if pid == task.pid {
            &mut task.group
        } else {
            let (parent, did_exec, group) = self
                .ready
                .iter_mut()
                .chain(self.blocked.iter_mut().map(|(t, _)| t))
                .find(|t| t.pid == pid)
                .map(|t| (t.parent, t.did_exec, &mut t.group))
                .or_else(|| {
                    self.zombies
                        .iter_mut()
                        .find(|z| z.pid == pid)
                        .map(|z| (z.parent, z.did_exec, &mut z.group))
                })
                .ok_or(ESRCH)?;
            if parent != task.pid {
                return Err(ESRCH);
            }
            if did_exec {
                return Err(EACCES);
            }
            group
        };
        if pid == 1 || !exists {
            return Err(EPERM);
        }
        *target = group;
        Ok(())
    }

    fn write_time(&self, task: &Task, address: usize, ticks: u64, unit: u64) -> Result<()> {
        let freq = self.timer.frequency;
        let mut data = [0u8; 16];
        data[..8].copy_from_slice(&(ticks / freq).to_le_bytes());
        let frac = (u128::from(ticks % freq) * u128::from(unit) / u128::from(freq)) as u64;
        data[8..].copy_from_slice(&frac.to_le_bytes());
        task.memory.borrow().write(address, &data)
    }
}

fn io(
    task: &mut Task,
    fd: usize,
    vectors: Cow<'_, [(usize, usize)]>,
    write: bool,
    frequency: u64,
) -> Result<Action> {
    let file = task.fds.get(fd)?;
    let len = vectors.iter().try_fold(0usize, |n, &(_, size)| {
        n.checked_add(size)
            .filter(|v| *v <= isize::MAX as usize)
            .ok_or(EINVAL)
    })?;
    if write && file.pipe_space().is_some() {
        let op = PipeWrite {
            file: file.clone(),
            vectors: vectors.into_owned(),
            index: 0,
            offset: 0,
            total: len,
            written: 0,
        };
        return Pending::Write(op).start(task, frequency);
    }
    let mem = task.memory.borrow();
    let cap = file.pipe_read_len().unwrap_or(PIPE_BUF).min(len);
    let mut buf = io_buffer(cap)?;
    let mut filled = 0;
    for &(addr, size) in vectors.iter() {
        let n = size.min(cap - filled);
        if write {
            mem.read(addr, &mut buf[filled..filled + n])?;
        } else {
            mem.check(addr, n, true)?;
        }
        filled += n;
        if filled == cap {
            break;
        }
    }
    if !write && len != 0 && !file.read_ready() {
        return if file.flags() & NONBLOCK != 0 {
            Err(EAGAIN)
        } else {
            Ok(Action::Block(Wait::Read(fd)))
        };
    }
    let n = if write {
        file.write(&buf[..filled])?
    } else {
        let n = file.read(&mut buf[..filled])?;
        let mut copied = 0;
        for &(addr, size) in vectors.iter() {
            if copied == n {
                break;
            }
            let count = size.min(n - copied);
            mem.write(addr, &buf[copied..copied + count])?;
            copied += count;
        }
        n
    };
    Ok(Action::Return(n))
}

/// 大写入在内核中保留原始 iovec 和游标。唤醒后只提交尚未写入的字节。
pub(super) struct PipeWrite {
    file: Rc<OpenFile>,
    vectors: Vec<(usize, usize)>,
    index: usize,
    offset: usize,
    total: usize,
    written: usize,
}

fn io_buffer(len: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| ENOMEM)?;
    buf.resize(len, 0);
    Ok(buf)
}

impl PipeWrite {
    pub(super) fn written(&self) -> usize {
        self.written
    }
    pub(super) fn advance(&mut self, task: &mut Task) -> Result<Option<usize>> {
        if self.total == 0 {
            return Ok(Some(0));
        }
        let space = match self.file.pipe_space().expect("pipe writer") {
            Ok(n) => n,
            Err(e) => {
                task.pipe_signal_pending = task.signal_action(super::SIGPIPE as usize).handler != 1;
                return self.partial_or_error(e);
            }
        };
        let nonblocking = self.file.flags() & NONBLOCK != 0;
        let atomic = self.total <= PIPE_BUF;
        if space == 0 || (atomic && space < self.total) {
            return if nonblocking {
                self.partial_or_error(EAGAIN)
            } else {
                Ok(None)
            };
        }
        let limit = space.min(self.total - self.written);
        let mut buf = match io_buffer(limit) {
            Ok(buf) => buf,
            Err(e) => return self.partial_or_error(e),
        };
        let mut n = 0;
        let mem = task.memory.borrow();
        // 按页取数：后续页故障时，大写入可报告已提交前缀，小写入仍整体提交。
        while n < limit {
            let (base, len) = self.vectors[self.index];
            if self.offset == len {
                self.index += 1;
                self.offset = 0;
                continue;
            }
            let copied = base
                .checked_add(self.offset)
                .ok_or(EFAULT)
                .and_then(|addr| {
                    let size = (len - self.offset)
                        .min(limit - n)
                        .min(crate::mm::PAGE_SIZE - addr % crate::mm::PAGE_SIZE);
                    mem.read(addr, &mut buf[n..n + size])?;
                    Ok(size)
                });
            match copied {
                Ok(size) => {
                    n += size;
                    self.offset += size;
                }
                Err(e) => {
                    if !atomic && n != 0 {
                        self.written += self.file.write(&buf[..n])?;
                    }
                    return self.partial_or_error(e);
                }
            }
        }
        self.written += self.file.write(&buf[..n])?;
        Ok((nonblocking || self.written == self.total).then_some(self.written))
    }
    fn partial_or_error(&self, err: isize) -> Result<Option<usize>> {
        if self.written == 0 {
            Err(err)
        } else {
            Ok(Some(self.written))
        }
    }
}

fn time_pair(task: &Task, address: usize, seconds: u64, fraction: u64) -> Result<()> {
    let mut data = [0; 16];
    data[..8].copy_from_slice(&seconds.to_le_bytes());
    data[8..].copy_from_slice(&fraction.to_le_bytes());
    task.memory.borrow().write(address, &data)
}

fn statx(task: &Task, address: usize, info: Info) -> Result<()> {
    let mut data = [0u8; 256];
    // TYPE, MODE, UID, GID, SIZE；Ext4 文件和目录额外提供 ATIME 与 MTIME。
    let mut mask = 0x21bu32;
    if matches!(info.mode & 0o170000, 0o040000 | 0o100000 | 0o120000) {
        mask |= 0x60;
    }
    data[..4].copy_from_slice(&mask.to_le_bytes());
    data[4..8].copy_from_slice(&4096u32.to_le_bytes());
    data[20..24].copy_from_slice(&info.uid.to_le_bytes());
    data[24..28].copy_from_slice(&info.gid.to_le_bytes());
    data[28..30].copy_from_slice(&(info.mode as u16).to_le_bytes());
    data[40..48].copy_from_slice(&info.size.to_le_bytes());
    for (offset, (sec, nsec)) in [(64, info.accessed), (112, info.modified)] {
        data[offset..offset + 8].copy_from_slice(&sec.to_le_bytes());
        data[offset + 8..offset + 12].copy_from_slice(&nsec.to_le_bytes());
    }
    task.memory.borrow().write(address, &data)
}

fn signal_action(
    task: &mut Task,
    signal: usize,
    new: usize,
    old: usize,
    size: usize,
) -> Result<()> {
    if !(1..=64).contains(&signal) || size != 8 {
        return Err(EINVAL);
    }
    let mem = task.memory.borrow();
    let previous = task.signal_action(signal);
    let update = if new == 0 {
        None
    } else {
        if matches!(signal, abi::SIGKILL | abi::SIGSTOP) {
            return Err(EINVAL);
        }
        let mut data = [0; 24];
        mem.read(new, &mut data)?;
        let mut action = hal::UserSignalAction::decode(data);
        // 用户回调及信号帧归 #23。这里只接受默认或忽略处置。
        if action.handler > 1 {
            return Err(ENOSYS);
        }
        // RV64 通用 SA_* 位。没有用户回调时，回调专用标志只参与查询。
        if action.flags & !abi::SUPPORTED_SA_FLAGS != 0 {
            return Err(EOPNOTSUPP);
        }
        action.mask &= !abi::UNMASKABLE_SIGNALS; // SIGKILL / SIGSTOP
        Some(action)
    };
    if old != 0 {
        let bytes = previous.encode();
        mem.check(old, bytes.len(), true)?;
        mem.write(old, &bytes)?;
    }
    if let Some(action) = update {
        if action == hal::UserSignalAction::default() {
            task.signal_actions.remove(&signal);
        } else {
            task.signal_actions.insert(signal, action);
        }
        if signal == super::SIGPIPE as usize && action.handler == 1 {
            task.pipe_signal_pending = false;
        }
    }
    Ok(())
}
