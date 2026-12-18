//! RISC-V Linux 系统调用分派。阻塞时保留 ecall，唤醒后重新验证参数与资源。
pub(super) mod messages;
use super::{
    Action, Pending, Scheduler, Task, Wait,
    abi::{self, nr},
    error::*,
    fd::{NONBLOCK, OpenFile, PIPE_BUF},
    load_program,
    memory::Memory,
    rt_prio::check_rt_prio_limit,
    runtime,
};
use crate::block::ArcBlockDevice;
use crate::fs::{
    Ext4Filesystem, Ext4Fs, Fat32Filesystem, Fat32Fs, FsCreds, FsError, MAY_EXEC, MAY_WRITE,
    Metadata, NodeKind, OpenFlags, PathBase, SeekFrom, TmpFs,
};
use crate::hal;
use crate::klog::{
    self, SYSLOG_ACTION_CLEAR, SYSLOG_ACTION_CLOSE, SYSLOG_ACTION_CONSOLE_LEVEL,
    SYSLOG_ACTION_CONSOLE_OFF, SYSLOG_ACTION_CONSOLE_ON, SYSLOG_ACTION_OPEN, SYSLOG_ACTION_READ,
    SYSLOG_ACTION_READ_ALL, SYSLOG_ACTION_READ_CLEAR, SYSLOG_ACTION_SIZE_BUFFER,
    SYSLOG_ACTION_SIZE_UNREAD,
};
use crate::sched::{
    SCHED_BATCH, SCHED_DEADLINE, SCHED_FIFO, SCHED_FLAG_RESET_ON_FORK, SCHED_IDLE, SCHED_NORMAL,
    SCHED_RESET_ON_FORK, SCHED_RR,
};
use alloc::{borrow::Cow, rc::Rc, sync::Arc, vec::Vec};
use core::cell::RefCell;

const SOCKET_IO_MAX: usize = 8192;
const MSG_DONTWAIT: usize = 0x40;
const SO_RCVTIMEO_OLD: usize = 20;
const SO_RCVTIMEO_NEW: usize = 66;

impl Scheduler {
    fn detach_undo(task: &mut Task) {
        if Rc::strong_count(&task.sem_undo_id) == 1 {
            task.ipc_ns
                .borrow_mut()
                .sysv
                .on_undo_exit(*task.sem_undo_id, task.tgid);
        }
        // 使用独立高位计数器，避免消耗 PID 空间或与 fork 的 PID 号冲突。
        static NEXT_UNSHARE_UNDO_ID: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(1 << 40);
        let next_id = NEXT_UNSHARE_UNDO_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        task.sem_undo_id = Rc::new(next_id);
    }
    fn join_namespace(task: &mut Task, fd: usize, kind: usize) -> Result<usize> {
        use super::Namespace::*;
        let f = task.fds.get(fd)?;
        if f.is_path_only() {
            return Err(EBADF);
        }
        let ns = f.namespace.borrow().clone().ok_or(EINVAL)?;
        let expected = match &ns {
            Uts(_) => abi::CLONE_NEWUTS,
            Ipc(_) => abi::CLONE_NEWIPC,
            Net(_) => abi::CLONE_NEWNET,
            Pid(_) => abi::CLONE_NEWPID,
            Mount(_) => abi::CLONE_NEWNS,
        };
        if kind != 0 && kind != expected {
            return Err(EINVAL);
        }
        // 尚未为所有命名空间保存所属 user_ns，只允许初始空间管理员加入。
        if !task.has_init_cap(abi::CAP_SYS_ADMIN) {
            return Err(EPERM);
        }
        match ns {
            Uts(n) => task.uts_ns = n,
            Net(n) => task.net_ns = n,
            Ipc(n) => {
                if Rc::strong_count(&task.sem_undo_id) > 1 {
                    return Err(EINVAL);
                }
                Self::detach_undo(task);
                task.ipc_ns = n;
            }
            Pid(n) => {
                if !task.pid_ns.is_same_or_ancestor_of(&n) {
                    return Err(EINVAL);
                }
                task.pid_ns_for_children = n;
            }
            Mount(n) => {
                if !task.has_init_cap(abi::CAP_SYS_CHROOT) || task.is_chrooted() {
                    return Err(EPERM);
                }
                if Rc::strong_count(&task.fs_context) > 1 {
                    return Err(EINVAL);
                }
                let new_cwd = crate::fs::Vfs::from_namespace(n.clone())
                    .open_as(
                        PathBase::Root,
                        "/",
                        crate::fs::OpenFlags::PATH | crate::fs::OpenFlags::DIRECTORY,
                        0,
                        &FsCreds::root(),
                    )
                    .map_err(FsError::to_errno)?;
                let mut ctx = task.fs_context.borrow_mut();
                ctx.cwd = new_cwd;
                ctx.root = None;
                task.mount_ns = n;
            }
        }
        Ok(0)
    }

    fn on_closed_file(task: &Task, file: &super::fd::OpenFile) {
        if let Ok(q) = file.mq() {
            q.borrow_mut().cancel(task);
        }
        if let Ok(node) = file.node() {
            task.files.locks.release_inode(task.tgid, node.identity());
        }
    }

    pub(super) fn syscall(
        &mut self,
        task: &mut Task,
        number: usize,
        args: [usize; 6],
    ) -> Result<Action> {
        let [a, b, c, d, e, f] = args;
        let volume = task.volume();
        let old_ids = (
            task.creds.euid,
            task.creds.egid,
            task.creds.fsuid,
            task.creds.fsgid,
        );
        let result = match number {
            nr::SETNS => Self::join_namespace(task, a, b)?,
            nr::MQ_OPEN..=nr::MQ_GETSETATTR => return self.mqueue(task, number, args),
            nr::SETXATTR..=nr::FREMOVEXATTR => self.xattr(task, number, args)?,
            nr::GETCWD => {
                // getcwd
                let fs_ctx = task.fs_context.borrow();
                let cwd = fs_ctx
                    .cwd
                    .directory_path_relative_to(&task.mount_ns, fs_ctx.root.as_deref())
                    .map_err(FsError::to_errno)?;
                drop(fs_ctx);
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
            nr::EVENTFD2 => task.fds.eventfd(a as u32, b)?,
            nr::INOTIFY_INIT1 => task
                .fds
                .inotify(volume.vfs.inotify_hub(), task.creds.euid, a)?,
            nr::INOTIFY_ADD_WATCH => {
                use crate::fs::{
                    IN_ADD_WATCH_VALID, IN_DONT_FOLLOW, IN_MASK_ADD, IN_MASK_CREATE, IN_ONLYDIR,
                    MAY_READ, OpenFlags, encode_sdev,
                };
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let inst = file.inotify()?.clone();
                let mask = c as u32;
                // Linux 仅要求 mask 含任一已知 ALL_INOTIFY_BITS 位（含控制标志位），未知位忽略。
                if (mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0)
                    || (mask & IN_ADD_WATCH_VALID == 0)
                {
                    return Err(EINVAL);
                }
                let clean_mask = mask & IN_ADD_WATCH_VALID;
                let raw = task.memory.borrow().string(b, 4096)?;
                let path = task.path(-100isize as usize, &raw)?;
                let mut open_flags = OpenFlags::PATH;
                if clean_mask & IN_DONT_FOLLOW != 0 {
                    open_flags |= OpenFlags::NOFOLLOW;
                }
                if clean_mask & IN_ONLYDIR != 0 {
                    open_flags |= OpenFlags::DIRECTORY;
                }
                let creds = task.fs_creds();
                let desc = self.with_proc_view(task, || {
                    volume
                        .vfs
                        .open_as(path.base(), &path.name, open_flags, 0, &creds)
                        .map_err(FsError::to_errno)
                })?;
                let meta = desc.stat().map_err(FsError::to_errno)?;
                creds
                    .check_access(&meta, MAY_READ)
                    .map_err(FsError::to_errno)?;
                let key = desc.identity();
                let sdev = encode_sdev(meta.dev);
                volume
                    .vfs
                    .inotify_hub()
                    .add_watch(&inst, key, sdev, clean_mask)
                    .map_err(FsError::to_errno)? as usize
            }
            nr::INOTIFY_RM_WATCH => {
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let inst = file.inotify()?.clone();
                volume
                    .vfs
                    .inotify_hub()
                    .remove_watch(&inst, b as i32)
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::EPOLL_CREATE1 => task.fds.epoll_create(a)?,
            nr::EPOLL_CTL => {
                const EPOLL_CTL_DEL: usize = 2;
                let ep_file = task.fds.get(a)?;
                let target = task.fds.get(c)?;
                if ep_file.is_path_only() || target.is_path_only() {
                    return Err(EBADF);
                }
                let ep = ep_file.epoll()?;
                if !matches!(b, 1..=3) {
                    return Err(EINVAL);
                }
                let (events, data) = if b == EPOLL_CTL_DEL {
                    (0, 0)
                } else {
                    let mut raw = [0u8; abi::EpollEvent::SIZE];
                    task.memory.borrow().read(d, &mut raw)?;
                    let ev = abi::EpollEvent::from_bytes(&raw);
                    (ev.events, ev.data)
                };
                let sig = task.signal_poll_state();
                ep.borrow_mut()
                    .ctl(&ep_file, b, c, &target, (events, data), sig)?;
                0
            }
            nr::EPOLL_PWAIT | nr::EPOLL_PWAIT2 => {
                return super::poll::start_epoll(
                    task,
                    number == nr::EPOLL_PWAIT2,
                    args,
                    self.timer.frequency,
                );
            }
            nr::DUP => task.fds.dup(a)?,
            nr::DUP3 => {
                let replaced = (a != b).then(|| task.fds.get(b).ok()).flatten();
                let fd = task.fds.dup3(a, b, c)?;
                if let Some(file) = replaced {
                    Self::on_closed_file(task, &file);
                }
                fd
            }
            nr::FCNTL => {
                if matches!(b, 8..=11) || (b == 4 && task.fds.get(a)?.is_pipe()) {
                    self.async_fcntl(task, a, b, c)?
                } else if matches!(b, 5..=7) {
                    return self.fcntl_record_lock(task, a, b, c);
                } else {
                    task.fds
                        .fcntl(a, b, c, task.has_init_cap(abi::CAP_SYS_RESOURCE))?
                }
            }
            nr::IOCTL => self.handle_ioctl(task, a, b as u32, c)?,
            nr::IOPRIO_SET => {
                self.ioprio_set(task, a as i32, b as i32, c as i32)?;
                0
            }
            nr::IOPRIO_GET => self.ioprio_get(task, a as i32, b as i32)?,
            nr::FLOCK => {
                const LOCK_SH: usize = 1;
                const LOCK_EX: usize = 2;
                const LOCK_NB: usize = 4;
                const LOCK_UN: usize = 8;
                let file = task.fds.get(a)?;
                let key = file.flock_key()?;
                let nonblock = b & LOCK_NB != 0;
                let op = b & !LOCK_NB;
                match op {
                    LOCK_UN => {
                        task.files.flocks.unlock(key, file.ofd_id());
                        file.set_flock_owner(None);
                        0
                    }
                    LOCK_SH | LOCK_EX => {
                        let exclusive = op == LOCK_EX;
                        match task.files.flocks.try_lock(key, file.ofd_id(), exclusive) {
                            Ok(()) => {
                                file.set_flock_owner(Some((task.files.flocks.clone(), key)));
                                0
                            }
                            Err(EAGAIN) => {
                                file.set_flock_owner(None);
                                if nonblock {
                                    return Err(EAGAIN);
                                }
                                return Ok(Action::Block(Wait::Flock {
                                    key,
                                    file,
                                    exclusive,
                                }));
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    _ => return Err(EINVAL),
                }
            }
            nr::MKNODAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let ftype = c & 0o170000;
                let kind = match ftype {
                    0 | 0o100000 => NodeKind::RegularFile,
                    0o010000 => NodeKind::Fifo,
                    0o020000 => NodeKind::CharDevice,
                    0o040000 => return Err(EPERM),
                    0o060000 => NodeKind::BlockDevice,
                    0o140000 => NodeKind::Socket,
                    _ => return Err(EINVAL),
                };
                let perm = (c & !task.fs_context.borrow().umask & 0o7777) as u16;
                self.with_proc_view(task, || {
                    task.vfs()
                        .mknod_as(path.base(), &path.name, kind, perm, &task.fs_creds())
                        .map_err(|e| match e {
                            FsError::Unsupported => EPERM,
                            other => other.to_errno(),
                        })
                })?;
                0
            }
            nr::MKDIRAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                self.with_proc_view(task, || {
                    volume
                        .vfs
                        .mkdir_as(
                            path.base(),
                            &path.name,
                            (c & !task.fs_context.borrow().umask & 0o7777) as u16,
                            &task.fs_creds(),
                        )
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::UNLINKAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                self.with_proc_view(task, || {
                    match c {
                        0 => volume
                            .vfs
                            .unlink_as(path.base(), &path.name, &task.fs_creds()),
                        0x200 => volume
                            .vfs
                            .rmdir_as(path.base(), &path.name, &task.fs_creds()),
                        _ => return Err(EINVAL),
                    }
                    .map_err(FsError::to_errno)
                })?;
                if c == 0 {
                    let _ = task.files.mappings.reap();
                }
                0
            }
            nr::RENAMEAT | nr::RENAMEAT2 | nr::LINKAT => {
                const AT_SYMLINK_FOLLOW: usize = 0x400;
                if number == nr::LINKAT && e & !AT_SYMLINK_FOLLOW != 0 {
                    return Err(if e == 0x1000 { EOPNOTSUPP } else { EINVAL });
                }
                if number == nr::RENAMEAT2 && e & !1 != 0 {
                    return Err(if e & !7 != 0 { EINVAL } else { EOPNOTSUPP });
                }
                let mem = task.memory.borrow();
                let from = task.path(a, &mem.string(b, 4096)?)?;
                let to = task.path(c, &mem.string(d, 4096)?)?;
                let vfs = &volume.vfs;
                self.with_proc_view(task, || {
                    if number == nr::LINKAT {
                        vfs.link_at_bases_as(
                            from.base(),
                            &from.name,
                            to.base(),
                            &to.name,
                            e & AT_SYMLINK_FOLLOW != 0,
                            &task.fs_creds(),
                        )
                        .map(|_| ())
                        .map_err(FsError::to_errno)
                    } else {
                        let noreplace = number == nr::RENAMEAT2 && e & 1 != 0;
                        vfs.rename_at_as(
                            from.base(),
                            &from.name,
                            to.base(),
                            &to.name,
                            noreplace,
                            &task.fs_creds(),
                        )
                        .map_err(FsError::to_errno)
                    }
                })?;
                0
            }
            nr::SYMLINKAT => {
                let mem = task.memory.borrow();
                let target = mem.string(a, 4096)?;
                let name = task.path(b, &mem.string(c, 4096)?)?;
                self.with_proc_view(task, || {
                    volume
                        .vfs
                        .symlink_as(name.base(), &target, &name.name, &task.fs_creds())
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::READLINKAT => {
                let size = d as i32;
                if size <= 0 {
                    return Err(EINVAL);
                }
                let mem = task.memory.borrow();
                let raw = mem.string(b, 4096)?;
                let target = if raw.is_empty() && a as i32 != -100 {
                    let file = task.fds.get(a as u32 as usize)?;
                    self.with_proc_view(task, || {
                        file.any_node()
                            .map_err(|_| EINVAL)?
                            .readlink()
                            .map_err(FsError::to_errno)
                    })?
                } else {
                    let path = task.path(a, &raw)?;
                    self.with_proc_view(task, || {
                        volume
                            .vfs
                            .readlink_as(path.base(), &path.name, &task.fs_creds())
                            .map_err(FsError::to_errno)
                    })?
                };
                let n = target.len().min(size as usize);
                mem.write(c, &target.as_bytes()[..n])?;
                n
            }
            nr::UNSHARE => {
                const SUPPORTED: usize = abi::CLONE_FS
                    | abi::CLONE_FILES
                    | abi::CLONE_SYSVSEM
                    | abi::CLONE_NEWCGROUP
                    | abi::CLONE_NEWNS
                    | abi::CLONE_NEWUTS
                    | abi::CLONE_NEWIPC
                    | abi::CLONE_NEWPID
                    | abi::CLONE_NEWUSER
                    | abi::CLONE_NEWNET;
                if a & !SUPPORTED != 0 {
                    return Err(EINVAL);
                }
                let new_mount_ns = a & abi::CLONE_NEWNS != 0;
                let new_pid_ns = a & abi::CLONE_NEWPID != 0;
                let new_user_ns = a & abi::CLONE_NEWUSER != 0;
                let new_uts_ns = a & abi::CLONE_NEWUTS != 0;
                let new_ipc_ns = a & abi::CLONE_NEWIPC != 0;
                let new_net_ns = a & abi::CLONE_NEWNET != 0;
                if new_user_ns
                    && (self.live().any(|t| t.tgid == task.tgid)
                        || Rc::strong_count(&task.memory) > 1)
                {
                    return Err(EINVAL);
                }
                if (a & abi::CLONE_NEWCGROUP != 0
                    || new_mount_ns
                    || new_pid_ns
                    || new_uts_ns
                    || new_ipc_ns
                    || new_net_ns)
                    && !new_user_ns
                    && !task.ns_capable(&task.user_ns, abi::CAP_SYS_ADMIN)
                {
                    return Err(EPERM);
                }
                if new_pid_ns && !Rc::ptr_eq(&task.pid_ns_for_children, &task.pid_ns) {
                    return Err(EINVAL);
                }
                let next_user_ns = if new_user_ns {
                    if task.is_chrooted() {
                        return Err(EPERM);
                    }
                    Some(super::UserNamespace::new_child(
                        &task.user_ns,
                        task.creds.euid,
                        task.creds.egid,
                    )?)
                } else {
                    None
                };
                let next_pid_ns = if new_pid_ns {
                    Some(super::PidNamespace::new_child(&task.pid_ns)?)
                } else {
                    None
                };
                if a & abi::CLONE_FILES != 0 {
                    task.fds = task.fds.fork_copy();
                }
                if a & (abi::CLONE_FS | abi::CLONE_NEWNS | abi::CLONE_NEWUSER) != 0 {
                    let mut ctx = task.fs_context.borrow().clone();
                    if new_mount_ns {
                        let ns = task.mount_ns.clone_namespace();
                        ctx.cwd = ns.rebind_cwd(&task.mount_ns, &ctx.cwd);
                        ctx.root = ctx.root.as_ref().map(|r| ns.rebind_cwd(&task.mount_ns, r));
                        task.mount_ns = ns;
                    }
                    task.fs_context = Rc::new(RefCell::new(ctx));
                }
                if let Some(uns) = next_user_ns {
                    task.user_ns = uns;
                    task.creds.cap_effective = abi::CAP_FULL_SET;
                    task.creds.cap_permitted = abi::CAP_FULL_SET;
                    task.creds.cap_inheritable = 0;
                    task.creds.cap_bset = abi::CAP_FULL_SET;
                    task.creds.securebits = 0;
                }
                if a & abi::CLONE_NEWCGROUP != 0 {
                    task.cgroup_root = Some(runtime::cgroup_hierarchy().namespace_root(task.tgid));
                }
                if let Some(pid_ns) = next_pid_ns {
                    task.pid_ns_for_children = pid_ns;
                }
                if new_uts_ns {
                    let cloned = task.uts_ns.borrow().clone_in(task.user_ns.clone());
                    task.uts_ns = Rc::new(RefCell::new(cloned));
                }
                if a & (abi::CLONE_SYSVSEM | abi::CLONE_NEWIPC) != 0 {
                    Self::detach_undo(task);
                }
                if new_ipc_ns {
                    task.ipc_ns = Rc::new(RefCell::new(super::IpcNamespace::default()));
                }
                if new_net_ns {
                    task.net_ns = Rc::new(super::NetNamespace::new_isolated());
                }
                0
            }
            nr::UMOUNT2 => {
                const UMOUNT_NOFOLLOW: usize = 8;
                if b & !UMOUNT_NOFOLLOW != 0 {
                    return Err(EINVAL);
                }
                if a == 0 {
                    return Err(EFAULT);
                }
                let target = task.memory.borrow().string(a, 4096)?;
                if target.is_empty() {
                    return Err(ENOENT);
                }
                if task.creds.euid != 0 {
                    return Err(EPERM);
                }
                let target = task.path(-100isize as usize, &target)?;
                self.with_proc_view(task, || {
                    task.vfs()
                        .umount_existing_as(
                            target.base(),
                            &target.name,
                            b & UMOUNT_NOFOLLOW != 0,
                            &task.fs_creds(),
                        )
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::MOUNT => {
                self.with_proc_view(task, || mount_fs(task, a, b, c, d, e))?;
                0
            }
            nr::STATFS | nr::FSTATFS => {
                let stats = if number == nr::FSTATFS {
                    self.with_proc_view(task, || task.fds.get(a)?.fs_stats())?
                } else {
                    let path =
                        task.path((-100isize) as usize, &task.memory.borrow().string(a, 4096)?)?;
                    match self.with_proc_view(task, || {
                        volume
                            .vfs
                            .stats_as(path.base(), &path.name, &task.fs_creds())
                    }) {
                        Ok(stats) => stats,
                        Err(FsError::ExternalFd(pid, target_fd)) => {
                            self.resolve_external_fd(task, pid, target_fd)?.fs_stats()?
                        }
                        Err(err) => return Err(err.to_errno()),
                    }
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
                    0x20 | u64::from(stats.read_only) | (u64::from(stats.nosuid) << 1),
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
                set_file_times(self, task, a, b, c, d)?;
                0
            }
            nr::TRUNCATE => {
                if (b as isize) < 0 {
                    return Err(EINVAL);
                }
                let path = task.path(-100isize as usize, &task.memory.borrow().string(a, 4096)?)?;
                let node = match self.with_proc_view(task, || {
                    volume
                        .vfs
                        .open_for_truncate_as(path.base(), &path.name, &task.fs_creds())
                }) {
                    Ok(node) => node,
                    Err(FsError::ExternalFd(pid, target_fd)) => {
                        self.resolve_external_fd(task, pid, target_fd)?;
                        return Err(EINVAL);
                    }
                    Err(err) => return Err(err.to_errno()),
                };
                check_fsize_truncate(task, &node, b as u64)?;
                node.truncate(b as u64).map_err(FsError::to_errno)?;
                task.files.mappings.truncated(&node, b as u64);
                node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::FTRUNCATE => {
                if (b as isize) < 0 {
                    return Err(EINVAL);
                }
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let node = fd.node().map_err(|_| EINVAL)?;
                check_fsize_truncate(task, node, b as u64)?;
                node.truncate(b as u64).map_err(FsError::to_errno)?;
                task.files.mappings.truncated(node, b as u64);
                node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::FALLOCATE => {
                const FALLOC_FL_KEEP_SIZE: usize = 1;
                const FALLOC_FL_PUNCH_HOLE: usize = 2;
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let off = c as i64;
                let len = d as i64;
                if off < 0 || len <= 0 {
                    return Err(EINVAL);
                }
                if !fd.can_write() {
                    return Err(EBADF);
                }
                let end = off.checked_add(len).ok_or(EFBIG)? as u64;
                let Ok(node) = fd.node() else {
                    let kind = fd.metadata()?.kind;
                    return Err(if kind == NodeKind::Fifo {
                        ESPIPE
                    } else {
                        ENODEV
                    });
                };
                match node.kind() {
                    NodeKind::RegularFile => {}
                    NodeKind::Directory => return Err(EISDIR),
                    NodeKind::Fifo => return Err(ESPIPE),
                    _ => return Err(ENODEV),
                }
                if node.is_read_only() {
                    return Err(EROFS);
                }
                if !matches!(b, 0 | 3) {
                    return Err(EOPNOTSUPP);
                }
                let size = node.stat().map_err(FsError::to_errno)?.size;
                if b == 0 && end > size {
                    check_fsize_truncate(task, node, end)?;
                }
                node.fallocate(b as u32, off as u64, len as u64)
                    .map_err(|e| match e {
                        FsError::Unsupported => EOPNOTSUPP,
                        other => other.to_errno(),
                    })?;
                let mut modified = false;
                if b == (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE) {
                    let hole_end = end.min(size);
                    if (off as u64) < hole_end {
                        task.files.mappings.zero_range(node, off as u64, hole_end);
                        modified = true;
                    }
                } else {
                    if end > size {
                        task.files.mappings.truncated(node, end);
                    }
                    modified = true;
                }
                node.notify_modify();
                if modified {
                    node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                        .map_err(FsError::to_errno)?;
                }
                0
            }
            nr::FCHMOD => {
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let node = fd.node().map_err(|_| EINVAL)?;
                if node.is_read_only() {
                    return Err(EROFS);
                }
                let meta = node.stat().map_err(FsError::to_errno)?;
                let mut mode = b as u16;
                if task.creds.fsuid != 0 {
                    if meta.uid != task.creds.fsuid {
                        return Err(EPERM);
                    }
                    if !task.creds.in_fs_group(meta.gid) {
                        mode &= !0o2000;
                    }
                }
                node.set_mode(mode).map_err(FsError::to_errno)?;
                0
            }
            nr::FCHMODAT => {
                // Linux fchmodat(dirfd, pathname, mode) 仅取 3 个参数，不含 flags。
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let meta = match self.with_proc_view(task, || {
                    volume
                        .vfs
                        .stat_as(path.base(), &path.name, true, &task.fs_creds())
                }) {
                    Ok(meta) => meta,
                    Err(FsError::ExternalFd(pid, target_fd)) => {
                        self.resolve_external_fd(task, pid, target_fd)?;
                        return Err(EINVAL);
                    }
                    Err(err) => return Err(err.to_errno()),
                };
                self.with_proc_view(task, || {
                    if volume
                        .vfs
                        .read_only_with_follow_as(path.base(), &path.name, true, &task.fs_creds())
                        .map_err(FsError::to_errno)?
                    {
                        return Err(EROFS);
                    }
                    let mut mode = c as u16;
                    if task.creds.fsuid != 0 {
                        if meta.uid != task.creds.fsuid {
                            return Err(EPERM);
                        }
                        if !task.creds.in_fs_group(meta.gid) {
                            mode &= !0o2000;
                        }
                    }
                    volume
                        .vfs
                        .set_mode_as(path.base(), &path.name, true, mode, &task.fs_creds())
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::FCHMODAT2 => {
                if d & !0x100 != 0 {
                    return Err(EINVAL);
                }
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let follow = d & 0x100 == 0;
                let meta = match self.with_proc_view(task, || {
                    volume
                        .vfs
                        .stat_as(path.base(), &path.name, follow, &task.fs_creds())
                }) {
                    Ok(meta) => meta,
                    Err(FsError::ExternalFd(pid, target_fd)) => {
                        self.resolve_external_fd(task, pid, target_fd)?;
                        return Err(EINVAL);
                    }
                    Err(err) => return Err(err.to_errno()),
                };
                self.with_proc_view(task, || {
                    if volume
                        .vfs
                        .read_only_with_follow_as(path.base(), &path.name, follow, &task.fs_creds())
                        .map_err(FsError::to_errno)?
                    {
                        return Err(EROFS);
                    }
                    let mut mode = c as u16;
                    if task.creds.fsuid != 0 {
                        if meta.uid != task.creds.fsuid {
                            return Err(EPERM);
                        }
                        if !task.creds.in_fs_group(meta.gid) {
                            mode &= !0o2000;
                        }
                    }
                    volume
                        .vfs
                        .set_mode_as(path.base(), &path.name, follow, mode, &task.fs_creds())
                        .map_err(FsError::to_errno)
                })?;
                0
            }
            nr::FCHOWN => {
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let node = fd.node().map_err(|_| EINVAL)?;
                if node.is_read_only() {
                    return Err(EROFS);
                }
                let uid = (b as u32 != u32::MAX).then_some(b as u32);
                let gid = (c as u32 != u32::MAX).then_some(c as u32);
                let meta = node.stat().map_err(FsError::to_errno)?;
                check_chown_perm(task, &meta, uid, gid)?;
                node.set_owner_as(uid, gid, &task.fs_creds())
                    .map_err(FsError::to_errno)?;
                0
            }
            nr::FCHOWNAT => {
                if e & !0x1100 != 0 {
                    return Err(EINVAL);
                }
                let uid = (c as u32 != u32::MAX).then_some(c as u32);
                let gid = (d as u32 != u32::MAX).then_some(d as u32);
                let raw = task.memory.borrow().string(b, 4096)?;
                if raw.is_empty() && e & 0x1000 != 0 {
                    let node = if a as i32 == -100 {
                        task.fs_context.borrow().cwd.clone()
                    } else {
                        task.fds.get(a)?.any_node().map_err(|_| EINVAL)?.clone()
                    };
                    if node.is_read_only() {
                        return Err(EROFS);
                    }
                    let meta = node.stat().map_err(FsError::to_errno)?;
                    check_chown_perm(task, &meta, uid, gid)?;
                    node.set_owner_as(uid, gid, &task.fs_creds())
                        .map_err(FsError::to_errno)?;
                } else {
                    let path = task.path(a, &raw)?;
                    let follow = e & 0x100 == 0;
                    let meta = match self.with_proc_view(task, || {
                        volume
                            .vfs
                            .stat_as(path.base(), &path.name, follow, &task.fs_creds())
                    }) {
                        Ok(meta) => meta,
                        Err(FsError::ExternalFd(pid, target_fd)) => {
                            self.resolve_external_fd(task, pid, target_fd)?;
                            return Err(EINVAL);
                        }
                        Err(err) => return Err(err.to_errno()),
                    };
                    self.with_proc_view(task, || {
                        if volume
                            .vfs
                            .read_only_with_follow_as(
                                path.base(),
                                &path.name,
                                follow,
                                &task.fs_creds(),
                            )
                            .map_err(FsError::to_errno)?
                        {
                            return Err(EROFS);
                        }
                        check_chown_perm(task, &meta, uid, gid)?;
                        volume
                            .vfs
                            .set_owner_as(
                                path.base(),
                                &path.name,
                                follow,
                                uid,
                                gid,
                                &task.fs_creds(),
                            )
                            .map_err(FsError::to_errno)
                    })?;
                }
                0
            }
            nr::SYNC => {
                let _ = task.files.mappings.reap();
                task.vfs().sync_all().map_err(FsError::to_errno)?;
                0
            }
            nr::FSYNC | nr::FDATASYNC => {
                let fd = task.fds.get(a)?;
                if fd.is_path_only() {
                    return Err(EBADF);
                }
                let node = fd.node().map_err(|_| EINVAL)?;
                task.files.mappings.sync_file(node)?;
                node.sync().map_err(FsError::to_errno)?;
                let _ = task.files.mappings.reap();
                0
            }
            nr::TIMERFD_CREATE => task.fds.timerfd(a, b)?,
            nr::TIMERFD_SETTIME => {
                const TFD_TIMER_ABSTIME: usize = 1;
                const TFD_TIMER_CANCEL_ON_SET: usize = 2;
                if b & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 {
                    return Err(EINVAL);
                }
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let tf = file.timerfd()?;
                let mem = task.memory.borrow();
                let mut raw = [0u8; abi::Itimerspec::SIZE];
                mem.read(c, &mut raw)?;
                let spec = abi::Itimerspec::from_bytes(&raw);
                let iv_total = spec.it_interval.checked_nonneg_ns().ok_or(EINVAL)?;
                let val_total = spec.it_value.checked_nonneg_ns().ok_or(EINVAL)?;
                if d != 0 {
                    mem.check(d, abi::Itimerspec::SIZE, true)?;
                }
                let ((old_rem, old_iv), was_canceled) = tf.borrow_mut().settime(
                    b & TFD_TIMER_ABSTIME != 0,
                    b & TFD_TIMER_CANCEL_ON_SET != 0,
                    val_total,
                    iv_total,
                );
                if d != 0 {
                    let out = abi::Itimerspec::from_ns(old_iv, old_rem).to_bytes();
                    mem.write(d, &out)?;
                }
                if was_canceled {
                    return Err(ECANCELED);
                }
                0
            }
            nr::TIMERFD_GETTIME => {
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let tf = file.timerfd()?;
                let (rem, iv) = tf.borrow_mut().gettime();
                let out = abi::Itimerspec::from_ns(iv, rem).to_bytes();
                task.memory.borrow().write(b, &out)?;
                0
            }
            nr::UMASK => core::mem::replace(&mut task.fs_context.borrow_mut().umask, a & 0o777),
            nr::PRCTL => match a {
                1 => {
                    // PR_SET_PDEATHSIG
                    if b > 64 {
                        return Err(EINVAL);
                    }
                    task.pdeathsig = b as i32;
                    0
                }
                2 => {
                    // PR_GET_PDEATHSIG
                    task.memory
                        .borrow()
                        .write(b, &task.pdeathsig.to_le_bytes())?;
                    0
                }
                3 => usize::from(task.dumpable), // PR_GET_DUMPABLE
                4 => {
                    // PR_SET_DUMPABLE
                    if b > 1 {
                        return Err(EINVAL);
                    }
                    task.dumpable = b as u8;
                    0
                }
                15 => {
                    // PR_SET_NAME
                    let mem = task.memory.borrow();
                    let mut comm = [0u8; 16];
                    for (i, slot) in comm.iter_mut().take(15).enumerate() {
                        let mut byte = [0u8; 1];
                        mem.read(b.checked_add(i).ok_or(EFAULT)?, &mut byte)?;
                        if byte[0] == 0 {
                            break;
                        }
                        *slot = byte[0];
                    }
                    task.comm = comm;
                    0
                }
                16 => {
                    // PR_GET_NAME
                    task.memory.borrow().write(b, &task.comm)?;
                    0
                }
                23 => {
                    // PR_CAPBSET_READ
                    if b > 40 {
                        return Err(EINVAL);
                    }
                    usize::from((task.creds.cap_bset >> b) & 1 != 0)
                }
                24 => {
                    // PR_CAPBSET_DROP
                    if task.creds.cap_effective & abi::CAP_SETPCAP == 0 {
                        return Err(EPERM);
                    }
                    if b > 40 {
                        return Err(EINVAL);
                    }
                    task.creds.cap_bset &= !(1u64 << b);
                    0
                }
                27 => task.creds.securebits as usize, // PR_GET_SECUREBITS
                28 => {
                    // PR_SET_SECUREBITS
                    const SECURE_ALL_BITS: usize = 0x55;
                    const SECURE_ALL_LOCKS: usize = SECURE_ALL_BITS << 1;
                    if task.creds.cap_effective & abi::CAP_SETPCAP == 0 {
                        return Err(EPERM);
                    }
                    if b & !(SECURE_ALL_BITS | SECURE_ALL_LOCKS) != 0 {
                        return Err(EINVAL);
                    }
                    let locked_mask = (task.creds.securebits & (SECURE_ALL_LOCKS as u32)) >> 1;
                    let locked_bits =
                        (task.creds.securebits & (SECURE_ALL_LOCKS as u32)) | locked_mask;
                    if (b as u32 ^ task.creds.securebits) & locked_bits != 0 {
                        return Err(EPERM);
                    }
                    task.creds.securebits = b as u32;
                    0
                }
                29 => {
                    // PR_SET_TIMERSLACK
                    task.timer_slack_ns = if b == 0 {
                        task.default_timer_slack_ns
                    } else {
                        b as u64
                    };
                    0
                }
                30 => task.timer_slack_ns as usize, // PR_GET_TIMERSLACK
                36 => {
                    // PR_SET_CHILD_SUBREAPER
                    task.group_signals.borrow_mut().is_child_subreaper = b != 0;
                    0
                }
                37 => {
                    // PR_GET_CHILD_SUBREAPER
                    let val = i32::from(task.group_signals.borrow().is_child_subreaper);
                    task.memory.borrow().write(b, &val.to_le_bytes())?;
                    0
                }
                38 => {
                    // PR_SET_NO_NEW_PRIVS
                    if b != 1 || c != 0 || d != 0 || e != 0 {
                        return Err(EINVAL);
                    }
                    task.no_new_privs = true;
                    0
                }
                39 => {
                    // PR_GET_NO_NEW_PRIVS
                    if b != 0 || c != 0 || d != 0 || e != 0 {
                        return Err(EINVAL);
                    }
                    usize::from(task.no_new_privs)
                }
                40 => {
                    // PR_GET_TID_ADDRESS
                    task.memory
                        .borrow()
                        .write(b, &task.clear_tid.to_le_bytes())?;
                    0
                }
                _ => return Err(EINVAL),
            },
            nr::SYSINFO => {
                let mut info = [0u8; 112];
                let uptime = hal::read_time() / self.timer.frequency.max(1);
                let free_bytes = (crate::mm::available_frames() * crate::mm::PAGE_SIZE) as u64;
                let total_bytes = (crate::mm::total_frames() * crate::mm::PAGE_SIZE) as u64;
                let total_bytes = total_bytes.max(free_bytes);
                let procs = (self.live().count() + 1) as u16;
                info[0..8].copy_from_slice(&uptime.to_le_bytes());
                info[32..40].copy_from_slice(&total_bytes.to_le_bytes());
                info[40..48].copy_from_slice(&free_bytes.to_le_bytes());
                info[80..82].copy_from_slice(&procs.to_le_bytes());
                info[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit = 1
                task.memory.borrow().write(a, &info)?;
                0
            }
            nr::FACCESSAT | nr::FACCESSAT2 => {
                // faccessat / faccessat2
                if c & !7 != 0 || (number == nr::FACCESSAT2 && d & !0x300 != 0) {
                    return Err(EINVAL);
                }
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let follow = !(number == nr::FACCESSAT2 && d & 0x100 != 0);
                let use_eff = number == nr::FACCESSAT2 && d & 0x200 != 0;
                let creds = if use_eff {
                    FsCreds {
                        uid: task.creds.euid,
                        gid: task.creds.egid,
                        groups: task.creds.groups.clone(),
                    }
                } else {
                    task.real_fs_creds()
                };
                match self.with_proc_view(task, || {
                    volume.vfs.stat_as(path.base(), &path.name, follow, &creds)
                }) {
                    Ok(info) => {
                        if c & usize::from(MAY_WRITE) != 0
                            && info.kind.writes_filesystem_data()
                            && self.with_proc_view(task, || {
                                volume
                                    .vfs
                                    .read_only_with_follow_as(
                                        path.base(),
                                        &path.name,
                                        follow,
                                        &creds,
                                    )
                                    .map_err(FsError::to_errno)
                            })?
                        {
                            return Err(EROFS);
                        }
                        creds
                            .check_access(&info, (c & 7) as u8)
                            .map_err(FsError::to_errno)?;
                    }
                    Err(FsError::ExternalFd(pid, target_fd)) => {
                        let orig = self.resolve_external_fd(task, pid, target_fd)?;
                        let (can_read, can_write) = orig.proc_access_caps();
                        if c & usize::from(MAY_EXEC) != 0 {
                            return Err(EACCES);
                        }
                        if c & usize::from(super::MAY_READ) != 0 && !can_read {
                            return Err(EACCES);
                        }
                        if c & usize::from(MAY_WRITE) != 0 && !can_write {
                            return Err(EACCES);
                        }
                    }
                    Err(err) => return Err(err.to_errno()),
                }
                0
            }
            nr::CHDIR => {
                let path =
                    task.path((-100isize) as usize, &task.memory.borrow().string(a, 4096)?)?;
                let dir = self
                    .with_proc_view(task, || {
                        volume.open_at_as_fs_err(
                            path.base(),
                            &path.name,
                            OpenFlags::PATH | OpenFlags::DIRECTORY,
                            0,
                            &task.fs_creds(),
                        )
                    })
                    .map_err(|e| match e {
                        FsError::ExternalFd(_, _) => ENOTDIR,
                        other => other.to_errno(),
                    })?;
                let meta = self.with_proc_view(task, || {
                    dir.check_open(OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                        .map_err(FsError::to_errno)?;
                    dir.stat().map_err(FsError::to_errno)
                })?;
                task.fs_creds()
                    .check_access(&meta, MAY_EXEC)
                    .map_err(FsError::to_errno)?;
                task.fs_context.borrow_mut().cwd = dir;
                0
            }
            nr::FCHDIR => {
                let fd = task.fds.get(a)?;
                let dir = fd.any_node()?;
                if dir.kind() != NodeKind::Directory {
                    return Err(ENOTDIR);
                }
                let meta = self.with_proc_view(task, || {
                    dir.check_open(OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                        .map_err(FsError::to_errno)?;
                    dir.stat().map_err(FsError::to_errno)
                })?;
                task.fs_creds()
                    .check_access(&meta, MAY_EXEC)
                    .map_err(FsError::to_errno)?;
                task.fs_context.borrow_mut().cwd = dir.clone_anchor();
                0
            }
            nr::CHROOT => {
                let volume = task.volume();
                let path =
                    task.path((-100isize) as usize, &task.memory.borrow().string(a, 4096)?)?;
                let dir = self
                    .with_proc_view(task, || {
                        volume.open_at_as_fs_err(
                            path.base(),
                            &path.name,
                            OpenFlags::PATH | OpenFlags::DIRECTORY,
                            0,
                            &task.fs_creds(),
                        )
                    })
                    .map_err(|e| match e {
                        FsError::ExternalFd(_, _) => ENOTDIR,
                        other => other.to_errno(),
                    })?;
                let meta = self.with_proc_view(task, || {
                    dir.check_open(OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                        .map_err(FsError::to_errno)?;
                    dir.stat().map_err(FsError::to_errno)
                })?;
                task.fs_creds()
                    .check_access(&meta, MAY_EXEC)
                    .map_err(FsError::to_errno)?;
                if task.creds.cap_effective & abi::CAP_SYS_CHROOT == 0 {
                    return Err(EPERM);
                }
                task.fs_context.borrow_mut().root = Some(dir);
                0
            }
            nr::OPENAT => {
                let path = task.path(a, &task.memory.borrow().string(b, 4096)?)?;
                let creds = task.fs_creds();
                let mode = d & !task.fs_context.borrow().umask;
                match self.with_proc_view(task, || {
                    task.fds
                        .open_as_fs_err(&volume, path.base(), &path.name, c, mode, &creds)
                }) {
                    Ok(new_fd) => {
                        if let Ok(opened) = task.fds.get(new_fd)
                            && let Ok(desc) = opened.any_node()
                            && let Ok(st) = desc.stats()
                            && matches!(st.magic, 0x9fa0 | crate::fs::CGROUP2_SUPER_MAGIC)
                        {
                            opened.set_opener(task.opener_creds());
                            if st.magic == 0x9fa0
                                && let Some((pid, name)) =
                                    crate::fs::vfs::pseudo::namespace_handle(desc.identity().1)
                            {
                                use super::Namespace::*;
                                let target = match self.check_proc_ptrace_read(
                                    task,
                                    pid.map_or(task.tgid, |p| p as usize),
                                ) {
                                    Ok(t) => t,
                                    Err(e) => {
                                        task.fds.close(new_fd)?;
                                        return Err(e);
                                    }
                                };
                                *opened.namespace.borrow_mut() = Some(match name {
                                    "uts" => Uts(target.uts_ns.clone()),
                                    "ipc" => Ipc(target.ipc_ns.clone()),
                                    "pid" => Pid(target.pid_ns.clone()),
                                    "net" => Net(target.net_ns.clone()),
                                    "mnt" => Mount(target.mount_ns.clone()),
                                    _ => unreachable!(),
                                });
                            }
                        }
                        new_fd
                    }
                    Err(Ok(FsError::ExternalFd(pid, target_fd))) => {
                        let orig = self.resolve_external_fd(task, pid, target_fd)?;
                        let reopened = orig.reopen_proc_fd(c)?;
                        reopened.set_opener(task.opener_creds());
                        task.fds
                            .install_existing(reopened, c & super::fd::CLOEXEC != 0)?
                    }
                    Err(Ok(fs_err)) => return Err(fs_err.to_errno()),
                    Err(Err(errno)) => return Err(errno),
                }
            }
            nr::CLOSE => {
                let file = task.fds.get(a)?;
                task.fds.close(a)?;
                Self::on_closed_file(task, &file);
                let _ = task.files.mappings.reap();
                0
            }
            nr::CLOSE_RANGE => {
                for file in task.fds.close_range(a, b, c)? {
                    Self::on_closed_file(task, &file);
                }
                let _ = task.files.mappings.reap();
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
                // socket(domain, type, protocol)：SOCK_CLOEXEC/SOCK_NONBLOCK 在 type 里。
                let flags = b & !0xf;
                if flags & !(NONBLOCK | super::fd::CLOEXEC) != 0 {
                    return Err(EINVAL);
                }
                task.fds.check_free_slot()?;
                let socket = crate::net::socket_in_ns(task.net_ns.id(), a, b & 0xf, c)?;
                task.fds.socket(socket, flags)?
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
                let file = task.fds.get(a)?;
                let socket = file.socket()?.clone();
                let mem = task.memory.borrow();
                let (addr, port) = sockaddr(&mem, b, c)?;
                drop(mem);
                match crate::net::connect(&socket, addr, port, file.flags() & NONBLOCK != 0) {
                    Ok(()) => 0,
                    // 阻塞 socket 先挂起，握手定下来后再重入把结论返回。
                    Err(crate::net::EINPROGRESS) if file.flags() & NONBLOCK == 0 => {
                        return Ok(Action::Block(Wait::Connect(a)));
                    }
                    Err(error) => return Err(error),
                }
            }
            nr::ACCEPT | nr::ACCEPT4 => {
                let file = task.fds.get(a)?;
                let socket = file.socket()?.clone();
                let flags = if number == nr::ACCEPT4 { d } else { 0 };
                if flags & !(NONBLOCK | super::fd::CLOEXEC) != 0 {
                    return Err(EINVAL);
                }
                task.fds.check_free_slot()?;
                let mem = task.memory.borrow();
                let out = sockaddr_output(&mem, b, c, &socket)?;
                let accepted = match crate::net::accept(&socket) {
                    Ok(accepted) => accepted,
                    // 队列空：非阻塞直接返回，阻塞时挂到监听 fd 上等队列非空。
                    Err(crate::net::EAGAIN) if file.flags() & NONBLOCK == 0 => {
                        return socket_read_wait(a, &socket);
                    }
                    Err(e) => return Err(e),
                };
                if let Some(len) = out {
                    let endpoint = accepted.peer_endpoint().ok_or(crate::net::ENOTCONN)?;
                    write_sockaddr(&mem, b, len, c, endpoint)?;
                }
                task.fds.socket(accepted, flags)?
            }
            nr::SENDMSG | nr::RECVMSG | nr::SENDMMSG | nr::RECVMMSG => {
                return self.socket_messages(task, number, args);
            }
            nr::SENDTO => {
                // sendto(fd, buf, len, flags, dest_addr, addrlen)
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                let len = c.min(SOCKET_IO_MAX);
                let mem = task.memory.borrow();
                mem.check(b, len, false)?;
                let dest = if e != 0 {
                    let (addr, port) = sockaddr(&mem, e, f)?;
                    Some(crate::net::IpEndpoint::new(addr, port))
                } else {
                    None
                };
                let mut data = io_buffer(len)?;
                mem.read(b, &mut data)?;
                drop(mem);
                match socket.write(&data, dest) {
                    Err(EAGAIN)
                        if socket.is_tcp()
                            && file.flags() & NONBLOCK == 0
                            && d & MSG_DONTWAIT == 0 =>
                    {
                        return Ok(Action::Block(Wait::SocketWrite(a)));
                    }
                    result => result?,
                }
            }
            nr::RECVFROM => {
                // recvfrom(fd, buf, len, flags, src_addr, addrlen)
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                if socket.is_listener() {
                    return Err(crate::net::ENOTCONN);
                }
                let len = c.min(SOCKET_IO_MAX);
                let mem = task.memory.borrow();
                // 确保数据区和可选的地址输出都可写，再从协议栈消费。
                mem.check(b, len, true)?;
                let out = sockaddr_output(&mem, e, f, socket)?;
                let mut data = io_buffer(len)?;
                let (n, from) = match socket.recv_from(&mut data) {
                    Err(EAGAIN) if file.flags() & NONBLOCK == 0 && d & MSG_DONTWAIT == 0 => {
                        return socket_read_wait(a, socket);
                    }
                    other => other?,
                };
                mem.write(b, &data[..n])?;
                if let (Some(len), Some(endpoint)) = (out, from) {
                    write_sockaddr(&mem, e, len, f, endpoint)?;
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
                let len = read_addrlen(&mem, c)?;
                write_sockaddr(&mem, b, len, c, endpoint)?;
                0
            }
            nr::SETSOCKOPT => {
                // setsockopt(fd, level, optname, optval, optlen)
                let file = task.fds.get(a)?;
                let socket = file.socket()?;
                match (b, c) {
                    (1, SO_RCVTIMEO_OLD | SO_RCVTIMEO_NEW) => {
                        let timeout =
                            recv_timeout(&task.memory.borrow(), d, e, self.timer.frequency)?;
                        socket.recv_timeout_ticks.set(timeout);
                        0
                    }
                    // SOL_SOCKET：SO_REUSEADDR(2) 与 SO_REUSEPORT(15) 独立记录供同端口 UDP 分流判定。
                    (1, 2) | (1, 15) => {
                        let mem = task.memory.borrow();
                        if e < size_of::<i32>() {
                            return Err(EINVAL);
                        }
                        let mut raw = [0u8; 4];
                        mem.read(d, &mut raw)?;
                        let enabled = i32::from_le_bytes(raw) != 0;
                        if c == 2 {
                            socket.set_reuse_addr(enabled);
                        } else {
                            socket.set_reuse_port(enabled);
                        }
                        0
                    }
                    // SOL_SOCKET：保活、收发缓冲、linger 接受（缓冲大小暂不改变行为）。
                    (1, 9) | (1, 7) | (1, 8) | (1, 13) => 0,
                    // IPPROTO_TCP 的 TCP_NODELAY：smoltcp 本来就不攒包。
                    (6, 1) => 0,
                    // IPPROTO_IPV6 的 IPV6_V6ONLY：回环上通配监听同时接 IPv4。
                    (41, 26) => 0,
                    _ => return Err(ENOPROTOOPT),
                }
            }
            nr::GETSOCKOPT => {
                // getsockopt(fd, level, optname, optval, optlen)
                let socket = task.fds.get(a)?.socket()?.clone();
                let mem = task.memory.borrow();
                let capacity = read_addrlen(&mem, e)?;
                if b == 1 && matches!(c, SO_RCVTIMEO_OLD | SO_RCVTIMEO_NEW) {
                    let bytes = super::signal::pair(
                        socket.recv_timeout_ticks.get().unwrap_or(0),
                        1_000_000,
                        self.timer.frequency,
                    );
                    let size = capacity.min(bytes.len());
                    mem.write(d, &bytes[..size])?;
                    mem.write(e, &(size as u32).to_le_bytes())?;
                    return Ok(Action::Return(0));
                }
                let size = capacity.min(size_of::<i32>());
                // 特别是 SO_ERROR，确认能交付结果之后再清除待报告的错误。
                mem.check(d, size, true)?;
                let value: i32 = match (b, c) {
                    (1, 3) => {
                        if socket.is_tcp() {
                            1
                        } else {
                            2
                        }
                    }
                    (1, 2) => i32::from(socket.reuse_addr()),
                    (1, 15) => i32::from(socket.reuse_port()),
                    (1, 9) | (6, 1) => 1,
                    // SO_ERROR：把待报告的 connect 错误取走，读一次清一次。
                    (1, 4) => socket.take_connect_error() as i32,
                    (1, 7) | (1, 8) => SOCKET_IO_MAX as i32,
                    _ => return Err(ENOPROTOOPT),
                };
                mem.write(d, &value.to_le_bytes()[..size])?;
                mem.write(e, &(size as u32).to_le_bytes())?;
                0
            }
            nr::SHUTDOWN => {
                task.fds.get(a)?.socket()?.shutdown(b)?;
                0
            }
            nr::GETDENTS64 => self.with_proc_view(task, || getdents(task, a, b, c))?,
            nr::LSEEK => self.with_proc_view(task, || task.fds.get(a)?.seek(b as i64, c))?,
            nr::READ | nr::WRITE => {
                return io(
                    self,
                    task,
                    a,
                    Cow::Borrowed(&[(b, c)]),
                    IoOpts {
                        write: number == nr::WRITE,
                        vectored: false,
                        append: false,
                    },
                );
            }
            nr::READV | nr::WRITEV => {
                task.fds.get(a)?;
                let vectors = read_iovecs(&task.memory.borrow(), b, c)?;
                return io(
                    self,
                    task,
                    a,
                    Cow::Owned(vectors),
                    IoOpts {
                        write: number == nr::WRITEV,
                        vectored: true,
                        append: false,
                    },
                );
            }
            nr::PREAD64 | nr::PWRITE64 => {
                let file = task.fds.get(a)?;
                let offset = u64::try_from(d as i64).map_err(|_| EINVAL)?;
                return pio(
                    self,
                    task,
                    &file,
                    &[(b, c)],
                    offset,
                    IoOpts {
                        write: number == nr::PWRITE64,
                        vectored: false,
                        append: false,
                    },
                );
            }
            nr::PREADV | nr::PWRITEV => {
                let file = task.fds.get(a)?;
                let offset = u64::try_from(d as i64).map_err(|_| EINVAL)?;
                let vectors = read_iovecs(&task.memory.borrow(), b, c)?;
                return pio(
                    self,
                    task,
                    &file,
                    &vectors,
                    offset,
                    IoOpts {
                        write: number == nr::PWRITEV,
                        vectored: true,
                        append: false,
                    },
                );
            }
            nr::PREADV2 | nr::PWRITEV2 => {
                const RWF_HIPRI: u32 = 0x01;
                const RWF_DSYNC: u32 = 0x02;
                const RWF_SYNC: u32 = 0x04;
                const RWF_NOWAIT: u32 = 0x08;
                const RWF_APPEND: u32 = 0x10;
                const RWF_SUPPORTED: u32 =
                    RWF_HIPRI | RWF_DSYNC | RWF_SYNC | RWF_NOWAIT | RWF_APPEND;
                let write = number == nr::PWRITEV2;
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let offset = d as i64;
                if offset < -1 {
                    return Err(EINVAL);
                }
                if offset >= 0 {
                    if file.is_anon_fd() {
                        return Err(ESPIPE);
                    }
                    let node = file.node().map_err(|_| ESPIPE)?;
                    if !matches!(
                        node.kind(),
                        NodeKind::RegularFile
                            | NodeKind::Directory
                            | NodeKind::BlockDevice
                            | NodeKind::CharDevice
                    ) || node.console_io().is_some()
                    {
                        return Err(ESPIPE);
                    }
                }
                if (write && !file.can_write()) || (!write && !file.can_read()) {
                    return Err(EBADF);
                }
                if offset >= 0
                    && file
                        .node()
                        .is_ok_and(|node| node.kind() == NodeKind::Directory)
                {
                    return Err(EISDIR);
                }
                let vectors = read_iovecs(&task.memory.borrow(), b, c)?;
                let flags = args[5] as u32;
                if flags & !RWF_SUPPORTED != 0 {
                    return Err(EOPNOTSUPP);
                }
                if flags & RWF_NOWAIT != 0 {
                    let Ok(node) = file.node() else {
                        return Err(EOPNOTSUPP);
                    };
                    if !matches!(node.kind(), NodeKind::RegularFile | NodeKind::BlockDevice) {
                        return Err(EOPNOTSUPP);
                    }
                }
                let opts = IoOpts {
                    write,
                    vectored: true,
                    append: write && flags & RWF_APPEND != 0,
                };
                let action = if offset == -1 {
                    io(self, task, a, Cow::Owned(vectors), opts)?
                } else {
                    pio(self, task, &file, &vectors, offset as u64, opts)?
                };
                if write
                    && flags & (RWF_DSYNC | RWF_SYNC) != 0
                    && matches!(action, Action::Return(n) if n > 0)
                    && let Ok(node) = file.node()
                    && matches!(node.kind(), NodeKind::RegularFile | NodeKind::BlockDevice)
                {
                    node.sync().map_err(FsError::to_errno)?;
                }
                return Ok(action);
            }
            nr::PSELECT6 | nr::PPOLL => {
                return super::poll::start(task, number, args, self.timer.frequency);
            }
            nr::SIGNALFD4 => {
                if d & !(NONBLOCK | super::fd::CLOEXEC) != 0 || c != 8 {
                    return Err(EINVAL);
                }
                let mut raw = [0u8; 8];
                task.memory.borrow().read(b, &mut raw)?;
                let mask = u64::from_le_bytes(raw) & !abi::UNMASKABLE_SIGNALS;
                let ufd = a as i32;
                if ufd == -1 {
                    task.fds.signalfd(mask, d)?
                } else if ufd < -1 {
                    return Err(EBADF);
                } else {
                    let file = task.fds.get(a)?;
                    if file.is_path_only() {
                        return Err(EBADF);
                    }
                    let mut sfd = file.signalfd()?.borrow_mut();
                    sfd.mask = mask;
                    sfd.mask_gen = sfd.mask_gen.wrapping_add(1);
                    a
                }
            }
            nr::NEWFSTATAT => {
                let info = self.info_at(task, a, b, d)?;
                stat(task, c, &info)?;
                0
            }
            nr::FSTAT => {
                let meta = self.with_proc_view(task, || task.fds.get(a)?.metadata())?;
                stat(task, b, &meta)?;
                0
            }
            nr::EXIT => return Ok(Action::ExitThread(((a as i32) & 255) << 8)),
            nr::EXIT_GROUP => return Ok(Action::Exit(((a as i32) & 255) << 8)),
            nr::CAPGET => {
                self.capget(task, a, b)?;
                0
            }
            nr::CAPSET => {
                self.capset(task, a, b)?;
                0
            }
            nr::SET_TID_ADDRESS => {
                task.clear_tid = a;
                task.pid_ns.vpid_of(task.pid)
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
                return Ok(Action::Block(Wait::Until(until, b)));
            }
            nr::CLOCK_SETTIME => {
                let clk = a as i32;
                if clk != 0 {
                    return Err(EINVAL);
                }
                let mut raw = [0u8; abi::Timespec::SIZE];
                task.memory.borrow().read(b, &mut raw)?;
                let ts = abi::Timespec::from_bytes(&raw);
                let ns = ts.checked_nonneg_ns().ok_or(EINVAL)?;
                if !task.has_init_cap(abi::CAP_SYS_TIME) {
                    return Err(EPERM);
                }
                super::runtime::set_realtime_ns(ns);
                0
            }
            nr::SETTIMEOFDAY => {
                let ns = if a != 0 {
                    let mut raw = [0u8; abi::Timeval::SIZE];
                    task.memory.borrow().read(a, &mut raw)?;
                    Some(
                        abi::Timeval::from_bytes(&raw)
                            .checked_nonneg_ns()
                            .ok_or(EINVAL)?,
                    )
                } else {
                    None
                };
                let tz = if b != 0 {
                    let mut raw = [0u8; abi::Timezone::SIZE];
                    task.memory.borrow().read(b, &mut raw)?;
                    Some(abi::Timezone::from_bytes(&raw))
                } else {
                    None
                };
                if !task.has_init_cap(abi::CAP_SYS_TIME) {
                    return Err(EPERM);
                }
                if let Some(tz) = tz
                    && !tz.is_valid()
                {
                    return Err(EINVAL);
                }
                if let Some(ns) = ns {
                    super::runtime::set_realtime_ns(ns);
                }
                0
            }
            nr::CLOCK_GETTIME => {
                let clk = a as i32;
                if matches!(clk, 0 | 5) {
                    let ns = super::runtime::realtime_ns().ok_or(ENOSYS)?;
                    time_pair(task, b, ns / 1_000_000_000, ns % 1_000_000_000)?;
                    return Ok(Action::Return(0));
                }
                // CLOCK_MONOTONIC, MONOTONIC_RAW, MONOTONIC_COARSE, BOOTTIME 及动态进程/线程 CPU 时钟
                let ticks = match clk {
                    1 | 4 | 6 | 7 => hal::read_time(),
                    2 => {
                        let sum = self.group_usage(task, false);
                        sum.user.saturating_add(sum.system)
                    }
                    3 => task.usage.user.saturating_add(task.usage.system),
                    clk if clk < 0 => self.dynamic_cpu_clock_ticks(task, clk)?,
                    _ => return Err(EINVAL),
                };
                self.write_time(task, b, ticks, 1_000_000_000)?;
                0
            }
            nr::CLOCK_GETRES => {
                let clk = a as i32;
                if clk < 0 {
                    let _ = self.dynamic_cpu_clock_ticks(task, clk)?;
                } else if !matches!(clk, 0..=7) {
                    return Err(EINVAL);
                }
                if b != 0 {
                    let res_ns = (1_000_000_000 / self.timer.frequency).max(1);
                    time_pair(task, b, 0, res_ns)?;
                }
                0
            }
            nr::CLOCK_NANOSLEEP => {
                const TIMER_ABSTIME: usize = 1;
                let clk = a as i32;
                if matches!(clk, 3..=6) {
                    return Err(EOPNOTSUPP);
                }
                if !matches!(clk, 0 | 1 | 7) || b & !TIMER_ABSTIME != 0 {
                    return Err(EINVAL);
                }
                let mut time = [0u8; 16];
                task.memory.borrow().read(c, &mut time)?;
                let sec = i64::from_le_bytes(time[..8].try_into().unwrap());
                let ns = i64::from_le_bytes(time[8..].try_into().unwrap());
                if sec < 0 || !(0..1_000_000_000).contains(&ns) {
                    return Err(EINVAL);
                }
                let req_ns = (sec as u128) * 1_000_000_000 + (ns as u128);
                let freq = u128::from(self.timer.frequency);
                if b & TIMER_ABSTIME != 0 {
                    let until = if clk == 0 {
                        let now_ns = u128::from(super::runtime::realtime_ns().ok_or(ENOSYS)?);
                        if req_ns <= now_ns {
                            return Ok(Action::Return(0));
                        }
                        let delta = ((req_ns - now_ns) * freq).div_ceil(1_000_000_000);
                        hal::read_time().saturating_add(u64::try_from(delta).map_err(|_| EINVAL)?)
                    } else {
                        let target = (req_ns * freq).div_ceil(1_000_000_000);
                        let target = u64::try_from(target).map_err(|_| EINVAL)?;
                        if hal::read_time() >= target {
                            return Ok(Action::Return(0));
                        }
                        target
                    };
                    return Ok(Action::Block(Wait::Until(until, 0)));
                }
                let ticks = (req_ns * freq).div_ceil(1_000_000_000);
                if ticks == 0 {
                    return Ok(Action::Return(0));
                }
                let until =
                    hal::read_time().saturating_add(u64::try_from(ticks).map_err(|_| EINVAL)?);
                return Ok(Action::Block(Wait::Until(until, d)));
            }
            nr::SYSLOG => return syslog(task, a as i32, b, c as i32),
            nr::SCHED_GET_PRIORITY_MAX => match a as i32 {
                SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => 0,
                SCHED_FIFO | SCHED_RR => 99,
                _ => return Err(EINVAL),
            },
            nr::SCHED_GET_PRIORITY_MIN => match a as i32 {
                SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => 0,
                SCHED_FIFO | SCHED_RR => 1,
                _ => return Err(EINVAL),
            },
            nr::SCHED_RR_GET_INTERVAL => {
                let pid = a as i32;
                if pid < 0 {
                    return Err(EINVAL);
                }
                let target = self.find_task(task, pid)?;
                let quantum_ns = if target.sched_policy == SCHED_FIFO {
                    0
                } else {
                    10_000_000
                };
                time_pair(task, b, 0, quantum_ns)?;
                0
            }
            nr::SCHED_GETATTR => {
                let pid = a as i32;
                let size = c as u32 as usize;
                if b == 0 || pid < 0 || d != 0 || !(48..=crate::mm::PAGE_SIZE).contains(&size) {
                    return Err(EINVAL);
                }
                let target = self.find_task(task, pid)?;
                let mut attr = [0u8; 48];
                attr[0..4].copy_from_slice(&48u32.to_le_bytes());
                attr[4..8].copy_from_slice(&(target.sched_policy as u32).to_le_bytes());
                let flags = if target.sched_reset_on_fork {
                    SCHED_FLAG_RESET_ON_FORK
                } else {
                    0
                };
                attr[8..16].copy_from_slice(&flags.to_le_bytes());
                attr[16..20].copy_from_slice(&i32::from(target.nice).to_le_bytes());
                attr[20..24].copy_from_slice(&target.sched_priority.to_le_bytes());
                if target.sched_policy == SCHED_DEADLINE {
                    let params = target.sched_deadline_params.map(u64::to_le_bytes);
                    attr[24..48].copy_from_slice(params.as_flattened());
                }
                let mem = task.memory.borrow();
                mem.check(b, size, true)?;
                mem.write(b, &attr)?;
                let zeros = [0u8; 64];
                let mut off = attr.len();
                while off < size {
                    let chunk = (size - off).min(zeros.len());
                    mem.write(b + off, &zeros[..chunk])?;
                    off += chunk;
                }
                0
            }
            nr::SCHED_SETATTR => {
                let pid = a as i32;
                if pid < 0 || c != 0 || b == 0 {
                    return Err(EINVAL);
                }
                let target = self.find_task(task, pid)?;
                let mut attr = [0u8; 48];
                task.memory.borrow().read(b, &mut attr)?;
                let size = u32::from_le_bytes(attr[0..4].try_into().unwrap());
                let policy = i32::from_le_bytes(attr[4..8].try_into().unwrap());
                let flags = u64::from_le_bytes(attr[8..16].try_into().unwrap());
                let sched_nice = i32::from_le_bytes(attr[16..20].try_into().unwrap());
                let priority = i32::from_le_bytes(attr[20..24].try_into().unwrap());
                if size < 48 || flags & !SCHED_FLAG_RESET_ON_FORK != 0 {
                    return Err(EINVAL);
                }
                let reset = flags & SCHED_FLAG_RESET_ON_FORK != 0;
                let new_nice = if matches!(policy, SCHED_NORMAL | SCHED_BATCH) {
                    if !(-20..=19).contains(&sched_nice) {
                        return Err(EINVAL);
                    }
                    Some(sched_nice as i8)
                } else {
                    None
                };
                let deadline_params = if policy == SCHED_DEADLINE {
                    let runtime = u64::from_le_bytes(attr[24..32].try_into().unwrap());
                    let deadline = u64::from_le_bytes(attr[32..40].try_into().unwrap());
                    let period = u64::from_le_bytes(attr[40..48].try_into().unwrap());
                    let period = if period == 0 { deadline } else { period };
                    if priority != 0 || runtime == 0 || runtime > deadline || deadline > period {
                        return Err(EINVAL);
                    }
                    [runtime, deadline, period]
                } else {
                    check_sched_priority(policy, priority)?;
                    [0; 3]
                };
                check_sched_permission(task, target, policy, priority, reset)?;
                if let Some(nice) = new_nice
                    && nice < target.nice
                    && task.creds.euid != 0
                {
                    let limit = target.rlimits.borrow()[abi::RLIMIT_NICE][0];
                    let need = (20 - i32::from(nice)) as usize;
                    if need > limit {
                        return Err(EPERM);
                    }
                }
                self.update_sched(
                    task,
                    pid,
                    SchedUpdate {
                        policy,
                        priority,
                        nice: new_nice,
                        reset,
                        deadline_params,
                    },
                );
                0
            }
            nr::SCHED_GETSCHEDULER => {
                let pid = a as i32;
                if pid < 0 {
                    return Err(EINVAL);
                }
                let target = self.find_task(task, pid)?;
                (target.sched_policy
                    | if target.sched_reset_on_fork {
                        SCHED_RESET_ON_FORK
                    } else {
                        0
                    }) as usize
            }
            nr::SCHED_GETPARAM => {
                let pid = a as i32;
                if pid < 0 || b == 0 {
                    return Err(EINVAL);
                }
                let prio = self.find_task(task, pid)?.sched_priority;
                task.memory.borrow().write(b, &prio.to_le_bytes())?;
                0
            }
            nr::SCHED_SETSCHEDULER | nr::SCHED_SETPARAM => {
                let pid = a as i32;
                if pid < 0 {
                    return Err(EINVAL);
                }
                let (policy, param_ptr) = if number == nr::SCHED_SETSCHEDULER {
                    (Some(b as i32), c)
                } else {
                    (None, b)
                };
                if param_ptr == 0 || policy.is_some_and(|policy| policy < 0) {
                    return Err(EINVAL);
                }
                let mut raw = [0u8; 4];
                task.memory.borrow().read(param_ptr, &mut raw)?;
                let priority = i32::from_le_bytes(raw);
                let target = self.find_task(task, pid)?;
                let (policy, reset) = match policy {
                    Some(policy) => (
                        policy & !SCHED_RESET_ON_FORK,
                        policy & SCHED_RESET_ON_FORK != 0,
                    ),
                    None => (target.sched_policy, target.sched_reset_on_fork),
                };
                check_sched_priority(policy, priority)?;
                check_sched_permission(task, target, policy, priority, reset)?;
                self.update_sched(
                    task,
                    pid,
                    SchedUpdate {
                        policy,
                        priority,
                        nice: None,
                        reset,
                        deadline_params: [0; 3],
                    },
                );
                0
            }
            nr::SCHED_GETAFFINITY => {
                let pid = a as i32;
                if pid < 0 || b < 8 || !b.is_multiple_of(8) {
                    return Err(EINVAL);
                }
                let _ = self.find_task(task, pid)?;
                let mut mask = [0u8; 8];
                mask[0] = 1; // 单 hart CPU 0
                task.memory.borrow().write(c, &mask)?;
                8
            }
            nr::SCHED_SETAFFINITY => {
                let pid = a as i32;
                if pid < 0 || b == 0 {
                    return Err(EINVAL);
                }
                let check_len = b.min(128);
                let mut buf = [0u8; 128];
                task.memory.borrow().read(c, &mut buf[..check_len])?;
                let target = self.find_task(task, pid)?;
                if task.creds.euid != 0 && !same_sched_owner(task, target) {
                    return Err(EPERM);
                }
                if buf[0] & 1 == 0 {
                    return Err(EINVAL);
                }
                0
            }
            nr::SCHED_YIELD => return Ok(Action::Yield),
            nr::GETITIMER | nr::SETITIMER => {
                return task.itimer(number, a, b, c, self.timer.frequency);
            }
            nr::TIMER_CREATE => self.timer_create(task, a as i32, b, c)?,
            nr::TIMER_GETTIME => self.timer_gettime(task, a as i32, b)?,
            nr::TIMER_GETOVERRUN => self.timer_getoverrun(task, a as i32)?,
            nr::TIMER_SETTIME => self.timer_settime(task, a as i32, b, c, d)?,
            nr::TIMER_DELETE => self.timer_delete(task, a as i32)?,
            nr::KILL | nr::TKILL | nr::TGKILL => return self.send_signal(task, number, a, b, c),
            nr::RT_SIGQUEUEINFO => {
                let pid = a as i32;
                let sig = b as i32;
                let mut info = [0u8; 128];
                task.memory.borrow().read(c, &mut info)?;
                let code = i32::from_le_bytes(info[8..12].try_into().unwrap());
                let value = usize::from_le_bytes(info[24..32].try_into().unwrap());
                if (code >= 0 || code == -6) && pid != task.pid_ns.vpid_of(task.pid) as i32 {
                    return Err(EPERM);
                }
                if !(0..=64).contains(&sig) {
                    return Err(EINVAL);
                }
                if pid <= 0 {
                    return Err(ESRCH);
                }
                return self.send_queued_signal(task, pid, sig, code, value);
            }
            nr::RT_SIGRETURN => return task.return_from_handler(),
            nr::SIGALTSTACK => return task.sigaltstack(a, b),
            nr::RT_SIGPENDING | nr::RT_SIGSUSPEND | nr::RT_SIGTIMEDWAIT => {
                return task.signal_wait(number, args, self.timer.frequency);
            }
            nr::RT_SIGACTION => {
                signal_action(task, a, b, c, d)?;
                if b != 0 && task.ignores(a) {
                    for t in self
                        .ready
                        .iter_mut()
                        .chain(self.blocked.iter_mut().map(|(t, _)| t))
                    {
                        if Rc::ptr_eq(&t.signal_actions, &task.signal_actions) {
                            t.discard_signal(a);
                        }
                    }
                }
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
                    let own = self.group_usage(task, false);
                    let children = self.group_usage(task, true);
                    let times = [own.user, own.system, children.user, children.system]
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
                let group = if a == 0 {
                    task.group
                } else {
                    let g = task.pid_ns.global_of(a).ok_or(ESRCH)?;
                    if g == task.pid || g == task.tgid {
                        task.group
                    } else {
                        self.live()
                            .find(|t| t.pid == g || t.tgid == g)
                            .map(|t| t.group)
                            .or_else(|| self.zombies.iter().find(|z| z.pid == g).map(|z| z.group))
                            .ok_or(ESRCH)?
                    }
                };
                task.pid_ns.vpid_of(group)
            }
            nr::GETSID => {
                let a = usize::try_from(a as i32).map_err(|_| ESRCH)?;
                let session = if a == 0 {
                    task.session
                } else {
                    let g = task.pid_ns.global_of(a).ok_or(ESRCH)?;
                    if g == task.tgid {
                        task.session
                    } else {
                        self.live()
                            .find(|t| t.tgid == g)
                            .map(|t| t.session)
                            .or_else(|| self.zombies.iter().find(|z| z.pid == g).map(|z| z.session))
                            .ok_or(ESRCH)?
                    }
                };
                task.pid_ns.vpid_of(session)
            }
            nr::SETSID => {
                if task.group == task.tgid
                    || self.live().any(|t| t.group == task.tgid)
                    || self.zombies.iter().any(|z| z.group == task.tgid)
                {
                    return Err(EPERM);
                }
                let tgid = task.tgid;
                let old_group = task.group;
                let old_session = task.session;
                task.group = tgid;
                task.session = tgid;
                task.has_ctty = false;
                for t in self
                    .ready
                    .iter_mut()
                    .chain(self.blocked.iter_mut().map(|(t, _)| t))
                {
                    if t.tgid == tgid {
                        t.group = tgid;
                        t.session = tgid;
                        t.has_ctty = false;
                    }
                }
                for old_id in [old_group, old_session] {
                    if old_id != 0
                        && old_id != task.tgid
                        && old_id != task.pid
                        && old_id != task.group
                        && old_id != task.session
                    {
                        self.reap_pid_refs(
                            &task.pid_ns,
                            0,
                            old_id,
                            0,
                            &[[task.pid, task.tgid, task.group, task.session]],
                        );
                    }
                }
                task.pid_ns.vpid_of(tgid)
            }
            nr::PERSONALITY => {
                let old = task.personality;
                let persona = a as u32;
                if persona != u32::MAX {
                    task.personality = persona;
                }
                old as usize
            }
            nr::UNAME => {
                const UNAME26: u32 = 0x0002_0000;
                let release = if task.personality & UNAME26 != 0 {
                    "2.6.75.0-focos"
                } else {
                    "4.15.0-focos"
                };
                let mut data = [0u8; 65 * 6];
                // release 表示 RISC-V Linux 用户 ABI 目标，version 保留 FocOS 自身版本。
                for (i, text) in [
                    (0, "FocOS"),
                    (2, release),
                    (3, "FocOS 0.1"),
                    (4, hal::MACHINE_NAME),
                ] {
                    data[i * 65..i * 65 + text.len()].copy_from_slice(text.as_bytes());
                }
                let uts = task.uts_ns.borrow();
                data[65..130].copy_from_slice(&uts.nodename);
                data[325..390].copy_from_slice(&uts.domainname);
                drop(uts);
                task.memory.borrow().write(a, &data)?;
                0
            }
            nr::SETHOSTNAME | nr::SETDOMAINNAME => {
                if !task.ns_capable(&task.uts_ns.borrow().user_ns, abi::CAP_SYS_ADMIN) {
                    return Err(EPERM);
                }
                let len = b as isize;
                if !(0..=64).contains(&len) {
                    return Err(EINVAL);
                }
                let mut buf = [0u8; 65];
                let n = len as usize;
                if n != 0 {
                    task.memory.borrow().read(a, &mut buf[..n])?;
                }
                let mut uts = task.uts_ns.borrow_mut();
                if number == nr::SETHOSTNAME {
                    uts.nodename = buf;
                } else {
                    uts.domainname = buf;
                }
                0
            }
            nr::GETCPU => {
                let mem = task.memory.borrow();
                if a != 0 {
                    mem.write(a, &0u32.to_le_bytes())?;
                }
                if b != 0 {
                    mem.write(b, &0u32.to_le_bytes())?;
                }
                0
            }
            nr::GETPRIORITY => self.get_priority(task, a as i32, b as i32)?,
            nr::SETPRIORITY => {
                self.set_priority(task, a as i32, b as i32, c as i32)?;
                0
            }
            nr::GETRLIMIT | nr::SETRLIMIT | nr::PRLIMIT64 => {
                let (pid, resource, new, old) = match number {
                    nr::GETRLIMIT => (0, a, 0, b),
                    nr::SETRLIMIT => (0, a, b, 0),
                    _ => (a as i32, b, c, d),
                };
                let res = resource as u32 as usize;
                if res >= 16 {
                    return Err(EINVAL);
                }
                let target = if pid == 0 || pid == task.pid as i32 || pid == task.tgid as i32 {
                    &*task
                } else {
                    self.live()
                        .find(|t| t.pid as i32 == pid || t.tgid as i32 == pid)
                        .ok_or(ESRCH)?
                };
                let cap = match res {
                    abi::RLIMIT_STACK => super::memory::STACK_CAPACITY,
                    abi::RLIMIT_NOFILE => super::fd::FD_LIMIT,
                    _ => usize::MAX,
                };
                let limits = match res {
                    abi::RLIMIT_STACK => target.stack_limit.get(),
                    abi::RLIMIT_NOFILE => target.fds.nofile_limit().get(),
                    i => target.rlimits.borrow()[i],
                };
                let mem = task.memory.borrow();
                let update = if new != 0 || number == nr::SETRLIMIT {
                    let mut bytes = [0; 16];
                    mem.read(new, &mut bytes)?;
                    let soft = usize::from_le_bytes(bytes[..8].try_into().unwrap());
                    let hard = usize::from_le_bytes(bytes[8..].try_into().unwrap());
                    if soft > hard {
                        return Err(EINVAL);
                    }
                    let same_owner =
                        target.creds.uid == task.creds.euid || target.creds.uid == task.creds.uid;
                    if hard > cap || (task.creds.euid != 0 && (hard > limits[1] || !same_owner)) {
                        return Err(EPERM);
                    }
                    Some([soft, hard])
                } else {
                    None
                };
                if old != 0 || number == nr::GETRLIMIT {
                    mem.write(old, limits.map(usize::to_le_bytes).as_flattened())?;
                }
                if let Some(update) = update {
                    target.rlimits.borrow_mut()[res] = update;
                    if res == abi::RLIMIT_CPU {
                        self.check_cpu_rlimit(target, Some(task));
                    } else if res == abi::RLIMIT_STACK {
                        target.stack_limit.set(update);
                    } else if res == abi::RLIMIT_NOFILE {
                        target.fds.nofile_limit().set(update);
                    }
                }
                0
            }
            nr::GETRUSAGE => {
                let usage = match a as isize {
                    0 => self.group_usage(task, false),
                    1 => task.usage,
                    -1 => self.group_usage(task, true),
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
            nr::GETPID => task.pid_ns.vpid_of(task.tgid),
            nr::GETTID => task.pid_ns.vpid_of(task.pid),
            nr::GETPPID => task.pid_ns.vpid_of(task.parent),
            nr::GETUID => task.user_ns.kuid_to_ns(task.creds.uid) as usize,
            nr::GETEUID => task.user_ns.kuid_to_ns(task.creds.euid) as usize,
            nr::GETGID => task.user_ns.kgid_to_ns(task.creds.gid) as usize,
            nr::GETEGID => task.user_ns.kgid_to_ns(task.creds.egid) as usize,
            nr::SETUID => {
                let raw = a as u32;
                let id = task.user_ns.map_to_kuid(raw).ok_or(EINVAL)?;
                let (ou, oe, os) = (task.creds.uid, task.creds.euid, task.creds.suid);
                let has_priv = task.creds.cap_effective & abi::CAP_SETUID != 0;
                if has_priv {
                    task.creds.uid = id;
                    task.creds.euid = id;
                    task.creds.suid = id;
                } else if id == task.creds.uid || id == task.creds.suid || id == task.creds.euid {
                    task.creds.euid = id;
                } else {
                    return Err(EPERM);
                }
                task.creds.fsuid = task.creds.euid;
                task.creds.on_uid_change(&task.user_ns, ou, oe, os);
                0
            }
            nr::SETGID => {
                let raw = a as u32;
                let id = task.user_ns.map_to_kgid(raw).ok_or(EINVAL)?;
                let has_priv = task.creds.cap_effective & abi::CAP_SETGID != 0;
                if has_priv {
                    task.creds.gid = id;
                    task.creds.egid = id;
                    task.creds.sgid = id;
                } else if id == task.creds.gid || id == task.creds.sgid || id == task.creds.egid {
                    task.creds.egid = id;
                } else {
                    return Err(EPERM);
                }
                task.creds.fsgid = task.creds.egid;
                0
            }
            nr::SETREUID => {
                let (raw_r, raw_e) = (a as u32, b as u32);
                let ruid = if raw_r == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kuid(raw_r).ok_or(EINVAL)?
                };
                let euid = if raw_e == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kuid(raw_e).ok_or(EINVAL)?
                };
                let old_uid = task.creds.uid;
                let old_euid = task.creds.euid;
                let old_suid = task.creds.suid;
                let has_priv = task.creds.cap_effective & abi::CAP_SETUID != 0;
                let ruid_ok = ruid == u32::MAX || ruid == old_uid || ruid == old_euid;
                let euid_ok =
                    euid == u32::MAX || euid == old_uid || euid == old_euid || euid == old_suid;
                if !has_priv && (!ruid_ok || !euid_ok) {
                    return Err(EPERM);
                }
                if ruid != u32::MAX {
                    task.creds.uid = ruid;
                }
                if euid != u32::MAX {
                    task.creds.euid = euid;
                }
                if ruid != u32::MAX || (euid != u32::MAX && euid != old_uid) {
                    task.creds.suid = task.creds.euid;
                }
                task.creds.fsuid = task.creds.euid;
                task.creds
                    .on_uid_change(&task.user_ns, old_uid, old_euid, old_suid);
                0
            }
            nr::SETREGID => {
                let (raw_r, raw_e) = (a as u32, b as u32);
                let rgid = if raw_r == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kgid(raw_r).ok_or(EINVAL)?
                };
                let egid = if raw_e == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kgid(raw_e).ok_or(EINVAL)?
                };
                let old_gid = task.creds.gid;
                let old_egid = task.creds.egid;
                let old_sgid = task.creds.sgid;
                let has_priv = task.creds.cap_effective & abi::CAP_SETGID != 0;
                let rgid_ok = rgid == u32::MAX || rgid == old_gid || rgid == old_egid;
                let egid_ok =
                    egid == u32::MAX || egid == old_gid || egid == old_egid || egid == old_sgid;
                if !has_priv && (!rgid_ok || !egid_ok) {
                    return Err(EPERM);
                }
                if rgid != u32::MAX {
                    task.creds.gid = rgid;
                }
                if egid != u32::MAX {
                    task.creds.egid = egid;
                }
                if rgid != u32::MAX || (egid != u32::MAX && egid != old_gid) {
                    task.creds.sgid = task.creds.egid;
                }
                task.creds.fsgid = task.creds.egid;
                0
            }
            nr::SETRESUID => {
                let (raw_r, raw_e, raw_s) = (a as u32, b as u32, c as u32);
                let ruid = if raw_r == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kuid(raw_r).ok_or(EINVAL)?
                };
                let euid = if raw_e == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kuid(raw_e).ok_or(EINVAL)?
                };
                let suid = if raw_s == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kuid(raw_s).ok_or(EINVAL)?
                };
                let (ou, oe, os) = (task.creds.uid, task.creds.euid, task.creds.suid);
                let has_priv = task.creds.cap_effective & abi::CAP_SETUID != 0;
                let allowed = |v: u32| v == u32::MAX || v == ou || v == oe || v == os;
                if !has_priv && (!allowed(ruid) || !allowed(euid) || !allowed(suid)) {
                    return Err(EPERM);
                }
                if ruid != u32::MAX {
                    task.creds.uid = ruid;
                }
                if euid != u32::MAX {
                    task.creds.euid = euid;
                }
                if suid != u32::MAX {
                    task.creds.suid = suid;
                }
                task.creds.fsuid = task.creds.euid;
                task.creds.on_uid_change(&task.user_ns, ou, oe, os);
                0
            }
            nr::SETRESGID => {
                let (raw_r, raw_e, raw_s) = (a as u32, b as u32, c as u32);
                let rgid = if raw_r == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kgid(raw_r).ok_or(EINVAL)?
                };
                let egid = if raw_e == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kgid(raw_e).ok_or(EINVAL)?
                };
                let sgid = if raw_s == u32::MAX {
                    u32::MAX
                } else {
                    task.user_ns.map_to_kgid(raw_s).ok_or(EINVAL)?
                };
                let (og, oe, os) = (task.creds.gid, task.creds.egid, task.creds.sgid);
                let has_priv = task.creds.cap_effective & abi::CAP_SETGID != 0;
                let allowed = |v: u32| v == u32::MAX || v == og || v == oe || v == os;
                if !has_priv && (!allowed(rgid) || !allowed(egid) || !allowed(sgid)) {
                    return Err(EPERM);
                }
                if rgid != u32::MAX {
                    task.creds.gid = rgid;
                }
                if egid != u32::MAX {
                    task.creds.egid = egid;
                }
                if sgid != u32::MAX {
                    task.creds.sgid = sgid;
                }
                task.creds.fsgid = task.creds.egid;
                0
            }
            nr::SETFSUID => {
                let old = task.user_ns.kuid_to_ns(task.creds.fsuid);
                let raw = a as u32;
                if let Some(id) = task.user_ns.map_to_kuid(raw)
                    && (task.creds.cap_effective & abi::CAP_SETUID != 0
                        || id == task.creds.uid
                        || id == task.creds.euid
                        || id == task.creds.suid
                        || id == task.creds.fsuid)
                {
                    task.creds.fsuid = id;
                }
                old as usize
            }
            nr::SETFSGID => {
                let old = task.user_ns.kgid_to_ns(task.creds.fsgid);
                let raw = a as u32;
                if let Some(id) = task.user_ns.map_to_kgid(raw)
                    && (task.creds.cap_effective & abi::CAP_SETGID != 0
                        || id == task.creds.gid
                        || id == task.creds.egid
                        || id == task.creds.sgid
                        || id == task.creds.fsgid)
                {
                    task.creds.fsgid = id;
                }
                old as usize
            }
            nr::GETRESUID => {
                let mem = task.memory.borrow();
                mem.write(a, &task.user_ns.kuid_to_ns(task.creds.uid).to_le_bytes())?;
                mem.write(b, &task.user_ns.kuid_to_ns(task.creds.euid).to_le_bytes())?;
                mem.write(c, &task.user_ns.kuid_to_ns(task.creds.suid).to_le_bytes())?;
                0
            }
            nr::GETRESGID => {
                let mem = task.memory.borrow();
                mem.write(a, &task.user_ns.kgid_to_ns(task.creds.gid).to_le_bytes())?;
                mem.write(b, &task.user_ns.kgid_to_ns(task.creds.egid).to_le_bytes())?;
                mem.write(c, &task.user_ns.kgid_to_ns(task.creds.sgid).to_le_bytes())?;
                0
            }
            nr::GETGROUPS => {
                let size = a as i32;
                if size < 0 {
                    return Err(EINVAL);
                }
                let len = task.creds.groups.len();
                if size == 0 {
                    return Ok(Action::Return(len));
                }
                if (size as usize) < len {
                    return Err(EINVAL);
                }
                if len != 0 {
                    let mut bytes = Vec::new();
                    bytes.try_reserve_exact(len * 4).map_err(|_| ENOMEM)?;
                    bytes.extend(
                        task.creds
                            .groups
                            .iter()
                            .flat_map(|&gid| task.user_ns.kgid_to_ns(gid).to_le_bytes()),
                    );
                    task.memory.borrow().write(b, &bytes)?;
                }
                len
            }
            nr::SETGROUPS => {
                if task.user_ns.setgroups_denied() || !task.user_ns.gid_map_written() {
                    return Err(EPERM);
                }
                if task.creds.cap_effective & abi::CAP_SETGID == 0 {
                    return Err(EPERM);
                }
                if a > 65536 {
                    return Err(EINVAL);
                }
                let mut groups = Vec::new();
                if a != 0 {
                    let mem = task.memory.borrow();
                    mem.check(b, a * 4, false)?;
                    groups.try_reserve_exact(a).map_err(|_| ENOMEM)?;
                    let mut bytes = [0; 256];
                    for offset in (0..a).step_by(bytes.len() / 4) {
                        let len = ((a - offset) * 4).min(bytes.len());
                        mem.read(b + offset * 4, &mut bytes[..len])?;
                        for &value in bytes[..len].as_chunks::<4>().0 {
                            let raw_gid = u32::from_le_bytes(value);
                            let gid = task.user_ns.map_to_kgid(raw_gid).ok_or(EINVAL)?;
                            groups.push(gid);
                        }
                    }
                    groups.sort_unstable();
                }
                task.creds.groups = Arc::from(groups);
                0
            }
            nr::MSGGET => task
                .ipc_ns
                .borrow_mut()
                .sysv
                .msgget(a as i32, b, &task.creds)?,
            nr::MSGSND => {
                const IPC_NOWAIT: usize = 0o4000;
                let (mtype, data) = task.ipc_ns.borrow().sysv.msgsnd_prepare(
                    &task.memory.borrow(),
                    a as i32,
                    b,
                    c,
                )?;
                if !task.ipc_ns.borrow_mut().sysv.try_msgsnd(
                    a as i32,
                    mtype,
                    &data,
                    &task.creds,
                    task.tgid,
                    false,
                )? {
                    if d & IPC_NOWAIT != 0 {
                        return Err(EAGAIN);
                    }
                    return Ok(Action::Block(Wait::MsgSend(
                        super::sysv_ipc::PendingMsgSend {
                            msqid: a as i32,
                            mtype,
                            data,
                        },
                    )));
                }
                0
            }
            nr::MSGRCV => {
                const IPC_NOWAIT: usize = 0o4000;
                if let Some(n) = task.ipc_ns.borrow_mut().sysv.try_msgrcv(
                    &task.memory.borrow(),
                    a as i32,
                    b,
                    c,
                    d as isize as i64,
                    e,
                    &task.creds,
                    task.tgid,
                    false,
                )? {
                    n
                } else {
                    if e & IPC_NOWAIT != 0 {
                        return Err(ENOMSG);
                    }
                    return Ok(Action::Block(Wait::MsgRecv(
                        super::sysv_ipc::PendingMsgRecv {
                            msqid: a as i32,
                            msgp: b,
                            msgsz: c,
                            msgtyp: d as isize as i64,
                            msgflg: e,
                        },
                    )));
                }
            }
            nr::MSGCTL => task.ipc_ns.borrow_mut().sysv.msgctl(
                &task.memory.borrow(),
                a as i32,
                b,
                c,
                &task.creds,
            )?,
            nr::SEMGET => {
                task.ipc_ns
                    .borrow_mut()
                    .sysv
                    .semget(a as i32, b as i32, c, &task.creds)?
            }
            nr::SEMOP | nr::SEMTIMEDOP => {
                let deadline = if number == nr::SEMTIMEDOP && d != 0 {
                    let mut raw = [0u8; abi::Timespec::SIZE];
                    task.memory.borrow().read(d, &mut raw)?;
                    let ns = abi::Timespec::from_bytes(&raw)
                        .checked_nonneg_ns()
                        .ok_or(EINVAL)?;
                    let ticks = (u128::from(ns) * u128::from(self.timer.frequency))
                        .div_ceil(1_000_000_000)
                        .min(u128::from(u64::MAX)) as u64;
                    Some(hal::read_time().saturating_add(ticks))
                } else {
                    None
                };
                if (a as i32) < 0 || c == 0 {
                    return Err(EINVAL);
                }
                if c > 500 {
                    return Err(E2BIG);
                }
                let ops = task
                    .ipc_ns
                    .borrow()
                    .sysv
                    .read_semops(&task.memory.borrow(), b, c)?;
                if let super::sysv_ipc::SemOpOutcome::Blocked { num, for_zero } =
                    task.ipc_ns.borrow_mut().sysv.try_semop(
                        a as i32,
                        &ops,
                        &task.creds,
                        task.tgid,
                        *task.sem_undo_id,
                        false,
                    )?
                {
                    if deadline.is_some_and(|dl| hal::read_time() >= dl) {
                        return Err(EAGAIN);
                    }
                    return Ok(Action::Block(Wait::SemOp(super::sysv_ipc::PendingSemOp {
                        semid: a as i32,
                        ops,
                        deadline,
                        blocked_num: num,
                        blocked_for_zero: for_zero,
                    })));
                }
                0
            }
            nr::SEMCTL => {
                let semid = a as i32;
                let semnum = b as i32;
                let (mut ncnt, mut zcnt) = (0usize, 0usize);
                for (waiter, wait) in &self.blocked {
                    if Rc::ptr_eq(&waiter.ipc_ns, &task.ipc_ns)
                        && let Wait::SemOp(p) = wait
                        && p.semid == semid
                        && i32::from(p.blocked_num) == semnum
                    {
                        if p.blocked_for_zero {
                            zcnt += 1;
                        } else {
                            ncnt += 1;
                        }
                    }
                }
                task.ipc_ns.borrow_mut().sysv.semctl(
                    &task.memory.borrow(),
                    semid,
                    semnum,
                    c,
                    d,
                    &task.creds,
                    task.tgid,
                    ncnt,
                    zcnt,
                )?
            }
            nr::SHMGET => {
                task.ipc_ns
                    .borrow()
                    .shm
                    .shmget(a as i32, b, c, &task.creds, task.tgid)?
            }
            nr::SHMAT => task.ipc_ns.borrow().shm.shmat(
                &mut task.memory.borrow_mut(),
                a as i32,
                b,
                c,
                &task.creds,
                task.tgid,
            )?,
            nr::SHMDT => {
                super::shm::ShmTable::shmdt_memory(&mut task.memory.borrow_mut(), a, task.tgid)?;
                0
            }
            nr::SHMCTL => {
                let memlock_limit = task.rlimits.borrow()[abi::RLIMIT_MEMLOCK][0];
                task.ipc_ns.borrow().shm.shmctl(
                    &task.memory.borrow(),
                    a as i32,
                    b,
                    c,
                    &task.creds,
                    memlock_limit,
                )?
            }
            nr::SOCKETPAIR => {
                if a != 1 {
                    return Err(EAFNOSUPPORT);
                }
                let sock_type = b & 0xf;
                let flags = b & !0xf;
                if !matches!(sock_type, 1 | 2 | 5) || c != 0 {
                    return Err(EINVAL);
                }
                task.memory.borrow().check(d, 8, true)?;
                let pair = task.fds.socketpair(flags)?;
                task.memory
                    .borrow()
                    .write(d, pair.map(i32::to_le_bytes).as_flattened())?;
                0
            }
            nr::BRK => {
                let (result, detached) = {
                    let mut mem = task.memory.borrow_mut();
                    let cg_owner = mem.cgroup_owner_tgid();
                    let old_brk = mem.brk(0, task.creds.euid == 0);
                    let old_end = old_brk.saturating_add(4095) & !4095;
                    let new_end = a.saturating_add(4095) & !4095;
                    let charge = if a > old_brk && new_end > old_end {
                        new_end - old_end
                    } else {
                        0
                    };
                    if charge > i64::MAX as usize {
                        return Ok(Action::Return(old_brk));
                    }
                    if charge > 0
                        && super::runtime::cgroup_hierarchy()
                            .try_charge_memory(cg_owner, charge as i64)
                            .is_err()
                    {
                        return Ok(Action::Return(old_brk));
                    }
                    let res = mem.brk(a, task.creds.euid == 0);
                    if charge > 0 && res <= old_brk {
                        let _ = super::runtime::cgroup_hierarchy()
                            .try_charge_memory(cg_owner, -(charge as i64));
                    } else if res > old_brk {
                        let res_end = res.saturating_add(4095) & !4095;
                        if res_end > old_end {
                            mem.record_cgroup_charged(old_end..res_end);
                        }
                        if charge > 0 && new_end > res_end {
                            let excess = new_end - res_end;
                            let _ = super::runtime::cgroup_hierarchy()
                                .try_charge_memory(cg_owner, -(excess as i64));
                        }
                    } else if res < old_brk {
                        let res_end = res.saturating_add(4095) & !4095;
                        let freed = mem.take_cgroup_charged_in(res_end..old_end);
                        if freed > 0 {
                            let _ = super::runtime::cgroup_hierarchy()
                                .try_charge_memory(cg_owner, -(freed as i64));
                        }
                    }
                    let detached = mem.take_detached_shm();
                    (res, detached)
                };
                super::shm::ShmTable::release_detached(&detached, task.tgid);
                result
            }
            nr::MUNMAP => {
                let (detached, uncharge, cg_owner) = {
                    let mut mem = task.memory.borrow_mut();
                    let cg_owner = mem.cgroup_owner_tgid();
                    mem.munmap(a, b)?;
                    let uncharge = if b > 0 {
                        let start = a & !4095;
                        let len = b.saturating_add(4095) & !4095;
                        mem.take_cgroup_charged_in(start..start.saturating_add(len))
                    } else {
                        0
                    };
                    (mem.take_detached_shm(), uncharge, cg_owner)
                };
                if uncharge > 0 && cg_owner != 0 {
                    let _ = super::runtime::cgroup_hierarchy()
                        .try_charge_memory(cg_owner, -(uncharge as i64));
                }
                super::shm::ShmTable::release_detached(&detached, task.tgid);
                let _ = task.files.mappings.reap();
                0
            }
            nr::MREMAP => {
                let (result, detached) = {
                    let mut mem = task.memory.borrow_mut();
                    let cg_owner = mem.cgroup_owner_tgid();
                    let res = mem.mremap(
                        &task.files.mappings,
                        [a, b, c, d, e],
                        task.creds.euid == 0,
                        |delta| {
                            super::runtime::cgroup_hierarchy()
                                .try_charge_memory(cg_owner, delta)
                                .map_err(|_| ENOMEM)
                        },
                    );
                    let detached = mem.take_detached_shm();
                    (res, detached)
                };
                super::shm::ShmTable::release_detached(&detached, task.tgid);
                let _ = task.files.mappings.reap();
                result?
            }
            nr::FUTEX => return self.futex(task, args),
            nr::SET_ROBUST_LIST => {
                if b != size_of::<[usize; 3]>() {
                    return Err(EINVAL);
                }
                task.robust_list = a;
                0
            }
            nr::GET_ROBUST_LIST => {
                let tid = a as i32;
                if tid < 0 {
                    return Err(EINVAL);
                }
                let head = if tid == 0 || tid == task.pid as i32 {
                    task.robust_list
                } else {
                    let target = self.live().find(|t| t.pid as i32 == tid).ok_or(ESRCH)?;
                    let allowed = target.tgid == task.tgid
                        || task.ns_capable(&target.user_ns, abi::CAP_SYS_PTRACE)
                        || (Rc::ptr_eq(&task.user_ns, &target.user_ns)
                            && target.dumpable == 1
                            && [target.creds.uid, target.creds.euid, target.creds.suid]
                                == [task.creds.uid; 3]
                            && [target.creds.gid, target.creds.egid, target.creds.sgid]
                                == [task.creds.gid; 3]
                            && target.creds.cap_permitted & !task.creds.cap_permitted == 0);
                    if !allowed {
                        return Err(EPERM);
                    }
                    target.robust_list
                };
                let mem = task.memory.borrow();
                mem.check(b, size_of::<usize>(), true)?;
                mem.check(c, size_of::<usize>(), true)?;
                mem.write(c, &size_of::<[usize; 3]>().to_le_bytes())?;
                mem.write(b, &head.to_le_bytes())?;
                0
            }
            nr::CLONE => return self.fork(task, args, None),
            nr::CLONE3 => return self.clone3(task, a, b),
            nr::PIDFD_OPEN => {
                let pid = a as i32;
                let flags = b as u32;
                if pid <= 0 || flags & !abi::PIDFD_NONBLOCK != 0 {
                    return Err(EINVAL);
                }
                let pid_u = task.pid_ns.global_of(pid as usize).ok_or(ESRCH)?;
                let state = if task.pid == pid_u {
                    if task.tgid != pid_u {
                        return Err(EINVAL);
                    }
                    task.pidfd_state.clone()
                } else if task.tgid == pid_u {
                    task.pidfd_state.clone()
                } else if let Some(t) = self.live().find(|t| t.pid == pid_u) {
                    if t.tgid != pid_u {
                        return Err(EINVAL);
                    }
                    t.pidfd_state.clone()
                } else if let Some(t) = self.live().find(|t| t.tgid == pid_u) {
                    t.pidfd_state.clone()
                } else if let Some(z) = self.zombies.iter().find(|z| z.pid == pid_u) {
                    z.pidfd_state.clone()
                } else {
                    return Err(ESRCH);
                };
                task.fds.pidfd(state, flags & abi::PIDFD_NONBLOCK != 0)?
            }
            nr::PIDFD_SEND_SIGNAL => {
                let flags = d as u32;
                if flags != 0 {
                    return Err(EINVAL);
                }
                let fd = i32::try_from(a as isize)
                    .ok()
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or(EBADF)?;
                let sig = b as i32;
                let info_ptr = c;
                let file = task.fds.get(fd)?;
                let (target_tgid, exited, reaped) = if let Ok(state) = file.pidfd() {
                    (state.tgid, state.exited.get(), state.reaped.get())
                } else if let Ok(node) = file.node()
                    && node.kind() == NodeKind::Directory
                    && node
                        .stats()
                        .ok()
                        .is_some_and(|st| st.magic == crate::fs::vfs::pseudo::PROC_SUPER_MAGIC)
                    && let Some(tgid) = crate::fs::vfs::pseudo::proc_pid_dir_tgid(node.identity().1)
                {
                    let alive = task.tgid == tgid || self.live().any(|t| t.tgid == tgid);
                    let zombie = !alive && self.zombies.iter().any(|z| z.pid == tgid);
                    (tgid, !alive, !alive && !zombie)
                } else {
                    return Err(EBADF);
                };
                if !(0..=64).contains(&sig) {
                    return Err(EINVAL);
                }
                let queued = if info_ptr != 0 {
                    let mut info = [0u8; 128];
                    task.memory.borrow().read(info_ptr, &mut info)?;
                    let si_signo = i32::from_le_bytes(info[0..4].try_into().unwrap());
                    if si_signo != sig {
                        return Err(EINVAL);
                    }
                    let code = i32::from_le_bytes(info[8..12].try_into().unwrap());
                    let value = usize::from_le_bytes(info[24..32].try_into().unwrap());
                    if (code >= 0 || code == -6) && target_tgid != task.pid {
                        return Err(EPERM);
                    }
                    Some((code, value))
                } else {
                    None
                };
                if reaped {
                    return Err(ESRCH);
                }
                let local_target = task.pid_ns.vpid_of(target_tgid);
                if local_target == 0 {
                    return Err(EINVAL);
                }
                if exited {
                    // 未回收僵尸：校验权限后返回 0（对齐 Linux pidfd_send_signal / kill 僵尸语义）。
                    let z = self
                        .zombies
                        .iter()
                        .find(|z| z.pid == target_tgid)
                        .ok_or(ESRCH)?;
                    if target_tgid != task.tgid && !task.ns_capable(&z.user_ns, abi::CAP_KILL) {
                        let same_session_cont = sig == 18 && z.session == task.session;
                        let uid_ok = task.creds.euid == z.uid || task.creds.uid == z.uid;
                        if !same_session_cont && !uid_ok {
                            return Err(EPERM);
                        }
                    }
                    return Ok(Action::Return(0));
                }
                if target_tgid != task.tgid {
                    let target = self.live_task_by_tgid(target_tgid).ok_or(ESRCH)?;
                    if !task.ns_capable(&target.user_ns, abi::CAP_KILL) {
                        let same_session_cont = sig == 18 && target.session == task.session;
                        let uid_ok = task.creds.euid == target.creds.uid
                            || task.creds.euid == target.creds.suid
                            || task.creds.uid == target.creds.uid
                            || task.creds.uid == target.creds.suid;
                        if !same_session_cont && !uid_ok {
                            return Err(EPERM);
                        }
                    }
                }
                return self.send_signal_with_info(
                    task,
                    nr::KILL,
                    local_target,
                    sig as usize,
                    0,
                    queued,
                );
            }
            nr::PIDFD_GETFD => {
                let flags = c as u32;
                if flags != 0 {
                    return Err(EINVAL);
                }
                let fd = i32::try_from(a as isize)
                    .ok()
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or(EBADF)?;
                let target_fd = i32::try_from(b as isize)
                    .ok()
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or(EBADF)?;
                let file = task.fds.get(fd)?;
                let state = file.pidfd().map_err(|_| EBADF)?.clone();
                if state.exited.get() {
                    return Err(ESRCH);
                }
                let orig = if state.tgid == task.tgid {
                    task.fds.get(target_fd)?
                } else {
                    let target = self.live_task_by_tgid(state.tgid).ok_or(ESRCH)?;
                    let allowed = task.ns_capable(&target.user_ns, abi::CAP_SYS_PTRACE)
                        || (Rc::ptr_eq(&task.user_ns, &target.user_ns)
                            && target.dumpable == 1
                            && [target.creds.uid, target.creds.euid, target.creds.suid]
                                == [task.creds.uid; 3]
                            && [target.creds.gid, target.creds.egid, target.creds.sgid]
                                == [task.creds.gid; 3]
                            && target.creds.cap_permitted & !task.creds.cap_permitted == 0);
                    if !allowed {
                        return Err(EPERM);
                    }
                    target.fds.get(target_fd)?
                };
                task.fds.install_cloexec(orig)?
            }
            nr::KCMP => self.kcmp(task, args)?,
            nr::MEMBARRIER => self.membarrier(task, a as i32, b as u32)?,
            nr::EXECVE => {
                let mem = task.memory.borrow();
                let path = task.path((-100isize) as usize, &mem.string(a, 4096)?)?;
                let mut budget = 0;
                let mut argv = mem.strings(b, &mut budget)?;
                let env = mem.strings(c, &mut budget)?;
                drop(mem);
                // Linux 5.18+ (CVE-2021-4034): 空 argv 补入一个空串使 argc == 1。
                if argv.is_empty() {
                    argv.push(Vec::new());
                }
                let mut program = self.with_proc_view(task, || {
                    load_program(
                        &volume,
                        (&volume, path.base(), &path.name),
                        argv,
                        &env,
                        task.stack_limit.get()[0],
                        (&task.creds, task.no_new_privs, &task.user_ns),
                    )
                })?;
                program.memory.set_stack_limit(task.stack_limit.clone());
                program.memory.set_rlimits(task.rlimits.clone());
                program.memory.set_privileged(program.creds.euid == 0);
                program.memory.set_cgroup_owner_tgid(task.tgid);
                self.end_peers(task.tgid);
                super::runtime::cgroup_hierarchy().reset_process_threads(task.tgid);
                self.release_thread_words(task);
                if task.pid != task.tgid {
                    task.pid_ns.unregister_global(task.pid);
                }
                task.pid = task.tgid;
                task.dead_threads.borrow_mut().leader_status = None;
                task.clear_posix_timers();
                task.robust_list = 0;
                if Rc::strong_count(&task.memory) == 1 {
                    super::shm::ShmTable::detach_all_memory(
                        &mut task.memory.borrow_mut(),
                        task.tgid,
                    );
                } else if task.memory.borrow().cgroup_owner_tgid() == task.tgid
                    && let Some(other) = self
                        .live()
                        .find(|t| t.tgid != task.tgid && Rc::ptr_eq(&t.memory, &task.memory))
                {
                    let other_tgid = other.tgid;
                    task.memory.borrow().set_cgroup_owner_tgid(other_tgid);
                    super::runtime::cgroup_hierarchy()
                        .transfer_process_memory(task.tgid, other_tgid);
                }
                task.memory = Rc::new(RefCell::new(program.memory));
                let _ = task.files.mappings.reap();
                task.context = program.context;
                task.exe_file = program.exe_file;
                task.comm = program.comm;
                if program.creds.euid != task.creds.euid || program.creds.egid != task.creds.egid {
                    const PER_CLEAR_ON_SETID: u32 = 0x0074_0000;
                    task.personality &= !PER_CLEAR_ON_SETID;
                }
                task.creds = program.creds;
                task.dumpable = program.dumpable;
                runtime::register_task(task);
                task.clear_tid = 0;
                task.did_exec = true;
                // Linux execve(2) 在替换映像并合并线程组时统一将进程退出信号重置为 SIGCHLD。
                task.exit_signal = super::SIGCHLD;
                let actions = task.signal_actions.borrow().clone();
                task.signal_actions = Rc::new(RefCell::new(actions));
                task.altstack = [0, 2, 0];
                task.signal_actions.borrow_mut().retain(|_, action| {
                    action.flags = 0;
                    action.mask = 0;
                    action.handler == 1
                });
                task.fds = task.fds.fork_copy();
                for file in task.fds.on_exec() {
                    Self::on_closed_file(task, &file);
                }
                return Ok(Action::Exec);
            }
            nr::MMAP => {
                let file = if d & abi::MAP_ANONYMOUS == 0 {
                    let f = task.fds.get(e as u32 as usize)?;
                    if f.is_path_only() {
                        return Err(EBADF);
                    }
                    Some(f.node()?.clone())
                } else {
                    None
                };
                let (result, detached) = {
                    let mut mem = task.memory.borrow_mut();
                    let cg_owner = mem.cgroup_owner_tgid();
                    let res = mem.mmap(
                        &task.files.mappings,
                        file.as_ref(),
                        args,
                        task.creds.euid == 0,
                        |delta| {
                            super::runtime::cgroup_hierarchy()
                                .try_charge_memory(cg_owner, delta)
                                .map_err(FsError::to_errno)
                        },
                    );
                    let detached = mem.take_detached_shm();
                    (res, detached)
                };
                super::shm::ShmTable::release_detached(&detached, task.tgid);
                // 即使其他 inode 的延迟写回失败，已经安装的映射仍需返回给调用者。
                let _ = task.files.mappings.reap();
                result?
            }
            nr::MSYNC => {
                if c & !7 != 0 || c & 5 == 5 {
                    return Err(EINVAL);
                }
                task.memory.borrow().sync_range(a, b, false, c & 2 != 0)?;
                if c & 4 != 0 {
                    volume.vfs.sync_all().map_err(FsError::to_errno)?;
                }
                0
            }
            nr::READAHEAD => {
                let file = task.fds.get(a)?;
                if file.is_path_only() || !file.can_read() {
                    return Err(EBADF);
                }
                let Ok(node) = file.node() else {
                    return Err(EINVAL);
                };
                if !matches!(node.kind(), NodeKind::RegularFile | NodeKind::BlockDevice)
                    || (b as i64) < 0
                {
                    return Err(EINVAL);
                }
                0
            }
            nr::FADVISE64 => {
                let file = task.fds.get(a)?;
                if file.is_path_only() {
                    return Err(EBADF);
                }
                let node = file.node().map_err(|_| ESPIPE)?;
                if node.kind() == NodeKind::Fifo {
                    return Err(ESPIPE);
                }
                if (c as i64) < 0 || d > 5 {
                    return Err(EINVAL);
                }
                0
            }
            nr::MEMFD_CREATE => {
                const MFD_CLOEXEC: usize = 1;
                const MFD_ALLOW_SEALING: usize = 2;
                if b & !(MFD_CLOEXEC | MFD_ALLOW_SEALING) != 0 {
                    return Err(EINVAL);
                }
                let _name = task
                    .memory
                    .borrow()
                    .string(a, 249)
                    .map_err(|e| if e == ENAMETOOLONG { EINVAL } else { e })?;
                static NEXT_MEMFD: core::sync::atomic::AtomicU64 =
                    core::sync::atomic::AtomicU64::new(1);
                let id = NEXT_MEMFD.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let path = alloc::format!("/dev/shm/.memfd-{id}");
                let open_flags = 2 | 0x40 | 0x80 | if b & MFD_CLOEXEC != 0 { 0x80000 } else { 0 };
                // memfd 不受进程 chroot 根目录影响，始终在挂载命名空间真实 /dev/shm 创建匿名后备文件。
                let memfd_vol = task.unrooted_volume();
                let fd = task.fds.open_as(
                    &memfd_vol,
                    PathBase::Root,
                    &path,
                    open_flags,
                    0o777,
                    &FsCreds::root(),
                )?;
                let _ = memfd_vol.vfs.unlink(PathBase::Root, &path);
                if let Err(err) = task
                    .fds
                    .get(fd)
                    .and_then(|file| file.node().cloned())
                    .and_then(|node| {
                        node.init_owner(task.creds.fsuid, task.creds.fsgid)
                            .map_err(FsError::to_errno)
                    })
                {
                    let _ = task.fds.close(fd);
                    return Err(err);
                }
                fd
            }
            nr::SENDFILE => copy_between_fds(self, task, b, a, c, 0, d, FileCopy::Sendfile)?,
            nr::SPLICE => return handle_splice(self, task, a, b, c, d, e, args[5]),
            nr::TEE => return handle_tee(task, a, b, c, d),
            nr::VMSPLICE => return handle_vmsplice(task, a, b, c, d),
            nr::COPY_FILE_RANGE => {
                if args[5] != 0 {
                    return Err(EINVAL);
                }
                copy_between_fds(self, task, a, c, b, d, e, FileCopy::CopyFileRange)?
            }
            nr::PROCESS_VM_READV | nr::PROCESS_VM_WRITEV => {
                self.process_vm_rw(task, args, number == nr::PROCESS_VM_WRITEV)?
            }
            nr::MPROTECT => {
                task.memory.borrow_mut().protect(a, b, c)?;
                0
            }
            nr::MLOCK | nr::MLOCK2 => {
                let flags = if number == nr::MLOCK { 0 } else { c };
                task.memory
                    .borrow_mut()
                    .mlock_range(a, b, flags, task.creds.euid == 0)?;
                0
            }
            nr::MUNLOCK => {
                task.memory.borrow_mut().munlock_range(a, b)?;
                0
            }
            nr::MLOCKALL => {
                task.memory.borrow_mut().mlockall(a, task.creds.euid == 0)?;
                0
            }
            nr::MUNLOCKALL => {
                task.memory.borrow_mut().munlockall();
                0
            }
            nr::MINCORE => {
                task.memory.borrow().mincore(a, b, c)?;
                0
            }
            nr::MADVISE => {
                if !a.is_multiple_of(crate::mm::PAGE_SIZE) {
                    return Err(EINVAL);
                }
                if a.checked_add(b)
                    .is_none_or(|end| end > crate::mm::address::USER_END)
                {
                    return Err(EINVAL);
                }
                match c {
                    3 => task.memory.borrow().populate_anon(a, b)?,
                    4 => task.memory.borrow_mut().madvise_dontneed(a, b)?,
                    0..=2 | 8 | 9 | 12..=17 | 20..=25 => {
                        task.memory.borrow().check_mapped(a, b)?;
                    }
                    _ => return Err(EINVAL),
                }
                0
            }
            nr::WAIT4 => return self.wait4(task, args),
            nr::WAITID => return self.waitid(task, args),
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
        match number {
            nr::SETUID
            | nr::SETGID
            | nr::SETREUID
            | nr::SETREGID
            | nr::SETRESUID
            | nr::SETRESGID
            | nr::SETFSUID
            | nr::SETFSGID => {
                if old_ids
                    != (
                        task.creds.euid,
                        task.creds.egid,
                        task.creds.fsuid,
                        task.creds.fsgid,
                    )
                {
                    task.dumpable = 0;
                    task.memory.borrow().set_privileged(task.creds.euid == 0);
                }
                runtime::refresh_task(task);
            }
            nr::SETGROUPS | nr::UNSHARE => runtime::refresh_task(task),
            nr::PRCTL if a == 15 => runtime::refresh_task(task),
            _ => {}
        }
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
            return self.with_proc_view(task, || {
                if dirfd as i32 == -100 {
                    task.fs_context
                        .borrow()
                        .cwd
                        .stat()
                        .map_err(FsError::to_errno)
                } else {
                    task.fds.get(dirfd)?.metadata()
                }
            });
        }
        let path = task.path(dirfd, &name)?;
        let volume = task.volume();
        match self.with_proc_view(task, || {
            volume.vfs.stat_as(
                path.base(),
                &path.name,
                flags & NOFOLLOW == 0,
                &task.fs_creds(),
            )
        }) {
            Ok(meta) => Ok(meta),
            Err(FsError::ExternalFd(pid, target_fd)) => {
                let target_tgid = match pid {
                    None => task.tgid,
                    Some(p) => usize::try_from(p).map_err(|_| ENOENT)?,
                };
                let target = self.check_proc_ptrace_read(task, target_tgid)?;
                target.fds.get(target_fd).map_err(|_| ENOENT)?.metadata()
            }
            Err(err) => Err(err.to_errno()),
        }
    }

    fn set_group(&mut self, task: &mut Task, pid: usize, pgid: usize) -> Result<()> {
        let pid = usize::try_from(pid as i32).map_err(|_| ESRCH)?;
        let pgid = usize::try_from(pgid as i32).map_err(|_| EINVAL)?;
        let pid = if pid == 0 {
            task.tgid
        } else {
            task.pid_ns.global_of(pid).ok_or(ESRCH)?
        };
        let group = if pgid == 0 {
            pid
        } else {
            task.pid_ns.global_of(pgid).ok_or(EPERM)?
        };
        let target_session = if pid == task.tgid {
            task.session
        } else {
            if task.pid == pid || self.live().any(|t| t.pid == pid && t.tgid != pid) {
                return Err(EINVAL);
            }
            let (parent, did_exec, session) = self
                .live()
                .find(|t| t.tgid == pid)
                .map(|t| (t.parent, t.did_exec, t.session))
                .or_else(|| {
                    self.zombies
                        .iter()
                        .find(|z| z.pid == pid)
                        .map(|z| (z.parent, z.did_exec, z.session))
                })
                .ok_or(ESRCH)?;
            if parent != task.tgid {
                return Err(ESRCH);
            }
            if did_exec {
                return Err(EACCES);
            }
            session
        };
        // 会话首进程不得改组，也不能跨会话修改进程组。
        if pid == 1 || target_session == pid || target_session != task.session {
            return Err(EPERM);
        }
        let exists_in_session = group == pid
            || (group == task.group && task.session == target_session)
            || self
                .live()
                .any(|t| t.group == group && t.session == target_session)
            || self
                .zombies
                .iter()
                .any(|z| z.group == group && z.session == target_session);
        if !exists_in_session {
            return Err(EPERM);
        }
        let (old_group, target_pid_ns) = if task.tgid == pid {
            (task.group, task.pid_ns.clone())
        } else if let Some(t) = self.live().find(|t| t.tgid == pid) {
            (t.group, t.pid_ns.clone())
        } else if let Some(z) = self.zombies.iter().find(|z| z.pid == pid) {
            (z.group, z.pid_ns.clone())
        } else {
            (0, task.pid_ns.clone())
        };
        if task.tgid == pid {
            task.group = group;
        }
        for t in self
            .ready
            .iter_mut()
            .chain(self.blocked.iter_mut().map(|(t, _)| t))
        {
            if t.tgid == pid {
                t.group = group;
            }
        }
        for z in &mut self.zombies {
            if z.pid == pid {
                z.group = group;
            }
        }
        if old_group != 0
            && old_group != group
            && old_group != task.tgid
            && old_group != task.pid
            && old_group != task.group
            && old_group != task.session
        {
            self.reap_pid_refs(
                &target_pid_ns,
                0,
                old_group,
                0,
                &[[task.pid, task.tgid, task.group, task.session]],
            );
        }
        Ok(())
    }

    fn find_task<'a>(&'a self, current: &'a Task, pid: i32) -> Result<&'a Task> {
        if pid == 0 {
            return Ok(current);
        }
        if pid < 0 {
            return Err(ESRCH);
        }
        let global_pid = current.pid_ns.global_of(pid as usize).ok_or(ESRCH)?;
        if global_pid == current.pid {
            return Ok(current);
        }
        self.live().find(|t| t.pid == global_pid).ok_or(ESRCH)
    }

    fn update_sched(&mut self, current: &mut Task, pid: i32, params: SchedUpdate) {
        let slice = self.timer.slice() as i64;
        let update = |target: &mut Task| {
            target.sched_policy = params.policy;
            target.sched_priority = params.priority;
            if let Some(nice) = params.nice {
                target.nice = nice;
            }
            target.sched_deadline_params = params.deadline_params;
            target.sched_reset_on_fork = params.reset;
            target.rr_ticks = slice;
        };
        let target_pid = if pid == 0 {
            current.pid
        } else {
            current
                .pid_ns
                .global_of(pid as usize)
                .expect("validated scheduling target")
        };
        if target_pid == current.pid {
            update(current);
        } else if !self.ready.update_by_pid(target_pid, update) {
            // 分派前已查过 PID，单核上目标仍在就绪或阻塞队列。
            let (target, _) = self
                .blocked
                .iter_mut()
                .find(|(task, _)| task.pid == target_pid)
                .expect("validated scheduling target");
            update(target);
        }
    }

    fn get_priority(&self, current: &Task, which: i32, who: i32) -> Result<usize> {
        let mut best: Option<i8> = None;
        let mut consider = |t: &Task| {
            best = Some(best.map_or(t.nice, |b| b.min(t.nice)));
        };
        match which {
            0 => {
                if who < 0 {
                    return Err(ESRCH);
                }
                let target = self.find_task(current, who)?;
                consider(target);
            }
            1 => {
                if who < 0 {
                    return Err(ESRCH);
                }
                let pgrp = if who == 0 {
                    current.group
                } else {
                    who as usize
                };
                if current.group == pgrp {
                    consider(current);
                }
                for t in self.live() {
                    if t.group == pgrp {
                        consider(t);
                    }
                }
            }
            2 => {
                if who < 0 {
                    return Err(ESRCH);
                }
                let uid = if who == 0 {
                    current.creds.uid
                } else {
                    who as u32
                };
                if current.creds.uid == uid {
                    consider(current);
                }
                for t in self.live() {
                    if t.creds.uid == uid {
                        consider(t);
                    }
                }
            }
            _ => return Err(EINVAL),
        }
        best.map(|nice| (20 - i32::from(nice)) as usize)
            .ok_or(ESRCH)
    }

    fn set_priority(
        &mut self,
        current: &mut Task,
        which: i32,
        who: i32,
        niceval: i32,
    ) -> Result<()> {
        if !matches!(which, 0..=2) {
            return Err(EINVAL);
        }
        let nice = niceval.clamp(-20, 19) as i8;
        let caller_euid = current.creds.euid;
        let caller_uid = current.creds.uid;
        let caller_group = current.group;
        let base_slice = self.timer.slice();
        let apply = |target: &mut Task, err: &mut isize| {
            if *err == ESRCH {
                *err = 0;
            }
            if caller_euid != 0 && target.creds.uid != caller_euid && target.creds.uid != caller_uid
            {
                *err = EPERM;
                return;
            }
            if nice < target.nice && caller_euid != 0 {
                let limit = target.rlimits.borrow()[abi::RLIMIT_NICE][0];
                let need = (20 - i32::from(nice)) as usize;
                if need > limit {
                    *err = EACCES;
                    return;
                }
            }
            target.nice = nice;
            let slice = base_slice as i64;
            if target.rr_ticks > slice {
                target.rr_ticks = slice;
            }
        };
        let mut err = ESRCH;
        match which {
            0 => {
                if who < 0 {
                    return Err(ESRCH);
                }
                if who == 0 || who == current.pid as i32 {
                    apply(current, &mut err);
                } else {
                    for t in self
                        .ready
                        .iter_mut()
                        .chain(self.blocked.iter_mut().map(|(t, _)| t))
                    {
                        if t.pid as i32 == who {
                            apply(t, &mut err);
                            break;
                        }
                    }
                }
            }
            1 => {
                if who < 0 {
                    return Err(ESRCH);
                }
                let pgrp = if who == 0 { caller_group } else { who as usize };
                if current.group == pgrp {
                    apply(current, &mut err);
                }
                for t in self
                    .ready
                    .iter_mut()
                    .chain(self.blocked.iter_mut().map(|(t, _)| t))
                {
                    if t.group == pgrp {
                        apply(t, &mut err);
                    }
                }
            }
            2 => {
                if who < 0 {
                    return Err(ESRCH);
                }
                let uid = if who == 0 { caller_uid } else { who as u32 };
                if current.creds.uid == uid {
                    apply(current, &mut err);
                }
                for t in self
                    .ready
                    .iter_mut()
                    .chain(self.blocked.iter_mut().map(|(t, _)| t))
                {
                    if t.creds.uid == uid {
                        apply(t, &mut err);
                    }
                }
            }
            _ => unreachable!(),
        }
        if err == 0 { Ok(()) } else { Err(err) }
    }

    fn dynamic_cpu_clock_ticks(&self, current: &Task, clock_id: i32) -> Result<u64> {
        let which = clock_id & 3;
        if which == 3 {
            return Err(EINVAL);
        }
        let per_thread = clock_id & 4 != 0;
        let pid = !(clock_id >> 3);
        if pid < 0 {
            return Err(EINVAL);
        }
        let usage = if per_thread {
            // Linux check_clock: 线程 CPU 时钟仅允许查询同一线程组内的存活线程。
            let target = self.find_task(current, pid).map_err(|_| EINVAL)?;
            if target.tgid != current.tgid {
                return Err(EINVAL);
            }
            target.usage
        } else if pid == 0 || pid == current.tgid as i32 {
            self.group_usage(current, false)
        } else if let Some(target) = self.live().find(|t| t.tgid as i32 == pid) {
            // Linux check_clock: 进程 CPU 时钟不限跨用户查询，且未回收的僵尸进程仍可查。
            self.group_usage(target, false)
        } else if let Some(zombie) = self.zombies.iter().find(|z| z.pid as i32 == pid) {
            zombie.usage
        } else {
            return Err(EINVAL);
        };
        Ok(if which == 1 {
            usage.user
        } else {
            usage.user.saturating_add(usage.system)
        })
    }

    fn write_time(&self, task: &Task, address: usize, ticks: u64, unit: u64) -> Result<()> {
        let freq = self.timer.frequency;
        let mut data = [0u8; 16];
        data[..8].copy_from_slice(&(ticks / freq).to_le_bytes());
        let frac = (u128::from(ticks % freq) * u128::from(unit) / u128::from(freq)) as u64;
        data[8..].copy_from_slice(&frac.to_le_bytes());
        task.memory.borrow().write(address, &data)
    }

    fn capget(&self, task: &Task, hdr_ptr: usize, data_ptr: usize) -> Result<()> {
        let mem = task.memory.borrow();
        let mut raw_hdr = [0u8; abi::CapUserHeader::SIZE];
        mem.read(hdr_ptr, &mut raw_hdr)?;
        let hdr = abi::CapUserHeader::from_bytes(&raw_hdr);
        let tocopy = match hdr.version {
            abi::LINUX_CAPABILITY_VERSION_1 => 1usize,
            abi::LINUX_CAPABILITY_VERSION_2 | abi::LINUX_CAPABILITY_VERSION_3 => 2usize,
            _ => {
                mem.write(hdr_ptr, &abi::LINUX_CAPABILITY_VERSION_3.to_le_bytes())?;
                return if data_ptr == 0 { Ok(()) } else { Err(EINVAL) };
            }
        };
        if data_ptr == 0 {
            return Ok(());
        }
        if hdr.pid < 0 {
            return Err(EINVAL);
        }
        let target = if hdr.pid == 0 || hdr.pid == task.pid as i32 {
            task
        } else {
            self.live().find(|t| t.pid as i32 == hdr.pid).ok_or(ESRCH)?
        };
        let words = [
            abi::CapUserData {
                effective: target.creds.cap_effective as u32,
                permitted: target.creds.cap_permitted as u32,
                inheritable: target.creds.cap_inheritable as u32,
            },
            abi::CapUserData {
                effective: (target.creds.cap_effective >> 32) as u32,
                permitted: (target.creds.cap_permitted >> 32) as u32,
                inheritable: (target.creds.cap_inheritable >> 32) as u32,
            },
        ];
        for (i, item) in words.iter().take(tocopy).enumerate() {
            let at = data_ptr
                .checked_add(i * abi::CapUserData::SIZE)
                .ok_or(EFAULT)?;
            mem.write(at, &item.to_bytes())?;
        }
        Ok(())
    }

    fn capset(&self, task: &mut Task, hdr_ptr: usize, data_ptr: usize) -> Result<()> {
        let mem = task.memory.borrow();
        let mut raw_hdr = [0u8; abi::CapUserHeader::SIZE];
        mem.read(hdr_ptr, &mut raw_hdr)?;
        let hdr = abi::CapUserHeader::from_bytes(&raw_hdr);
        let tocopy = match hdr.version {
            abi::LINUX_CAPABILITY_VERSION_1 => 1usize,
            abi::LINUX_CAPABILITY_VERSION_2 | abi::LINUX_CAPABILITY_VERSION_3 => 2usize,
            _ => {
                mem.write(hdr_ptr, &abi::LINUX_CAPABILITY_VERSION_3.to_le_bytes())?;
                return Err(EINVAL);
            }
        };
        if hdr.pid != 0 && hdr.pid != task.pid_ns.vpid_of(task.pid) as i32 {
            return Err(EPERM);
        }
        if data_ptr == 0 {
            return Err(EFAULT);
        }
        let mut words = [abi::CapUserData::default(); 2];
        for (i, slot) in words.iter_mut().take(tocopy).enumerate() {
            let mut raw = [0u8; abi::CapUserData::SIZE];
            let at = data_ptr
                .checked_add(i * abi::CapUserData::SIZE)
                .ok_or(EFAULT)?;
            mem.read(at, &mut raw)?;
            *slot = abi::CapUserData::from_bytes(&raw);
        }
        let combine =
            |lo: u32, hi: u32| (u64::from(lo) | (u64::from(hi) << 32)) & abi::CAP_FULL_SET;
        let new_eff = combine(words[0].effective, words[1].effective);
        let new_prm = combine(words[0].permitted, words[1].permitted);
        let new_inh = combine(words[0].inheritable, words[1].inheritable);
        let old_eff = task.creds.cap_effective;
        let old_prm = task.creds.cap_permitted;
        let old_inh = task.creds.cap_inheritable;
        let old_bset = task.creds.cap_bset;
        // 对齐 Linux cap_capset：无 CAP_SETPCAP 时 pI 不可超出 old_pI | old_pP；始终不可超出 old_pI | bset；pP 不可超出 old_pP；pE 不可超出 new_pP。
        if old_eff & abi::CAP_SETPCAP == 0 && new_inh & !(old_inh | old_prm) != 0 {
            return Err(EPERM);
        }
        if new_inh & !(old_inh | old_bset) != 0 {
            return Err(EPERM);
        }
        if new_prm & !old_prm != 0 || new_eff & !new_prm != 0 {
            return Err(EPERM);
        }
        task.creds.cap_effective = new_eff;
        task.creds.cap_permitted = new_prm;
        task.creds.cap_inheritable = new_inh;
        Ok(())
    }

    fn kcmp(&self, task: &Task, args: [usize; 6]) -> Result<usize> {
        let [pid1_raw, pid2_raw, kind, idx1, idx2, _] = args;
        let find = |raw: usize| -> Result<&Task> {
            let pid = raw as i32;
            if pid <= 0 {
                return Err(ESRCH);
            }
            let target = if pid == task.pid as i32 {
                task
            } else {
                self.live().find(|t| t.pid as i32 == pid).ok_or(ESRCH)?
            };
            let tc = &target.creds;
            if !task.ptrace_may_access(
                target.tgid,
                [tc.uid, tc.euid, tc.suid],
                [tc.gid, tc.egid, tc.sgid],
                target.dumpable,
                &target.user_ns,
                false,
            ) {
                return Err(EACCES);
            }
            Ok(target)
        };
        let t1 = find(pid1_raw)?;
        let t2 = find(pid2_raw)?;
        let cmp = |a: usize, b: usize| match a.cmp(&b) {
            core::cmp::Ordering::Equal => 0,
            core::cmp::Ordering::Less => 1,
            core::cmp::Ordering::Greater => 2,
        };
        match kind {
            0 => {
                // KCMP_FILE
                let f1 = t1.fds.get(idx1)?;
                let f2 = t2.fds.get(idx2)?;
                Ok(cmp(Rc::as_ptr(&f1) as usize, Rc::as_ptr(&f2) as usize))
            }
            1 => Ok(cmp(
                Rc::as_ptr(&t1.memory) as usize,
                Rc::as_ptr(&t2.memory) as usize,
            )),
            2 => Ok(cmp(t1.fds.table_ptr(), t2.fds.table_ptr())),
            3 => Ok(cmp(
                Rc::as_ptr(&t1.fs_context) as usize,
                Rc::as_ptr(&t2.fs_context) as usize,
            )),
            4 => Ok(cmp(
                Rc::as_ptr(&t1.signal_actions) as usize,
                Rc::as_ptr(&t2.signal_actions) as usize,
            )),
            5 => Ok(cmp(
                Rc::as_ptr(&t1.io_context) as usize,
                Rc::as_ptr(&t2.io_context) as usize,
            )),
            6 => Ok(cmp(
                Rc::as_ptr(&t1.sem_undo_id) as usize,
                Rc::as_ptr(&t2.sem_undo_id) as usize,
            )),
            7 => {
                // KCMP_EPOLL_TFD
                let mut raw = [0u8; abi::KcmpEpollSlot::SIZE];
                task.memory.borrow().read(idx2, &mut raw)?;
                let slot = abi::KcmpEpollSlot::from_bytes(&raw);
                let f1 = t1.fds.get(idx1)?;
                let ep_file = t2.fds.get(slot.efd as usize)?;
                let ep = ep_file.epoll()?;
                let ptr2 = ep
                    .borrow()
                    .find_target_ptr(slot.tfd as usize, slot.toff as usize)
                    .ok_or(ENOENT)?;
                Ok(cmp(Rc::as_ptr(&f1) as usize, ptr2))
            }
            _ => Err(EINVAL),
        }
    }

    fn membarrier(&self, task: &Task, cmd: i32, flags: u32) -> Result<usize> {
        const CMD_QUERY: i32 = 0;
        const CMD_GLOBAL: i32 = 1 << 0;
        const CMD_GLOBAL_EXPEDITED: i32 = 1 << 1;
        const CMD_REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
        const CMD_PRIVATE_EXPEDITED: i32 = 1 << 3;
        const CMD_REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
        const CMD_PRIVATE_EXPEDITED_SYNC_CORE: i32 = 1 << 5;
        const CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: i32 = 1 << 6;
        const SUPPORTED: usize = (CMD_GLOBAL
            | CMD_GLOBAL_EXPEDITED
            | CMD_REGISTER_GLOBAL_EXPEDITED
            | CMD_PRIVATE_EXPEDITED
            | CMD_REGISTER_PRIVATE_EXPEDITED
            | CMD_PRIVATE_EXPEDITED_SYNC_CORE
            | CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE) as usize;
        if flags != 0 {
            return Err(EINVAL);
        }
        let mem = task.memory.borrow();
        match cmd {
            CMD_QUERY => Ok(SUPPORTED),
            CMD_GLOBAL | CMD_GLOBAL_EXPEDITED => {
                core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
                Ok(0)
            }
            CMD_REGISTER_GLOBAL_EXPEDITED => {
                mem.register_membarrier(CMD_REGISTER_GLOBAL_EXPEDITED as u32);
                Ok(0)
            }
            CMD_REGISTER_PRIVATE_EXPEDITED => {
                mem.register_membarrier(CMD_REGISTER_PRIVATE_EXPEDITED as u32);
                Ok(0)
            }
            CMD_PRIVATE_EXPEDITED => {
                if mem.membarrier_state() & (CMD_REGISTER_PRIVATE_EXPEDITED as u32) == 0 {
                    return Err(EPERM);
                }
                core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
                Ok(0)
            }
            CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE => {
                mem.register_membarrier(CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE as u32);
                Ok(0)
            }
            CMD_PRIVATE_EXPEDITED_SYNC_CORE => {
                if mem.membarrier_state() & (CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE as u32) == 0 {
                    return Err(EPERM);
                }
                core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
                hal::sync_instruction_cache();
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }

    fn clone3(&mut self, task: &mut Task, uargs: usize, size: usize) -> Result<Action> {
        if size < abi::CloneArgs::SIZE_VER0 {
            return Err(EINVAL);
        }
        if size > crate::mm::PAGE_SIZE {
            return Err(E2BIG);
        }
        let copy_len = size.min(abi::CloneArgs::SIZE);
        let mut raw = [0u8; abi::CloneArgs::SIZE];
        {
            let mem = task.memory.borrow();
            mem.read(uargs, &mut raw[..copy_len])?;
            if size > abi::CloneArgs::SIZE {
                let extra = size - abi::CloneArgs::SIZE;
                let mut tail = io_buffer(extra)?;
                let at = uargs.checked_add(abi::CloneArgs::SIZE).ok_or(EFAULT)?;
                mem.read(at, &mut tail)?;
                if tail.iter().any(|&b| b != 0) {
                    return Err(E2BIG);
                }
            }
        }
        let ca = abi::CloneArgs::from_bytes(&raw);
        // clone3 禁止在 flags 低 8 位传入 CSIGNAL 或高 32 位保留位；退出信号由 exit_signal 独立提供。
        if ca.flags > u32::MAX as u64 || (ca.flags as usize) & abi::CSIGNAL != 0 {
            return Err(EINVAL);
        }
        if ca.exit_signal > 64 {
            return Err(EINVAL);
        }
        if ca.set_tid_size != 0 || ca.set_tid != 0 {
            return Err(EINVAL);
        }
        if (ca.stack != 0) != (ca.stack_size != 0) {
            return Err(EINVAL);
        }
        let pidfd_ptr = if (ca.flags as usize) & abi::CLONE_PIDFD != 0 {
            let ptr = usize::try_from(ca.pidfd).map_err(|_| EFAULT)?;
            task.memory.borrow().check(ptr, 4, true)?;
            Some(ptr)
        } else {
            None
        };
        let sp = if ca.stack != 0 {
            usize::try_from(ca.stack)
                .ok()
                .and_then(|base| {
                    usize::try_from(ca.stack_size)
                        .ok()
                        .and_then(|sz| base.checked_add(sz))
                })
                .ok_or(EINVAL)?
        } else {
            0
        };
        let combined = (ca.flags as usize) | (ca.exit_signal as usize);
        let parent_tid = usize::try_from(ca.parent_tid).map_err(|_| EINVAL)?;
        let child_tid = usize::try_from(ca.child_tid).map_err(|_| EINVAL)?;
        let tls = usize::try_from(ca.tls).map_err(|_| EINVAL)?;
        self.fork(
            task,
            [combined, sp, parent_tid, tls, child_tid, 0],
            pidfd_ptr,
        )
    }

    fn ioprio_set(&mut self, current: &mut Task, which: i32, who: i32, raw: i32) -> Result<()> {
        if !matches!(which, 1..=3) {
            return Err(EINVAL);
        }
        if who < 0 {
            return Err(ESRCH);
        }
        let class = raw >> 13;
        let data = raw & 0x1fff;
        match class {
            0 => {
                if data != 0 {
                    return Err(EINVAL);
                }
            }
            1 => {
                if current.creds.euid != 0 {
                    return Err(EPERM);
                }
                if !(0..=7).contains(&data) {
                    return Err(EINVAL);
                }
            }
            2 => {
                if !(0..=7).contains(&data) {
                    return Err(EINVAL);
                }
            }
            3 => {}
            _ => return Err(EINVAL),
        }
        let prio = raw as u16;
        let caller_euid = current.creds.euid;
        let caller_uid = current.creds.uid;
        let caller_group = current.group;
        let mut err = ESRCH;
        let mut apply = |target: &mut Task| {
            if err == ESRCH {
                err = 0;
            }
            if caller_euid != 0 && target.creds.uid != caller_euid && target.creds.uid != caller_uid
            {
                err = EPERM;
                return;
            }
            target.ioprio = prio;
        };
        match which {
            1 => {
                if who == 0 || who == current.pid as i32 {
                    apply(current);
                } else {
                    for t in self
                        .ready
                        .iter_mut()
                        .chain(self.blocked.iter_mut().map(|(t, _)| t))
                    {
                        if t.pid as i32 == who {
                            apply(t);
                            break;
                        }
                    }
                }
            }
            2 => {
                let pgrp = if who == 0 { caller_group } else { who as usize };
                if current.group == pgrp {
                    apply(current);
                }
                for t in self
                    .ready
                    .iter_mut()
                    .chain(self.blocked.iter_mut().map(|(t, _)| t))
                {
                    if t.group == pgrp {
                        apply(t);
                    }
                }
            }
            3 => {
                let uid = if who == 0 { caller_uid } else { who as u32 };
                if current.creds.uid == uid {
                    apply(current);
                }
                for t in self
                    .ready
                    .iter_mut()
                    .chain(self.blocked.iter_mut().map(|(t, _)| t))
                {
                    if t.creds.uid == uid {
                        apply(t);
                    }
                }
            }
            _ => unreachable!(),
        }
        if err == 0 { Ok(()) } else { Err(err) }
    }

    fn ioprio_get(&self, current: &Task, which: i32, who: i32) -> Result<usize> {
        const IOPRIO_DEFAULT: u16 = (2 << 13) | 4;
        if !matches!(which, 1..=3) {
            return Err(EINVAL);
        }
        if who < 0 {
            return Err(ESRCH);
        }
        let norm = |p: u16| if (p >> 13) == 0 { IOPRIO_DEFAULT } else { p };
        let mut best: Option<u16> = None;
        let mut consider = |t: &Task| {
            best = Some(match best {
                None => t.ioprio,
                Some(prev) => norm(prev).min(norm(t.ioprio)),
            });
        };
        match which {
            1 => {
                let target = self.find_task(current, who)?;
                consider(target);
            }
            2 => {
                let pgrp = if who == 0 {
                    current.group
                } else {
                    who as usize
                };
                if current.group == pgrp {
                    consider(current);
                }
                for t in self.live() {
                    if t.group == pgrp {
                        consider(t);
                    }
                }
            }
            3 => {
                let uid = if who == 0 {
                    current.creds.uid
                } else {
                    who as u32
                };
                if current.creds.uid == uid {
                    consider(current);
                }
                for t in self.live() {
                    if t.creds.uid == uid {
                        consider(t);
                    }
                }
            }
            _ => unreachable!(),
        }
        best.map(usize::from).ok_or(ESRCH)
    }

    fn process_vm_rw(&self, task: &Task, args: [usize; 6], write: bool) -> Result<usize> {
        let [pid_raw, local_ptr, liovcnt, remote_ptr, riovcnt, flags] = args;
        if flags != 0 {
            return Err(EINVAL);
        }
        let (local_vecs, remote_vecs) = {
            let mem = task.memory.borrow();
            let l = read_iovecs(&mem, local_ptr, liovcnt)?;
            let r = read_iovecs(&mem, remote_ptr, riovcnt)?;
            (l, r)
        };
        let total = |vecs: &[(usize, usize)]| {
            vecs.iter().try_fold(0usize, |n, &(_, size)| {
                n.checked_add(size)
                    .filter(|v| *v <= isize::MAX as usize)
                    .ok_or(EINVAL)
            })
        };
        let local_total = total(&local_vecs)?;
        let remote_total = total(&remote_vecs)?;
        let limit = local_total.min(remote_total);
        if limit == 0 {
            return Ok(0);
        }
        let pid = pid_raw as i32;
        if pid <= 0 {
            return Err(ESRCH);
        }
        let target = if pid == task.pid as i32 {
            task
        } else {
            self.live().find(|t| t.pid as i32 == pid).ok_or(ESRCH)?
        };
        let tc = &target.creds;
        if !task.ptrace_may_access(
            target.tgid,
            [tc.uid, tc.euid, tc.suid],
            [tc.gid, tc.egid, tc.sgid],
            target.dumpable,
            &target.user_ns,
            false,
        ) {
            return Err(EPERM);
        }
        let mut buf = io_buffer(limit.min(PIPE_BUF))?;
        let local_mem = task.memory.borrow();
        let remote_mem = if Rc::ptr_eq(&task.memory, &target.memory) {
            None
        } else {
            Some(target.memory.borrow())
        };
        let rmem: &Memory = remote_mem.as_deref().unwrap_or(&local_mem);
        let (mut li, mut lo) = (0usize, 0usize);
        let (mut ri, mut ro) = (0usize, 0usize);
        let mut done = 0usize;
        while done < limit {
            while li < local_vecs.len() && lo == local_vecs[li].1 {
                li += 1;
                lo = 0;
            }
            while ri < remote_vecs.len() && ro == remote_vecs[ri].1 {
                ri += 1;
                ro = 0;
            }
            if li >= local_vecs.len() || ri >= remote_vecs.len() {
                break;
            }
            let l_addr = match local_vecs[li].0.checked_add(lo) {
                Some(a) => a,
                None if done > 0 => return Ok(done),
                None => return Err(EFAULT),
            };
            let r_addr = match remote_vecs[ri].0.checked_add(ro) {
                Some(a) => a,
                None if done > 0 => return Ok(done),
                None => return Err(EFAULT),
            };
            let page_rem = |addr: usize| crate::mm::PAGE_SIZE - (addr & (crate::mm::PAGE_SIZE - 1));
            let n = (local_vecs[li].1 - lo)
                .min(remote_vecs[ri].1 - ro)
                .min(buf.len())
                .min(limit - done)
                .min(page_rem(l_addr))
                .min(page_rem(r_addr));
            let step = (|| {
                if write {
                    local_mem.read(l_addr, &mut buf[..n])?;
                    rmem.write(r_addr, &buf[..n])?;
                } else {
                    rmem.read(r_addr, &mut buf[..n])?;
                    local_mem.write(l_addr, &buf[..n])?;
                }
                Ok(())
            })();
            match step {
                Ok(()) => {
                    done += n;
                    lo += n;
                    ro += n;
                }
                Err(_) if done > 0 => return Ok(done),
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }
}

struct SchedUpdate {
    policy: i32,
    priority: i32,
    nice: Option<i8>,
    reset: bool,
    deadline_params: [u64; 3],
}

fn check_sched_priority(policy: i32, priority: i32) -> Result<()> {
    match policy {
        SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE if priority == 0 => Ok(()),
        SCHED_FIFO | SCHED_RR if (1..=99).contains(&priority) => Ok(()),
        _ => Err(EINVAL),
    }
}

fn same_sched_owner(caller: &Task, target: &Task) -> bool {
    caller.creds.euid == target.creds.euid || caller.creds.euid == target.creds.uid
}

fn check_sched_permission(
    caller: &Task,
    target: &Task,
    policy: i32,
    priority: i32,
    reset: bool,
) -> Result<()> {
    if caller.creds.euid == 0 {
        return Ok(());
    }
    if !same_sched_owner(caller, target)
        || (target.sched_reset_on_fork && !reset)
        || (target.sched_policy == SCHED_IDLE && policy != SCHED_IDLE)
        || policy == SCHED_DEADLINE
    {
        return Err(EPERM);
    }
    if matches!(policy, SCHED_FIFO | SCHED_RR) {
        let rlim_rtprio = target.rlimits.borrow()[abi::RLIMIT_RTPRIO][0];
        check_rt_prio_limit(
            target.sched_policy,
            target.sched_priority,
            rlim_rtprio,
            policy,
            priority,
        )?;
    }
    Ok(())
}

fn read_iovecs(mem: &super::Memory, ptr: usize, count: usize) -> Result<Vec<(usize, usize)>> {
    if count > 1024 {
        return Err(EINVAL);
    }
    let mut vectors = Vec::new();
    vectors.try_reserve_exact(count).map_err(|_| ENOMEM)?;
    for idx in 0..count {
        let mut pair = [0u8; 16];
        let at = ptr.checked_add(idx * 16).ok_or(EFAULT)?;
        mem.read(at, &mut pair)?;
        let addr = usize::from_le_bytes(pair[..8].try_into().unwrap());
        let len = usize::from_le_bytes(pair[8..].try_into().unwrap());
        vectors.push((addr, len));
    }
    Ok(vectors)
}

fn fsize_limit(task: &Task) -> u64 {
    task.rlimits.borrow()[abi::RLIMIT_FSIZE][0] as u64
}

fn fsize_exceeded(task: &mut Task) -> isize {
    let _ = task.queue_thread_signal(super::signal::Info::kernel(abi::SIGXFSZ));
    FsError::FileTooLarge.to_errno()
}

fn clamp_fsize_write(task: &mut Task, start_offset: u64, total_len: usize) -> Result<usize> {
    let limit = fsize_limit(task);
    if total_len == 0 || limit == u64::MAX {
        return Ok(total_len);
    }
    if start_offset >= limit {
        return Err(fsize_exceeded(task));
    }
    Ok(total_len.min((limit - start_offset) as usize))
}

fn check_fsize_truncate(
    task: &mut Task,
    node: &crate::fs::OpenFileDescription,
    size: u64,
) -> Result<()> {
    if node.kind() == NodeKind::RegularFile
        && node.writable()
        && size > fsize_limit(task)
        && size > node.stat().map_err(FsError::to_errno)?.size
    {
        return Err(fsize_exceeded(task));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct IoOpts {
    write: bool,
    vectored: bool,
    append: bool,
}

fn write_offset(
    file: &OpenFile,
    node: &crate::fs::OpenFileDescription,
    append: bool,
) -> Result<u64> {
    if append || file.flags() & 0x400 != 0 {
        Ok(node.stat().map_err(FsError::to_errno)?.size)
    } else {
        Ok(node.offset())
    }
}

fn pio(
    scheduler: &Scheduler,
    task: &mut Task,
    file: &Rc<OpenFile>,
    vectors: &[(usize, usize)],
    mut offset: u64,
    opts: IoOpts,
) -> Result<Action> {
    let write = opts.write;
    if file.is_eventfd() && ((write && !file.can_write()) || (!write && !file.can_read())) {
        return Err(EBADF);
    }
    if file.is_anon_fd() {
        return Err(ESPIPE);
    }
    if write && !file.can_write() || !write && !file.can_read() {
        return Err(EBADF);
    }
    let node = file.node().map_err(|_| ESPIPE)?;
    if node.kind() == NodeKind::Directory {
        return Err(EISDIR);
    }
    let mapped_file = node.kind() == NodeKind::RegularFile;
    if !matches!(
        node.kind(),
        NodeKind::RegularFile | NodeKind::BlockDevice | NodeKind::CharDevice
    ) || node.console_io().is_some()
    {
        return Err(ESPIPE);
    }
    let len = vectors.iter().try_fold(0usize, |n, &(_, size)| {
        n.checked_add(size)
            .filter(|v| *v <= isize::MAX as usize)
            .ok_or(EINVAL)
    })?;
    if write && mapped_file && (opts.append || file.flags() & 0x400 != 0) {
        offset = node.stat().map_err(FsError::to_errno)?.size;
    }
    let max_len = if write && mapped_file {
        clamp_fsize_write(task, offset, len)?
    } else {
        len
    };
    let is_procfs = node
        .stats()
        .is_ok_and(|st| st.magic == crate::fs::vfs::pseudo::PROC_SUPER_MAGIC);
    let opener = file.opener();
    if write && is_procfs {
        if len >= 4096 {
            return Err(EINVAL);
        }
        let mut buf = io_buffer(len)?;
        let mem = task.memory.borrow();
        let mut cursor = 0usize;
        for &(base, size) in vectors {
            if size == 0 {
                continue;
            }
            mem.read(base, &mut buf[cursor..cursor + size])?;
            cursor += size;
        }
        let got = super::runtime::with_proc_view_opener(scheduler, task, opener.as_ref(), || {
            node.write_at(offset, &buf).map_err(FsError::to_errno)
        })?;
        return Ok(Action::Return(got));
    }
    let mut buf = io_buffer(max_len.min(PIPE_BUF))?;
    let mut done = 0usize;
    let mem = task.memory.borrow();
    for &(base, size) in vectors {
        let mut pos = 0usize;
        while pos < size && done < max_len {
            let n = (size - pos).min(buf.len()).min(max_len - done);
            let op = (|| {
                let at = base.checked_add(pos).ok_or(EFAULT)?;
                if write {
                    mem.read(at, &mut buf[..n])?;
                    let got = super::runtime::with_proc_view_opener(
                        scheduler,
                        task,
                        opener.as_ref(),
                        || node.write_at(offset, &buf[..n]).map_err(FsError::to_errno),
                    )?;
                    if mapped_file {
                        task.files.mappings.wrote(node, offset, &buf[..got]);
                    }
                    Ok(got)
                } else {
                    mem.check(at, n, true)?;
                    let got = super::runtime::with_proc_view_opener(
                        scheduler,
                        task,
                        opener.as_ref(),
                        || {
                            node.read_at(offset, &mut buf[..n])
                                .map_err(FsError::to_errno)
                        },
                    )?;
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
                Err(_) if done > 0 => {
                    if write {
                        node.notify_modify();
                    } else {
                        node.notify_access();
                    }
                    return Ok(Action::Return(done));
                }
                Err(e) => return Err(e),
            };
            if write && done == 0 && got != 0 {
                node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                    .map_err(FsError::to_errno)?;
            }
            done += got;
            offset = offset.saturating_add(got as u64);
            if got < n {
                if done > 0 {
                    if write {
                        node.notify_modify();
                    } else {
                        node.notify_access();
                    }
                }
                return Ok(Action::Return(done));
            }
            pos += got;
        }
    }
    if done > 0 {
        if write {
            node.notify_modify();
        } else {
            node.notify_access();
        }
    }
    Ok(Action::Return(done))
}

fn io(
    scheduler: &Scheduler,
    task: &mut Task,
    fd: usize,
    vectors: Cow<'_, [(usize, usize)]>,
    opts: IoOpts,
) -> Result<Action> {
    let write = opts.write;
    let vectored = opts.vectored;
    let frequency = scheduler.timer.frequency;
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
        let max_len = if write && mapped_file && len != 0 {
            clamp_fsize_write(task, write_offset(&file, node, opts.append)?, len)?
        } else {
            len
        };
        let is_procfs = node
            .stats()
            .is_ok_and(|st| st.magic == crate::fs::vfs::pseudo::PROC_SUPER_MAGIC);
        let opener = file.opener();
        if write && is_procfs {
            if len >= 4096 {
                return Err(EINVAL);
            }
            let mut buf = io_buffer(len)?;
            let mem = task.memory.borrow();
            let mut cursor = 0usize;
            for &(base, size) in vectors.iter() {
                if size == 0 {
                    continue;
                }
                mem.read(base, &mut buf[cursor..cursor + size])?;
                cursor += size;
            }
            let got =
                super::runtime::with_proc_view_opener(scheduler, task, opener.as_ref(), || {
                    file.write_with_append(&buf, opts.append)
                })?;
            return Ok(Action::Return(got));
        }
        let mut buf = io_buffer(max_len.min(PIPE_BUF))?;
        let mut done = 0;
        let mem = task.memory.borrow();
        for &(base, size) in vectors.iter() {
            let mut pos = 0;
            while pos < size && done < max_len {
                let n = (size - pos).min(buf.len()).min(max_len - done);
                let op = (|| {
                    let at = base.checked_add(pos).ok_or(EFAULT)?;
                    if write {
                        mem.read(at, &mut buf[..n])?;
                        let got = super::runtime::with_proc_view_opener(
                            scheduler,
                            task,
                            opener.as_ref(),
                            || file.write_with_append(&buf[..n], opts.append),
                        )?;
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
                        let got = super::runtime::with_proc_view_opener(
                            scheduler,
                            task,
                            opener.as_ref(),
                            || file.read(&mut buf[..n]),
                        )?;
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
                if write && done == 0 && got != 0 {
                    node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                        .map_err(FsError::to_errno)?;
                }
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
    if file.is_eventfd() || file.is_timerfd() || file.is_signalfd() || file.is_inotify() {
        if file.is_eventfd() && ((write && !file.can_write()) || (!write && !file.can_read())) {
            return Err(EBADF);
        }
        if write {
            if file.is_timerfd() || file.is_signalfd() || file.is_inotify() {
                return Err(EINVAL);
            }
            let op = EventFdWrite {
                file: file.clone(),
                vectors: vectors.into_owned(),
                vectored,
                index: 0,
                written: 0,
            };
            return Pending::EventFdWrite(op).start(task, frequency);
        }
        let op = FdRead {
            file: file.clone(),
            vectors: vectors.into_owned(),
            total: len,
            vectored,
            progress: 0,
        };
        return Pending::FdRead(op).start(task, frequency);
    }
    file.check_io_request(write, len)?;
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
    if !write && len != 0 && file.socket().is_err() {
        let expired = core::mem::take(&mut task.tty_read_expired);
        if let Ok(node) = file.node()
            && node.readable()
            && let Some(tty) = node.console_io().and_then(|c| c.tty())
        {
            let short_read_ready = expired && (tty.readable_bytes() > 0 || tty.has_eof_front());
            if !short_read_ready {
                use crate::fs::TtyReadWait;
                match tty.read_wait_check(cap, file.flags() & NONBLOCK != 0) {
                    TtyReadWait::Ready => {}
                    TtyReadWait::ReturnZero => return Ok(Action::Return(0)),
                    TtyReadWait::Again => return Err(EAGAIN),
                    TtyReadWait::Block(min_bytes) => {
                        return Ok(Action::Block(Wait::TtyRead {
                            fd,
                            min_bytes,
                            timeout_ticks: 0,
                            deadline: None,
                            seen_bytes: 0,
                            return_zero_on_timeout: false,
                            vectors: vectors.to_vec(),
                            cap,
                        }));
                    }
                    TtyReadWait::Timed(tenths) => {
                        let ticks = ((u128::from(tenths) * u128::from(frequency)).div_ceil(10)
                            as u64)
                            .max(1);
                        let deadline = hal::read_time().saturating_add(ticks);
                        return Ok(Action::Block(Wait::TtyRead {
                            fd,
                            min_bytes: 1,
                            timeout_ticks: ticks,
                            deadline: Some(deadline),
                            seen_bytes: 0,
                            return_zero_on_timeout: true,
                            vectors: vectors.to_vec(),
                            cap,
                        }));
                    }
                    TtyReadWait::InterByte { min, tenths } => {
                        let ticks = ((u128::from(tenths) * u128::from(frequency)).div_ceil(10)
                            as u64)
                            .max(1);
                        let avail = tty.readable_bytes();
                        let deadline = (avail > 0).then(|| hal::read_time().saturating_add(ticks));
                        return Ok(Action::Block(Wait::TtyRead {
                            fd,
                            min_bytes: min,
                            timeout_ticks: ticks,
                            deadline,
                            seen_bytes: avail,
                            return_zero_on_timeout: false,
                            vectors: vectors.to_vec(),
                            cap,
                        }));
                    }
                }
            }
        } else if !file.read_ready() {
            return if file.flags() & NONBLOCK != 0 {
                Err(EAGAIN)
            } else {
                Ok(Action::Block(Wait::Read(fd)))
            };
        }
    }
    let n = if write {
        match file.write(&buf[..filled]) {
            Err(EAGAIN)
                if file.flags() & NONBLOCK == 0 && file.socket().is_ok_and(|s| s.is_tcp()) =>
            {
                return Ok(Action::Block(Wait::SocketWrite(fd)));
            }
            result => result?,
        }
    } else {
        let n = match file.read(&mut buf[..filled]) {
            Err(EAGAIN) if file.socket().is_ok() && file.flags() & NONBLOCK == 0 => {
                return socket_read_wait(fd, file.socket()?);
            }
            result => result?,
        };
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

/// eventfd / timerfd 阻塞读：直接持有 `Rc<OpenFile>`，免疫阻塞期间其他线程 `close`/`dup2` 替换 fd 号。
/// 对齐 Linux 6.18 `eventfd_read` / `timerfd_read_iter`：按总长度校验，一次调用最多取一次 8 字节计数；
/// 确认就绪后先消费计数再复制到用户缓冲，目标无效返回 `EFAULT` 时计数已消耗。
pub(super) struct FdRead {
    file: Rc<OpenFile>,
    vectors: Vec<(usize, usize)>,
    total: usize,
    vectored: bool,
    progress: usize,
}

impl FdRead {
    pub(super) fn progress(&self) -> usize {
        self.progress
    }

    pub(super) fn external_wakeup(&self) -> bool {
        self.file.has_external_wakeup()
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.file.timer_deadline_ticks()
    }

    pub(super) fn signalfd_mask(&self) -> Option<u64> {
        self.file.signalfd().ok().map(|s| s.borrow().mask)
    }

    pub(super) fn advance(&mut self, task: &mut Task) -> Result<Option<usize>> {
        let nonblocking = self.file.flags() & NONBLOCK != 0;
        if self.vectored && self.total == 0 {
            return Ok(Some(0));
        }
        if self.file.is_signalfd() {
            return self.advance_signalfd(task, nonblocking);
        }
        if self.file.is_inotify() {
            return self.advance_inotify(task, nonblocking);
        }
        if self.total < 8 {
            return Err(EINVAL);
        }
        if !self.file.read_ready() {
            return if nonblocking { Err(EAGAIN) } else { Ok(None) };
        }
        let mut raw = [0u8; 8];
        let n = match self.file.read(&mut raw) {
            Ok(n) => n,
            Err(EAGAIN) => return if nonblocking { Err(EAGAIN) } else { Ok(None) },
            Err(e) => return Err(e),
        };
        self.progress += n;
        let mem = task.memory.borrow();
        let is_timerfd = self.file.is_timerfd();
        let mut copied = 0usize;
        for &(addr, size) in &self.vectors {
            if copied == n {
                break;
            }
            let count = size.min(n - copied);
            let mut off = 0usize;
            while off < count {
                let Some(cur_addr) = addr.checked_add(off) else {
                    return if is_timerfd && copied > 0 {
                        Ok(Some(copied))
                    } else {
                        Err(EFAULT)
                    };
                };
                // 按页边界切分：timerfd 在分段或单段跨页中途失败时返回实际已复制字节数，
                // eventfd 则要求完整 8 字节否则返回 EFAULT（两者计数均已消费）。
                let page_rem = crate::mm::PAGE_SIZE - (cur_addr & (crate::mm::PAGE_SIZE - 1));
                let chunk = (count - off).min(page_rem);
                if let Err(e) = mem.write(cur_addr, &raw[copied..copied + chunk]) {
                    return if is_timerfd && copied > 0 {
                        Ok(Some(copied))
                    } else {
                        Err(e)
                    };
                }
                copied += chunk;
                off += chunk;
            }
        }
        Ok(Some(copied))
    }

    fn advance_signalfd(&mut self, task: &mut Task, nonblocking: bool) -> Result<Option<usize>> {
        const ENTRY: usize = abi::SignalfdSiginfo::SIZE;
        if self.total < ENTRY {
            return Err(EINVAL);
        }
        let mask = self.file.signalfd()?.borrow().mask;
        let mut done = 0usize;
        while self.total - done >= ENTRY {
            if task.pending_mask() & mask == 0 {
                break;
            }
            if let Err(e) = check_iovecs_slice(&task.memory.borrow(), &self.vectors, done, ENTRY) {
                return if done > 0 { Ok(Some(done)) } else { Err(e) };
            }
            let Some(info) = task.take_matching(mask) else {
                break;
            };
            let raw = info.to_signalfd_siginfo().to_bytes();
            write_iovecs_slice(&task.memory.borrow(), &self.vectors, done, &raw)?;
            done += ENTRY;
            self.progress += ENTRY;
        }
        if done > 0 {
            Ok(Some(done))
        } else if nonblocking {
            Err(EAGAIN)
        } else {
            Ok(None)
        }
    }

    fn advance_inotify(&mut self, task: &mut Task, nonblocking: bool) -> Result<Option<usize>> {
        let inst = self.file.inotify()?;
        let mut done = 0usize;
        while let Some(need) = inst.next_event_len() {
            if need > self.total - done {
                return if done > 0 {
                    Ok(Some(done))
                } else {
                    Err(EINVAL)
                };
            }
            if let Err(e) = check_iovecs_slice(&task.memory.borrow(), &self.vectors, done, need) {
                return if done > 0 { Ok(Some(done)) } else { Err(e) };
            }
            let mut buf = io_buffer(need)?;
            let n = match inst.pop_event(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) => {
                    return if done > 0 {
                        Ok(Some(done))
                    } else {
                        Err(err.to_errno())
                    };
                }
            };
            write_iovecs_slice(&task.memory.borrow(), &self.vectors, done, &buf[..n])?;
            done += n;
            self.progress += n;
        }
        if done > 0 {
            Ok(Some(done))
        } else if nonblocking {
            Err(EAGAIN)
        } else {
            Ok(None)
        }
    }
}

fn check_iovecs_slice(
    mem: &Memory,
    vectors: &[(usize, usize)],
    mut skip: usize,
    mut need: usize,
) -> Result<()> {
    for &(addr, size) in vectors {
        if need == 0 {
            break;
        }
        if skip >= size {
            skip -= size;
            continue;
        }
        let take = (size - skip).min(need);
        let at = addr.checked_add(skip).ok_or(EFAULT)?;
        mem.check(at, take, true)?;
        skip = 0;
        need -= take;
    }
    Ok(())
}

fn write_iovecs_slice(
    mem: &Memory,
    vectors: &[(usize, usize)],
    mut skip: usize,
    data: &[u8],
) -> Result<()> {
    let mut off = 0usize;
    for &(addr, size) in vectors {
        if off == data.len() {
            break;
        }
        if skip >= size {
            skip -= size;
            continue;
        }
        let take = (size - skip).min(data.len() - off);
        let at = addr.checked_add(skip).ok_or(EFAULT)?;
        mem.write(at, &data[off..off + take])?;
        skip = 0;
        off += take;
    }
    Ok(())
}

/// eventfd 逐段 8 字节写入（对齐 Linux `do_loop_readv_writev` + `eventfd_write`），
/// 阻塞时持有 `Rc<OpenFile>` 与 iovec 进度，唤醒后从断点继续提交。
pub(super) struct EventFdWrite {
    file: Rc<OpenFile>,
    vectors: Vec<(usize, usize)>,
    vectored: bool,
    index: usize,
    written: usize,
}

impl EventFdWrite {
    pub(super) fn written(&self) -> usize {
        self.written
    }

    pub(super) fn advance(&mut self, task: &mut Task) -> Result<Option<usize>> {
        let nonblocking = self.file.flags() & NONBLOCK != 0;
        let mem = task.memory.borrow();
        while self.index < self.vectors.len() {
            let (addr, size) = self.vectors[self.index];
            if self.vectored && size == 0 {
                self.index += 1;
                continue;
            }
            if size != 8 {
                return if self.written > 0 {
                    Ok(Some(self.written))
                } else {
                    Err(EINVAL)
                };
            }
            let mut raw = [0u8; 8];
            if let Err(e) = mem.read(addr, &mut raw) {
                return if self.written > 0 {
                    Ok(Some(self.written))
                } else {
                    Err(e)
                };
            }
            match self.file.write(&raw) {
                Ok(n) => {
                    self.written += n;
                    self.index += 1;
                }
                Err(EAGAIN) => {
                    return if nonblocking {
                        if self.written > 0 {
                            Ok(Some(self.written))
                        } else {
                            Err(EAGAIN)
                        }
                    } else {
                        Ok(None)
                    };
                }
                Err(e) => {
                    return if self.written > 0 {
                        Ok(Some(self.written))
                    } else {
                        Err(e)
                    };
                }
            }
        }
        Ok(Some(self.written))
    }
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

/// 解析 `sockaddr_in` / `sockaddr_in6`：family 小端，端口和地址都是网络字节序。
fn sockaddr(mem: &Memory, addr: usize, len: usize) -> Result<(crate::net::IpAddress, u16)> {
    if addr == 0 || len < 2 {
        return Err(EINVAL);
    }
    let mut family = [0u8; 2];
    mem.read(addr, &mut family)?;
    match u16::from_le_bytes(family) {
        2 => {
            if len < 16 {
                return Err(EINVAL);
            }
            let mut buf = [0u8; 16];
            mem.read(addr, &mut buf)?;
            let port = u16::from_be_bytes([buf[2], buf[3]]);
            Ok((
                crate::net::IpAddress::v4(buf[4], buf[5], buf[6], buf[7]),
                port,
            ))
        }
        10 => {
            if len < 28 {
                return Err(EINVAL);
            }
            let mut buf = [0u8; 28];
            mem.read(addr, &mut buf)?;
            let port = u16::from_be_bytes([buf[2], buf[3]]);
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[8..24]);
            let address = crate::net::IpAddress::v6(
                u16::from_be_bytes([octets[0], octets[1]]),
                u16::from_be_bytes([octets[2], octets[3]]),
                u16::from_be_bytes([octets[4], octets[5]]),
                u16::from_be_bytes([octets[6], octets[7]]),
                u16::from_be_bytes([octets[8], octets[9]]),
                u16::from_be_bytes([octets[10], octets[11]]),
                u16::from_be_bytes([octets[12], octets[13]]),
                u16::from_be_bytes([octets[14], octets[15]]),
            );
            Ok((address, port))
        }
        _ => Err(EAFNOSUPPORT),
    }
}

/// RV64 上两个 SO_RCVTIMEO 选项均使用一对 64 位的秒和微秒。
fn recv_timeout(mem: &Memory, ptr: usize, len: usize, hz: u64) -> Result<Option<u64>> {
    let mut bytes = [0u8; 16];
    if len < bytes.len() {
        return Err(EINVAL);
    }
    mem.read(ptr, &mut bytes)?;
    let sec = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let usec = i64::from_le_bytes(bytes[8..].try_into().unwrap());
    if !(0..1_000_000).contains(&usec) {
        return Err(EDOM);
    }
    if sec < 0 {
        return Ok(Some(0));
    }
    if sec == 0 && usec == 0 {
        return Ok(None);
    }
    // 超过计时范围时按无限等待处理。正的亚 tick 间隔向上取整。
    match super::signal::duration(sec, usec, 1_000_000, hz) {
        Ok(ticks) => Ok(Some(ticks)),
        Err(EOVERFLOW) => Ok(None),
        Err(e) => Err(e),
    }
}

fn socket_read_wait(fd: usize, socket: &crate::net::Socket) -> Result<Action> {
    Ok(Action::Block(match socket.recv_timeout_ticks.get() {
        None => Wait::Read(fd),
        Some(0) => return Err(EAGAIN),
        Some(ticks) => Wait::TimedRead {
            fd,
            deadline: hal::read_time().saturating_add(ticks),
        },
    }))
}

/// socklen_t 是输入输出参数。先准备好写回页，再取走连接或待报告错误。
fn read_addrlen(mem: &Memory, addr: usize) -> Result<usize> {
    if addr == 0 {
        return Err(EFAULT);
    }
    let mut buf = [0u8; 4];
    mem.read(addr, &mut buf)?;
    mem.check(addr, buf.len(), true)?;
    usize::try_from(i32::from_le_bytes(buf)).map_err(|_| EINVAL)
}

fn sockaddr_output(
    mem: &Memory,
    addr: usize,
    addrlen: usize,
    socket: &crate::net::Socket,
) -> Result<Option<usize>> {
    if addr == 0 {
        return Ok(None);
    }
    let len = read_addrlen(mem, addrlen)?.min(socket.address_capacity());
    mem.check(addr, len, true)?;
    Ok(Some(len))
}

/// 只复制用户缓冲区能容纳的前缀，addrlen 始终写回实际协议地址长度。
fn write_sockaddr(
    mem: &Memory,
    addr: usize,
    len: usize,
    addrlen: usize,
    endpoint: crate::net::IpEndpoint,
) -> Result<()> {
    let mut buf = [0u8; 28];
    buf[2..4].copy_from_slice(&endpoint.port.to_be_bytes());
    let size = match endpoint.addr {
        crate::net::IpAddress::Ipv4(v4) => {
            buf[..2].copy_from_slice(&2u16.to_le_bytes());
            buf[4..8].copy_from_slice(&v4.octets());
            16
        }
        crate::net::IpAddress::Ipv6(v6) => {
            buf[..2].copy_from_slice(&10u16.to_le_bytes());
            buf[8..24].copy_from_slice(&v6.octets());
            28
        }
    };
    mem.write(addr, &buf[..len.min(size)])?;
    mem.write(addrlen, &(size as u32).to_le_bytes())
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
        let nonblocking = self.file.flags() & NONBLOCK != 0;
        if self.file.flags() & super::fd::DIRECT != 0 {
            while self.written < self.total {
                let space = match self.file.pipe_space().expect("pipe writer") {
                    Ok(n) => n,
                    Err(e) => {
                        task.queue_thread_signal(super::signal::Info::kernel(
                            super::SIGPIPE as usize,
                        ))?;
                        return self.partial_or_error(e);
                    }
                };
                let target = (self.total - self.written).min(PIPE_BUF);
                if space < target {
                    return if nonblocking {
                        self.partial_or_error(EAGAIN)
                    } else {
                        Ok(None)
                    };
                }
                let mut buf = match io_buffer(target) {
                    Ok(buf) => buf,
                    Err(e) => return self.partial_or_error(e),
                };
                let mut n = 0;
                let mem = task.memory.borrow();
                while n < target {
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
                                .min(target - n)
                                .min(crate::mm::PAGE_SIZE - addr % crate::mm::PAGE_SIZE);
                            mem.read(addr, &mut buf[n..n + size])?;
                            Ok(size)
                        });
                    match copied {
                        Ok(size) => {
                            n += size;
                            self.offset += size;
                        }
                        Err(e) => return self.partial_or_error(e),
                    }
                }
                self.written += self.file.write(&buf[..n])?;
            }
            return Ok(Some(self.written));
        }
        let space = match self.file.pipe_space().expect("pipe writer") {
            Ok(n) => n,
            Err(e) => {
                task.queue_thread_signal(super::signal::Info::kernel(super::SIGPIPE as usize))?;
                return self.partial_or_error(e);
            }
        };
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
    scheduler: &Scheduler,
    task: &Task,
    dirfd: usize,
    path_ptr: usize,
    time_ptr: usize,
    flags: usize,
) -> Result<()> {
    let volume = task.volume();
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
                0..=999_999_999 => FileTime::Set(sec),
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
            .set_times_as(times, &task.fs_creds())
            .map_err(FsError::to_errno);
    }
    let path = mem.string(path_ptr, 4096)?;
    if path.is_empty() && flags & EMPTY_PATH != 0 {
        let node = if dirfd as i32 == -100 {
            task.fs_context.borrow().cwd.clone()
        } else {
            task.fds.get(dirfd)?.node()?.clone()
        };
        return node
            .set_times_as(times, &task.fs_creds())
            .map_err(FsError::to_errno);
    }
    let path = task.path(dirfd, &path)?;
    match scheduler.with_proc_view(task, || {
        volume.vfs.set_times_as(
            path.base(),
            &path.name,
            flags & NOFOLLOW == 0,
            times,
            &task.fs_creds(),
        )
    }) {
        Ok(()) => Ok(()),
        Err(FsError::ExternalFd(pid, target_fd)) => {
            scheduler.resolve_external_fd(task, pid, target_fd)?;
            Err(ENODEV)
        }
        Err(err) => Err(err.to_errno()),
    }
}

fn syslog(task: &Task, action: i32, buf: usize, len: i32) -> Result<Action> {
    // 当前采用基于 euid 的简化凭据检查（对齐 dmesg_restrict=0，未实现 CAP_SYSLOG/LSM）。
    if task.creds.euid != 0 && !matches!(action, SYSLOG_ACTION_READ_ALL | SYSLOG_ACTION_SIZE_BUFFER)
    {
        return Err(EPERM);
    }
    let result = match action {
        SYSLOG_ACTION_CLOSE | SYSLOG_ACTION_OPEN => 0,
        SYSLOG_ACTION_READ..=SYSLOG_ACTION_READ_CLEAR => {
            if buf == 0 || len < 0 {
                return Err(EINVAL);
            }
            if len == 0 {
                return Ok(Action::Return(0));
            }
            let len = len as usize;
            let n = read_syslog(task, buf, len, action)?;
            if action == SYSLOG_ACTION_READ && n == 0 {
                // S 态全程关本核中断（SIE=0），入队 blocked 后外层循环首步即调用 wake(None)，无丢唤醒窗口。
                return Ok(Action::Block(Wait::SyslogRead(buf, len)));
            }
            n
        }
        SYSLOG_ACTION_CLEAR => {
            klog::clear();
            0
        }
        SYSLOG_ACTION_CONSOLE_OFF => {
            klog::console_off();
            0
        }
        SYSLOG_ACTION_CONSOLE_ON => {
            klog::console_on();
            0
        }
        SYSLOG_ACTION_CONSOLE_LEVEL => {
            if !(1..=8).contains(&len) {
                return Err(EINVAL);
            }
            klog::set_console_level(len as u8);
            0
        }
        SYSLOG_ACTION_SIZE_UNREAD => klog::size_unread(),
        SYSLOG_ACTION_SIZE_BUFFER => klog::LOG_BUF_LEN,
        _ => return Err(EINVAL),
    };
    Ok(Action::Return(result))
}

pub(super) fn read_syslog(task: &Task, buf: usize, len: usize, action: i32) -> Result<usize> {
    let memory = task.memory.borrow();
    // 持有 memory 借用并先完成按需扩栈/COW 物化与可写校验，以及临时缓冲分配；
    // 确保 EFAULT / ENOMEM 均在触碰 read_seq 或 clear_seq 游标之前返回。
    memory.check(buf, len, true)?;
    let consume = action == SYSLOG_ACTION_READ;
    if consume && klog::size_unread() == 0 {
        return Ok(0);
    }
    let cap = len.min(klog::LOG_BUF_LEN);
    let mut tmp = Vec::new();
    tmp.try_reserve_exact(cap).map_err(|_| ENOMEM)?;
    tmp.resize(cap, 0);
    let n = if consume {
        klog::read_consume(&mut tmp)
    } else {
        klog::read_all(&mut tmp, action == SYSLOG_ACTION_READ_CLEAR)
    };
    if n > 0 {
        memory.write(buf, &tmp[..n])?;
    }
    Ok(n)
}

fn time_pair(task: &Task, address: usize, seconds: u64, fraction: u64) -> Result<()> {
    let mut data = [0; 16];
    data[..8].copy_from_slice(&seconds.to_le_bytes());
    data[8..].copy_from_slice(&fraction.to_le_bytes());
    task.memory.borrow().write(address, &data)
}

fn stat(task: &Task, address: usize, m: &Metadata) -> Result<()> {
    task.memory
        .borrow()
        .write(address, &crate::fs::stat_bytes(m))
}

fn statx(task: &Task, address: usize, m: Metadata) -> Result<()> {
    task.memory
        .borrow()
        .write(address, &crate::fs::statx_bytes(&m))
}

fn getdents(task: &Task, fd: usize, address: usize, count: usize) -> Result<usize> {
    let fd = task.fds.get(fd)?;
    if fd.is_path_only() {
        return Err(EBADF);
    }
    let open = fd.node().map_err(|_| ENOTDIR)?;
    let entries = open
        .read_dir_in(&task.mount_ns)
        .map_err(FsError::to_errno)?;
    let start = usize::try_from(open.offset()).map_err(|_| EINVAL)?;
    let mut written = 0;
    let mem = task.memory.borrow();
    for (index, entry) in entries.iter().enumerate().skip(start) {
        // linux_dirent64 头长 19，名字含 NUL，整个记录按 8 字节对齐。
        let len = (20 + entry.name.len()).next_multiple_of(8);
        if len > count - written {
            if written == 0 {
                return Err(EINVAL);
            }
            open.notify_access();
            return Ok(written);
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
    if written > 0 {
        open.notify_access();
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
        // 部分 libc 会把 32 位 sa_flags 符号扩展。RV64 不使用用户提供的 restorer。
        action.flags &= u32::MAX as usize;
        action.flags &= abi::SUPPORTED_SA_FLAGS;
        action.mask &= !abi::UNMASKABLE_SIGNALS; // SIGKILL / SIGSTOP
        Some(action)
    };
    if old != 0 {
        let bytes = previous.encode();
        mem.check(old, bytes.len(), true)?;
        mem.write(old, &bytes)?;
    }
    drop(mem);
    if let Some(action) = update {
        if action == hal::UserSignalAction::default() {
            task.signal_actions.borrow_mut().remove(&signal);
        } else {
            task.signal_actions.borrow_mut().insert(signal, action);
        }
        if task.ignores(signal) {
            task.discard_signal(signal);
        }
    }
    Ok(())
}

fn parse_tmpfs_max_pages(data: &str, total_pages: usize) -> Result<Option<Option<usize>>> {
    let mut result: Option<Option<usize>> = None;
    for opt in data.split(',').filter(|s| !s.is_empty()) {
        if let Some(val) = opt.strip_prefix("size=") {
            if val.is_empty() {
                return Err(EINVAL);
            }
            if let Some(pct_str) = val.strip_suffix('%') {
                if pct_str.is_empty() || !pct_str.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(EINVAL);
                }
                let pct: u64 = pct_str.parse().map_err(|_| EINVAL)?;
                // Linux shmem 不限制百分比上限（size=101% 合法），u128 运算与 try_from 防溢出。
                let pages = if pct == 0 {
                    None
                } else {
                    Some(
                        usize::try_from((total_pages as u128 * pct as u128) / 100)
                            .map_err(|_| EINVAL)?,
                    )
                };
                result = Some(pages);
            } else {
                let (num_str, mult): (&str, u64) = match val.as_bytes().last() {
                    Some(b'k' | b'K') => (&val[..val.len() - 1], 1024),
                    Some(b'm' | b'M') => (&val[..val.len() - 1], 1024 * 1024),
                    Some(b'g' | b'G') => (&val[..val.len() - 1], 1024 * 1024 * 1024),
                    Some(b't' | b'T') => (&val[..val.len() - 1], 1024 * 1024 * 1024 * 1024),
                    _ => (val, 1),
                };
                if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(EINVAL);
                }
                let bytes = num_str
                    .parse::<u64>()
                    .ok()
                    .and_then(|n| n.checked_mul(mult))
                    .ok_or(EINVAL)?;
                let pages = if bytes == 0 {
                    None
                } else {
                    Some(usize::try_from(bytes.div_ceil(4096)).map_err(|_| EINVAL)?)
                };
                result = Some(pages);
            }
        } else if let Some(val) = opt.strip_prefix("nr_blocks=") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(EINVAL);
            }
            let blocks: u64 = val.parse().map_err(|_| EINVAL)?;
            // 对齐 Linux shmem_parse_one：超过最大可寻址页数返 EINVAL，不再与 size=0 哨兵冲突。
            if blocks > (usize::MAX / 4096) as u64 {
                return Err(EINVAL);
            }
            let pages = if blocks == 0 {
                None
            } else {
                Some(usize::try_from(blocks).map_err(|_| EINVAL)?)
            };
            result = Some(pages);
        }
    }
    Ok(result)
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
    const MS_NOSUID: usize = 2;
    const MS_REMOUNT: usize = 0x20;
    const MS_BIND: usize = 0x1000;
    const MS_REC: usize = 0x4000;
    const MS_SILENT: usize = 0x8000;
    const MS_PRIVATE: usize = 1 << 18;
    const MS_MGC_MSK: usize = 0xffff_0000;
    const MS_MGC_VAL: usize = 0xc0ed_0000;
    let flags = if (flags & MS_MGC_MSK) == MS_MGC_VAL {
        flags & !MS_MGC_MSK
    } else {
        flags
    };
    const REMOUNT_BIND: usize = MS_REMOUNT | MS_BIND;
    let operation = if flags & MS_PRIVATE != 0 {
        MS_PRIVATE
    } else if flags & MS_REMOUNT != 0 {
        flags & REMOUNT_BIND
    } else {
        flags & MS_BIND
    };
    let allowed = match operation {
        MS_PRIVATE => MS_PRIVATE | MS_REC | MS_SILENT,
        0 => MS_RDONLY | MS_NOSUID | MS_SILENT,
        _ => operation | MS_RDONLY | MS_NOSUID | MS_REC | MS_SILENT,
    };
    if flags & !allowed != 0 {
        return Err(EINVAL);
    }
    if target_ptr == 0 {
        return Err(EFAULT);
    }
    let target_raw = task.memory.borrow().string(target_ptr, 4096)?;
    if target_raw.is_empty() {
        return Err(ENOENT);
    }

    let vfs = task.vfs();
    let creds = task.fs_creds();
    let want_ro = flags & MS_RDONLY != 0;
    let nosuid = flags & MS_NOSUID != 0;
    if operation != 0 {
        if task.creds.euid != 0 {
            return Err(EPERM);
        }
        let target = task.path(-100isize as usize, &target_raw)?;
        return match operation {
            MS_PRIVATE => vfs.check_private_mount_as(target.base(), &target.name, &creds),
            MS_BIND => {
                if source_ptr == 0 {
                    return Err(EINVAL);
                }
                let source = task.memory.borrow().string(source_ptr, 4096)?;
                if source.is_empty() {
                    return Err(EINVAL);
                }
                let source = task.path(-100isize as usize, &source)?;
                // 两条路径相对时都从同一个 cwd 开始。
                let base = if target.dir.is_some() {
                    target.base()
                } else {
                    source.base()
                };
                vfs.bind_mount_as(
                    base,
                    &source.name,
                    &target.name,
                    flags & MS_REC != 0,
                    &creds,
                )
            }
            MS_REMOUNT => {
                let data = if data_ptr == 0 {
                    alloc::string::String::new()
                } else {
                    task.memory
                        .borrow()
                        .string(data_ptr, 4096)
                        .map_err(|err| if err == ENAMETOOLONG { EINVAL } else { err })?
                };
                let max_pages = if !data.is_empty()
                    && vfs
                        .stats_as(target.base(), &target.name, &creds)
                        .is_ok_and(|st| st.magic == 0x0102_1994)
                {
                    parse_tmpfs_max_pages(&data, crate::mm::total_frames())?
                } else {
                    None
                };
                vfs.remount_mount_with_max_pages_as(
                    target.base(),
                    &target.name,
                    want_ro,
                    nosuid,
                    max_pages,
                    &creds,
                )
            }
            _ => vfs.remount_mount_flags_with_nosuid_as(
                target.base(),
                &target.name,
                want_ro,
                nosuid,
                &creds,
            ),
        }
        .map_err(FsError::to_errno);
    }

    if fstype_ptr == 0 {
        return Err(EINVAL);
    }
    let (source_raw, fstype, data) = {
        let mem = task.memory.borrow();
        let fstype = mem.string(fstype_ptr, 256)?;
        if source_ptr == 0 && fstype != "cgroup2" {
            return Err(EINVAL);
        }
        let source = if source_ptr == 0 {
            alloc::string::String::new()
        } else {
            mem.string(source_ptr, 4096)?
        };
        let data = if data_ptr == 0 {
            alloc::string::String::new()
        } else {
            mem.string(data_ptr, 4096)
                .map_err(|err| if err == ENAMETOOLONG { EINVAL } else { err })?
        };
        (source, fstype, data)
    };
    if task.creds.euid != 0 {
        return Err(EPERM);
    }
    if !matches!(
        fstype.as_str(),
        "vfat" | "fat32" | "msdos" | "ext4" | "tmpfs" | "cgroup2"
    ) {
        return Err(ENODEV);
    }
    if !matches!(fstype.as_str(), "tmpfs" | "cgroup2") && source_raw.is_empty() {
        return Err(ENOENT);
    }
    let target = task.path(-100isize as usize, &target_raw)?;
    let clock = vfs.clock();
    if fstype == "cgroup2" {
        return vfs.mount_existing_with_flags_as(
            target.base(),
            &target.name,
            None,
            want_ro,
            nosuid,
            || Ok(crate::fs::CgroupFs::new(super::runtime::cgroup_hierarchy())),
            &creds,
        );
    }
    if fstype == "tmpfs" {
        static NEXT_TMPFS_DEV: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(20);
        let dev = NEXT_TMPFS_DEV.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let size_pages = parse_tmpfs_max_pages(&data, crate::mm::total_frames())?;
        let store = match size_pages {
            Some(pages) => crate::mm::PhysicalTmpPageStore::with_max_pages(pages),
            None => crate::mm::PhysicalTmpPageStore::new(),
        };
        return vfs.mount_existing_with_flags_as(
            target.base(),
            &target.name,
            None,
            want_ro,
            nosuid,
            || {
                Ok(Arc::new(TmpFs::with_clock_store(
                    dev,
                    clock,
                    Arc::new(store),
                )))
            },
            &creds,
        );
    }
    let source = task.path(-100isize as usize, &source_raw)?;
    let blk = vfs
        .open_block_device_as(source.base(), &source.name, &creds)
        .map_err(FsError::to_errno)?;
    if !want_ro && blk.read_only() {
        return Err(EROFS);
    }
    let ro = want_ro || blk.read_only();
    let dev_key = Arc::as_ptr(&blk) as *const () as usize;

    let mount_err = |err: FsError| match err {
        FsError::Corrupted | FsError::InvalidInput | FsError::Unsupported => EINVAL,
        other => other.to_errno(),
    };
    vfs.mount_existing_with_flags_as(
        target.base(),
        &target.name,
        Some(dev_key),
        want_ro,
        nosuid,
        || match fstype.as_str() {
            "vfat" | "fat32" | "msdos" => {
                let dir_mask = data
                    .split(',')
                    .filter_map(|option| option.strip_prefix("dmask="))
                    .next_back()
                    .map(|value| {
                        u16::from_str_radix(value, 8)
                            .ok()
                            .filter(|&mask| mask <= 0o777)
                            .ok_or(EINVAL)
                    })
                    .transpose()?;
                let fat =
                    Fat32Fs::mount_with_clock(ArcBlockDevice(blk), clock, ro).map_err(mount_err)?;
                let fs = match dir_mask {
                    Some(mask) => Fat32Filesystem::with_dir_mask(fat, mask),
                    None => Fat32Filesystem::new(fat),
                };
                Ok(Arc::new(fs))
            }
            "ext4" => {
                let ext4 =
                    Ext4Fs::mount_with_clock(ArcBlockDevice(blk), clock, ro).map_err(mount_err)?;
                Ok(Arc::new(Ext4Filesystem::new(ext4)))
            }
            _ => Err(ENODEV),
        },
        &creds,
    )
}

impl Scheduler {
    fn handle_ioctl(&mut self, task: &mut Task, fd: usize, req: u32, arg: usize) -> Result<usize> {
        use crate::fs::{DevFs, LoopConfig, LoopInfo, LoopInfo64, Termios, Termios2, Winsize};

        const RTC_RD_TIME: u32 = 0x8024_7009;
        // TTY ioctls (RV64 Linux asm-generic/ioctls.h)
        const TCGETS: u32 = 0x5401;
        const TCSETS: u32 = 0x5402;
        const TCSETSW: u32 = 0x5403;
        const TCSETSF: u32 = 0x5404;
        const TCSBRK: u32 = 0x5409;
        const TCXONC: u32 = 0x540A;
        const TCFLSH: u32 = 0x540B;
        const TIOCSCTTY: u32 = 0x540E;
        const TIOCGPGRP: u32 = 0x540F;
        const TIOCSPGRP: u32 = 0x5410;
        const TIOCOUTQ: u32 = 0x5411;
        const TIOCGWINSZ: u32 = 0x5413;
        const TIOCSWINSZ: u32 = 0x5414;
        const FIONREAD: u32 = 0x541B;
        const TIOCNOTTY: u32 = 0x5422;
        const TIOCGSID: u32 = 0x5429;
        const TCGETS2: u32 = 0x802C_542A;
        const TCSETS2: u32 = 0x402C_542B;
        const TCSETSW2: u32 = 0x402C_542C;
        const TCSETSF2: u32 = 0x402C_542D;
        const SIGWINCH: usize = 28;
        // Loop control ioctls
        const LOOP_CTL_ADD: u32 = 0x4C80;
        const LOOP_CTL_REMOVE: u32 = 0x4C81;
        const LOOP_CTL_GET_FREE: u32 = 0x4C82;
        // Loop device ioctls
        const LOOP_SET_FD: u32 = 0x4C00;
        const LOOP_CLR_FD: u32 = 0x4C01;
        const LOOP_SET_STATUS: u32 = 0x4C02;
        const LOOP_GET_STATUS: u32 = 0x4C03;
        const LOOP_SET_STATUS64: u32 = 0x4C04;
        const LOOP_GET_STATUS64: u32 = 0x4C05;
        const LOOP_CHANGE_FD: u32 = 0x4C06;
        const LOOP_SET_CAPACITY: u32 = 0x4C07;
        const LOOP_SET_DIRECT_IO: u32 = 0x4C08;
        const LOOP_SET_BLOCK_SIZE: u32 = 0x4C09;
        const LOOP_CONFIGURE: u32 = 0x4C0A;
        // Generic block device ioctls
        const BLKROSET: u32 = 0x125D;
        const BLKROGET: u32 = 0x125E;
        const BLKRRPART: u32 = 0x125F;
        const BLKGETSIZE: u32 = 0x1260;
        const BLKFLSBUF: u32 = 0x1261;
        const BLKSSZGET: u32 = 0x1268;
        const BLKBSZGET: u32 = 0x8008_1270;
        const BLKGETSIZE64: u32 = 0x8008_1272;

        let file = task.fds.get(fd)?;
        if file.is_path_only() {
            return Err(EBADF);
        }
        const FS_IOC_GETFLAGS: u32 = 0x80086601;
        const FS_IOC_SETFLAGS: u32 = 0x40086602;
        if matches!(req, FS_IOC_GETFLAGS | FS_IOC_SETFLAGS) {
            let node = file.node().map_err(|_| ENOTTY)?;
            let old = node
                .inode_flags()
                .map_err(FsError::to_errno)?
                .ok_or(ENOTTY)?;
            let mem = task.memory.borrow();
            if req == FS_IOC_GETFLAGS {
                mem.write(arg, &old.to_le_bytes())?;
                return Ok(0);
            }
            let mut buf = [0; 4];
            mem.read(arg, &mut buf)?;
            let flags = u32::from_le_bytes(buf);
            if node.is_read_only() {
                return Err(EROFS);
            }
            if task.creds.fsuid != node.stat().map_err(FsError::to_errno)?.uid
                && !task.has_init_cap(abi::CAP_FOWNER)
            {
                return Err(EPERM);
            }
            if flags != old && !task.has_init_cap(abi::CAP_LINUX_IMMUTABLE) {
                return Err(EPERM);
            }
            if flags != 0 && old != flags {
                if task.files.mappings.has_live_pages(node) {
                    return Err(EBUSY);
                }
                task.files.mappings.sync_file(node)?;
            }
            node.set_inode_flags(flags).map_err(FsError::to_errno)?;
            return Ok(0);
        }
        if req == FIONREAD
            && let Ok(inst) = file.inotify()
        {
            let bytes = inst.queued_bytes().min(i32::MAX as usize) as i32;
            task.memory.borrow().write(arg, &bytes.to_le_bytes())?;
            return Ok(0);
        }
        if req == RTC_RD_TIME {
            let meta = file.metadata()?;
            if DevFs::is_rtc_node(&meta) {
                let secs = super::runtime::realtime_ns().unwrap_or(0) / 1_000_000_000;
                let rtc = encode_rtc_time(secs as i64);
                task.memory.borrow().write(arg, &rtc)?;
                return Ok(0);
            }
        }
        let Ok(node) = file.node() else {
            return Err(ENOTTY);
        };
        if let Some(tty) = node.console_io().and_then(|c| c.tty()) {
            match req {
                TCGETS => {
                    let raw = tty.termios().to_bytes();
                    task.memory.borrow().write(arg, &raw)?;
                    return Ok(0);
                }
                TCSETS | TCSETSW | TCSETSF => {
                    let mut raw = [0u8; Termios::SIZE];
                    task.memory.borrow().read(arg, &mut raw)?;
                    tty.set_termios(Termios::from_bytes(&raw), req == TCSETSF);
                    return Ok(0);
                }
                TCGETS2 => {
                    let raw = tty.termios2().to_bytes();
                    task.memory.borrow().write(arg, &raw)?;
                    return Ok(0);
                }
                TCSETS2 | TCSETSW2 | TCSETSF2 => {
                    let mut raw = [0u8; Termios2::SIZE];
                    task.memory.borrow().read(arg, &mut raw)?;
                    tty.set_termios2(Termios2::from_bytes(&raw), req == TCSETSF2);
                    return Ok(0);
                }
                TIOCGWINSZ => {
                    let raw = tty.winsize().to_bytes();
                    task.memory.borrow().write(arg, &raw)?;
                    return Ok(0);
                }
                TIOCSWINSZ => {
                    let mut raw = [0u8; Winsize::SIZE];
                    task.memory.borrow().read(arg, &mut raw)?;
                    let (changed, fg_pgrp) = tty.set_winsize(Winsize::from_bytes(&raw));
                    if changed {
                        self.send_group_signal(fg_pgrp, SIGWINCH, Some(task));
                    }
                    return Ok(0);
                }
                TIOCGPGRP => {
                    let owner_sid = tty.session_id();
                    if !task.has_ctty || owner_sid == 0 || owner_sid != task.session {
                        return Err(ENOTTY);
                    }
                    let pgrp = task.pid_ns.vpid_of(tty.fg_pgrp()) as i32;
                    task.memory.borrow().write(arg, &pgrp.to_le_bytes())?;
                    return Ok(0);
                }
                TIOCSPGRP => {
                    let mut raw = [0u8; 4];
                    task.memory.borrow().read(arg, &mut raw)?;
                    let pgid = i32::from_le_bytes(raw);
                    if pgid <= 0 {
                        return Err(EINVAL);
                    }
                    let owner_sid = tty.session_id();
                    if !task.has_ctty || owner_sid == 0 || owner_sid != task.session {
                        return Err(ENOTTY);
                    }
                    let target = task.pid_ns.global_of(pgid as usize).ok_or(ESRCH)?;
                    let exists = task.group == target
                        || self.live().any(|t| t.group == target)
                        || self.zombies.iter().any(|z| z.group == target);
                    if !exists {
                        return Err(ESRCH);
                    }
                    let same_session = (task.group == target)
                        || self
                            .live()
                            .any(|t| t.group == target && t.session == task.session)
                        || self
                            .zombies
                            .iter()
                            .any(|z| z.group == target && z.session == task.session);
                    if !same_session {
                        return Err(EPERM);
                    }
                    tty.set_fg_pgrp(target);
                    return Ok(0);
                }
                TIOCGSID => {
                    let owner_sid = tty.session_id();
                    if owner_sid == 0 || !task.has_ctty || owner_sid != task.session {
                        return Err(ENOTTY);
                    }
                    let sid = task.pid_ns.vpid_of(owner_sid) as i32;
                    task.memory.borrow().write(arg, &sid.to_le_bytes())?;
                    return Ok(0);
                }
                TIOCSCTTY => {
                    // 已以此 tty 为控制终端则幂等返回 0。
                    if task.has_ctty && tty.session_id() == task.session {
                        return Ok(0);
                    }
                    // 仅允许会话首进程（session leader）且当前无其他控制终端时获取控制终端。
                    if task.session != task.tgid || task.has_ctty {
                        return Err(EPERM);
                    }
                    let old_sid = tty.session_id();
                    if old_sid != 0 && old_sid != task.session {
                        // 已被其他会话占用：仅允许 root 传 arg == 1 强制接管。
                        if arg != 1 || task.creds.euid != 0 {
                            return Err(EPERM);
                        }
                        for t in self
                            .ready
                            .iter_mut()
                            .chain(self.blocked.iter_mut().map(|(t, _)| t))
                        {
                            if t.session == old_sid {
                                t.has_ctty = false;
                            }
                        }
                    }
                    tty.set_session_id(task.session);
                    tty.set_fg_pgrp(task.group);
                    task.has_ctty = true;
                    let my_sid = task.session;
                    for t in self
                        .ready
                        .iter_mut()
                        .chain(self.blocked.iter_mut().map(|(t, _)| t))
                    {
                        if t.session == my_sid {
                            t.has_ctty = true;
                        }
                    }
                    return Ok(0);
                }
                TIOCNOTTY => {
                    if !task.has_ctty || tty.session_id() != task.session {
                        return Err(ENOTTY);
                    }
                    let my_sid = task.session;
                    if task.session == task.tgid {
                        let old_fg = tty.fg_pgrp();
                        tty.set_session_id(0);
                        tty.set_fg_pgrp(0);
                        task.has_ctty = false;
                        for t in self
                            .ready
                            .iter_mut()
                            .chain(self.blocked.iter_mut().map(|(t, _)| t))
                        {
                            if t.session == my_sid {
                                t.has_ctty = false;
                            }
                        }
                        if old_fg != 0 && old_fg != task.group {
                            const SIGHUP: usize = 1;
                            const SIGCONT: usize = 18;
                            self.send_group_signal(old_fg, SIGHUP, Some(task));
                            self.send_group_signal(old_fg, SIGCONT, Some(task));
                        }
                    } else {
                        let tgid = task.tgid;
                        task.has_ctty = false;
                        for t in self
                            .ready
                            .iter_mut()
                            .chain(self.blocked.iter_mut().map(|(t, _)| t))
                        {
                            if t.tgid == tgid {
                                t.has_ctty = false;
                            }
                        }
                    }
                    return Ok(0);
                }
                TCFLSH => {
                    match arg {
                        0 | 2 => tty.flush_input(),
                        1 => {}
                        _ => return Err(EINVAL),
                    }
                    return Ok(0);
                }
                TCXONC => {
                    match arg {
                        0 => tty.set_output_stopped(true),  // TCOOFF
                        1 => tty.set_output_stopped(false), // TCOON
                        2 | 3 => {}                         // TCIOFF / TCION
                        _ => return Err(EINVAL),
                    }
                    return Ok(0);
                }
                TCSBRK => return Ok(0),
                FIONREAD => {
                    let avail = tty.readable_bytes().min(i32::MAX as usize) as i32;
                    task.memory.borrow().write(arg, &avail.to_le_bytes())?;
                    return Ok(0);
                }
                TIOCOUTQ => {
                    task.memory.borrow().write(arg, &0i32.to_le_bytes())?;
                    return Ok(0);
                }
                _ => return Err(ENOTTY),
            }
        }
        let (fs_key, ino) = node.identity();
        if let Some(ctl) = node.loop_control() {
            let vfs = task.vfs();
            return match req {
                LOOP_CTL_ADD => {
                    if task.creds.euid != 0 {
                        return Err(EPERM);
                    }
                    let nr = i32::try_from(arg as isize)
                        .ok()
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or(EINVAL)?;
                    let added = ctl.ctl_add(nr).map_err(FsError::to_errno)?;
                    Ok(added as usize)
                }
                LOOP_CTL_REMOVE => {
                    if task.creds.euid != 0 {
                        return Err(EPERM);
                    }
                    let nr = i32::try_from(arg as isize)
                        .ok()
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or(EINVAL)?;
                    vfs.with_op_lock(|| -> Result<()> {
                        let removed_key = ctl
                            .ctl_remove(nr, |n, key| {
                                vfs.is_backing_dev_mounted(key)
                                    || vfs.open_inode_count(fs_key, DevFs::loop_ino(n)) > 0
                            })
                            .map_err(FsError::to_errno)?;
                        vfs.unregister_loop_autoclear(removed_key);
                        Ok(())
                    })?;
                    Ok(0)
                }
                LOOP_CTL_GET_FREE => {
                    if task.creds.euid != 0 {
                        return Err(EPERM);
                    }
                    let nr = ctl
                        .ctl_get_free(|_, key| vfs.is_backing_dev_mounted(key))
                        .map_err(FsError::to_errno)?;
                    Ok(nr as usize)
                }
                _ => Err(ENOTTY),
            };
        }
        if let Some(loop_dev) = node.loop_device() {
            let map_loop_err = |e: FsError| match e {
                FsError::NoDevice => ENXIO,
                other => other.to_errno(),
            };
            let vfs = task.vfs();
            let can_modify_loop = node.writable() || task.creds.euid == 0;
            match req {
                LOOP_SET_FD => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    let bfd = i32::try_from(arg as isize)
                        .ok()
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or(EBADF)?;
                    let backing_file = task.fds.get(bfd)?;
                    if backing_file.is_path_only() {
                        return Err(EBADF);
                    }
                    let backing_node = backing_file.node().map_err(|_| EINVAL)?.clone();
                    if !backing_node.readable() {
                        return Err(EBADF);
                    }
                    if backing_node.kind() != NodeKind::RegularFile {
                        return Err(EINVAL);
                    }
                    let backing_ro = !backing_node.writable() || backing_node.is_read_only();
                    let read_only = backing_ro || !node.writable();
                    let name = backing_file.path().unwrap_or("");
                    loop_dev
                        .set_fd(backing_node, backing_ro, read_only, name)
                        .map_err(map_loop_err)?;
                    return Ok(0);
                }
                LOOP_CLR_FD => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    // 在 op_lock 内原子判占用并取出旧 backing，锁外再 drop 避免重入 op_lock 死锁。
                    let old_backing = vfs.with_op_lock(|| {
                        if !loop_dev.is_bound() {
                            return Err(ENXIO);
                        }
                        // 对齐 Linux `loop_clr_fd`：挂载占用或存在其他打开描述符时均置 AUTOCLEAR 并返 0。
                        if vfs.is_backing_dev_mounted(loop_dev.dev_key())
                            || vfs.open_inode_count(fs_key, ino) > 1
                        {
                            loop_dev.set_autoclear(true);
                            vfs.register_loop_autoclear(fs_key, ino, &loop_dev);
                            return Ok(None);
                        }
                        let old = loop_dev.take_backing().map_err(map_loop_err)?;
                        vfs.unregister_loop_autoclear(loop_dev.dev_key());
                        Ok(old)
                    })?;
                    drop(old_backing);
                    return Ok(0);
                }
                LOOP_GET_STATUS64 => {
                    let info = loop_dev.get_status64().map_err(map_loop_err)?;
                    task.memory.borrow().write(arg, &info.to_bytes())?;
                    return Ok(0);
                }
                LOOP_SET_STATUS64 => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    let mut raw = [0u8; LoopInfo64::SIZE];
                    task.memory.borrow().read(arg, &mut raw)?;
                    let info = LoopInfo64::from_bytes(&raw);
                    vfs.with_op_lock(|| -> Result<()> {
                        let mounted = vfs.is_backing_dev_mounted(loop_dev.dev_key());
                        loop_dev
                            .set_status64(&info, mounted)
                            .map_err(map_loop_err)?;
                        if loop_dev.autoclear_enabled() {
                            vfs.register_loop_autoclear(fs_key, ino, &loop_dev);
                        } else {
                            vfs.unregister_loop_autoclear(loop_dev.dev_key());
                        }
                        Ok(())
                    })?;
                    return Ok(0);
                }
                LOOP_GET_STATUS => {
                    let info = loop_dev.get_status32().map_err(map_loop_err)?;
                    task.memory.borrow().write(arg, &info.to_bytes())?;
                    return Ok(0);
                }
                LOOP_SET_STATUS => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    let mut raw = [0u8; LoopInfo::SIZE];
                    task.memory.borrow().read(arg, &mut raw)?;
                    let info = LoopInfo::from_bytes(&raw);
                    vfs.with_op_lock(|| -> Result<()> {
                        let mounted = vfs.is_backing_dev_mounted(loop_dev.dev_key());
                        loop_dev
                            .set_status32(&info, mounted)
                            .map_err(map_loop_err)?;
                        if loop_dev.autoclear_enabled() {
                            vfs.register_loop_autoclear(fs_key, ino, &loop_dev);
                        } else {
                            vfs.unregister_loop_autoclear(loop_dev.dev_key());
                        }
                        Ok(())
                    })?;
                    return Ok(0);
                }
                LOOP_CHANGE_FD => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    if !loop_dev.is_bound() {
                        return Err(ENXIO);
                    }
                    if !crate::block::SharedBlockDevice::read_only(loop_dev.as_ref()) {
                        return Err(EINVAL);
                    }
                    let bfd = i32::try_from(arg as isize)
                        .ok()
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or(EBADF)?;
                    let backing_file = task.fds.get(bfd)?;
                    if backing_file.is_path_only() {
                        return Err(EBADF);
                    }
                    let backing_node = backing_file.node().map_err(|_| EINVAL)?.clone();
                    if !backing_node.readable() {
                        return Err(EBADF);
                    }
                    if backing_node.kind() != NodeKind::RegularFile {
                        return Err(EINVAL);
                    }
                    let new_backing_ro = !backing_node.writable() || backing_node.is_read_only();
                    let name = backing_file.path().unwrap_or("");
                    loop_dev
                        .change_fd(backing_node, new_backing_ro, name)
                        .map_err(map_loop_err)?;
                    return Ok(0);
                }
                LOOP_SET_CAPACITY => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    loop_dev.set_capacity().map_err(map_loop_err)?;
                    return Ok(0);
                }
                LOOP_SET_DIRECT_IO => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    loop_dev.set_direct_io(arg != 0).map_err(map_loop_err)?;
                    return Ok(0);
                }
                LOOP_SET_BLOCK_SIZE => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    vfs.with_op_lock(|| {
                        if !loop_dev.is_bound() {
                            return Err(ENXIO);
                        }
                        if vfs.is_backing_dev_mounted(loop_dev.dev_key()) {
                            return Err(EBUSY);
                        }
                        let sz = u32::try_from(arg).map_err(|_| EINVAL)?;
                        loop_dev.set_block_size(sz).map_err(map_loop_err)
                    })?;
                    return Ok(0);
                }
                LOOP_CONFIGURE => {
                    if !can_modify_loop {
                        return Err(EPERM);
                    }
                    let mut raw = [0u8; LoopConfig::SIZE];
                    task.memory.borrow().read(arg, &mut raw)?;
                    let cfg = LoopConfig::from_bytes(&raw);
                    cfg.validate_params().map_err(map_loop_err)?;
                    let bfd = usize::try_from(cfg.fd as i32).map_err(|_| EBADF)?;
                    let backing_file = task.fds.get(bfd)?;
                    if backing_file.is_path_only() {
                        return Err(EBADF);
                    }
                    let backing_node = backing_file.node().map_err(|_| EINVAL)?.clone();
                    if !backing_node.readable() {
                        return Err(EBADF);
                    }
                    if backing_node.kind() != NodeKind::RegularFile {
                        return Err(EINVAL);
                    }
                    let backing_ro = !backing_node.writable() || backing_node.is_read_only();
                    let read_only = backing_ro || !node.writable();
                    let name = backing_file.path().unwrap_or("");
                    vfs.with_op_lock(|| -> Result<()> {
                        loop_dev
                            .configure(backing_node, backing_ro, read_only, name, &cfg)
                            .map_err(map_loop_err)?;
                        if loop_dev.autoclear_enabled() {
                            vfs.register_loop_autoclear(fs_key, ino, &loop_dev);
                        }
                        Ok(())
                    })?;
                    return Ok(0);
                }
                _ => {}
            }
        }
        if let Some(blk) = node.block_device() {
            let sector_size: u32 = node
                .loop_device()
                .map_or(crate::block::BLOCK_SIZE as u32, |l| l.block_size());
            let mem = task.memory.borrow();
            return match req {
                BLKROSET => {
                    if task.creds.euid != 0 {
                        return Err(EACCES);
                    }
                    let mut raw = [0u8; 4];
                    mem.read(arg, &mut raw)?;
                    let ro = i32::from_le_bytes(raw) != 0;
                    if let Some(loop_dev) = node.loop_device() {
                        let vfs = task.vfs();
                        vfs.with_op_lock(|| {
                            if vfs.is_backing_dev_mounted(loop_dev.dev_key())
                                && ro
                                    != crate::block::SharedBlockDevice::read_only(loop_dev.as_ref())
                            {
                                return Err(EBUSY);
                            }
                            loop_dev.set_read_only(ro).map_err(FsError::to_errno)
                        })?;
                        Ok(0)
                    } else if ro == blk.read_only() {
                        Ok(0)
                    } else if !ro && blk.read_only() {
                        Err(EACCES)
                    } else {
                        Err(EOPNOTSUPP)
                    }
                }
                BLKROGET => {
                    let ro: i32 = i32::from(blk.read_only());
                    mem.write(arg, &ro.to_le_bytes())?;
                    Ok(0)
                }
                BLKRRPART => {
                    if task.creds.euid != 0 {
                        return Err(EACCES);
                    }
                    let blk_key = Arc::as_ptr(&blk) as *const () as usize;
                    if task.vfs().is_backing_dev_mounted(blk_key) {
                        return Err(EBUSY);
                    }
                    // 未实现分区表解析与 `/dev/loop<n>p<m>` 节点，不静默返回成功。
                    Err(EINVAL)
                }
                BLKGETSIZE => {
                    let sectors = blk.block_count() as usize;
                    mem.write(arg, &sectors.to_le_bytes())?;
                    Ok(0)
                }
                BLKGETSIZE64 => {
                    let bytes = blk
                        .block_count()
                        .saturating_mul(crate::block::BLOCK_SIZE as u64);
                    mem.write(arg, &bytes.to_le_bytes())?;
                    Ok(0)
                }
                BLKSSZGET => {
                    mem.write(arg, &(sector_size as i32).to_le_bytes())?;
                    Ok(0)
                }
                BLKBSZGET => {
                    // Linux `blkdev_common_ioctl` 使用 `put_int` 写入 4 字节 `i32`。
                    let bsz = (sector_size as i32).max(crate::mm::PAGE_SIZE as i32);
                    mem.write(arg, &bsz.to_le_bytes())?;
                    Ok(0)
                }
                BLKFLSBUF => {
                    if task.creds.euid != 0 {
                        return Err(EACCES);
                    }
                    match blk.flush() {
                        Ok(()) | Err(crate::block::BlockError::Unsupported) => Ok(0),
                        Err(e) => Err(FsError::from(e).to_errno()),
                    }
                }
                _ => Err(ENOTTY),
            };
        }
        Err(ENOTTY)
    }
}

/// 将 Unix 秒数转为 Linux `struct rtc_time`（9 * i32 = 36 字节，UTC）。
fn encode_rtc_time(unix_secs: i64) -> [u8; 36] {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let sec = (rem % 60) as i32;
    let min = ((rem / 60) % 60) as i32;
    let hour = (rem / 3600) as i32;
    let wday = (days + 4).rem_euclid(7) as i32;
    // Howard Hinnant civil-from-days 算法
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let mday = (doy - (153 * mp + 2) / 5 + 1) as i32;
    let mon_1 = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(mon_1 <= 2)) as i32;
    let mon = (mon_1 - 1) as i32;
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    const CUM_DAYS: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let yday = CUM_DAYS[mon as usize] + (mday - 1) + i32::from(leap && mon >= 2);
    let words = [sec, min, hour, mday, mon, year - 1900, wday, yday, 0];
    let mut out = [0u8; 36];
    for (i, w) in words.into_iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileCopy {
    Sendfile,
    CopyFileRange,
}

#[allow(clippy::too_many_arguments)]
fn copy_between_fds(
    scheduler: &Scheduler,
    task: &mut Task,
    in_fd: usize,
    out_fd: usize,
    off_in_ptr: usize,
    off_out_ptr: usize,
    count: usize,
    operation: FileCopy,
) -> Result<usize> {
    let src = task.fds.get(in_fd)?;
    let dst = task.fds.get(out_fd)?;
    if !src.can_read() || !dst.can_write() {
        return Err(EBADF);
    }
    let src_node = src.node().map_err(|_| EINVAL)?;
    if src_node.kind() == NodeKind::Directory {
        return Err(EISDIR);
    }
    let memory = task.memory.clone();
    let mem = memory.borrow();
    let mut off_in = if off_in_ptr != 0 {
        let mut raw = [0u8; 8];
        mem.read(off_in_ptr, &mut raw)?;
        let v = i64::from_le_bytes(raw);
        if v < 0 {
            return Err(EINVAL);
        }
        Some(v as u64)
    } else {
        None
    };
    let mut off_out = if off_out_ptr != 0 {
        let mut raw = [0u8; 8];
        mem.read(off_out_ptr, &mut raw)?;
        let v = i64::from_le_bytes(raw);
        if v < 0 {
            return Err(EINVAL);
        }
        Some(v as u64)
    } else {
        None
    };
    if (operation == FileCopy::CopyFileRange || off_out_ptr != 0) && dst.flags() & 0x400 != 0 {
        return Err(EBADF);
    }
    let mut buf = io_buffer(count.min(PIPE_BUF))?;
    let mut total = 0usize;
    while total < count {
        let take = (count - total).min(buf.len());
        let read_off = off_in.unwrap_or_else(|| src_node.offset());
        let got = scheduler.with_proc_view(task, || {
            src_node
                .read_at(read_off, &mut buf[..take])
                .map_err(FsError::to_errno)
        })?;
        task.files
            .mappings
            .overlay_read(src_node, read_off, &mut buf[..got]);
        if got == 0 {
            break;
        }
        let mut to_write = got;
        if let Ok(node) = dst.node()
            && node.kind() == NodeKind::RegularFile
            && fsize_limit(task) != u64::MAX
        {
            let offset = match off_out {
                Some(offset) => offset,
                None => write_offset(&dst, node, false)?,
            };
            if total > 0 && offset >= fsize_limit(task) {
                if operation == FileCopy::Sendfile {
                    fsize_exceeded(task);
                }
                break;
            }
            to_write = clamp_fsize_write(task, offset, got)?;
        }
        let dst_opener = dst.opener();
        let write_res = if let Some(off) = off_out.as_mut() {
            let dst_node = dst.node().map_err(|_| ESPIPE)?;
            super::runtime::with_proc_view_opener(scheduler, task, dst_opener.as_ref(), || {
                dst_node
                    .write_at(*off, &buf[..to_write])
                    .map_err(FsError::to_errno)
            })
            .inspect(|&n| {
                if dst_node.kind() == NodeKind::RegularFile {
                    task.files.mappings.wrote(dst_node, *off, &buf[..n]);
                }
                *off = off.saturating_add(n as u64);
            })
        } else {
            super::runtime::with_proc_view_opener(scheduler, task, dst_opener.as_ref(), || {
                dst.write(&buf[..to_write])
            })
            .inspect(|&n| {
                if let Ok(dst_node) = dst.node()
                    && dst_node.kind() == NodeKind::RegularFile
                {
                    task.files.mappings.wrote(
                        dst_node,
                        dst_node.offset().saturating_sub(n as u64),
                        &buf[..n],
                    );
                }
            })
        };
        let written = match write_res {
            Ok(n) => n,
            Err(_) if total > 0 => break,
            Err(e) => return Err(e),
        };
        if let Some(off) = off_in.as_mut() {
            *off = off.saturating_add(written as u64);
        } else if written > 0 {
            let _ = src_node.seek(SeekFrom::Start(read_off.saturating_add(written as u64)));
        }
        if total == 0
            && written != 0
            && let Ok(node) = dst.node()
        {
            node.clear_suid_sgid_if_unprivileged(&task.fs_creds())
                .map_err(FsError::to_errno)?;
        }
        total += written;
        if written < got {
            // sendfile retries the remaining source bytes after a limit-clamped
            // write. The retry queues SIGXFSZ and the syscall returns the bytes
            // already written. copy_file_range ends at the clamped length.
            if operation == FileCopy::Sendfile && written == to_write && to_write < got {
                fsize_exceeded(task);
            }
            break;
        }
    }
    if total > 0 {
        src_node.notify_access();
        if off_out.is_some()
            && let Ok(dst_node) = dst.node()
        {
            dst_node.notify_modify();
        }
    }
    if let Some(off) = off_in {
        mem.write(off_in_ptr, &(off as i64).to_le_bytes())?;
    }
    if let Some(off) = off_out {
        mem.write(off_out_ptr, &(off as i64).to_le_bytes())?;
    }
    Ok(total)
}

fn check_chown_perm(
    task: &Task,
    meta: &Metadata,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<()> {
    if task.creds.fsuid == 0 {
        return Ok(());
    }
    if meta.uid != task.creds.fsuid {
        return Err(EPERM);
    }
    if let Some(u) = uid
        && u != meta.uid
    {
        return Err(EPERM);
    }
    if let Some(g) = gid
        && g != meta.gid
        && !task.creds.in_fs_group(g)
    {
        return Err(EPERM);
    }
    Ok(())
}

impl Scheduler {
    fn file_lock_deadlocks(
        &self,
        locks: &super::files::FileLocks,
        requester: usize,
        key: (usize, u64),
        write: bool,
        start: u64,
        end: u64,
    ) -> bool {
        let mut visited = alloc::collections::BTreeSet::new();
        let mut stack = Vec::new();
        for pid in locks.conflict_pids(key, requester, write, start, end) {
            if visited.insert(pid) {
                stack.push(pid);
            }
        }
        while let Some(holder) = stack.pop() {
            for (task, wait) in &self.blocked {
                if task.tgid != holder {
                    continue;
                }
                if let Wait::FileLock {
                    key: wk,
                    l_type,
                    start: ws,
                    end: we,
                } = *wait
                {
                    for next in locks.conflict_pids(wk, holder, l_type == 1, ws, we) {
                        if next == requester {
                            return true;
                        }
                        if visited.insert(next) {
                            stack.push(next);
                        }
                    }
                }
            }
        }
        false
    }

    fn fcntl_record_lock(&self, task: &Task, fd: usize, cmd: usize, arg: usize) -> Result<Action> {
        let file = task.fds.get(fd)?;
        if file.is_path_only() {
            return Err(EBADF);
        }
        let node = file.node().map_err(|_| EINVAL)?;
        let meta = node.stat().map_err(FsError::to_errno)?;
        let mut buf = [0u8; 32];
        task.memory.borrow().read(arg, &mut buf)?;
        let l_type = i16::from_le_bytes(buf[0..2].try_into().unwrap());
        let l_whence = i16::from_le_bytes(buf[2..4].try_into().unwrap());
        let l_start = i64::from_le_bytes(buf[8..16].try_into().unwrap());
        let l_len = i64::from_le_bytes(buf[16..24].try_into().unwrap());
        if !matches!(l_type, 0..=2) || !matches!(l_whence, 0..=2) {
            return Err(EINVAL);
        }
        let base: i128 = match l_whence {
            0 => 0,
            1 => i128::from(node.offset()),
            2 => i128::from(meta.size),
            _ => unreachable!(),
        };
        let mut start = base + i128::from(l_start);
        let end = if l_len < 0 {
            let e = start - 1;
            start += i128::from(l_len);
            e
        } else if l_len == 0 {
            i128::from(u64::MAX)
        } else {
            start + i128::from(l_len) - 1
        };
        if start < 0 || start > i128::from(i64::MAX) || end < start {
            return Err(EINVAL);
        }
        if l_len != 0 && end > i128::from(i64::MAX) {
            return Err(EOVERFLOW);
        }
        let key = node.identity();
        if cmd == 5 {
            // F_GETLK
            if l_type == 2 {
                return Err(EINVAL);
            }
            if let Some(c) = task.files.locks.find_conflict(
                key,
                task.tgid,
                l_type == 1,
                start as u64,
                end as u64,
            ) {
                let c_type: i16 = if c.write { 1 } else { 0 };
                let c_len: i64 = if c.end == u64::MAX {
                    0
                } else {
                    (c.end - c.start + 1) as i64
                };
                buf[0..2].copy_from_slice(&c_type.to_le_bytes());
                buf[2..4].copy_from_slice(&0i16.to_le_bytes());
                buf[8..16].copy_from_slice(&(c.start as i64).to_le_bytes());
                buf[16..24].copy_from_slice(&c_len.to_le_bytes());
                buf[24..28].copy_from_slice(&(c.pid as i32).to_le_bytes());
            } else {
                buf[0..2].copy_from_slice(&2i16.to_le_bytes()); // F_UNLCK
            }
            task.memory.borrow().write(arg, &buf)?;
            return Ok(Action::Return(0));
        }
        if (l_type == 0 && !file.can_read()) || (l_type == 1 && !file.can_write()) {
            return Err(EBADF);
        }
        if cmd == 7 {
            // F_SETLKW: 遇冲突检测死锁环（EDEADLK），否则阻塞直到锁释放或信号中断（EINTR）。
            match task
                .files
                .locks
                .set_lock(key, task.tgid, l_type, start as u64, end as u64)
            {
                Ok(()) => return Ok(Action::Return(0)),
                Err(EAGAIN) => {
                    if self.file_lock_deadlocks(
                        &task.files.locks,
                        task.tgid,
                        key,
                        l_type == 1,
                        start as u64,
                        end as u64,
                    ) {
                        return Err(EDEADLK);
                    }
                    return Ok(Action::Block(Wait::FileLock {
                        key,
                        l_type,
                        start: start as u64,
                        end: end as u64,
                    }));
                }
                Err(e) => return Err(e),
            }
        }
        task.files
            .locks
            .set_lock(key, task.tgid, l_type, start as u64, end as u64)?;
        Ok(Action::Return(0))
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_splice(
    scheduler: &Scheduler,
    task: &mut Task,
    fd_in: usize,
    off_in_ptr: usize,
    fd_out: usize,
    off_out_ptr: usize,
    len: usize,
    flags: usize,
) -> Result<Action> {
    const SPLICE_F_NONBLOCK: usize = 2;
    const SPLICE_KNOWN_FLAGS: usize = 0x0f;
    const O_APPEND: usize = 0x400;
    if flags & !SPLICE_KNOWN_FLAGS != 0 {
        return Err(EINVAL);
    }
    let src = task.fds.get(fd_in)?;
    let dst = task.fds.get(fd_out)?;
    if !src.can_read() || !dst.can_write() {
        return Err(EBADF);
    }
    if src.node().is_ok_and(|n| n.kind() == NodeKind::Directory) {
        return Err(EINVAL);
    }
    if dst.flags() & O_APPEND != 0 {
        return Err(EINVAL);
    }
    if !src.is_pipe() && !dst.is_pipe() {
        return Err(EINVAL);
    }
    if src.same_pipe(&dst) {
        return Err(EINVAL);
    }
    if (src.is_pipe() && off_in_ptr != 0) || (dst.is_pipe() && off_out_ptr != 0) {
        return Err(ESPIPE);
    }
    if len == 0 {
        return Ok(Action::Return(0));
    }
    let nonblock = (flags & SPLICE_F_NONBLOCK != 0)
        || (src.flags() & super::fd::NONBLOCK != 0)
        || (dst.flags() & super::fd::NONBLOCK != 0);

    let mut off_in = if off_in_ptr != 0 {
        let mut raw = [0u8; 8];
        let mem = task.memory.borrow();
        mem.check(off_in_ptr, 8, true)?;
        mem.read(off_in_ptr, &mut raw)?;
        let v = i64::from_le_bytes(raw);
        if v < 0 {
            return Err(EINVAL);
        }
        Some(v as u64)
    } else {
        None
    };
    let mut off_out = if off_out_ptr != 0 {
        let mut raw = [0u8; 8];
        let mem = task.memory.borrow();
        mem.check(off_out_ptr, 8, true)?;
        mem.read(off_out_ptr, &mut raw)?;
        let v = i64::from_le_bytes(raw);
        if v < 0 {
            return Err(EINVAL);
        }
        Some(v as u64)
    } else {
        None
    };

    let mut buf = io_buffer(PIPE_BUF)?;
    let mut total = 0usize;
    let peek_src_pipe = src.is_pipe() && !dst.is_pipe();
    while total < len {
        let mut want = (len - total).min(buf.len());
        if dst.is_pipe() {
            match dst.pipe_space() {
                Some(Err(EPIPE)) => {
                    if total > 0 {
                        break;
                    }
                    task.queue_thread_signal(super::signal::Info::kernel(13))?;
                    return Err(EPIPE);
                }
                Some(Ok(0)) => {
                    if total > 0 {
                        break;
                    }
                    if nonblock {
                        return Err(EAGAIN);
                    }
                    return Ok(Action::Block(Wait::PipeWrite(fd_out)));
                }
                Some(Ok(space)) => {
                    want = want.min(space);
                }
                Some(Err(e)) => {
                    if total > 0 {
                        break;
                    }
                    return Err(e);
                }
                None => {}
            }
        }
        let read_res = if let Some(off) = off_in {
            scheduler.with_proc_view(task, || {
                src.node()
                    .map_err(|_| EINVAL)?
                    .read_at(off, &mut buf[..want])
                    .map_err(FsError::to_errno)
            })
        } else if peek_src_pipe {
            src.pipe_peek(&mut buf[..want])
        } else {
            scheduler.with_proc_view(task, || src.read(&mut buf[..want]))
        };
        let got = match read_res {
            Ok(0) => break,
            Ok(n) => n,
            Err(EAGAIN) if total > 0 => break,
            Err(EAGAIN) if !nonblock && src.is_pipe() => {
                return Ok(Action::Block(Wait::Read(fd_in)));
            }
            Err(e) => return Err(e),
        };
        if let Ok(src_node) = src.node()
            && src_node.kind() == NodeKind::RegularFile
        {
            let read_off = off_in.unwrap_or_else(|| src_node.offset().saturating_sub(got as u64));
            task.files
                .mappings
                .overlay_read(src_node, read_off, &mut buf[..got]);
        }
        let mut to_write = got;
        if let Ok(dst_node) = dst.node()
            && dst_node.kind() == NodeKind::RegularFile
            && fsize_limit(task) != u64::MAX
        {
            let offset = match off_out {
                Some(offset) => offset,
                None => write_offset(&dst, dst_node, false)?,
            };
            if total > 0 && offset >= fsize_limit(task) {
                if !src.is_pipe() && off_in.is_none() {
                    let _ = src.seek(-(got as i64), 1);
                }
                break;
            }
            match clamp_fsize_write(task, offset, got) {
                Ok(n) => to_write = n,
                Err(e) => {
                    if !src.is_pipe() && off_in.is_none() {
                        let _ = src.seek(-(got as i64), 1);
                    }
                    return Err(e);
                }
            }
        }
        let dst_opener = dst.opener();
        let write_res = if let Some(off) = off_out {
            let dst_node = dst.node().map_err(|_| EINVAL)?;
            super::runtime::with_proc_view_opener(scheduler, task, dst_opener.as_ref(), || {
                dst_node
                    .write_at(off, &buf[..to_write])
                    .map_err(FsError::to_errno)
            })
            .inspect(|&n| {
                if dst_node.kind() == NodeKind::RegularFile {
                    task.files.mappings.wrote(dst_node, off, &buf[..n]);
                }
            })
        } else {
            super::runtime::with_proc_view_opener(scheduler, task, dst_opener.as_ref(), || {
                dst.write(&buf[..to_write])
            })
            .inspect(|&n| {
                if let Ok(dst_node) = dst.node()
                    && dst_node.kind() == NodeKind::RegularFile
                {
                    task.files.mappings.wrote(
                        dst_node,
                        dst_node.offset().saturating_sub(n as u64),
                        &buf[..n],
                    );
                }
            })
        };
        let written = match write_res {
            Ok(n) => n,
            Err(EPIPE) if total == 0 => {
                if !src.is_pipe() && off_in.is_none() {
                    let _ = src.seek(-(got as i64), 1);
                }
                task.queue_thread_signal(super::signal::Info::kernel(13))?;
                return Err(EPIPE);
            }
            Err(_) if total > 0 => {
                if !src.is_pipe() && off_in.is_none() {
                    let _ = src.seek(-(got as i64), 1);
                }
                break;
            }
            Err(e) => {
                if !src.is_pipe() && off_in.is_none() {
                    let _ = src.seek(-(got as i64), 1);
                }
                return Err(e);
            }
        };
        if peek_src_pipe {
            src.pipe_consume(written);
        } else if written < got && !src.is_pipe() && off_in.is_none() {
            let _ = src.seek(-((got - written) as i64), 1);
        }
        if let Some(off) = off_in.as_mut() {
            *off = off.saturating_add(written as u64);
        }
        if let Some(off) = off_out.as_mut() {
            *off = off.saturating_add(written as u64);
        }
        total += written;
        if written < got {
            break;
        }
    }
    if total > 0 {
        if off_in.is_some()
            && let Ok(src_node) = src.node()
        {
            src_node.notify_access();
        }
        if off_out.is_some()
            && let Ok(dst_node) = dst.node()
        {
            dst_node.notify_modify();
        }
        if let Ok(dst_node) = dst.node()
            && dst_node.kind() == NodeKind::RegularFile
        {
            dst_node
                .clear_suid_sgid_if_unprivileged(&task.fs_creds())
                .map_err(FsError::to_errno)?;
        }
    }
    if let Some(off) = off_in {
        task.memory
            .borrow()
            .write(off_in_ptr, &(off as i64).to_le_bytes())?;
    }
    if let Some(off) = off_out {
        task.memory
            .borrow()
            .write(off_out_ptr, &(off as i64).to_le_bytes())?;
    }
    Ok(Action::Return(total))
}

fn handle_tee(
    task: &mut Task,
    fd_in: usize,
    fd_out: usize,
    len: usize,
    flags: usize,
) -> Result<Action> {
    const SPLICE_F_NONBLOCK: usize = 2;
    const SPLICE_KNOWN_FLAGS: usize = 0x0f;
    if flags & !SPLICE_KNOWN_FLAGS != 0 {
        return Err(EINVAL);
    }
    let src = task.fds.get(fd_in)?;
    let dst = task.fds.get(fd_out)?;
    if !src.can_read() || !dst.can_write() {
        return Err(EBADF);
    }
    let nonblock = (flags & SPLICE_F_NONBLOCK != 0)
        || (src.flags() & super::fd::NONBLOCK != 0)
        || (dst.flags() & super::fd::NONBLOCK != 0);
    match src.tee_to(&dst, len) {
        Ok(n) => Ok(Action::Return(n)),
        Err(EPIPE) => {
            task.queue_thread_signal(super::signal::Info::kernel(13))?;
            Err(EPIPE)
        }
        Err(EAGAIN) if !nonblock && !src.read_ready() => Ok(Action::Block(Wait::Read(fd_in))),
        Err(EAGAIN) if !nonblock && matches!(dst.pipe_space(), Some(Ok(0))) => {
            Ok(Action::Block(Wait::PipeWrite(fd_out)))
        }
        Err(e) => Err(e),
    }
}

fn handle_vmsplice(
    task: &mut Task,
    fd: usize,
    iov_ptr: usize,
    nr_segs: usize,
    flags: usize,
) -> Result<Action> {
    const SPLICE_F_NONBLOCK: usize = 2;
    const SPLICE_KNOWN_FLAGS: usize = 0x0f;
    if flags & !SPLICE_KNOWN_FLAGS != 0 {
        return Err(EINVAL);
    }
    let file = task.fds.get(fd)?;
    if !file.is_pipe() {
        return Err(EBADF);
    }
    let vectors = read_iovecs(&task.memory.borrow(), iov_ptr, nr_segs)?;
    let mut sum = 0usize;
    for &(_, seg_len) in &vectors {
        sum = sum
            .checked_add(seg_len)
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or(EINVAL)?;
    }
    if vectors.is_empty() {
        return Ok(Action::Return(0));
    }
    let nonblock = (flags & SPLICE_F_NONBLOCK != 0) || (file.flags() & super::fd::NONBLOCK != 0);
    let mut total = 0usize;
    let mut buf = io_buffer(PIPE_BUF)?;
    if file.is_write_pipe() {
        for (addr, mut rem) in vectors {
            let mut cur = addr;
            while rem > 0 {
                let n = rem.min(buf.len());
                if let Err(e) = task.memory.borrow().read(cur, &mut buf[..n]) {
                    return if total > 0 {
                        Ok(Action::Return(total))
                    } else {
                        Err(e)
                    };
                }
                match file.write(&buf[..n]) {
                    Ok(w) => {
                        total += w;
                        cur += w;
                        rem -= w;
                        if w < n {
                            return Ok(Action::Return(total));
                        }
                    }
                    Err(EPIPE) if total == 0 => {
                        task.queue_thread_signal(super::signal::Info::kernel(13))?;
                        return Err(EPIPE);
                    }
                    Err(_) if total > 0 => return Ok(Action::Return(total)),
                    Err(EAGAIN) if !nonblock => return Ok(Action::Block(Wait::PipeWrite(fd))),
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(Action::Return(total))
    } else {
        for (addr, mut rem) in vectors {
            let mut cur = addr;
            while rem > 0 {
                let n = rem.min(buf.len());
                // 先校验用户写缓冲，避免 EFAULT 时消耗管道字节。
                if let Err(e) = task.memory.borrow().check(cur, n, true) {
                    return if total > 0 {
                        Ok(Action::Return(total))
                    } else {
                        Err(e)
                    };
                }
                match file.read(&mut buf[..n]) {
                    Ok(0) => return Ok(Action::Return(total)),
                    Ok(r) => {
                        task.memory.borrow().write(cur, &buf[..r])?;
                        total += r;
                        cur += r;
                        rem -= r;
                        if r < n {
                            return Ok(Action::Return(total));
                        }
                    }
                    Err(EAGAIN) if total > 0 => return Ok(Action::Return(total)),
                    Err(EAGAIN) if !nonblock => return Ok(Action::Block(Wait::Read(fd))),
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(Action::Return(total))
    }
}
