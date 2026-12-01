//! RISC-V Linux 系统调用分派。阻塞时保留 ecall，唤醒后重新验证参数与资源。
use super::{
    Action, Pending, Scheduler, Task, Wait,
    abi::{self, nr},
    error::*,
    fd::{NONBLOCK, OpenFile, PIPE_BUF},
    load_program,
    memory::Memory,
};
use crate::block::ArcBlockDevice;
use crate::fs::{
    Ext4Filesystem, Ext4Fs, Fat32Filesystem, Fat32Fs, FsError, Metadata, NodeKind, OpenFlags,
    SeekFrom,
};
use crate::hal;
use alloc::{borrow::Cow, rc::Rc, sync::Arc, vec::Vec};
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
                let cwd = task.cwd.directory_path().map_err(FsError::to_errno)?;
                let len = cwd.len() + 1;
                if len > b {
                    return Err(ERANGE);
                }
                let mem = task.memory.borrow();
                mem.check(a, len, true)?;
                mem.write(a, cwd.as_bytes())?;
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
                task.files
                    .vfs
                    .mkdir("/", &path, (c & !task.umask & 0o7777) as u16)
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::UNLINKAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                match c {
                    0 => task.files.vfs.unlink("/", &path),
                    0x200 => task.files.vfs.rmdir("/", &path),
                    _ => return Err(EINVAL),
                }
                .map_err(FsError::to_errno)?;
                0
            }
            nr::RENAMEAT | nr::RENAMEAT2 | nr::LINKAT => {
                const AT_SYMLINK_FOLLOW: usize = 0x400;
                if number == nr::LINKAT && e & !AT_SYMLINK_FOLLOW != 0 {
                    return Err(if e == 0x1000 { EOPNOTSUPP } else { EINVAL });
                }
                if number == nr::RENAMEAT2 && e != 0 {
                    return Err(EOPNOTSUPP);
                }
                let mem = task.memory.borrow();
                let from = task.path(a, &mem.string(b, 4096)?)?;
                let to = task.path(c, &mem.string(d, 4096)?)?;
                let vfs = &task.files.vfs;
                if number == nr::LINKAT {
                    vfs.link_at("/", &from, &to, e & AT_SYMLINK_FOLLOW != 0)
                        .map_err(FsError::to_errno)?;
                } else {
                    vfs.rename("/", &from, &to).map_err(FsError::to_errno)?;
                }
                0
            }
            nr::SYMLINKAT => {
                let mem = task.memory.borrow();
                let target = mem.string(a, 4096)?;
                let name = task.path(b, &mem.string(c, 4096)?)?;
                task.files
                    .vfs
                    .symlink("/", &target, &name)
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::READLINKAT => {
                let size = d as i32;
                if size <= 0 {
                    return Err(EINVAL);
                }
                let mem = task.memory.borrow();
                let path = task.path(a, &mem.string(b, 4096)?)?;
                let target = task
                    .files
                    .vfs
                    .readlink("/", &task.files.resolve(&path)?)
                    .map_err(FsError::to_errno)?;
                let n = target.len().min(size as usize);
                mem.write(c, &target.as_bytes()[..n])?;
                n
            }
            nr::UMOUNT2 => {
                const UMOUNT_NOFOLLOW: usize = 8;
                if b & !UMOUNT_NOFOLLOW != 0 {
                    return Err(EINVAL);
                }
                let target = task.memory.borrow().string(a, 4096)?;
                if target.is_empty() {
                    return Err(ENOENT);
                }
                let cwd = task.cwd.directory_path().map_err(FsError::to_errno)?;
                task.files
                    .vfs
                    .umount_existing(&cwd, &target, b & UMOUNT_NOFOLLOW != 0)
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::MOUNT => {
                mount_fs(task, a, b, c, d, e)?;
                0
            }
            nr::STATFS | nr::FSTATFS => {
                let stats = if number == nr::FSTATFS {
                    task.fds.get(a)?.fs_stats()?
                } else {
                    let path =
                        task.path((-100isize) as usize, &task.memory.borrow().string(a, 4096)?)?;
                    task.files
                        .vfs
                        .stats("/", &task.files.resolve(&path)?)
                        .map_err(FsError::to_errno)?
                };
                let words = [
                    stats.magic,
                    stats.block_size,
                    stats.blocks,
                    stats.free,
                    stats.available,
                    stats.inodes,
                    stats.free_inodes,
                    stats.id,
                    255,
                    stats.block_size,
                    0x20 | u64::from(stats.read_only),
                    0,
                    0,
                    0,
                    0,
                ]
                .map(u64::to_le_bytes);
                task.memory.borrow().write(b, words.as_flattened())?;
                0
            }
            nr::UTIMENSAT => {
                set_file_times(task, a, b, c, d)?;
                0
            }
            nr::FTRUNCATE => {
                if (b as isize) < 0 {
                    return Err(EINVAL);
                }
                let node = task.fds.get(a)?.node().map_err(|_| EINVAL)?;
                node.truncate(b as u64).map_err(FsError::to_errno)?;
                task.files.mappings.truncated(node, b as u64);
                0
            }
            nr::FSYNC | nr::FDATASYNC => {
                let node = task.fds.get(a)?.node().map_err(|_| EINVAL)?;
                task.files.mappings.sync_file(node)?;
                node.sync().map_err(FsError::to_errno)?;
                0
            }
            nr::UMASK => core::mem::replace(&mut task.umask, a & 0o777),
            nr::FACCESSAT | nr::FACCESSAT2 => {
                // faccessat / faccessat2
                if c & !7 != 0 || (number == nr::FACCESSAT2 && d != 0) {
                    return Err(EINVAL);
                }
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let info = task.files.info(&path)?;
                if c & 2 != 0 && info.kind != NodeKind::CharDevice && task.files.read_only(&path)? {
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
                task.cwd = task.files.open(&path, OpenFlags::DIRECTORY, 0)?;
                0
            }
            nr::FCHDIR => {
                let dir = task.fds.get(a)?.node().map_err(|_| ENOTDIR)?;
                if dir.kind() != NodeKind::Directory {
                    return Err(ENOTDIR);
                }
                task.cwd = dir.clone();
                0
            }
            nr::OPENAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                task.fds.open(&task.files, &path, c, d & !task.umask)?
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
            nr::SOCKET => {
                let socket = crate::net::socket(a, b, c)?;
                task.fds.socket(socket, d & 0x80000 != 0)?
            }
            nr::BIND => {
                let socket = task.fds.get(a)?.socket()?.clone();
                let mem = task.memory.borrow();
                let (addr, port) = sockaddr(&mem, b, c)?;
                drop(mem);
                crate::net::bind(&socket, addr, port)?;
                0
            }
            nr::LISTEN => {
                let socket = task.fds.get(a)?.socket()?.clone();
                crate::net::listen(&socket, b)?;
                0
            }
            nr::CONNECT => {
                let socket = task.fds.get(a)?.socket()?.clone();
                let mem = task.memory.borrow();
                let (addr, port) = sockaddr(&mem, b, c)?;
                drop(mem);
                crate::net::connect(&socket, addr, port)?;
                0
            }
            nr::ACCEPT | nr::ACCEPT4 => {
                let socket = task.fds.get(a)?.socket()?.clone();
                // 监听 socket 还没等到连接时返回 EAGAIN，由调用方重试。
                let accepted = crate::net::accept(&socket)?;
                let flags = if number == nr::ACCEPT4 { d } else { 0 };
                let fd = task.fds.socket(accepted, flags & 0x80000 != 0)?;
                if b != 0 && c != 0 {
                    let mem = task.memory.borrow();
                    let peer = task.fds.get(fd)?.socket()?.peer_endpoint();
                    if let Some(peer) = peer {
                        write_sockaddr(&mem, b, c, peer.addr, peer.port)?;
                    }
                }
                fd
            }
            nr::SENDTO => {
                // sendto(fd, buf, len, flags, dest_addr, addrlen)
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                let mem = task.memory.borrow();
                let dest = if e != 0 {
                    let (addr, port) = sockaddr(&mem, e, f)?;
                    Some(crate::net::IpEndpoint::new(addr, port))
                } else {
                    None
                };
                let mut data = Vec::new();
                data.try_reserve_exact(c).map_err(|_| ENOMEM)?;
                data.resize(c, 0);
                mem.read(b, &mut data)?;
                drop(mem);
                socket.write(&data, dest)?
            }
            nr::RECVFROM => {
                // recvfrom(fd, buf, len, flags, src_addr, addrlen)
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                if !socket.read_ready() {
                    if socket.nonblocking() {
                        return Err(EAGAIN);
                    }
                    return Ok(Action::Block(Wait::Read(a)));
                }
                let mut data = Vec::new();
                data.try_reserve_exact(c).map_err(|_| ENOMEM)?;
                data.resize(c, 0);
                let (n, from) = socket.recv_from(&mut data)?;
                let mem = task.memory.borrow();
                mem.write(b, &data[..n])?;
                if e != 0 && f != 0 {
                    if let Some(from) = from {
                        write_sockaddr(&mem, e, f, from.addr, from.port)?;
                    }
                    write_addrlen(&mem, f, 16)?;
                }
                n
            }
            nr::GETSOCKNAME | nr::GETPEERNAME => {
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                let endpoint = if number == nr::GETPEERNAME {
                    socket.peer_endpoint().ok_or(crate::net::ENOTCONN)?
                } else {
                    socket.local_endpoint().ok_or(EINVAL)?
                };
                let mem = task.memory.borrow();
                write_sockaddr(&mem, b, c, endpoint.addr, endpoint.port)?;
                write_addrlen(&mem, c, 16)?;
                0
            }
            nr::SETSOCKOPT => {
                task.fds.get(a)?.socket()?;
                match b {
                    // SO_REUSEADDR/SO_REUSE_PORT/SO_KEEPALIVE 目前只是接受，不改变行为。
                    1 | 15 | 9 => 0,
                    _ => return Err(ENOPROTOOPT),
                }
            }
            nr::GETSOCKOPT => {
                task.fds.get(a)?.socket()?;
                return Err(ENOPROTOOPT);
            }
            nr::SHUTDOWN => {
                task.fds.get(a)?.socket()?.shutdown()?;
                0
            }
            nr::GETDENTS64 => getdents(task, a, b, c)?,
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
                let info = self.info_at(task, a, b, d)?;
                stat(task, c, &info)?;
                0
            }
            nr::FSTAT => {
                stat(task, b, &task.fds.get(a)?.metadata()?)?;
                0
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
                task.files.mappings.reap()?;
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
                let _ = task.files.mappings.reap();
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
                let mut mem = task.memory.borrow_mut();
                if d & abi::MAP_ANONYMOUS != 0 {
                    if d & abi::MAP_TYPE != abi::MAP_PRIVATE
                        || d & !(abi::MAP_PRIVATE
                            | abi::MAP_ANONYMOUS
                            | abi::MAP_STACK
                            | abi::MAP_NORESERVE)
                            != 0
                        || f != 0
                    {
                        return Err(ENOSYS);
                    }
                    mem.anonymous(a, b, c)?
                } else {
                    if d & !abi::MAP_NORESERVE != abi::MAP_SHARED {
                        return Err(EOPNOTSUPP);
                    }
                    let file = task.fds.get(e as u32 as usize)?.node()?;
                    mem.map_file(&task.files.mappings, file, a, b, c, f as u64)?
                }
            }
            nr::MSYNC => {
                if c & !7 != 0 || c & 5 == 5 {
                    return Err(EINVAL);
                }
                task.memory.borrow().sync_range(a, b, false)?;
                if c & 4 != 0 {
                    task.files.vfs.sync_all().map_err(FsError::to_errno)?;
                }
                0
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

    fn info_at(&self, task: &Task, dirfd: usize, address: usize, flags: usize) -> Result<Metadata> {
        const NOFOLLOW: usize = 0x100;
        const EMPTY_PATH: usize = 0x1000;
        if flags & !(NOFOLLOW | 0x800 | EMPTY_PATH) != 0 {
            return Err(EINVAL);
        }
        let name = task.memory.borrow().string(address, 4096)?;
        if name.is_empty() && flags & EMPTY_PATH != 0 {
            return if dirfd as i32 == -100 {
                task.cwd.stat().map_err(FsError::to_errno)
            } else {
                task.fds.get(dirfd)?.metadata()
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
    // 终端读停在当前输入或行尾；普通文件和可连续传输的设备分块处理整个 iovec。
    if let Ok(node) = file.node()
        && matches!(node.kind(), NodeKind::RegularFile | NodeKind::CharDevice)
        && (write || node.console_io().is_none())
    {
        let mapped_file = node.kind() == NodeKind::RegularFile;
        if write && !node.writable() || !write && !node.readable() {
            return Err(EBADF);
        }
        let mut buf = io_buffer(len.min(PIPE_BUF))?;
        let mut done = 0;
        let mem = task.memory.borrow();
        for &(base, size) in vectors.iter() {
            let mut pos = 0;
            while pos < size {
                let n = (size - pos).min(buf.len());
                let op = (|| {
                    let at = base.checked_add(pos).ok_or(EFAULT)?;
                    if write {
                        mem.read(at, &mut buf[..n])?;
                        let got = file.write(&buf[..n])?;
                        if mapped_file {
                            task.files.mappings.wrote(
                                node,
                                node.offset() - got as u64,
                                &buf[..got],
                            );
                        }
                        Ok(got)
                    } else {
                        mem.check(at, n, true)?;
                        let offset = node.offset();
                        let got = file.read(&mut buf[..n])?;
                        if mapped_file {
                            task.files
                                .mappings
                                .overlay_read(node, offset, &mut buf[..got]);
                        }
                        mem.write(at, &buf[..got])?;
                        Ok(got)
                    }
                })();
                let got = match op {
                    Ok(n) => n,
                    Err(_) if done > 0 => return Ok(Action::Return(done)),
                    Err(e) => return Err(e),
                };
                done += got;
                if got < n {
                    return Ok(Action::Return(done));
                }
                pos += got;
            }
        }
        return Ok(Action::Return(done));
    }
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

/// 解析 `sockaddr_in`：family 小端，端口和地址都是网络字节序。
fn sockaddr(mem: &Memory, addr: usize, len: usize) -> Result<(crate::net::IpAddress, u16)> {
    if addr == 0 || len < 16 {
        return Err(EINVAL);
    }
    let mut buf = [0u8; 16];
    mem.read(addr, &mut buf)?;
    if u16::from_le_bytes([buf[0], buf[1]]) != 2 {
        return Err(EAFNOSUPPORT);
    }
    let port = u16::from_be_bytes([buf[2], buf[3]]);
    let address = crate::net::IpAddress::v4(buf[4], buf[5], buf[6], buf[7]);
    Ok((address, port))
}

/// 写回 `sockaddr_in`。
fn write_sockaddr(
    mem: &Memory,
    addr: usize,
    len: usize,
    address: crate::net::IpAddress,
    port: u16,
) -> Result<()> {
    if addr == 0 || len < 16 {
        return Err(EINVAL);
    }
    let octets = match address {
        crate::net::IpAddress::Ipv4(v4) => v4.octets(),
    };
    let mut buf = [0u8; 16];
    buf[..2].copy_from_slice(&2u16.to_le_bytes());
    buf[2..4].copy_from_slice(&port.to_be_bytes());
    buf[4..8].copy_from_slice(&octets);
    mem.write(addr, &buf)
}

fn write_addrlen(mem: &Memory, addr: usize, len: u32) -> Result<()> {
    if addr == 0 {
        return Ok(());
    }
    mem.write(addr, &len.to_le_bytes())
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

fn set_file_times(
    task: &Task,
    dirfd: usize,
    path_ptr: usize,
    time_ptr: usize,
    flags: usize,
) -> Result<()> {
    use crate::fs::FileTime;
    const NOFOLLOW: usize = 0x100;
    const EMPTY_PATH: usize = 0x1000;
    if flags & !(NOFOLLOW | EMPTY_PATH) != 0 {
        return Err(EINVAL);
    }
    let mem = task.memory.borrow();
    let mut times = [FileTime::Now; 2];
    if time_ptr != 0 {
        let mut raw = [[0u8; 16]; 2];
        mem.read(time_ptr, raw.as_flattened_mut())?;
        for (t, pair) in times.iter_mut().zip(raw) {
            let sec = i64::from_le_bytes(pair[..8].try_into().unwrap());
            *t = match i64::from_le_bytes(pair[8..].try_into().unwrap()) {
                0x3fffffff => FileTime::Now,
                0x3ffffffe => FileTime::Omit,
                0..=999_999_999 => FileTime::Set(u32::try_from(sec).map_err(|_| EOVERFLOW)?),
                _ => return Err(EINVAL),
            };
        }
        if times == [FileTime::Omit; 2] {
            return Ok(());
        }
    }
    if path_ptr == 0 {
        if dirfd as i32 == -100 {
            return Err(EFAULT);
        }
        if flags != 0 {
            return Err(EINVAL);
        }
        return task
            .fds
            .get(dirfd)?
            .node()?
            .set_times(times)
            .map_err(FsError::to_errno);
    }
    let path = mem.string(path_ptr, 4096)?;
    if path.is_empty() && flags & EMPTY_PATH != 0 {
        let node = if dirfd as i32 == -100 {
            &task.cwd
        } else {
            task.fds.get(dirfd)?.node()?
        };
        return node.set_times(times).map_err(FsError::to_errno);
    }
    let path = task.path(dirfd, &path)?;
    task.files
        .vfs
        .set_times(
            "/",
            &task.files.resolve(&path)?,
            flags & NOFOLLOW == 0,
            times,
        )
        .map_err(FsError::to_errno)
}

fn time_pair(task: &Task, address: usize, seconds: u64, fraction: u64) -> Result<()> {
    let mut data = [0; 16];
    data[..8].copy_from_slice(&seconds.to_le_bytes());
    data[8..].copy_from_slice(&fraction.to_le_bytes());
    task.memory.borrow().write(address, &data)
}

/// RV64 asm-generic struct stat (128 bytes), including the ABI padding.
fn stat(task: &Task, address: usize, m: &Metadata) -> Result<()> {
    let mut data = [0u8; 128];
    data[0..8].copy_from_slice(&m.dev.to_le_bytes());
    data[8..16].copy_from_slice(&m.ino.to_le_bytes());
    data[16..20].copy_from_slice(&u32::from(m.mode).to_le_bytes());
    data[20..24].copy_from_slice(&u32::from(m.nlink).to_le_bytes());
    data[24..28].copy_from_slice(&m.uid.to_le_bytes());
    data[28..32].copy_from_slice(&m.gid.to_le_bytes());
    data[48..56].copy_from_slice(&m.size.to_le_bytes());
    data[56..60].copy_from_slice(&4096u32.to_le_bytes());
    data[64..72].copy_from_slice(&m.blocks.to_le_bytes());
    for (i, t) in [(72, m.atime), (88, m.mtime), (104, m.ctime)] {
        data[i..i + 8].copy_from_slice(&u64::from(t).to_le_bytes());
    }
    task.memory.borrow().write(address, &data)
}

fn statx(task: &Task, address: usize, m: Metadata) -> Result<()> {
    let mut data = [0u8; 256];
    data[..4].copy_from_slice(&0x7ffu32.to_le_bytes()); // STATX_BASIC_STATS
    data[4..8].copy_from_slice(&4096u32.to_le_bytes());
    data[16..20].copy_from_slice(&u32::from(m.nlink).to_le_bytes());
    data[20..24].copy_from_slice(&m.uid.to_le_bytes());
    data[24..28].copy_from_slice(&m.gid.to_le_bytes());
    data[28..30].copy_from_slice(&m.mode.to_le_bytes());
    data[32..40].copy_from_slice(&m.ino.to_le_bytes());
    data[40..48].copy_from_slice(&m.size.to_le_bytes());
    data[48..56].copy_from_slice(&m.blocks.to_le_bytes());
    for (i, t) in [(64, m.atime), (96, m.ctime), (112, m.mtime)] {
        data[i..i + 8].copy_from_slice(&u64::from(t).to_le_bytes());
    }
    data[136..140].copy_from_slice(&((m.dev >> 8) as u32).to_le_bytes());
    data[140..144].copy_from_slice(&((m.dev & 0xff) as u32).to_le_bytes());
    task.memory.borrow().write(address, &data)
}

fn getdents(task: &Task, fd: usize, address: usize, count: usize) -> Result<usize> {
    let open = task.fds.get(fd)?.node().map_err(|_| ENOTDIR)?;
    let entries = open.read_dir().map_err(FsError::to_errno)?;
    let start = usize::try_from(open.offset()).map_err(|_| EINVAL)?;
    let mut written = 0;
    let mem = task.memory.borrow();
    for (index, entry) in entries.iter().enumerate().skip(start) {
        // linux_dirent64 头长 19，名字含 NUL，整个记录按 8 字节对齐。
        let len = (20 + entry.name.len()).next_multiple_of(8);
        if len > count - written {
            return if written == 0 {
                Err(EINVAL)
            } else {
                Ok(written)
            };
        }
        let mut bytes = io_buffer(len)?;
        bytes[..8].copy_from_slice(&entry.ino.to_le_bytes());
        bytes[8..16].copy_from_slice(&((index + 1) as u64).to_le_bytes());
        bytes[16..18].copy_from_slice(&(len as u16).to_le_bytes());
        bytes[18] = match entry.kind {
            NodeKind::Fifo => 1,
            NodeKind::CharDevice => 2,
            NodeKind::Directory => 4,
            NodeKind::BlockDevice => 6,
            NodeKind::RegularFile => 8,
            NodeKind::Symlink => 10,
            NodeKind::Socket => 12,
        };
        bytes[19..19 + entry.name.len()].copy_from_slice(entry.name.as_bytes());
        if let Err(e) = address
            .checked_add(written)
            .ok_or(EFAULT)
            .and_then(|at| mem.write(at, &bytes))
        {
            return if written == 0 { Err(e) } else { Ok(written) };
        }
        open.seek(SeekFrom::Start((index + 1) as u64))
            .map_err(FsError::to_errno)?;
        written += len;
    }
    Ok(written)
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

fn mount_fs(
    task: &Task,
    source_ptr: usize,
    target_ptr: usize,
    fstype_ptr: usize,
    flags: usize,
    data_ptr: usize,
) -> Result<()> {
    const MS_RDONLY: usize = 1;
    const MS_SILENT: usize = 0x8000;
    const MS_MGC_MSK: usize = 0xffff_0000;
    const MS_MGC_VAL: usize = 0xc0ed_0000;
    const SUPPORTED_MOUNT_FLAGS: usize = MS_RDONLY | MS_SILENT;
    let flags = if (flags & MS_MGC_MSK) == MS_MGC_VAL {
        flags & !MS_MGC_MSK
    } else {
        flags
    };
    if flags & !SUPPORTED_MOUNT_FLAGS != 0 {
        return Err(EINVAL);
    }
    if target_ptr == 0 {
        return Err(EFAULT);
    }
    if source_ptr == 0 || fstype_ptr == 0 {
        return Err(EINVAL);
    }
    let (source_raw, target_raw, fstype) = {
        let mem = task.memory.borrow();
        let target = mem.string(target_ptr, 4096)?;
        let fstype = mem.string(fstype_ptr, 256)?;
        let source = mem.string(source_ptr, 4096)?;
        if data_ptr != 0
            && let Err(err) = mem.string(data_ptr, 4096)
        {
            return Err(if err == ENAMETOOLONG { EINVAL } else { err });
        }
        (source, target, fstype)
    };
    if !matches!(fstype.as_str(), "vfat" | "fat32" | "msdos" | "ext4") {
        return Err(ENODEV);
    }
    if target_raw.is_empty() || source_raw.is_empty() {
        return Err(ENOENT);
    }

    let cwd = task.cwd.directory_path().map_err(FsError::to_errno)?;
    let vfs = &task.files.vfs;
    let blk = vfs
        .open_block_device(&cwd, &source_raw)
        .map_err(FsError::to_errno)?;
    let want_ro = flags & MS_RDONLY != 0;
    if !want_ro && blk.read_only() {
        return Err(EROFS);
    }
    let ro = want_ro || blk.read_only();
    let dev_key = Arc::as_ptr(&blk) as *const () as usize;

    let clock = vfs.clock();
    let mount_err = |err: FsError| match err {
        FsError::Corrupted | FsError::InvalidInput | FsError::Unsupported => EINVAL,
        other => other.to_errno(),
    };
    vfs.mount_existing_with(&cwd, &target_raw, Some(dev_key), || match fstype.as_str() {
        "vfat" | "fat32" | "msdos" => {
            let fat =
                Fat32Fs::mount_with_clock(ArcBlockDevice(blk), clock, ro).map_err(mount_err)?;
            Ok(Arc::new(Fat32Filesystem::new(fat)))
        }
        "ext4" => {
            let ext4 =
                Ext4Fs::mount_with_clock(ArcBlockDevice(blk), clock, ro).map_err(mount_err)?;
            Ok(Arc::new(Ext4Filesystem::new(ext4)))
        }
        _ => Err(ENODEV),
    })
}
