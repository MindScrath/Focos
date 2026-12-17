//! ELF 启动随机数、时钟与活跃进程表。平台未提供种子或 RTC 时向调用者报告缺失。
use super::{Scheduler, Task};
use crate::fs::{
    CgroupHierarchy, CgroupTaskBridge, FsError, MountNamespace, ProcTaskStatus, TtyConsole,
};
use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use rand_chacha::{
    ChaCha20Rng,
    rand_core::{RngCore, SeedableRng},
};
use spin::Mutex;

static ENTROPY: Mutex<Option<ChaCha20Rng>> = Mutex::new(None);
static WALL_CLOCK: Mutex<Option<(u64, u64, u64)>> = Mutex::new(None);
static WALL_CLOCK_GEN: AtomicU64 = AtomicU64::new(0);
static ACTIVE_TTY: Mutex<Option<Arc<TtyConsole>>> = Mutex::new(None);
pub(super) const RUNNING: &str = "R (running)";
pub(super) const SLEEPING: &str = "S (sleeping)";
pub(super) const STOPPED: &str = "T (stopped)";
static CLOCK_FREQ: AtomicU64 = AtomicU64::new(10_000_000);

struct ProcSnapshot {
    status: ProcTaskStatus,
    dumpable: u8,
    locked_bytes: Option<Arc<AtomicU64>>,
    mount_ns: Option<Arc<MountNamespace>>,
}

impl ProcSnapshot {
    fn new(task: &Task, state: &'static str, threads: usize) -> Self {
        let creds = &task.creds;
        let name = task.comm.split(|&c| c == 0).next().unwrap_or_default();
        Self {
            status: ProcTaskStatus {
                name: String::from_utf8_lossy(name).into_owned(),
                state,
                tgid: task.tgid as u64,
                pid: task.pid as u64,
                ppid: task.parent as u64,
                uid: [creds.uid, creds.euid, creds.suid, creds.fsuid],
                gid: [creds.gid, creds.egid, creds.sgid, creds.fsgid],
                groups: creds.groups.clone(),
                vm_lck_kib: 0,
                threads,
            },
            dumpable: task.dumpable,
            locked_bytes: Some(task.memory.borrow().locked_bytes_counter()),
            mount_ns: Some(task.mount_ns.clone()),
        }
    }
}

static PROC_TASKS: Mutex<BTreeMap<u64, ProcSnapshot>> = Mutex::new(BTreeMap::new());
static CURRENT_PROC: Mutex<Option<(u64, Option<ProcSnapshot>)>> = Mutex::new(None);

#[derive(Clone, Copy)]
struct ProcView {
    scheduler: *const Scheduler,
    caller: *const Task,
    opener: Option<*const super::OpenerCreds>,
}

// SAFETY: 单核内核同步系统调用路径下，仅在 `with_proc_view` 作用域内持有只读共享引用指针，
// 期间 `Scheduler` 与 `Task` 均以 `&` 不可变借用，无跨核并发访问与可变别名。
unsafe impl Send for ProcView {}

static ACTIVE_PROC_VIEW: Mutex<Option<ProcView>> = Mutex::new(None);

/// 在系统调用执行 VFS 操作期间暴露只读进程表视图，供 `ProcFs` 实时读取 `maps`/`fd` 并复用 `check_proc_ptrace_read`。
pub(super) fn with_proc_view<R>(scheduler: &Scheduler, caller: &Task, f: impl FnOnce() -> R) -> R {
    with_proc_view_opener(scheduler, caller, None, f)
}

pub(super) fn with_proc_view_opener<R>(
    scheduler: &Scheduler,
    caller: &Task,
    opener: Option<&super::OpenerCreds>,
    f: impl FnOnce() -> R,
) -> R {
    struct Guard(Option<ProcView>);
    impl Drop for Guard {
        fn drop(&mut self) {
            *ACTIVE_PROC_VIEW.lock() = self.0;
        }
    }
    let prev = ACTIVE_PROC_VIEW.lock().replace(ProcView {
        scheduler: core::ptr::from_ref(scheduler),
        caller: core::ptr::from_ref(caller),
        opener: opener.map(core::ptr::from_ref),
    });
    let _guard = Guard(prev);
    f()
}

fn with_active_proc_view<R>(f: impl FnOnce(&Scheduler, &Task) -> R) -> Option<R> {
    let view = *ACTIVE_PROC_VIEW.lock();
    let view = view?;
    // SAFETY: 指针由外层 `with_proc_view(&Scheduler, &Task, ...)` 保证在整个闭包生命周期内有效且无可变借用。
    let (scheduler, caller) = unsafe { (&*view.scheduler, &*view.caller) };
    Some(f(scheduler, caller))
}

fn with_active_proc_view_opener<R>(
    f: impl FnOnce(&Scheduler, &Task, Option<&super::OpenerCreds>) -> R,
) -> Option<R> {
    let view = *ACTIVE_PROC_VIEW.lock();
    let view = view?;
    // SAFETY: 指针由外层 `with_proc_view_opener` 保证在整个闭包生命周期内有效且无可变借用。
    let (scheduler, caller, opener) =
        unsafe { (&*view.scheduler, &*view.caller, view.opener.map(|p| &*p)) };
    Some(f(scheduler, caller, opener))
}

fn map_ptrace_err(errno: isize) -> FsError {
    match errno {
        super::error::EACCES | super::error::EPERM => FsError::PermissionDenied,
        _ => FsError::NotFound,
    }
}

fn zombie_ptrace_check(
    scheduler: &Scheduler,
    caller: &Task,
    target_tgid: usize,
) -> Option<Result<(), FsError>> {
    let tasks = PROC_TASKS.lock();
    let snap = tasks.get(&(target_tgid as u64))?;
    let st = &snap.status;
    let zombie_ns = scheduler
        .zombies
        .iter()
        .find(|z| z.pid == target_tgid)
        .map(|z| z.user_ns.clone())?;
    let allowed = caller.ptrace_may_access(
        target_tgid,
        [st.uid[0], st.uid[1], st.uid[2]],
        [st.gid[0], st.gid[1], st.gid[2]],
        snap.dumpable,
        &zombie_ns,
        true,
    );
    Some(if allowed {
        Ok(())
    } else {
        Err(FsError::PermissionDenied)
    })
}

fn find_live_target<'a>(
    scheduler: &'a Scheduler,
    caller: &'a Task,
    target_tgid: usize,
) -> Option<&'a Task> {
    if target_tgid == caller.tgid {
        if caller.pid == target_tgid {
            return Some(caller);
        }
        return Some(scheduler.live_task_by_tgid(target_tgid).unwrap_or(caller));
    }
    scheduler.live_task_by_tgid(target_tgid)
}

pub fn pid_maps(pid: Option<u64>) -> Result<String, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            let target = scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map_err(map_ptrace_err)?;
            return Ok(target.memory.borrow().format_maps());
        }
        if let Some(res) = zombie_ptrace_check(scheduler, caller, target_tgid) {
            res?;
            return Ok(String::new());
        }
        Err(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_pagemap_read(pid: Option<u64>, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
    if buf.is_empty() {
        return Ok(0);
    }
    if !offset.is_multiple_of(8) || !buf.len().is_multiple_of(8) {
        return Err(FsError::InvalidInput);
    }
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            let target = scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map_err(map_ptrace_err)?;
            let show_pfn = caller.has_init_cap(super::abi::CAP_SYS_ADMIN);
            return Ok(target.memory.borrow().read_pagemap(offset, buf, show_pfn));
        }
        if let Some(res) = zombie_ptrace_check(scheduler, caller, target_tgid) {
            res?;
            return Ok(0);
        }
        Err(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_fds(pid: Option<u64>) -> Result<Vec<usize>, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            let target = scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map_err(map_ptrace_err)?;
            return Ok(target.fds.open_fd_numbers());
        }
        if let Some(res) = zombie_ptrace_check(scheduler, caller, target_tgid) {
            res?;
            return Ok(Vec::new());
        }
        Err(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_fd_mode(pid: Option<u64>, fd: usize) -> Option<u16> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).ok()?,
        };
        let target = find_live_target(scheduler, caller, target_tgid)?;
        let file = target.fds.get(fd).ok()?;
        let (r, w) = file.proc_access_caps();
        Some(0o120100 | if r { 0o400 } else { 0 } | if w { 0o200 } else { 0 })
    })
    .flatten()
}

pub fn pid_fd_target(pid: Option<u64>, fd: usize) -> Result<String, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = scheduler
            .check_proc_ptrace_read(caller, target_tgid)
            .map_err(map_ptrace_err)?;
        let root = caller.fs_context.borrow().root.clone();
        target
            .fds
            .proc_fd_target(fd, &caller.mount_ns, root.as_deref())
            .ok_or(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_exe_target(pid: Option<u64>) -> Result<String, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            let target = scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map_err(map_ptrace_err)?;
            let root = caller.fs_context.borrow().root.clone();
            return Ok(target
                .exe_file
                .path_relative_to(&caller.mount_ns, root.as_deref()));
        }
        zombie_ptrace_check(scheduler, caller, target_tgid)
            .transpose()?
            .ok_or(FsError::NotFound)?;
        Err(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_exe_magic_target(
    pid: Option<u64>,
) -> Result<Option<crate::fs::MagicLinkTarget>, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            let target = scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map_err(map_ptrace_err)?;
            return Ok(Some(crate::fs::MagicLinkTarget::VfsNode(
                target.exe_file.clone(),
            )));
        }
        zombie_ptrace_check(scheduler, caller, target_tgid)
            .transpose()?
            .ok_or(FsError::NotFound)?;
        Err(FsError::NotFound)
    })
    .unwrap_or(Ok(None))
}

pub fn pid_fdinfo(pid: Option<u64>, fd: usize) -> Result<String, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = scheduler
            .check_proc_ptrace_read(caller, target_tgid)
            .map_err(map_ptrace_err)?;
        target.fds.proc_fdinfo(fd).ok_or(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}
pub fn pid_fd_magic_target(
    pid: Option<u64>,
    fd: usize,
) -> Result<Option<crate::fs::MagicLinkTarget>, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = scheduler
            .check_proc_ptrace_read(caller, target_tgid)
            .map_err(map_ptrace_err)?;
        match target.fds.proc_fd_vfs_node(fd) {
            Some(Ok(desc)) => Ok(Some(crate::fs::MagicLinkTarget::VfsNode(desc))),
            Some(Err(())) => Ok(Some(crate::fs::MagicLinkTarget::NonVfsFd(pid, fd))),
            None => Err(FsError::NotFound),
        }
    })
    .unwrap_or(Ok(None))
}

pub fn current_tgid() -> Option<u64> {
    with_active_proc_view(|_, caller| caller.tgid as u64)
        .or_else(|| task_status(None).map(|st| st.tgid))
}

pub fn check_pid_ptrace_read(pid: Option<u64>) -> Result<(), FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            return scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map(|_| ())
                .map_err(map_ptrace_err);
        }
        zombie_ptrace_check(scheduler, caller, target_tgid).unwrap_or(Err(FsError::NotFound))
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_id_map_read(pid: Option<u64>, is_gid: bool) -> Result<String, FsError> {
    with_active_proc_view_opener(|scheduler, caller, opener| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let reader_ns = opener.map_or(&caller.user_ns, |o| &o.user_ns);
        if let Some(target) = find_live_target(scheduler, caller, target_tgid) {
            return Ok(target.user_ns.format_map(reader_ns, is_gid));
        }
        let z = scheduler
            .zombies
            .iter()
            .find(|z| z.pid == target_tgid)
            .ok_or(FsError::NotFound)?;
        Ok(z.user_ns.format_map(reader_ns, is_gid))
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_ns_id(pid: Option<u64>, name: &str) -> Result<u64, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = find_live_target(scheduler, caller, target_tgid).ok_or(FsError::NotFound)?;
        match name {
            "uts" => Ok(target.uts_ns.borrow().ns_id()),
            "ipc" => Ok(target.ipc_ns.borrow().ns_id()),
            "net" => Ok(target.net_ns.ns_id()),
            "pid" => Ok(target.pid_ns.ns_id()),
            "mnt" => Ok(0xE000_0000u64.wrapping_add(target.mount_ns.id())),
            _ => Err(FsError::NotFound),
        }
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_user_ns_id(pid: Option<u64>) -> Result<u64, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            let target = scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map_err(map_ptrace_err)?;
            return Ok(target.user_ns.ns_id());
        }
        zombie_ptrace_check(scheduler, caller, target_tgid).unwrap_or(Err(FsError::NotFound))?;
        let z = scheduler
            .zombies
            .iter()
            .find(|z| z.pid == target_tgid)
            .ok_or(FsError::NotFound)?;
        Ok(z.user_ns.ns_id())
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_id_map_write(pid: Option<u64>, is_gid: bool, data: &[u8]) -> Result<(), FsError> {
    with_active_proc_view_opener(|scheduler, caller, opener| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = find_live_target(scheduler, caller, target_tgid).ok_or(FsError::NotFound)?;
        target.user_ns.write_map(caller, opener, is_gid, data)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_setgroups_read(pid: Option<u64>) -> Result<String, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = find_live_target(scheduler, caller, target_tgid).ok_or(FsError::NotFound)?;
        Ok(target.user_ns.format_setgroups())
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_setgroups_write(pid: Option<u64>, data: &[u8]) -> Result<(), FsError> {
    with_active_proc_view_opener(|scheduler, caller, opener| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = find_live_target(scheduler, caller, target_tgid).ok_or(FsError::NotFound)?;
        target.user_ns.write_setgroups(caller, opener, data)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_fd_owner(pid: Option<u64>) -> Option<(u32, u32)> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).ok()?,
        };
        if target_tgid == caller.tgid {
            return Some((caller.creds.euid, caller.creds.egid));
        }
        if let Some(target) = scheduler.live_task_by_tgid(target_tgid) {
            return if target.dumpable == 1 {
                Some((target.creds.euid, target.creds.egid))
            } else {
                Some((0, 0))
            };
        }
        let tasks = PROC_TASKS.lock();
        let snap = tasks.get(&(target_tgid as u64))?;
        if snap.dumpable == 1 {
            Some((snap.status.uid[1], snap.status.gid[1]))
        } else {
            Some((0, 0))
        }
    })
    .flatten()
}

pub fn shm_limits() -> (usize, usize, u64) {
    (
        super::shm::MAX_SHM_BYTES,
        super::shm::SHMALL,
        super::shm::SHMMNI,
    )
}

pub fn pipe_max_size() -> usize {
    super::fd::PIPE_MAX_SZ
}

/// 调度器在系统调用期间提供当前线程的视图。进程表平时保留组长（或仍存活的组员）。
pub(super) fn with_current_task<T>(task: &mut Task, run: impl FnOnce(&mut Task) -> T) -> T {
    struct Scope;
    impl Drop for Scope {
        fn drop(&mut self) {
            let current = CURRENT_PROC.lock().take();
            drop(current);
        }
    }

    let tgid = task.tgid as u64;
    let snapshot = PROC_TASKS.lock().get(&tgid).and_then(|entry| {
        (entry.status.pid != task.pid as u64)
            .then(|| ProcSnapshot::new(task, RUNNING, entry.status.threads))
    });
    *CURRENT_PROC.lock() = Some((tgid, snapshot));
    let _scope = Scope;
    run(task)
}

fn query<T>(pid: Option<u64>, read: impl FnOnce(&ProcSnapshot) -> T) -> Option<T> {
    let current = CURRENT_PROC.lock();
    let pid = pid.or_else(|| current.as_ref().map(|(tgid, _)| *tgid))?;
    if let Some((tgid, Some(snapshot))) = current.as_ref()
        && *tgid == pid
    {
        return Some(read(snapshot));
    }
    PROC_TASKS.lock().get(&pid).map(read)
}

pub fn current_mount_namespace(pid: Option<u64>) -> Option<Arc<MountNamespace>> {
    query(pid, |entry| entry.mount_ns.clone()).flatten()
}

pub fn task_status(pid: Option<u64>) -> Option<ProcTaskStatus> {
    query(pid, |entry| {
        let mut status = entry.status.clone();
        status.vm_lck_kib = entry
            .locked_bytes
            .as_ref()
            .map_or(0, |c| c.load(Ordering::Relaxed) / 1024);
        status
    })
}

pub(super) fn register_task(task: &Task) {
    let old = PROC_TASKS
        .lock()
        .insert(task.tgid as u64, ProcSnapshot::new(task, RUNNING, 1));
    drop(old);
}

pub(super) fn refresh_task(task: &Task) {
    let old = {
        let mut tasks = PROC_TASKS.lock();
        let Some(entry) = tasks.get_mut(&(task.tgid as u64)) else {
            return;
        };
        if entry.status.pid != task.pid as u64 {
            return;
        }
        let snapshot = ProcSnapshot::new(task, entry.status.state, entry.status.threads);
        core::mem::replace(entry, snapshot)
    };
    drop(old);
}

pub(super) fn set_task_state(task: &Task, state: &'static str) {
    if let Some(entry) = PROC_TASKS.lock().get_mut(&(task.tgid as u64))
        && entry.status.pid == task.pid as u64
    {
        entry.status.state = state;
    }
}

pub(super) fn add_thread(tgid: usize) {
    if let Some(entry) = PROC_TASKS.lock().get_mut(&(tgid as u64)) {
        entry.status.threads += 1;
    }
}

pub(super) fn remove_thread(exiting: &Task, survivor: &Task, state: &'static str) {
    let old = {
        let mut tasks = PROC_TASKS.lock();
        let Some(entry) = tasks.get_mut(&(exiting.tgid as u64)) else {
            return;
        };
        entry.status.threads -= 1;
        if entry.status.pid != exiting.pid as u64 {
            return;
        }
        let snapshot = ProcSnapshot::new(survivor, state, entry.status.threads);
        core::mem::replace(entry, snapshot)
    };
    drop(old);
}

pub(super) fn reparent(tgid: usize, ppid: usize) {
    if let Some(entry) = PROC_TASKS.lock().get_mut(&(tgid as u64)) {
        entry.status.ppid = ppid as u64;
    }
}

pub(super) fn mark_zombie(tgid: usize) {
    let ns = {
        let mut tasks = PROC_TASKS.lock();
        let Some(entry) = tasks.get_mut(&(tgid as u64)) else {
            return;
        };
        entry.status.pid = tgid as u64;
        entry.status.state = "Z (zombie)";
        entry.status.threads = 1;
        entry.locked_bytes.take();
        entry.mount_ns.take()
    };
    drop(ns);
}

pub(super) fn unregister_tgid(tgid: usize) {
    let old = PROC_TASKS.lock().remove(&(tgid as u64));
    drop(old);
}

pub(super) fn clear_tgids() {
    let map = core::mem::take(&mut *PROC_TASKS.lock());
    drop(map);
}

pub fn tgid_exists(tgid: usize) -> bool {
    PROC_TASKS.lock().contains_key(&(tgid as u64))
}

pub fn init(seed: Option<[u8; 32]>, realtime: Option<(u64, u64)>, frequency: u64) {
    CLOCK_FREQ.store(frequency.max(1), Ordering::Relaxed);
    *ENTROPY.lock() = seed.map(ChaCha20Rng::from_seed);
    if let Some((epoch, ticks)) = realtime {
        let mut guard = WALL_CLOCK.lock();
        if guard.is_none() {
            *guard = Some((epoch, ticks, frequency));
        }
    }
}

pub fn timer_freq() -> u64 {
    CLOCK_FREQ.load(Ordering::Relaxed).max(1)
}

pub fn monotonic_ns() -> u64 {
    let freq = timer_freq();
    let ns = u128::from(crate::hal::read_time()) * 1_000_000_000 / u128::from(freq);
    u64::try_from(ns).unwrap_or(u64::MAX)
}

pub fn random(dst: &mut [u8]) -> bool {
    if let Some(rng) = ENTROPY.lock().as_mut() {
        rng.fill_bytes(dst);
        true
    } else {
        false
    }
}

/// 供 `/dev/urandom` 与 `/dev/random` 使用：只转发 DTB 熵池。
/// 没有种子时返回 `false`，由调用方把失败报给用户态，不用时钟凑数。
pub fn fill_urandom(dst: &mut [u8]) -> bool {
    random(dst)
}

/// 平台是否提供了可信随机种子。没有种子时不注册 `/dev/urandom`。
pub fn seeded() -> bool {
    ENTROPY.lock().is_some()
}

/// 无 DTB 种子时仍提供 libc 要求的 16 字节 AT_RANDOM。时钟只作启动兜底，
/// 不初始化熵池，应用请求 getrandom 时仍会收到永久不可用的错误。
pub fn startup_bytes() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    if !random(&mut bytes) {
        let mut rng = ChaCha20Rng::seed_from_u64(crate::hal::read_time());
        rng.fill_bytes(&mut bytes);
    }
    bytes
}

pub fn realtime_ns() -> Option<u64> {
    let (epoch, start, freq) = (*WALL_CLOCK.lock())?;
    let elapsed = u128::from(crate::hal::read_time().saturating_sub(start)) * 1_000_000_000
        / u128::from(freq);
    epoch.checked_add(u64::try_from(elapsed).ok()?)
}

pub fn wall_clock_gen() -> u64 {
    WALL_CLOCK_GEN.load(Ordering::Relaxed)
}

pub fn set_realtime_ns(ns: u64) {
    let ticks = crate::hal::read_time();
    let freq = timer_freq();
    *WALL_CLOCK.lock() = Some((ns, ticks, freq));
    WALL_CLOCK_GEN.fetch_add(1, Ordering::Relaxed);
}

/// 登记当前启动卷使用的串口终端，供调度器主动排空硬件 FIFO 并派发 `ISIG` 信号。
pub fn register_tty(tty: Arc<TtyConsole>) {
    *ACTIVE_TTY.lock() = Some(tty);
}

/// 组间清理或新会话开始时复位串口终端状态。
pub fn reset_tty() {
    if let Some(tty) = ACTIVE_TTY.lock().as_ref() {
        tty.reset();
    }
}

/// 从串口后端排空所有待读字节，返回需向前台进程组投递的 `(fg_pgrp, signals)`。
pub(super) fn poll_tty() -> (usize, Vec<usize>) {
    if let Some(tty) = ACTIVE_TTY.lock().as_ref().cloned() {
        tty.poll_input()
    } else {
        (0, Vec::new())
    }
}

struct RuntimeCgroupBridge;

impl CgroupTaskBridge for RuntimeCgroupBridge {
    fn current_tgid(&self) -> Option<usize> {
        current_tgid().and_then(|p| usize::try_from(p).ok())
    }

    fn tgid_exists(&self, tgid: usize) -> bool {
        tgid_exists(tgid)
    }

    fn resolve_pid(&self, pid: usize) -> Option<usize> {
        with_active_proc_view(|_, caller| caller.pid_ns.global_of(pid)).flatten()
    }

    fn format_pid(&self, global_tgid: usize) -> Option<usize> {
        with_active_proc_view(|_, caller| {
            let vpid = caller.pid_ns.vpid_of(global_tgid);
            (vpid != 0).then_some(vpid)
        })
        .flatten()
    }

    fn kill_processes(&self, targets: &[usize]) -> Result<(), FsError> {
        with_active_proc_view(|scheduler, caller| {
            for &id in targets {
                if id != 1
                    && let Some(target) = find_live_target(scheduler, caller, id)
                {
                    let _ = target.queue_group_signal(
                        super::signal::Info::kernel(super::abi::SIGKILL).with_force_init(),
                    );
                }
            }
        })
        .ok_or(FsError::PermissionDenied)
    }

    fn opener_root(&self) -> Option<u64> {
        with_active_proc_view_opener(|_, caller, o| {
            o.map_or_else(|| caller.cgroup_root_id(), |c| c.cgroup_root)
        })
        .flatten()
    }
    fn current_fs_creds(&self) -> Option<(crate::fs::FsCreds, bool)> {
        with_active_proc_view_opener(|_, caller, opener| match opener {
            Some(o) => (
                o.fs.clone(),
                o.user_ns.is_root() && o.cap_effective & super::abi::CAP_SYS_ADMIN != 0,
            ),
            None => (
                caller.fs_creds(),
                caller.has_init_cap(super::abi::CAP_SYS_ADMIN),
            ),
        })
    }

    fn can_move_target(&self, tgid: usize) -> Result<(), FsError> {
        with_active_proc_view_opener(|scheduler, caller, opener| {
            let o = opener.cloned().unwrap_or_else(|| caller.opener_creds());
            if o.user_ns.is_root() && o.cap_effective & super::abi::CAP_SYS_ADMIN != 0 {
                return Ok(());
            }
            let target = find_live_target(scheduler, caller, tgid).ok_or(FsError::NoSuchProcess)?;
            if o.euid == target.creds.uid || o.euid == target.creds.suid {
                Ok(())
            } else {
                Err(FsError::PermissionDenied)
            }
        })
        .unwrap_or(Err(FsError::PermissionDenied))
    }
}

static CGROUP_HIERARCHY: spin::Once<Arc<CgroupHierarchy>> = spin::Once::new();

pub fn cgroup_hierarchy() -> Arc<CgroupHierarchy> {
    CGROUP_HIERARCHY
        .call_once(|| Arc::new(CgroupHierarchy::new(Arc::new(RuntimeCgroupBridge))))
        .clone()
}

pub fn cgroups_text() -> String {
    let count = cgroup_hierarchy().cgroup_count();
    format!(
        "#subsys_name\thierarchy\tnum_cgroups\tenabled\npids\t0\t{count}\t1\nmemory\t0\t{count}\t1\ncpu\t0\t{count}\t1\ncpuset\t0\t{count}\t1\n"
    )
}

pub fn pid_cgroup_path(pid: Option<u64>) -> Result<String, FsError> {
    let tgid = match pid {
        None => match current_tgid() {
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
            None => return Ok(String::from("/")),
        },
        Some(p) => {
            let tgid = usize::try_from(p).map_err(|_| FsError::NotFound)?;
            if !tgid_exists(tgid) {
                return Err(FsError::NotFound);
            }
            tgid
        }
    };
    let h = cgroup_hierarchy();
    Ok(
        match with_active_proc_view(|_, caller| caller.cgroup_root.clone()).flatten() {
            Some(root) => h.relative_path(tgid, &root),
            None => h.path_of_process(tgid),
        },
    )
}

pub fn queues_max(new: Option<usize>) -> Result<usize, FsError> {
    with_active_proc_view(|_, caller| {
        let mut ipc = caller.ipc_ns.borrow_mut();
        if let Some(n) = new {
            if !caller.has_init_cap(super::abi::CAP_SYS_ADMIN) {
                return Err(FsError::PermissionDenied);
            }
            ipc.queues_max = Some(n);
        }
        Ok(ipc.queues_max.unwrap_or(256))
    })
    .unwrap_or(Err(FsError::PermissionDenied))
}
