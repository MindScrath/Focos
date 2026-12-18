//! 单 hart 用户进程：就绪队列、阻塞唤醒、退出回收及 Linux 系统调用。
mod abi;
mod elf;
mod error;
mod fd;
mod filemap;
mod files;
mod futex;
mod memory;
mod mqueue;
mod poll;
mod rt_prio;
pub mod runtime;
mod shm;
mod signal;
mod syscall;
mod sysv_ipc;
mod xattr;

use crate::{
    fs::{
        FsCreds, FsError, MAY_READ, Metadata, MountNamespace, NodeKind, OpenFileDescription,
        OpenFlags, PathBase, Vfs,
    },
    hal::{self, Timer, UserContext, UserEvent, UserSignalAction},
    mm,
    sched::{
        RunQueue, SCHED_BATCH, SCHED_DEADLINE, SCHED_FIFO, SCHED_NORMAL, SchedEntity, SchedRank,
    },
};
use alloc::{
    collections::BTreeMap,
    format,
    rc::Rc,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use error::*;
use fd::Fds;
use files::BootVolume;
use files::ProcessFiles;
use memory::Memory;

pub fn check_user_memory() {
    memory::check_user_memory().expect("user memory self-check");
}

#[derive(Clone, Copy, Default)]
struct Usage {
    user: u64,
    system: u64,
    peak_kib: u64,
    minor_faults: u64,
    input_blocks: u64,
    output_blocks: u64,
    voluntary: u64,
    involuntary: u64,
}

impl Usage {
    fn accumulate(&mut self, other: Self) {
        self.user = self.user.saturating_add(other.user);
        self.system = self.system.saturating_add(other.system);
        self.peak_kib = self.peak_kib.max(other.peak_kib);
        self.minor_faults = self.minor_faults.saturating_add(other.minor_faults);
        self.input_blocks = self.input_blocks.saturating_add(other.input_blocks);
        self.output_blocks = self.output_blocks.saturating_add(other.output_blocks);
        self.voluntary = self.voluntary.saturating_add(other.voluntary);
        self.involuntary = self.involuntary.saturating_add(other.involuntary);
    }

    /// Linux RV64 struct rusage。单 hart 按实际调度与后端块读写记账。
    fn write(&self, memory: &Memory, address: usize, frequency: u64) -> Result<()> {
        let mut words = [0u64; 18];
        for (i, ticks) in [(0, self.user), (2, self.system)] {
            words[i] = ticks / frequency;
            words[i + 1] =
                (u128::from(ticks % frequency) * 1_000_000 / u128::from(frequency)) as u64;
        }
        words[4] = self.peak_kib;
        words[8] = self.minor_faults;
        words[11] = self.input_blocks;
        words[12] = self.output_blocks;
        words[16] = self.voluntary;
        words[17] = self.involuntary;
        let encoded = words.map(u64::to_le_bytes);
        memory.check(address, encoded.as_flattened().len(), true)?;
        memory.write(address, encoded.as_flattened())
    }
}

const SIGPIPE: i32 = 13;
const SIGCHLD: usize = 17;

#[derive(Clone)]
struct FsContext {
    root: Option<Arc<OpenFileDescription>>,
    cwd: Arc<OpenFileDescription>,
    umask: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Creds {
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub fsuid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub fsgid: u32,
    pub groups: Arc<[u32]>,
    pub cap_effective: u64,
    pub cap_permitted: u64,
    pub cap_inheritable: u64,
    pub cap_bset: u64,
    pub securebits: u32,
}

impl Default for Creds {
    fn default() -> Self {
        Self {
            uid: 0,
            euid: 0,
            suid: 0,
            fsuid: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            fsgid: 0,
            groups: Arc::default(),
            cap_effective: abi::CAP_FULL_SET,
            cap_permitted: abi::CAP_FULL_SET,
            cap_inheritable: 0,
            cap_bset: abi::CAP_FULL_SET,
            securebits: 0,
        }
    }
}

/// 以 `cur_ns` 中、有效 UID 为 `euid`、有效能力为 `cap_eff` 的主体，判断其在 `target_ns` 内是否具备 `cap`。
fn creds_capable(
    cur_ns: &Rc<UserNamespace>,
    euid: u32,
    cap_eff: u64,
    target_ns: &Rc<UserNamespace>,
    cap: u64,
) -> bool {
    if Rc::ptr_eq(cur_ns, target_ns) {
        return cap_eff & cap != 0;
    }
    let mut cur = target_ns;
    while let Some(parent) = cur.parent.as_ref() {
        if Rc::ptr_eq(cur_ns, parent) {
            return cur.owner_uid == euid || (cap_eff & cap != 0);
        }
        cur = parent;
    }
    false
}

impl Creds {
    pub(super) fn on_uid_change(
        &mut self,
        user_ns: &UserNamespace,
        old_uid: u32,
        old_euid: u32,
        old_suid: u32,
    ) {
        if self.securebits & abi::SECBIT_NO_SETUID_FIXUP != 0 {
            return;
        }
        // 按任务所在 user_ns 的映射判断“命名空间 root”，而非宿主 kuid == 0。
        let is_root = |k: u32| user_ns.kuid_to_ns(k) == 0;
        if (is_root(old_uid) || is_root(old_euid) || is_root(old_suid))
            && !is_root(self.uid)
            && !is_root(self.euid)
            && !is_root(self.suid)
        {
            if self.securebits & abi::SECBIT_KEEP_CAPS == 0 {
                self.cap_permitted = 0;
            }
            self.cap_effective = 0;
        } else if is_root(old_euid) && !is_root(self.euid) {
            self.cap_effective = 0;
        } else if !is_root(old_euid) && is_root(self.euid) {
            self.cap_effective = self.cap_permitted;
        }
    }
    fn fs_creds(&self) -> FsCreds {
        FsCreds {
            uid: self.fsuid,
            gid: self.fsgid,
            groups: self.groups.clone(),
        }
    }

    fn in_group(&self, gid: u32) -> bool {
        self.egid == gid || self.groups.contains(&gid)
    }

    fn in_fs_group(&self, gid: u32) -> bool {
        self.fsgid == gid || self.groups.contains(&gid)
    }

    fn exec_transition(
        &self,
        meta: &Metadata,
        no_new_privs: bool,
        nosuid: bool,
        user_ns: &UserNamespace,
    ) -> (Self, u8) {
        let mut creds = self.clone();
        if !no_new_privs
            && !nosuid
            && user_ns.kuid_to_ns_opt(meta.uid).is_some()
            && user_ns.kgid_to_ns_opt(meta.gid).is_some()
        {
            if meta.mode & 0o4000 != 0 {
                creds.euid = meta.uid;
            }
            if meta.mode & 0o2010 == 0o2010 {
                creds.egid = meta.gid;
            }
        }
        creds.suid = creds.euid;
        creds.sgid = creds.egid;
        creds.fsuid = creds.euid;
        creds.fsgid = creds.egid;
        if creds.securebits & abi::SECBIT_KEEP_CAPS_LOCKED == 0 {
            creds.securebits &= !abi::SECBIT_KEEP_CAPS;
        }
        let ns_euid = user_ns.kuid_to_ns(creds.euid);
        let ns_uid = user_ns.kuid_to_ns(creds.uid);
        if creds.securebits & abi::SECBIT_NOROOT == 0 && (ns_euid == 0 || ns_uid == 0) {
            creds.cap_permitted = (creds.cap_inheritable | creds.cap_bset) & abi::CAP_FULL_SET;
            if no_new_privs {
                creds.cap_permitted &= self.cap_permitted;
            }
            creds.cap_effective = if ns_euid == 0 { creds.cap_permitted } else { 0 };
        } else {
            creds.cap_permitted = 0;
            creds.cap_effective = 0;
        }
        let readable = creds.fs_creds().check_access(meta, MAY_READ).is_ok();
        let dumpable = u8::from(creds.euid == creds.uid && creds.egid == creds.gid && readable);
        (creds, dumpable)
    }
}

const MAX_USER_NS_LEVEL: usize = 32;
const UID_GID_MAP_MAX_EXTENTS: usize = 340;
pub(super) const OVERFLOW_UID: u32 = 65534;
pub(super) const OVERFLOW_GID: u32 = 65534;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IdMapExtent {
    pub first: u32,
    pub lower_first: u32,
    pub count: u32,
}

static NEXT_NS_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0xF000_0001);

pub(super) fn alloc_ns_id() -> u64 {
    NEXT_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone)]
pub(super) struct OpenerCreds {
    pub cgroup_root: Option<u64>,
    pub fs: FsCreds,
    pub euid: u32,
    pub egid: u32,
    pub cap_effective: u64,
    pub user_ns: Rc<UserNamespace>,
}

pub(super) struct UserNamespace {
    id: u64,
    level: usize,
    parent: Option<Rc<UserNamespace>>,
    owner_uid: u32,
    uid_map: RefCell<Option<Vec<IdMapExtent>>>,
    gid_map: RefCell<Option<Vec<IdMapExtent>>>,
    setgroups_denied: Cell<bool>,
    setgroups_locked: Cell<bool>,
}

impl UserNamespace {
    fn root() -> Rc<Self> {
        let full = vec![IdMapExtent {
            first: 0,
            lower_first: 0,
            count: u32::MAX,
        }];
        Rc::new(Self {
            id: alloc_ns_id(),
            level: 0,
            parent: None,
            owner_uid: 0,
            uid_map: RefCell::new(Some(full.clone())),
            gid_map: RefCell::new(Some(full)),
            setgroups_denied: Cell::new(false),
            setgroups_locked: Cell::new(false),
        })
    }

    pub(super) fn new_child(parent: &Rc<Self>, owner_uid: u32, owner_gid: u32) -> Result<Rc<Self>> {
        // 对齐 Linux 4.9+ create_user_ns: parent_ns->level > 32 时返 -ENOSPC。
        if parent.level > MAX_USER_NS_LEVEL {
            return Err(ENOSPC);
        }
        // Linux create_user_ns: 创建者的 euid/egid 必须在父命名空间中已映射，否则返 -EPERM。
        if parent.kuid_to_ns_opt(owner_uid).is_none() || parent.kgid_to_ns_opt(owner_gid).is_none()
        {
            return Err(EPERM);
        }
        Ok(Rc::new(Self {
            id: alloc_ns_id(),
            level: parent.level + 1,
            parent: Some(parent.clone()),
            owner_uid,
            uid_map: RefCell::new(None),
            gid_map: RefCell::new(None),
            setgroups_denied: Cell::new(parent.setgroups_denied.get()),
            setgroups_locked: Cell::new(false),
        }))
    }

    pub(super) fn ns_id(&self) -> u64 {
        self.id
    }

    pub(super) fn is_root(&self) -> bool {
        self.level == 0
    }

    pub(super) fn gid_map_written(&self) -> bool {
        self.gid_map.borrow().is_some()
    }

    fn range_mapped_in_single_extent(&self, lower_first: u32, count: u32, is_gid: bool) -> bool {
        if count == 0 || lower_first == u32::MAX || lower_first.checked_add(count).is_none() {
            return false;
        }
        if self.level == 0 {
            return true;
        }
        let map = if is_gid {
            self.gid_map.borrow()
        } else {
            self.uid_map.borrow()
        };
        let Some(extents) = map.as_deref() else {
            return false;
        };
        for ext in extents {
            if lower_first >= ext.first {
                let offset = lower_first - ext.first;
                if offset < ext.count && count <= ext.count - offset {
                    let parent_lower = ext.lower_first + offset;
                    return self.parent.as_deref().is_some_and(|p| {
                        p.range_mapped_in_single_extent(parent_lower, count, is_gid)
                    });
                }
            }
        }
        false
    }

    fn map_to_lower(extents: &[IdMapExtent], id: u32) -> Option<u32> {
        for ext in extents {
            if id >= ext.first && id - ext.first < ext.count {
                return Some(ext.lower_first + (id - ext.first));
            }
        }
        None
    }

    fn map_from_lower(extents: &[IdMapExtent], lower: u32) -> Option<u32> {
        for ext in extents {
            if lower >= ext.lower_first && lower - ext.lower_first < ext.count {
                return Some(ext.first + (lower - ext.lower_first));
            }
        }
        None
    }

    pub(super) fn map_to_kuid(&self, ns_id: u32) -> Option<u32> {
        if self.level == 0 {
            return (ns_id != u32::MAX).then_some(ns_id);
        }
        let map = self.uid_map.borrow();
        let lower = Self::map_to_lower(map.as_deref()?, ns_id)?;
        self.parent.as_deref()?.map_to_kuid(lower)
    }

    pub(super) fn map_to_kgid(&self, ns_id: u32) -> Option<u32> {
        if self.level == 0 {
            return (ns_id != u32::MAX).then_some(ns_id);
        }
        let map = self.gid_map.borrow();
        let lower = Self::map_to_lower(map.as_deref()?, ns_id)?;
        self.parent.as_deref()?.map_to_kgid(lower)
    }

    pub(super) fn kuid_to_ns_opt(&self, kuid: u32) -> Option<u32> {
        if self.level == 0 {
            return Some(kuid);
        }
        let lower = self.parent.as_deref()?.kuid_to_ns_opt(kuid)?;
        let map = self.uid_map.borrow();
        Self::map_from_lower(map.as_deref()?, lower)
    }

    pub(super) fn kgid_to_ns_opt(&self, kgid: u32) -> Option<u32> {
        if self.level == 0 {
            return Some(kgid);
        }
        let lower = self.parent.as_deref()?.kgid_to_ns_opt(kgid)?;
        let map = self.gid_map.borrow();
        Self::map_from_lower(map.as_deref()?, lower)
    }

    pub(super) fn kuid_to_ns(&self, kuid: u32) -> u32 {
        self.kuid_to_ns_opt(kuid).unwrap_or(OVERFLOW_UID)
    }

    pub(super) fn kgid_to_ns(&self, kgid: u32) -> u32 {
        self.kgid_to_ns_opt(kgid).unwrap_or(OVERFLOW_GID)
    }

    pub(super) fn setgroups_denied(&self) -> bool {
        self.setgroups_denied.get()
    }

    pub(super) fn format_map(self: &Rc<Self>, reader_ns: &Rc<Self>, is_gid: bool) -> String {
        use core::fmt::Write;
        let map = if is_gid {
            self.gid_map.borrow()
        } else {
            self.uid_map.borrow()
        };
        let mut out = String::new();
        if let Some(extents) = map.as_deref() {
            for ext in extents {
                // 对齐 Linux uid_m_show / gid_m_show：同命名空间直接显示父空间 lower_first，
                // 跨命名空间则翻译到读者所在的 user_ns（不可见时为 u32::MAX）。
                let lower_in_reader = if Rc::ptr_eq(self, reader_ns) {
                    Some(ext.lower_first)
                } else if self.level == 0 {
                    if is_gid {
                        reader_ns.kgid_to_ns_opt(ext.lower_first)
                    } else {
                        reader_ns.kuid_to_ns_opt(ext.lower_first)
                    }
                } else if let Some(parent) = self.parent.as_deref() {
                    if is_gid {
                        parent
                            .map_to_kgid(ext.lower_first)
                            .and_then(|k| reader_ns.kgid_to_ns_opt(k))
                    } else {
                        parent
                            .map_to_kuid(ext.lower_first)
                            .and_then(|k| reader_ns.kuid_to_ns_opt(k))
                    }
                } else {
                    None
                }
                .unwrap_or(u32::MAX);
                let _ = writeln!(
                    out,
                    "{:>10} {:>10} {:>10}",
                    ext.first, lower_in_reader, ext.count
                );
            }
        }
        out
    }

    pub(super) fn format_setgroups(&self) -> String {
        if self.setgroups_denied.get() {
            String::from("deny\n")
        } else {
            String::from("allow\n")
        }
    }

    fn write_setgroups(
        self: &Rc<Self>,
        writer: &Task,
        opener: Option<&OpenerCreds>,
        data: &[u8],
    ) -> core::result::Result<(), FsError> {
        // 对齐 Linux：打开者与写入者都必须在目标 user_ns 内具备 CAP_SETGID（含初始命名空间）。
        let Some(opener) = opener else {
            return Err(FsError::NotPermitted);
        };
        let writer_ok = creds_capable(
            &writer.user_ns,
            writer.creds.euid,
            writer.creds.cap_effective,
            self,
            abi::CAP_SETGID,
        );
        let opener_ok = creds_capable(
            &opener.user_ns,
            opener.euid,
            opener.cap_effective,
            self,
            abi::CAP_SETGID,
        );
        if !writer_ok || !opener_ok {
            return Err(FsError::NotPermitted);
        }
        let s = core::str::from_utf8(data).map_err(|_| FsError::InvalidInput)?;
        let token = s.trim_end_matches(|c: char| c.is_ascii_whitespace());
        let deny = match token {
            "deny" => true,
            "allow" => false,
            _ => return Err(FsError::InvalidInput),
        };
        // 初始命名空间或已写入 gid_map（setgroups_locked）后，任何写入一律返 EPERM。
        if self.level == 0 || self.setgroups_locked.get() {
            return Err(FsError::NotPermitted);
        }
        if deny {
            self.setgroups_denied.set(true);
            Ok(())
        } else {
            if self.setgroups_denied.get() {
                return Err(FsError::NotPermitted);
            }
            Ok(())
        }
    }

    fn write_map(
        self: &Rc<Self>,
        writer: &Task,
        opener: Option<&OpenerCreds>,
        is_gid: bool,
        data: &[u8],
    ) -> core::result::Result<(), FsError> {
        if self.level == 0 {
            return Err(FsError::NotPermitted);
        }
        let parent = self.parent.as_ref().ok_or(FsError::NotPermitted)?;
        let needed_cap = if is_gid {
            abi::CAP_SETGID
        } else {
            abi::CAP_SETUID
        };
        let Some(opener) = opener else {
            return Err(FsError::NotPermitted);
        };
        // Linux map_write: 打开者与写入者所在 user_ns 均须属于 {self, parent} 且在目标 ns 具备 CAP_SETUID/GID。
        let in_self_or_parent =
            |ns: &Rc<UserNamespace>| Rc::ptr_eq(ns, self) || Rc::ptr_eq(ns, parent);
        if !in_self_or_parent(&opener.user_ns)
            || !in_self_or_parent(&writer.user_ns)
            || !creds_capable(
                &opener.user_ns,
                opener.euid,
                opener.cap_effective,
                self,
                needed_cap,
            )
            || !creds_capable(
                &writer.user_ns,
                writer.creds.euid,
                writer.creds.cap_effective,
                self,
                needed_cap,
            )
        {
            return Err(FsError::NotPermitted);
        }
        {
            let cur = if is_gid {
                self.gid_map.borrow()
            } else {
                self.uid_map.borrow()
            };
            if cur.is_some() {
                return Err(FsError::NotPermitted);
            }
        }
        let text = core::str::from_utf8(data).map_err(|_| FsError::InvalidInput)?;
        let mut extents: Vec<IdMapExtent> = Vec::new();
        for raw_line in text.split('\n') {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if extents.len() >= UID_GID_MAP_MAX_EXTENTS {
                return Err(FsError::InvalidInput);
            }
            let mut parts = line.split_ascii_whitespace();
            let first: u32 = parts
                .next()
                .ok_or(FsError::InvalidInput)?
                .parse()
                .map_err(|_| FsError::InvalidInput)?;
            let lower_first: u32 = parts
                .next()
                .ok_or(FsError::InvalidInput)?
                .parse()
                .map_err(|_| FsError::InvalidInput)?;
            let count: u32 = parts
                .next()
                .ok_or(FsError::InvalidInput)?
                .parse()
                .map_err(|_| FsError::InvalidInput)?;
            if parts.next().is_some() || count == 0 {
                return Err(FsError::InvalidInput);
            }
            if first == u32::MAX
                || lower_first == u32::MAX
                || first.checked_add(count).is_none()
                || lower_first.checked_add(count).is_none()
            {
                return Err(FsError::InvalidInput);
            }
            let end = first + count;
            let lower_end = lower_first + count;
            for prev in &extents {
                let p_end = prev.first + prev.count;
                let pl_end = prev.lower_first + prev.count;
                if (first < p_end && prev.first < end)
                    || (lower_first < pl_end && prev.lower_first < lower_end)
                {
                    return Err(FsError::InvalidInput);
                }
            }
            if !parent.range_mapped_in_single_extent(lower_first, count, is_gid) {
                return Err(FsError::NotPermitted);
            }
            extents.push(IdMapExtent {
                first,
                lower_first,
                count,
            });
        }
        if extents.is_empty() {
            return Err(FsError::InvalidInput);
        }
        // 复用 ns_capable 语义：既看祖先命名空间的能力位，也看 parent 创建者（owner_uid）。
        let has_parent_cap = |ns: &Rc<UserNamespace>, euid: u32, cap_eff: u64| {
            creds_capable(ns, euid, cap_eff, parent, needed_cap)
        };
        let writer_priv = has_parent_cap(
            &writer.user_ns,
            writer.creds.euid,
            writer.creds.cap_effective,
        );
        let opener_priv = has_parent_cap(&opener.user_ns, opener.euid, opener.cap_effective);
        let parent_privileged = writer_priv && opener_priv;
        if !parent_privileged {
            if extents.len() != 1 || extents[0].count != 1 {
                return Err(FsError::NotPermitted);
            }
            if is_gid && !self.setgroups_denied.get() {
                return Err(FsError::NotPermitted);
            }
            let lower_k = if is_gid {
                parent.map_to_kgid(extents[0].lower_first)
            } else {
                parent.map_to_kuid(extents[0].lower_first)
            };
            let self_k = if is_gid {
                writer.creds.egid
            } else {
                writer.creds.euid
            };
            let opener_k = if is_gid { opener.egid } else { opener.euid };
            if writer.creds.euid != self.owner_uid
                || opener.euid != self.owner_uid
                || lower_k != Some(self_k)
                || lower_k != Some(opener_k)
            {
                return Err(FsError::NotPermitted);
            }
        }
        if is_gid {
            *self.gid_map.borrow_mut() = Some(extents);
            self.setgroups_locked.set(true);
        } else {
            *self.uid_map.borrow_mut() = Some(extents);
        }
        Ok(())
    }
}

#[derive(Default)]
struct DeadThreads {
    usage: Usage,
    children: Usage,
    leader_status: Option<i32>,
}

const MAX_PID_NS_LEVEL: usize = 32;

pub(super) struct PidNamespace {
    ns_id: u64,
    level: usize,
    parent: Option<Rc<PidNamespace>>,
    next_vpid: Cell<usize>,
    global_to_local: RefCell<BTreeMap<usize, usize>>,
    local_to_global: RefCell<BTreeMap<usize, usize>>,
    child_reaper_tgid: Cell<Option<usize>>,
    dead: Cell<bool>,
}

impl PidNamespace {
    fn root() -> Rc<Self> {
        Rc::new(Self {
            ns_id: alloc_ns_id(),
            level: 0,
            parent: None,
            next_vpid: Cell::new(2),
            global_to_local: RefCell::new(BTreeMap::new()),
            local_to_global: RefCell::new(BTreeMap::new()),
            child_reaper_tgid: Cell::new(Some(1)),
            dead: Cell::new(false),
        })
    }

    pub(super) fn new_child(parent: &Rc<Self>) -> Result<Rc<Self>> {
        if parent.level >= MAX_PID_NS_LEVEL {
            return Err(ENOSPC);
        }
        Ok(Rc::new(Self {
            ns_id: alloc_ns_id(),
            level: parent.level + 1,
            parent: Some(parent.clone()),
            next_vpid: Cell::new(1),
            global_to_local: RefCell::new(BTreeMap::new()),
            local_to_global: RefCell::new(BTreeMap::new()),
            child_reaper_tgid: Cell::new(None),
            dead: Cell::new(false),
        }))
    }

    pub(super) fn ns_id(&self) -> u64 {
        self.ns_id
    }

    pub(super) fn is_root(&self) -> bool {
        self.level == 0
    }

    pub(super) fn is_dead(&self) -> bool {
        let mut cur = Some(self);
        while let Some(ns) = cur {
            if ns.dead.get() {
                return true;
            }
            cur = ns.parent.as_deref();
        }
        false
    }

    pub(super) fn mark_dead(&self) {
        self.dead.set(true);
    }

    pub(super) fn child_reaper_tgid(&self) -> Option<usize> {
        self.child_reaper_tgid.get()
    }

    /// 在本命名空间及所有祖先命名空间登记新任务全局 ID。
    pub(super) fn register_global(&self, global_id: usize, is_group_leader: bool) {
        let mut cur = Some(self);
        while let Some(ns) = cur {
            if ns.level > 0 {
                let mut vpid = ns.next_vpid.get();
                let mut l2g = ns.local_to_global.borrow_mut();
                while vpid == 0 || l2g.contains_key(&vpid) {
                    vpid = vpid.wrapping_add(1).max(1);
                }
                ns.next_vpid.set(vpid.wrapping_add(1).max(1));
                l2g.insert(vpid, global_id);
                ns.global_to_local.borrow_mut().insert(global_id, vpid);
                if vpid == 1 && is_group_leader && ns.child_reaper_tgid.get().is_none() {
                    ns.child_reaper_tgid.set(Some(global_id));
                }
            }
            cur = ns.parent.as_deref();
        }
    }

    /// 从本命名空间及所有祖先命名空间注销已回收的全局 ID。
    pub(super) fn unregister_global(&self, global_id: usize) {
        let mut cur = Some(self);
        while let Some(ns) = cur {
            if ns.level > 0
                && let Some(vpid) = ns.global_to_local.borrow_mut().remove(&global_id)
            {
                ns.local_to_global.borrow_mut().remove(&vpid);
                if ns.child_reaper_tgid.get() == Some(global_id) {
                    ns.child_reaper_tgid.set(None);
                }
            }
            cur = ns.parent.as_deref();
        }
    }

    /// 仅在 fork 写入 CHILD_SETTID/PARENT_SETTID 失败时回滚未提交的登记。
    fn rollback_register(&self, global_id: usize) {
        let mut cur = Some(self);
        while let Some(ns) = cur {
            if ns.level > 0
                && let Some(vpid) = ns.global_to_local.borrow_mut().remove(&global_id)
            {
                ns.local_to_global.borrow_mut().remove(&vpid);
                if ns.child_reaper_tgid.get() == Some(global_id) {
                    ns.child_reaper_tgid.set(None);
                    if vpid == 1 && ns.local_to_global.borrow().is_empty() {
                        ns.next_vpid.set(1);
                    }
                }
            }
            cur = ns.parent.as_deref();
        }
    }

    /// 将全局 ID 翻译为本命名空间内的局部 PID（不可见返回 0）。
    pub(super) fn vpid_of(&self, global_id: usize) -> usize {
        if global_id == 0 {
            return 0;
        }
        if self.level == 0 {
            return global_id;
        }
        self.global_to_local
            .borrow()
            .get(&global_id)
            .copied()
            .unwrap_or(0)
    }

    /// 将本命名空间内的局部 PID 翻译为全局 ID（不存在返回 `None`）。
    pub(super) fn global_of(&self, vpid: usize) -> Option<usize> {
        if vpid == 0 {
            return None;
        }
        if self.level == 0 {
            return Some(vpid);
        }
        self.local_to_global.borrow().get(&vpid).copied()
    }

    pub(super) fn contains_global(&self, global_id: usize) -> bool {
        self.vpid_of(global_id) != 0
    }

    /// 判断 `self` 是否是 `other` 的严格祖先命名空间。
    pub(super) fn is_strict_ancestor_of(self: &Rc<Self>, other: &Rc<Self>) -> bool {
        let mut cur = other.parent.as_ref();
        while let Some(ns) = cur {
            if Rc::ptr_eq(self, ns) {
                return true;
            }
            cur = ns.parent.as_ref();
        }
        false
    }

    pub(super) fn is_same_or_ancestor_of(self: &Rc<Self>, other: &Rc<Self>) -> bool {
        Rc::ptr_eq(self, other) || self.is_strict_ancestor_of(other)
    }
}

#[derive(Clone)]
struct UtsNamespace {
    ns_id: u64,
    nodename: [u8; 65],
    domainname: [u8; 65],
    user_ns: Rc<UserNamespace>,
}

impl UtsNamespace {
    fn new_in(user_ns: Rc<UserNamespace>) -> Self {
        let mut nodename = [0u8; 65];
        nodename[..5].copy_from_slice(b"focos");
        Self {
            ns_id: alloc_ns_id(),
            nodename,
            domainname: [0u8; 65],
            user_ns,
        }
    }

    fn clone_in(&self, user_ns: Rc<UserNamespace>) -> Self {
        Self {
            ns_id: alloc_ns_id(),
            nodename: self.nodename,
            domainname: self.domainname,
            user_ns,
        }
    }

    fn ns_id(&self) -> u64 {
        self.ns_id
    }
}

struct IpcNamespace {
    ns_id: u64,
    queues_max: Option<usize>,
    queues: BTreeMap<alloc::string::String, mqueue::Queue>,
    sysv: sysv_ipc::SysvIpcTable,
    shm: Rc<shm::ShmTable>,
}

impl Default for IpcNamespace {
    fn default() -> Self {
        Self {
            ns_id: alloc_ns_id(),
            queues_max: None,
            queues: BTreeMap::new(),
            sysv: sysv_ipc::SysvIpcTable::default(),
            shm: Rc::new(shm::ShmTable::default()),
        }
    }
}

impl IpcNamespace {
    fn ns_id(&self) -> u64 {
        self.ns_id
    }
}

impl Drop for IpcNamespace {
    fn drop(&mut self) {
        // 仍被外部映射持有的段只标记待删除，不再整体跳过清理。
        self.shm.destroy_orphaned();
    }
}

struct NetNamespace {
    id: u64,
    ns_id: u64,
}

impl NetNamespace {
    fn root() -> Self {
        Self {
            id: 0,
            ns_id: alloc_ns_id(),
        }
    }

    fn new_isolated() -> Self {
        Self {
            id: crate::net::alloc_namespace_id(),
            ns_id: alloc_ns_id(),
        }
    }

    fn id(&self) -> u64 {
        self.id
    }

    fn ns_id(&self) -> u64 {
        self.ns_id
    }
}

impl Drop for NetNamespace {
    fn drop(&mut self) {
        crate::net::drop_namespace(self.id);
    }
}

struct Task {
    pid: usize,
    tgid: usize,
    parent: usize,
    group: usize,
    session: usize,
    has_ctty: bool,
    tty_read_expired: bool,
    creds: Creds,
    did_exec: bool,
    exit_signal: usize,
    files: Rc<ProcessFiles>,
    cgroup_root: Option<Arc<[u64]>>,
    mount_ns: Arc<MountNamespace>,
    pid_ns: Rc<PidNamespace>,
    pid_ns_for_children: Rc<PidNamespace>,
    user_ns: Rc<UserNamespace>,
    uts_ns: Rc<RefCell<UtsNamespace>>,
    ipc_ns: Rc<RefCell<IpcNamespace>>,
    net_ns: Rc<NetNamespace>,
    context: UserContext,
    memory: Rc<RefCell<Memory>>,
    fds: Fds,
    fs_context: Rc<RefCell<FsContext>>,
    dead_threads: Rc<RefCell<DeadThreads>>,
    stack_limit: Rc<Cell<[usize; 2]>>,
    rlimits: Rc<RefCell<[[usize; 2]; 16]>>,
    clear_tid: usize,
    robust_list: usize,
    signal_mask: u64,
    signal_actions: Rc<RefCell<BTreeMap<usize, UserSignalAction>>>,
    group_signals: Rc<RefCell<signal::GroupSignals>>,
    pidfd_state: Rc<fd::PidFdState>,
    pending: signal::Signals,
    claimed: Option<signal::Info>,
    restore_mask: Option<u64>,
    altstack: [usize; 3],
    sched_policy: i32,
    sched_priority: i32,
    nice: i8,
    sched_deadline_params: [u64; 3],
    sched_reset_on_fork: bool,
    rr_ticks: i64,
    comm: [u8; 16],
    exe_file: Arc<OpenFileDescription>,
    pdeathsig: i32,
    dumpable: u8,
    no_new_privs: bool,
    personality: u32,
    ioprio: u16,
    timer_slack_ns: u64,
    default_timer_slack_ns: u64,
    io_context: Rc<()>,
    sem_undo_id: Rc<usize>,
    usage: Usage,
    children_usage: Usage,
}

impl SchedEntity for Task {
    fn pid(&self) -> usize {
        self.pid
    }

    fn sched_class(&self) -> SchedRank {
        SchedRank::from_policy(self.sched_policy, self.sched_priority)
    }

    fn sched_policy(&self) -> i32 {
        self.sched_policy
    }
}

impl Task {
    fn sync_memory_limits(&self) {
        // CLONE_VM 可跨线程组共享地址空间，扩栈时使用当前任务的限制和权限。
        let mut memory = self.memory.borrow_mut();
        memory.set_rlimits(self.rlimits.clone());
        memory.set_stack_limit(self.stack_limit.clone());
        memory.set_privileged(self.creds.euid == 0);
    }

    fn fs_creds(&self) -> FsCreds {
        self.creds.fs_creds()
    }

    pub(super) fn has_init_cap(&self, cap: u64) -> bool {
        self.user_ns.is_root() && (self.creds.cap_effective & cap != 0)
    }

    pub(super) fn ns_capable(&self, target_ns: &Rc<UserNamespace>, cap: u64) -> bool {
        creds_capable(
            &self.user_ns,
            self.creds.euid,
            self.creds.cap_effective,
            target_ns,
            cap,
        )
    }

    pub(super) fn is_chrooted(&self) -> bool {
        self.fs_context
            .borrow()
            .root
            .as_ref()
            .is_some_and(|r| self.mount_ns.topmost_root_identity().ok() != Some(r.mount_identity()))
    }

    /// 统一 `ptrace_may_access` 门控（覆盖 `/proc`、`process_vm_rw`、`kcmp` 与僵尸目标）。
    pub(super) fn ptrace_may_access(
        &self,
        target_tgid: usize,
        target_uid_triple: [u32; 3],
        target_gid_triple: [u32; 3],
        target_dumpable: u8,
        target_ns: &Rc<UserNamespace>,
        use_fscreds: bool,
    ) -> bool {
        if target_tgid == self.tgid {
            return true;
        }
        if self.ns_capable(target_ns, abi::CAP_SYS_PTRACE) {
            return true;
        }
        if target_dumpable != 1 || !Rc::ptr_eq(&self.user_ns, target_ns) {
            return false;
        }
        let (my_uid, my_gid) = if use_fscreds {
            (self.creds.euid, self.creds.egid)
        } else {
            (self.creds.uid, self.creds.gid)
        };
        target_uid_triple == [my_uid; 3] && target_gid_triple == [my_gid; 3]
    }

    fn cgroup_root_id(&self) -> Option<u64> {
        self.cgroup_root.as_deref()?.first().copied()
    }

    pub(super) fn opener_creds(&self) -> OpenerCreds {
        OpenerCreds {
            cgroup_root: self.cgroup_root_id(),
            fs: self.fs_creds(),
            euid: self.creds.euid,
            egid: self.creds.egid,
            cap_effective: self.creds.cap_effective,
            user_ns: self.user_ns.clone(),
        }
    }

    fn real_fs_creds(&self) -> FsCreds {
        FsCreds {
            uid: self.creds.uid,
            gid: self.creds.gid,
            groups: self.creds.groups.clone(),
        }
    }

    pub(super) fn is_ns_init(&self) -> bool {
        self.pid_ns.vpid_of(self.tgid) == 1
    }

    fn vfs(&self) -> Vfs {
        Vfs::from_namespace_and_root(self.mount_ns.clone(), self.fs_context.borrow().root.clone())
    }

    // 每次从任务当前的挂载命名空间构建路径视图。
    fn volume(&self) -> BootVolume {
        BootVolume {
            vfs: self.vfs(),
            files: self.files.clone(),
        }
    }

    // 不带 chroot 根的挂载命名空间视图（供 memfd_create 等内部匿名后备文件使用）。
    fn unrooted_volume(&self) -> BootVolume {
        BootVolume {
            vfs: Vfs::from_namespace(self.mount_ns.clone()),
            files: self.files.clone(),
        }
    }

    fn uses_timeslice(&self) -> bool {
        !matches!(self.sched_policy, SCHED_FIFO | SCHED_DEADLINE)
    }

    fn charge_timeslice(&mut self, elapsed: u64, base_slice: u64) {
        if elapsed == 0 {
            return;
        }
        // Linux 40 级 nice 权重表（nice -20..=19），按比例折算普通任务时间片消耗。
        const NICE_WEIGHT: [u32; 40] = [
            88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, 9548, 7620, 6100,
            4904, 3906, 3121, 2501, 1991, 1586, 1277, 1024, 820, 655, 526, 423, 335, 272, 215, 172,
            137, 110, 87, 70, 56, 45, 36, 29, 23, 18, 15,
        ];
        let delta = if matches!(self.sched_policy, SCHED_NORMAL | SCHED_BATCH) {
            let idx = (i32::from(self.nice) + 20).clamp(0, 39) as usize;
            ((u128::from(elapsed) * 1024) / u128::from(NICE_WEIGHT[idx])).clamp(1, i64::MAX as u128)
                as i64
        } else {
            i64::try_from(elapsed).unwrap_or(i64::MAX)
        };
        let floor = -(base_slice as i64).saturating_mul(16);
        self.rr_ticks = self.rr_ticks.saturating_sub(delta).max(floor);
    }

    fn signal_action(&self, signal: usize) -> UserSignalAction {
        self.signal_actions
            .borrow()
            .get(&signal)
            .copied()
            .unwrap_or_default()
    }

    fn auto_reap_children(&self) -> bool {
        let action = self.signal_action(SIGCHLD);
        action.handler == 1 || action.flags & abi::SA_NOCLDWAIT != 0
    }

    fn path(&self, dirfd: usize, raw: &str) -> Result<TaskPath> {
        if raw.is_empty() {
            return Err(ENOENT);
        }
        if raw.split('/').any(|part| part.len() > 255) {
            return Err(ENAMETOOLONG);
        }
        let dir = if raw.starts_with('/') {
            None
        } else if dirfd as i32 == -100 {
            Some(self.fs_context.borrow().cwd.clone())
        } else {
            let file = self.fds.get(dirfd as u32 as usize)?;
            let node = file.any_node()?;
            if node.kind() != NodeKind::Directory {
                return Err(ENOTDIR);
            }
            Some(node.clone())
        };

        Ok(TaskPath {
            dir,
            name: raw.to_string(),
        })
    }

    fn finish(&mut self, value: isize) {
        self.context.set_result(value);
        self.context.finish_syscall();
    }
}

struct TaskPath {
    dir: Option<Arc<OpenFileDescription>>,
    name: String,
}

impl TaskPath {
    fn base(&self) -> PathBase<'_> {
        self.dir.as_ref().map_or(PathBase::Root, PathBase::Dir)
    }
}

enum Wait {
    Mq {
        queue: mqueue::Queue,
        send: bool,
        deadline: Option<u64>,
    },
    Read(usize),
    TimedRead {
        fd: usize,
        deadline: u64,
    },
    TtyRead {
        fd: usize,
        min_bytes: usize,
        timeout_ticks: u64,
        deadline: Option<u64>,
        seen_bytes: usize,
        return_zero_on_timeout: bool,
        vectors: Vec<(usize, usize)>,
        cap: usize,
    },
    Connect(usize),
    SocketWrite(usize),
    PipeWrite(usize),
    SyslogRead(usize, usize),
    Pending(Pending),
    Child(ChildWait),
    Vfork(usize),
    Until(u64, usize),
    Suspend,
    Futex(futex::FutexWait),
    FileLock {
        key: (usize, u64),
        l_type: i16,
        start: u64,
        end: u64,
    },
    Flock {
        key: files::FlockKey,
        file: Rc<fd::OpenFile>,
        exclusive: bool,
    },
    Stopped,
    SignalSet(u64, usize, Option<u64>),
    MsgSend(sysv_ipc::PendingMsgSend),
    MsgRecv(sysv_ipc::PendingMsgRecv),
    SemOp(sysv_ipc::PendingSemOp),
}

impl Wait {
    fn external_wakeup(&self, fds: &Fds) -> bool {
        match self {
            Self::Futex(f) => f.deadline.is_some(),
            Self::Mq { deadline, .. } => deadline.is_some(),
            Self::SemOp(s) => s.deadline.is_some(),
            Self::TimedRead { .. } | Self::Until(..) | Self::SignalSet(_, _, Some(_)) => true,
            Self::TtyRead { fd, deadline, .. } => {
                deadline.is_some() || fds.get(*fd).is_ok_and(|f| f.has_external_wakeup())
            }
            Self::Read(fd) | Self::Connect(fd) | Self::SocketWrite(fd) => {
                fds.get(*fd).is_ok_and(|f| f.has_external_wakeup())
            }
            Self::Pending(Pending::Messages(m)) => m.external_wakeup(),
            Self::Pending(Pending::FdRead(read)) => read.external_wakeup(),
            Self::Pending(Pending::Poll(poll)) => poll.external_wakeup(fds),
            Self::Pending(Pending::Epoll(epoll)) => epoll.external_wakeup(),
            _ => false,
        }
    }
}

enum Pending {
    Messages(syscall::messages::Messages),
    Write(syscall::PipeWrite),
    EventFdWrite(syscall::EventFdWrite),
    FdRead(syscall::FdRead),
    Poll(poll::WaitSet),
    Epoll(poll::EpollWait),
}

impl Pending {
    fn written(&self) -> usize {
        match self {
            Self::Messages(m) => m.done,
            Self::Write(write) => write.written(),
            Self::EventFdWrite(write) => write.written(),
            Self::FdRead(read) => read.progress(),
            Self::Poll(_) | Self::Epoll(_) => 0,
        }
    }
    fn signalfd_mask(&self) -> Option<u64> {
        match self {
            Self::FdRead(read) => read.signalfd_mask(),
            _ => None,
        }
    }
    fn advance(&mut self, task: &mut Task, frequency: u64) -> Result<Option<usize>> {
        match self {
            Self::Messages(m) => m.advance(task, frequency),
            Self::Write(write) => write.advance(task),
            Self::EventFdWrite(write) => write.advance(task),
            Self::FdRead(read) => read.advance(task),
            Self::Poll(poll) => poll.advance(task, frequency),
            Self::Epoll(epoll) => epoll.advance(task),
        }
    }

    fn start(mut self, task: &mut Task, frequency: u64) -> Result<Action> {
        Ok(match self.advance(task, frequency)? {
            Some(n) => Action::Return(n),
            None => Action::Block(Wait::Pending(self)),
        })
    }
}

enum Action {
    Return(usize),
    Yield,
    Restored,
    Exec,
    Block(Wait),
    Exit(i32),
    ExitThread(i32),
}

struct Zombie {
    uid: u32,
    pid: usize,
    parent: usize,
    group: usize,
    session: usize,
    did_exec: bool,
    exit_signal: usize,
    status: i32,
    usage: Usage,
    total_usage: Usage,
    pid_ns: Rc<PidNamespace>,
    pidfd_state: Rc<fd::PidFdState>,
    user_ns: Rc<UserNamespace>,
}

// 打开时固定命名空间，目标退出或随后 unshare 不改变句柄。
#[derive(Clone)]
enum Namespace {
    Uts(Rc<RefCell<UtsNamespace>>),
    Ipc(Rc<RefCell<IpcNamespace>>),
    Net(Rc<NetNamespace>),
    Pid(Rc<PidNamespace>),
    Mount(Arc<MountNamespace>),
}

impl Namespace {
    fn ns_id(&self) -> u64 {
        match self {
            Self::Uts(n) => n.borrow().ns_id(),
            Self::Ipc(n) => n.borrow().ns_id(),
            Self::Net(n) => n.ns_id(),
            Self::Pid(n) => n.ns_id(),
            Self::Mount(n) => 0xE000_0000u64.wrapping_add(n.id()),
        }
    }
}
struct Scheduler {
    async_files: BTreeMap<u64, signal::AsyncFile>,
    timer: Timer,
    ready: RunQueue<Task>,
    blocked: Vec<(Task, Wait)>,
    zombies: Vec<Zombie>,
    next_pid: usize,
    preemptions: usize,
    trace: bool,
}

#[derive(Clone, Copy)]
struct ChildWait {
    selector: isize,
    options: u32,
    exited: bool,
}

impl ChildWait {
    fn job_status(self, child: &Task) -> Option<i32> {
        child.group_signals.borrow().wait_status.filter(|s| {
            let flag = if *s == 0xffff {
                abi::WCONTINUED
            } else {
                abi::WUNTRACED
            };
            self.options & flag != 0
        })
    }

    fn matches(self, pid: usize, pgid: usize, exit_signal: usize, parent_group: usize) -> bool {
        if self.options & abi::WALL == 0
            && (self.options & abi::WCLONE != 0) != (exit_signal != SIGCHLD)
        {
            return false;
        }
        match self.selector {
            -1 => true,
            0 => pgid == parent_group,
            n if n > 0 => pid == n as usize,
            n => pgid == n.unsigned_abs(),
        }
    }
}

impl Scheduler {
    fn live(&self) -> impl Iterator<Item = &Task> {
        self.ready.iter().chain(self.blocked.iter().map(|(t, _)| t))
    }

    pub(super) fn live_task_by_tgid(&self, tgid: usize) -> Option<&Task> {
        let mut fallback = None;
        for task in self.live() {
            if task.tgid == tgid {
                if task.pid == tgid {
                    return Some(task);
                }
                if fallback.is_none() {
                    fallback = Some(task);
                }
            }
        }
        fallback
    }

    pub(super) fn with_proc_view<R>(&self, caller: &Task, f: impl FnOnce() -> R) -> R {
        runtime::with_proc_view(self, caller, f)
    }

    pub(super) fn resolve_external_fd(
        &self,
        caller: &Task,
        pid: Option<u64>,
        target_fd: usize,
    ) -> Result<Rc<fd::OpenFile>> {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| ENOENT)?,
        };
        let target = self.check_proc_ptrace_read(caller, target_tgid)?;
        target.fds.get(target_fd).map_err(|_| ENOENT)
    }

    pub(super) fn check_proc_ptrace_read<'a>(
        &'a self,
        caller: &'a Task,
        target_tgid: usize,
    ) -> Result<&'a Task> {
        if target_tgid == caller.tgid {
            return Ok(if caller.pid == target_tgid {
                caller
            } else {
                self.live_task_by_tgid(target_tgid).unwrap_or(caller)
            });
        }
        let target = self.live_task_by_tgid(target_tgid).ok_or(ENOENT)?;
        let tc = &target.creds;
        if caller.ptrace_may_access(
            target.tgid,
            [tc.uid, tc.euid, tc.suid],
            [tc.gid, tc.egid, tc.sgid],
            target.dumpable,
            &target.user_ns,
            true,
        ) {
            Ok(target)
        } else {
            Err(EACCES)
        }
    }

    fn flush_parent_notices(&mut self, running: Option<&Task>) -> bool {
        let notices: Vec<_> = self
            .live()
            .chain(running)
            .filter_map(|t| {
                t.group_signals
                    .borrow_mut()
                    .parent_notice
                    .take()
                    .map(|status| (t.parent, t.tgid, t.creds.uid, status))
            })
            .collect();
        for &(parent_pid, child_pid, child_uid, status) in &notices {
            if let Some(parent) = self.live().chain(running).find(|t| t.tgid == parent_pid)
                && parent.signal_action(SIGCHLD).flags & abi::SA_NOCLDSTOP == 0
            {
                parent
                    .queue_group_signal(signal::Info::child(SIGCHLD, child_pid, child_uid, status))
                    .expect("standard SIGCHLD");
            }
        }
        !notices.is_empty()
    }

    fn wake(&mut self, mut running: Option<&mut Task>) -> bool {
        self.notify_async_files(running.as_deref());
        let mut i = 0;
        let mut wrote = self.flush_parent_notices(running.as_deref());
        let mut timer_updates = signal::TimerUpdates::default();
        while i < self.blocked.len() {
            let (proc_ns, thread_ns) = self.task_cpu_clocks_ns(&self.blocked[i].0);
            let group_mask = self.group_blocked_mask(self.blocked[i].0.tgid, running.as_deref());
            let child_ready = if let Wait::Child(wanted) = self.blocked[i].1 {
                let (parent_pid, parent_group) = (self.blocked[i].0.tgid, self.blocked[i].0.group);
                let matches = |parent, pid, group, signal| {
                    parent == parent_pid && wanted.matches(pid, group, signal, parent_group)
                };
                let mut children = self
                    .live()
                    .chain(running.as_deref())
                    .filter(|t| matches(t.parent, t.tgid, t.group, t.exit_signal))
                    .peekable();
                (wanted.exited
                    && self
                        .zombies
                        .iter()
                        .any(|z| matches(z.parent, z.pid, z.group, z.exit_signal)))
                    || children.peek().is_none()
                    || children.any(|t| wanted.job_status(t).is_some())
            } else {
                false
            };
            let (task, wait) = &mut self.blocked[i];
            task.sync_memory_limits();
            let more = task.update_timer(proc_ns, thread_ns, group_mask);
            timer_updates.directed.extend(more.directed);
            timer_updates.stop_cont.extend(more.stop_cont);
            timer_updates.changed |= more.changed;
            wrote |= more.changed;
            let wanted_signal = match wait {
                Wait::SignalSet(set, ..) => task.pending_mask() & *set != 0,
                Wait::Pending(op) => op
                    .signalfd_mask()
                    .is_some_and(|set| task.pending_mask() & set != 0),
                _ => false,
            };
            if !wanted_signal
                && !matches!(wait, Wait::Vfork(_) | Wait::Stopped)
                && task.consume_default_stop()
            {
                wrote = true;
            }
            let stopped = task.group_signals.borrow().stopped;
            let interrupt = !stopped
                && !wanted_signal
                && !child_ready
                && !matches!(wait, Wait::Vfork(_) | Wait::Stopped)
                && task.next_signal().is_some();
            let ready = if stopped {
                false
            } else if child_ready {
                true
            } else if interrupt {
                task.claim_interrupt();
                task.interrupt_wait(wait, self.timer.frequency);
                true
            } else {
                match wait {
                    Wait::Mq {
                        queue,
                        send,
                        deadline,
                    } => {
                        if queue.borrow().ready(*send) {
                            true
                        } else if deadline.is_some_and(|d| hal::read_time() >= d) {
                            task.finish(-ETIMEDOUT);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::Read(fd) => !task.fds.get(*fd).is_ok_and(|f| !f.read_ready()),
                    Wait::TimedRead { fd, deadline } => {
                        // 数据和定时器同时就绪时先重试读取。超时直接结束系统调用，
                        // 避免再次执行 ecall 后重新计算相对期限。
                        if !task.fds.get(*fd).is_ok_and(|f| !f.read_ready()) {
                            true
                        } else if hal::read_time() >= *deadline {
                            task.finish(-EAGAIN);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::TtyRead {
                        fd,
                        min_bytes,
                        timeout_ticks,
                        deadline,
                        seen_bytes,
                        return_zero_on_timeout,
                        ..
                    } => {
                        let file = task.fds.get(*fd).ok();
                        let console = file
                            .as_ref()
                            .and_then(|f| f.node().ok())
                            .and_then(|n| n.console_io());
                        if let Some(tty) = console.and_then(|c| c.tty()) {
                            if *return_zero_on_timeout {
                                // VMIN=0, VTIME>0：任意字节到达即唤醒，超时无字节返回 0。
                                if tty.read_ready_for(1) {
                                    true
                                } else if deadline.is_some_and(|d| hal::read_time() >= d) {
                                    task.finish(0);
                                    true
                                } else {
                                    false
                                }
                            } else if *timeout_ticks == 0 {
                                // 规范模式或 VMIN>0, VTIME=0：按 min(VMIN, count) 判断就绪。
                                tty.read_ready_for(*min_bytes)
                            } else {
                                // VMIN>0, VTIME>0：收到首字节后启动并按新字节刷新字节间超时。
                                let avail = tty.readable_bytes();
                                let eof = tty.has_eof_front();
                                if avail >= *min_bytes || eof {
                                    true
                                } else if avail > 0 {
                                    let now = hal::read_time();
                                    if deadline.is_none() || avail > *seen_bytes {
                                        *seen_bytes = avail;
                                        *deadline = Some(now.saturating_add(*timeout_ticks));
                                        false
                                    } else if deadline.is_some_and(|d| now >= d) {
                                        task.tty_read_expired = true;
                                        true
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                }
                            }
                        } else {
                            // fd 已关闭或不再指向 TTY，唤醒重入 syscall 走错误路径。
                            true
                        }
                    }
                    Wait::Connect(fd) => !task
                        .fds
                        .get(*fd)
                        .is_ok_and(|file| file.socket().is_ok_and(|s| !s.connect_settled())),
                    Wait::SocketWrite(fd) => !task
                        .fds
                        .get(*fd)
                        .is_ok_and(|file| file.socket().is_ok_and(|s| !s.write_ready())),
                    Wait::PipeWrite(fd) => !task
                        .fds
                        .get(*fd)
                        .is_ok_and(|f| matches!(f.pipe_space(), Some(Ok(0)))),
                    Wait::SyslogRead(buf, len) => {
                        if crate::klog::size_unread() == 0 {
                            false
                        } else {
                            match syscall::read_syslog(
                                task,
                                *buf,
                                *len,
                                crate::klog::SYSLOG_ACTION_READ,
                            ) {
                                Ok(0) => false,
                                Ok(n) => {
                                    task.finish(n as isize);
                                    true
                                }
                                Err(e) => {
                                    task.finish(-e);
                                    true
                                }
                            }
                        }
                    }
                    Wait::Until(until, _) => {
                        if hal::read_time() >= *until {
                            task.finish(0);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::Futex(f) => {
                        if f.deadline.is_some_and(|t| hal::read_time() >= t) {
                            task.finish(-ETIMEDOUT);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::FileLock {
                        key,
                        l_type,
                        start,
                        end,
                    } => {
                        if task
                            .files
                            .locks
                            .set_lock(*key, task.tgid, *l_type, *start, *end)
                            .is_ok()
                        {
                            task.finish(0);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::Flock {
                        key,
                        file,
                        exclusive,
                    } => {
                        if task
                            .files
                            .flocks
                            .try_lock(*key, file.ofd_id(), *exclusive)
                            .is_ok()
                        {
                            file.set_flock_owner(Some((task.files.flocks.clone(), *key)));
                            task.finish(0);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::MsgSend(p) => {
                        let res = task.ipc_ns.borrow_mut().sysv.try_msgsnd(
                            p.msqid,
                            p.mtype,
                            &p.data,
                            &task.creds,
                            task.tgid,
                            true,
                        );
                        match res {
                            Ok(true) => {
                                wrote = true;
                                task.finish(0);
                                true
                            }
                            Ok(false) => false,
                            Err(e) => {
                                task.finish(-e);
                                true
                            }
                        }
                    }
                    Wait::MsgRecv(p) => {
                        let res = task.ipc_ns.borrow_mut().sysv.try_msgrcv(
                            &task.memory.borrow(),
                            p.msqid,
                            p.msgp,
                            p.msgsz,
                            p.msgtyp,
                            p.msgflg,
                            &task.creds,
                            task.tgid,
                            true,
                        );
                        match res {
                            Ok(Some(n)) => {
                                wrote = true;
                                task.finish(n as isize);
                                true
                            }
                            Ok(None) => false,
                            Err(e) => {
                                task.finish(-e);
                                true
                            }
                        }
                    }
                    Wait::SemOp(p) => {
                        let res = task.ipc_ns.borrow_mut().sysv.try_semop(
                            p.semid,
                            &p.ops,
                            &task.creds,
                            task.tgid,
                            *task.sem_undo_id,
                            true,
                        );
                        match res {
                            Ok(sysv_ipc::SemOpOutcome::Done) => {
                                wrote = true;
                                task.finish(0);
                                true
                            }
                            Ok(sysv_ipc::SemOpOutcome::Blocked { num, for_zero }) => {
                                p.blocked_num = num;
                                p.blocked_for_zero = for_zero;
                                if p.deadline.is_some_and(|d| hal::read_time() >= d) {
                                    task.finish(-EAGAIN);
                                    true
                                } else {
                                    false
                                }
                            }
                            Err(e) => {
                                task.finish(-e);
                                true
                            }
                        }
                    }
                    Wait::Suspend => false,
                    Wait::Stopped => !task.group_signals.borrow().stopped,
                    Wait::SignalSet(set, info, end) => {
                        if let Some(signal) = task.take_matching(*set) {
                            let result = task.write_siginfo(*info, signal);
                            task.finish(result.map_or_else(|e| -e, |n| n as isize));
                            true
                        } else if end.is_some_and(|d| hal::read_time() >= d) {
                            task.finish(-EAGAIN);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::Pending(op) => {
                        let before = op.written();
                        let result = op.advance(task, self.timer.frequency);
                        wrote |= op.written() != before;
                        match result {
                            Ok(None) => false,
                            Ok(Some(n)) => {
                                task.finish(n as isize);
                                true
                            }
                            Err(e) => {
                                task.finish(-e);
                                true
                            }
                        }
                    }
                    Wait::Child(_) => child_ready,
                    Wait::Vfork(_) => false,
                }
            };
            if stopped {
                runtime::set_task_state(&self.blocked[i].0, runtime::STOPPED);
            } else if !ready {
                runtime::set_task_state(&self.blocked[i].0, runtime::SLEEPING);
            }
            if ready {
                let (task, _) = self.blocked.remove(i);
                self.enqueue_woken(task);
            } else {
                i += 1;
            }
        }
        wrote |= self.dispatch_timer_updates(timer_updates, running.as_deref_mut());
        wrote |= self.flush_parent_notices(running.as_deref());
        if let Some(task) = running {
            task.sync_memory_limits();
        }
        wrote
    }

    fn enqueue_woken(&mut self, mut task: Task) {
        task.rr_ticks = self.timer.slice() as i64;
        runtime::set_task_state(&task, runtime::RUNNING);
        self.ready.push_back(task);
    }

    fn release_vfork(&mut self, child: usize) {
        if let Some(i) = self
            .blocked
            .iter()
            .position(|(_, w)| matches!(w, Wait::Vfork(pid) if *pid == child))
        {
            let (task, _) = self.blocked.remove(i);
            self.enqueue_woken(task);
        }
    }

    fn fork(
        &mut self,
        task: &mut Task,
        args: [usize; 6],
        clone3_pidfd_ptr: Option<usize>,
    ) -> Result<Action> {
        let (policy, priority, nice, deadline_params) = if task.sched_reset_on_fork {
            (SCHED_NORMAL, 0, task.nice.max(0), [0; 3])
        } else {
            (
                task.sched_policy,
                task.sched_priority,
                task.nice,
                task.sched_deadline_params,
            )
        };
        let [raw_flags, sp, parent_tid, tls, child_tid, _] = args;
        let high = raw_flags >> 32;
        let flags = if high == 0
            || (high == u32::MAX as usize && (raw_flags as u32 as usize) & abi::CLONE_IO != 0)
        {
            raw_flags as u32 as usize
        } else {
            return Err(EINVAL);
        };
        const VFORK_VM: usize = abi::CLONE_VFORK | abi::CLONE_VM;
        const SETTLS: usize = 0x0008_0000;
        const PARENT_SETTID: usize = 0x0010_0000;
        const CHILD_CLEARTID: usize = 0x0020_0000;
        const CHILD_SETTID: usize = 0x0100_0000;
        const SIGHAND: usize = 0x800;
        const THREAD: usize = 0x10000;
        const SYSVSEM: usize = 0x40000;
        // musl 仍传入已废弃、在 Linux 上无效果的 CLONE_DETACHED。
        const DETACHED: usize = 0x400000;
        let vf = flags & abi::CLONE_VFORK != 0;
        let thread = flags & THREAD != 0;
        let vm = flags & abi::CLONE_VM != 0;
        let sighand = flags & SIGHAND != 0;
        let exit_signal = flags & abi::CSIGNAL;
        let new_mount_ns = flags & abi::CLONE_NEWNS != 0;
        let new_pid_ns = flags & abi::CLONE_NEWPID != 0;
        let new_user_ns = flags & abi::CLONE_NEWUSER != 0;
        let unshared_pid_ns = !Rc::ptr_eq(&task.pid_ns_for_children, &task.pid_ns);
        let new_uts_ns = flags & abi::CLONE_NEWUTS != 0;
        let new_ipc_ns = flags & abi::CLONE_NEWIPC != 0;
        let new_net_ns = flags & abi::CLONE_NEWNET != 0;
        if flags
            & !(abi::CSIGNAL
                | VFORK_VM
                | SETTLS
                | PARENT_SETTID
                | CHILD_CLEARTID
                | CHILD_SETTID
                | abi::CLONE_FS
                | abi::CLONE_FILES
                | abi::CLONE_PIDFD
                | abi::CLONE_NEWCGROUP
                | abi::CLONE_NEWNS
                | abi::CLONE_NEWPID
                | abi::CLONE_NEWUSER
                | abi::CLONE_NEWUTS
                | abi::CLONE_NEWIPC
                | abi::CLONE_NEWNET
                | abi::CLONE_IO
                | SIGHAND
                | THREAD
                | SYSVSEM
                | DETACHED)
            != 0
            || (new_mount_ns || new_user_ns) && flags & abi::CLONE_FS != 0
            || new_pid_ns && (thread || sighand)
            || new_user_ns && (thread || sighand)
            || new_ipc_ns && flags & SYSVSEM != 0
            || sighand && !vm
            || thread && (!sighand || vf || exit_signal != 0)
            || (flags & abi::CLONE_PIDFD != 0
                && (thread || (clone3_pidfd_ptr.is_none() && flags & PARENT_SETTID != 0)))
            || exit_signal > 64
        {
            return Err(EINVAL);
        }
        if (flags & abi::CLONE_NEWCGROUP != 0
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
        if unshared_pid_ns && (new_pid_ns || thread || sighand) {
            return Err(EINVAL);
        }
        let child_pid_ns = if new_pid_ns {
            PidNamespace::new_child(&task.pid_ns)?
        } else if thread {
            task.pid_ns.clone()
        } else {
            task.pid_ns_for_children.clone()
        };
        if child_pid_ns.is_dead() {
            return Err(ENOMEM);
        }
        let child_user_ns = if new_user_ns {
            if task.is_chrooted() {
                return Err(EPERM);
            }
            UserNamespace::new_child(&task.user_ns, task.creds.euid, task.creds.egid)?
        } else {
            task.user_ns.clone()
        };
        if task.creds.uid != 0 && task.creds.euid != 0 {
            let uid = task.creds.uid;
            let count = 1
                + self.live().filter(|t| t.creds.uid == uid).count()
                + self.zombies.iter().filter(|z| z.uid == uid).count();
            if count >= task.rlimits.borrow()[abi::RLIMIT_NPROC][0] {
                return Err(EAGAIN);
            }
        }
        let rank = SchedRank::from_policy(policy, priority);
        self.ready
            .try_reserve(rank, self.blocked.len() + 2)
            .map_err(|_| EAGAIN)?;
        self.blocked
            .try_reserve(self.ready.len() + 2)
            .map_err(|_| EAGAIN)?;
        self.zombies
            .try_reserve(self.ready.len() + self.blocked.len() + 2)
            .map_err(|_| EAGAIN)?;
        if crate::mm::available_heap_bytes() < 2 * 1024 * 1024 {
            return Err(ENOMEM);
        }
        let pidfd_out_ptr = if flags & abi::CLONE_PIDFD != 0 {
            let ptr = clone3_pidfd_ptr.unwrap_or(parent_tid);
            task.memory.borrow().check(ptr, 4, true)?;
            Some(ptr)
        } else {
            None
        };
        for (bit, ptr) in [(PARENT_SETTID, parent_tid), (CHILD_SETTID, child_tid)] {
            if flags & bit != 0 {
                task.memory.borrow().check(ptr, 4, true)?;
            }
        }
        let child_rlimits = if thread {
            task.rlimits.clone()
        } else {
            Rc::new(RefCell::new(*task.rlimits.borrow()))
        };
        let memory = if vm {
            task.memory.clone()
        } else {
            let mut memory = task.memory.borrow().fork()?;
            memory.set_rlimits(child_rlimits.clone());
            memory.set_privileged(task.creds.euid == 0);
            Rc::new(RefCell::new(memory))
        };
        let pid = self.next_pid;
        if !vm {
            memory.borrow().set_cgroup_owner_tgid(pid);
        }
        let next = pid
            .checked_add(1)
            .filter(|p| *p <= i32::MAX as usize)
            .ok_or(EAGAIN)?;
        struct CgroupRegGuard(Option<(usize, bool)>);
        impl Drop for CgroupRegGuard {
            fn drop(&mut self) {
                if let Some((tgid, is_thread)) = self.0.take() {
                    if is_thread {
                        runtime::cgroup_hierarchy().unregister_thread(tgid);
                    } else {
                        runtime::cgroup_hierarchy().unregister_process(tgid);
                    }
                }
            }
        }
        let mut cgroup_guard = if !thread {
            runtime::cgroup_hierarchy()
                .try_register_process(pid, Some(task.tgid))
                .map_err(FsError::to_errno)?;
            CgroupRegGuard(Some((pid, false)))
        } else {
            runtime::cgroup_hierarchy()
                .try_register_thread(task.tgid)
                .map_err(FsError::to_errno)?;
            CgroupRegGuard(Some((task.tgid, true)))
        };
        let mut context = task.context.clone();
        if flags & SETTLS != 0 {
            context.set_tls(tls);
        }
        if sp != 0 {
            context.set_stack(sp);
        }
        context.set_result(0);
        context.finish_syscall();
        child_pid_ns.register_global(pid, !thread);
        let child_vpid = child_pid_ns.vpid_of(pid);
        let parent_vpid = task.pid_ns.vpid_of(pid);
        if flags & CHILD_SETTID != 0
            && let Err(err) = memory
                .borrow()
                .write(child_tid, &(child_vpid as i32).to_le_bytes())
        {
            child_pid_ns.rollback_register(pid);
            return Err(err);
        }
        if flags & PARENT_SETTID != 0
            && let Err(err) = task
                .memory
                .borrow()
                .write(parent_tid, &(parent_vpid as i32).to_le_bytes())
        {
            child_pid_ns.rollback_register(pid);
            return Err(err);
        }
        let child_pidfd_state = if thread {
            task.pidfd_state.clone()
        } else {
            fd::PidFdState::new(pid)
        };
        let child_fds = if flags & abi::CLONE_FILES != 0 {
            if let Some(ptr) = pidfd_out_ptr {
                let pfd = match task.fds.pidfd(child_pidfd_state.clone(), false) {
                    Ok(fd) => fd,
                    Err(e) => {
                        child_pid_ns.rollback_register(pid);
                        return Err(e);
                    }
                };
                if let Err(e) = task.memory.borrow().write(ptr, &(pfd as i32).to_le_bytes()) {
                    let _ = task.fds.close(pfd);
                    child_pid_ns.rollback_register(pid);
                    return Err(e);
                }
            }
            task.fds.clone()
        } else {
            let copied = task.fds.fork_copy();
            if let Some(ptr) = pidfd_out_ptr {
                let pfd = match task.fds.pidfd(child_pidfd_state.clone(), false) {
                    Ok(fd) => fd,
                    Err(e) => {
                        child_pid_ns.rollback_register(pid);
                        return Err(e);
                    }
                };
                if let Err(e) = task.memory.borrow().write(ptr, &(pfd as i32).to_le_bytes()) {
                    let _ = task.fds.close(pfd);
                    child_pid_ns.rollback_register(pid);
                    return Err(e);
                }
            }
            copied
        };
        let child_stack_limit = if thread {
            task.stack_limit.clone()
        } else {
            let limit = Rc::new(Cell::new(task.stack_limit.get()));
            if !vm {
                memory.borrow_mut().set_stack_limit(limit.clone());
            }
            limit
        };
        if !vm {
            shm::ShmTable::on_fork_memory(&memory.borrow(), task.tgid);
        }
        cgroup_guard.0 = None;
        self.next_pid = next;
        let mount_ns = if new_mount_ns {
            task.mount_ns.clone_namespace()
        } else {
            task.mount_ns.clone()
        };
        let uts_ns = if new_uts_ns {
            Rc::new(RefCell::new(
                task.uts_ns.borrow().clone_in(child_user_ns.clone()),
            ))
        } else {
            task.uts_ns.clone()
        };
        let ipc_ns = if new_ipc_ns {
            Rc::new(RefCell::new(IpcNamespace::default()))
        } else {
            task.ipc_ns.clone()
        };
        let net_ns = if new_net_ns {
            Rc::new(NetNamespace::new_isolated())
        } else {
            task.net_ns.clone()
        };
        let fs_context = if flags & abi::CLONE_FS != 0 {
            task.fs_context.clone()
        } else {
            let mut ctx = task.fs_context.borrow().clone();
            if new_mount_ns {
                ctx.cwd = mount_ns.rebind_cwd(&task.mount_ns, &ctx.cwd);
                ctx.root = ctx
                    .root
                    .as_ref()
                    .map(|r| mount_ns.rebind_cwd(&task.mount_ns, r));
            }
            Rc::new(RefCell::new(ctx))
        };
        let mut child_creds = task.creds.clone();
        if new_user_ns {
            child_creds.cap_effective = abi::CAP_FULL_SET;
            child_creds.cap_permitted = abi::CAP_FULL_SET;
            child_creds.cap_inheritable = 0;
            child_creds.cap_bset = abi::CAP_FULL_SET;
            child_creds.securebits = 0;
        }
        let child = Task {
            cgroup_root: if flags & abi::CLONE_NEWCGROUP != 0 {
                Some(runtime::cgroup_hierarchy().namespace_root(task.tgid))
            } else {
                task.cgroup_root.clone()
            },
            pid,
            tgid: if thread { task.tgid } else { pid },
            parent: if thread { task.parent } else { task.tgid },
            group: task.group,
            session: task.session,
            has_ctty: task.has_ctty,
            tty_read_expired: false,
            creds: child_creds,
            did_exec: thread && task.did_exec,
            exit_signal: if thread {
                task.exit_signal
            } else {
                exit_signal
            },
            files: task.files.clone(),
            mount_ns,
            pid_ns: child_pid_ns.clone(),
            pid_ns_for_children: child_pid_ns,
            user_ns: child_user_ns,
            uts_ns,
            ipc_ns,
            net_ns,
            context,
            memory,
            fds: child_fds,
            fs_context,
            stack_limit: child_stack_limit,
            rlimits: child_rlimits,
            dead_threads: if thread {
                task.dead_threads.clone()
            } else {
                Rc::default()
            },
            robust_list: 0,
            clear_tid: if flags & CHILD_CLEARTID != 0 {
                child_tid
            } else {
                0
            },
            signal_mask: task.signal_mask,
            signal_actions: if sighand {
                task.signal_actions.clone()
            } else {
                Rc::new(RefCell::new(task.signal_actions.borrow().clone()))
            },
            group_signals: if thread {
                task.group_signals.clone()
            } else {
                Rc::default()
            },
            pidfd_state: child_pidfd_state,
            pending: signal::Signals::default(),
            claimed: None,
            restore_mask: None,
            altstack: if vm && !vf { [0, 2, 0] } else { task.altstack },
            sched_policy: policy,
            sched_priority: priority,
            nice,
            sched_deadline_params: deadline_params,
            sched_reset_on_fork: false,
            rr_ticks: self.timer.slice() as i64,
            comm: task.comm,
            exe_file: task.exe_file.clone(),
            pdeathsig: 0,
            dumpable: task.dumpable,
            no_new_privs: task.no_new_privs,
            personality: task.personality,
            ioprio: task.ioprio,
            timer_slack_ns: task.timer_slack_ns,
            default_timer_slack_ns: task.timer_slack_ns,
            io_context: if flags & abi::CLONE_IO != 0 {
                task.io_context.clone()
            } else {
                Rc::new(())
            },
            sem_undo_id: if flags & SYSVSEM != 0 {
                task.sem_undo_id.clone()
            } else {
                Rc::new(pid)
            },
            usage: Usage::default(),
            children_usage: Usage::default(),
        };
        if thread {
            runtime::add_thread(task.tgid);
        } else {
            runtime::register_task(&child);
        }
        self.ready.push_back(child);
        if vf {
            Ok(Action::Block(Wait::Vfork(pid)))
        } else {
            Ok(Action::Return(parent_vpid))
        }
    }

    fn wait4(&mut self, task: &mut Task, args: [usize; 6]) -> Result<Action> {
        let [wanted, address, flags, usage, _, _] = args;
        let flags = flags as u32;
        if flags & !(abi::WNOHANG | abi::WUNTRACED | abi::WCONTINUED | abi::WCLONE | abi::WALL) != 0
        {
            return Err(EINVAL);
        }
        // Linux kernel_wait4: INT_MIN 取反会溢出，显式返回 -ESRCH。
        if wanted as i32 == i32::MIN {
            return Err(ESRCH);
        }
        let raw_sel = wanted as i32 as isize;
        let selector = if raw_sel > 0 {
            let Some(g) = task.pid_ns.global_of(raw_sel as usize) else {
                return Err(ECHILD);
            };
            g as isize
        } else if raw_sel < -1 {
            let Some(g) = task.pid_ns.global_of(raw_sel.unsigned_abs()) else {
                return Err(ECHILD);
            };
            -(g as isize)
        } else {
            raw_sel
        };
        let wanted = ChildWait {
            selector,
            options: flags,
            exited: true,
        };
        let matches = |pid, group, signal| wanted.matches(pid, group, signal, task.group);
        if let Some(i) = self
            .zombies
            .iter()
            .position(|z| z.parent == task.tgid && matches(z.pid, z.group, z.exit_signal))
        {
            let z = &self.zombies[i];
            let m = task.memory.borrow();
            if address != 0 {
                m.check(address, 4, true)?;
            }
            if usage != 0 {
                z.total_usage.write(&m, usage, self.timer.frequency)?;
            }
            if address != 0 {
                m.write(address, &z.status.to_le_bytes())?;
            }
            let child = self.zombies.swap_remove(i);
            let ret_pid = task.pid_ns.vpid_of(child.pid);
            self.reap_pid_refs(
                &child.pid_ns,
                child.pid,
                child.group,
                child.session,
                &[[task.pid, task.tgid, task.group, task.session]],
            );
            child.pidfd_state.mark_reaped();
            runtime::unregister_tgid(child.pid);
            task.children_usage.accumulate(child.total_usage);
            return Ok(Action::Return(ret_pid));
        }
        let mut children = self
            .live()
            .filter(|t| t.parent == task.tgid && matches(t.tgid, t.group, t.exit_signal))
            .peekable();
        if children.peek().is_none() {
            return Err(ECHILD);
        }
        for child in children {
            if let Some(status) = wanted.job_status(child) {
                let m = task.memory.borrow();
                if address != 0 {
                    m.check(address, 4, true)?;
                }
                if usage != 0 {
                    let mut total = self.group_usage(child, false);
                    total.accumulate(self.group_usage(child, true));
                    total.write(&m, usage, self.timer.frequency)?;
                }
                if address != 0 {
                    m.write(address, &status.to_le_bytes())?;
                }
                child.group_signals.borrow_mut().wait_status = None;
                return Ok(Action::Return(task.pid_ns.vpid_of(child.tgid)));
            }
        }
        if flags & abi::WNOHANG != 0 {
            Ok(Action::Return(0))
        } else {
            Ok(Action::Block(Wait::Child(wanted)))
        }
    }

    fn waitid(&mut self, task: &mut Task, args: [usize; 6]) -> Result<Action> {
        const P_ALL: usize = 0;
        const P_PID: usize = 1;
        const P_PGID: usize = 2;
        const P_PIDFD: usize = 3;
        const WEXITED: u32 = 4;
        const WNOWAIT: u32 = 0x0100_0000;
        let [idtype, id, infop, options, usage, _] = args;
        let options = options as u32;
        let valid_opts = abi::WNOHANG | abi::WUNTRACED | WEXITED | abi::WCONTINUED | WNOWAIT;
        if options & !valid_opts != 0 || options & (abi::WUNTRACED | WEXITED | abi::WCONTINUED) == 0
        {
            return Err(EINVAL);
        }
        let mut pidfd_nonblock = false;
        let selector = match idtype {
            P_ALL => -1isize,
            P_PID => {
                if id == 0 || id > i32::MAX as usize {
                    return Err(EINVAL);
                }
                let Some(g) = task.pid_ns.global_of(id) else {
                    return Err(ECHILD);
                };
                g as isize
            }
            P_PGID => {
                if id > i32::MAX as usize {
                    return Err(EINVAL);
                }
                if id == 0 {
                    0
                } else {
                    let Some(g) = task.pid_ns.global_of(id) else {
                        return Err(ECHILD);
                    };
                    -(g as isize)
                }
            }
            P_PIDFD => {
                let fd = i32::try_from(id as isize)
                    .ok()
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or(EINVAL)?;
                let file = task.fds.get(fd)?;
                let state = file.pidfd().map_err(|_| EBADF)?;
                pidfd_nonblock = file.flags() & fd::NONBLOCK != 0;
                if state.reaped.get() {
                    return Err(ECHILD);
                }
                state.tgid as isize
            }
            _ => return Err(EINVAL),
        };
        let wanted = ChildWait {
            selector,
            options: (options & (abi::WNOHANG | abi::WUNTRACED | abi::WCONTINUED)) | abi::WALL,
            exited: options & WEXITED != 0,
        };
        let matches = |pid, group, signal| wanted.matches(pid, group, signal, task.group);
        let encode_siginfo = |pid: usize, status: i32| -> [u8; 128] {
            let (code, val) = if status == 0xffff {
                (6i32, 18i32) // CLD_CONTINUED, SIGCONT
            } else if status & 0xff == 0x7f {
                (5, status >> 8) // CLD_STOPPED
            } else if status & 0x7f == 0 {
                (1, status >> 8) // CLD_EXITED
            } else {
                (2, status & 0x7f) // CLD_KILLED
            };
            let mut buf = [0u8; 128];
            buf[0..4].copy_from_slice(&(SIGCHLD as i32).to_le_bytes());
            buf[8..12].copy_from_slice(&code.to_le_bytes());
            buf[16..20].copy_from_slice(&(pid as i32).to_le_bytes());
            buf[24..28].copy_from_slice(&val.to_le_bytes());
            buf
        };
        if options & WEXITED != 0
            && let Some(i) = self
                .zombies
                .iter()
                .position(|z| z.parent == task.tgid && matches(z.pid, z.group, z.exit_signal))
        {
            let z = &self.zombies[i];
            let m = task.memory.borrow();
            if infop != 0 {
                m.check(infop, 128, true)?;
            }
            if usage != 0 {
                z.total_usage.write(&m, usage, self.timer.frequency)?;
            }
            if infop != 0 {
                m.write(infop, &encode_siginfo(task.pid_ns.vpid_of(z.pid), z.status))?;
            }
            if options & WNOWAIT == 0 {
                let child = self.zombies.swap_remove(i);
                self.reap_pid_refs(
                    &child.pid_ns,
                    child.pid,
                    child.group,
                    child.session,
                    &[[task.pid, task.tgid, task.group, task.session]],
                );
                child.pidfd_state.mark_reaped();
                runtime::unregister_tgid(child.pid);
                task.children_usage.accumulate(child.total_usage);
            }
            return Ok(Action::Return(0));
        }
        let mut children = self
            .live()
            .filter(|t| t.parent == task.tgid && matches(t.tgid, t.group, t.exit_signal))
            .peekable();
        if children.peek().is_none() {
            return Err(ECHILD);
        }
        for child in children {
            if let Some(status) = wanted.job_status(child) {
                let m = task.memory.borrow();
                if infop != 0 {
                    m.check(infop, 128, true)?;
                }
                if usage != 0 {
                    let mut total = self.group_usage(child, false);
                    total.accumulate(self.group_usage(child, true));
                    total.write(&m, usage, self.timer.frequency)?;
                }
                if infop != 0 {
                    m.write(
                        infop,
                        &encode_siginfo(task.pid_ns.vpid_of(child.tgid), status),
                    )?;
                }
                if options & WNOWAIT == 0 {
                    child.group_signals.borrow_mut().wait_status = None;
                }
                return Ok(Action::Return(0));
            }
        }
        if options & abi::WNOHANG != 0 {
            if infop != 0 {
                task.memory.borrow().write(infop, &[0u8; 128])?;
            }
            Ok(Action::Return(0))
        } else if pidfd_nonblock {
            Err(EAGAIN)
        } else {
            Ok(Action::Block(Wait::Child(wanted)))
        }
    }

    fn check_cpu_rlimit(&self, task: &Task, running: Option<&Task>) {
        let [soft, hard] = task.rlimits.borrow()[abi::RLIMIT_CPU];
        if soft == usize::MAX && hard == usize::MAX {
            return;
        }
        let mut usage = self.group_usage(task, false);
        if let Some(running) =
            running.filter(|running| running.tgid == task.tgid && running.pid != task.pid)
        {
            usage.accumulate(running.usage);
        }
        let total_ticks = u128::from(usage.user) + u128::from(usage.system);
        let hz = u128::from(self.timer.frequency.max(1));
        let reached = |seconds: u128| {
            if seconds == 0 {
                total_ticks > 0
            } else {
                total_ticks >= seconds.saturating_mul(hz)
            }
        };
        if hard != usize::MAX && reached(hard as u128) {
            let _ = task.queue_group_signal(signal::Info::kernel(abi::SIGKILL));
            return;
        }
        if soft != usize::MAX && reached(soft as u128) {
            let _ = task.queue_group_signal(signal::Info::kernel(abi::SIGXCPU));
            let next_soft = ((total_ticks / hz) as usize)
                .saturating_add(1)
                .min(hard.min(usize::MAX - 1));
            if soft < next_soft {
                task.rlimits.borrow_mut()[abi::RLIMIT_CPU][0] = next_soft;
            }
        }
    }

    fn group_usage(&self, current: &Task, children: bool) -> Usage {
        let dead = current.dead_threads.borrow();
        let mut sum = if children { dead.children } else { dead.usage };
        for t in core::iter::once(current).chain(
            self.live()
                .filter(|t| t.tgid == current.tgid && t.pid != current.pid),
        ) {
            sum.accumulate(if children { t.children_usage } else { t.usage });
        }
        sum
    }

    pub(super) fn task_cpu_clocks_ns(&self, current: &Task) -> (u64, u64) {
        self.task_cpu_clocks_ns_for_tid(current, current.pid)
    }

    pub(super) fn task_cpu_clocks_ns_for_tid(
        &self,
        current: &Task,
        owner_tid: usize,
    ) -> (u64, u64) {
        let sum = self.group_usage(current, false);
        let thread_usage = if owner_tid == current.pid {
            current.usage
        } else {
            self.live()
                .find(|t| t.pid == owner_tid && t.tgid == current.tgid)
                .map_or(Usage::default(), |t| t.usage)
        };
        (
            signal::cpu_ticks_to_ns(sum.user.saturating_add(sum.system)),
            signal::cpu_ticks_to_ns(thread_usage.user.saturating_add(thread_usage.system)),
        )
    }

    fn end_thread(&mut self, task: &Task) {
        self.release_vfork(task.pid);
        self.release_thread_words(task);
        if Rc::strong_count(&task.sem_undo_id) == 1 {
            task.ipc_ns
                .borrow_mut()
                .sysv
                .on_undo_exit(*task.sem_undo_id, task.tgid);
        }
        let final_cpu_ns =
            signal::cpu_ticks_to_ns(task.usage.user.saturating_add(task.usage.system));
        task.freeze_thread_cpu_timers(final_cpu_ns);
        if task.pid != task.tgid {
            task.pid_ns.unregister_global(task.pid);
        }
        let mut dead = task.dead_threads.borrow_mut();
        dead.usage.accumulate(task.usage);
        dead.children.accumulate(task.children_usage);
    }

    fn end_peers(&mut self, tgid: usize) {
        loop {
            let member = if let Some(task) = self.ready.remove_where(|t| t.tgid == tgid) {
                Some(task)
            } else {
                self.blocked
                    .iter()
                    .position(|(t, _)| t.tgid == tgid)
                    .map(|i| self.blocked.swap_remove(i).0)
            };
            let Some(member) = member else { break };
            self.end_thread(&member);
        }
    }

    fn is_pid_referenced(&self, global_id: usize, active: &[[usize; 4]]) -> bool {
        active.iter().any(|ids| ids.contains(&global_id))
            || self.live().any(|t| {
                t.pid == global_id
                    || t.tgid == global_id
                    || t.group == global_id
                    || t.session == global_id
            })
            || self
                .zombies
                .iter()
                .any(|z| z.pid == global_id || z.group == global_id || z.session == global_id)
    }

    fn reap_pid_refs(
        &self,
        ns: &PidNamespace,
        pid: usize,
        group: usize,
        session: usize,
        active: &[[usize; 4]],
    ) {
        for id in [pid, group, session] {
            if id != 0 && !self.is_pid_referenced(id, active) {
                ns.unregister_global(id);
                for t in self.live() {
                    t.pid_ns.unregister_global(id);
                    t.pid_ns_for_children.unregister_global(id);
                }
                for z in &self.zombies {
                    z.pid_ns.unregister_global(id);
                }
            }
        }
    }

    fn find_reaper(&self, start_parent: usize, pid_ns: &PidNamespace) -> usize {
        // 若当前命名空间的 child_reaper 已非存活任务（僵尸或已回收），沿 parent 逐级向上寻找存活命名空间。
        let mut target_ns = pid_ns;
        let ns_init = loop {
            if let Some(init) = target_ns.child_reaper_tgid()
                && self.live().any(|t| t.tgid == init)
            {
                break init;
            }
            match target_ns.parent.as_deref() {
                Some(parent_ns) => target_ns = parent_ns,
                None => break 1,
            }
        };
        let mut cur = start_parent;
        for _ in 0..1024 {
            if cur <= 1 || cur == ns_init {
                return ns_init;
            }
            // 不跨越目标 PID 命名空间边界：若当前祖先在 `target_ns` 中不可见，直接收归其存活 reaper。
            if !target_ns.is_root() && target_ns.vpid_of(cur) == 0 {
                return ns_init;
            }
            if let Some(t) = self.live().find(|t| t.tgid == cur) {
                if t.group_signals.borrow().is_child_subreaper {
                    return cur;
                }
                cur = t.parent;
            } else if let Some(z) = self.zombies.iter().find(|z| z.pid == cur) {
                cur = z.parent;
            } else {
                return ns_init;
            }
        }
        ns_init
    }

    /// 非根 PID 命名空间的 PID 1 退出时，标记命名空间死亡并对残留成员走正常 SIGKILL 退出路径，
    /// 保留父进程在命名空间之外的僵尸供外部 `wait` 观察 `WIFSIGNALED(SIGKILL)`。
    fn zap_pid_ns(&mut self, ns: &Rc<PidNamespace>, active: &[[usize; 4]]) {
        ns.mark_dead();
        loop {
            let member = if let Some(t) = self
                .ready
                .remove_where(|t| ns.is_same_or_ancestor_of(&t.pid_ns))
            {
                Some(t)
            } else {
                self.blocked
                    .iter()
                    .position(|(t, _)| ns.is_same_or_ancestor_of(&t.pid_ns))
                    .map(|i| self.blocked.swap_remove(i).0)
            };
            let Some(member) = member else { break };
            let _ = self.exit_task_with_outer(member, 9, true, active);
        }
        let parent_outside_ns = |parent_tgid: usize| {
            self.ready
                .iter()
                .chain(self.blocked.iter().map(|(t, _)| t))
                .any(|t| t.tgid == parent_tgid && !ns.is_same_or_ancestor_of(&t.pid_ns))
        };
        let mut reaped = Vec::new();
        self.zombies.retain(|z| {
            if ns.is_same_or_ancestor_of(&z.pid_ns) && !parent_outside_ns(z.parent) {
                z.pidfd_state.mark_reaped();
                runtime::unregister_tgid(z.pid);
                reaped.push((z.pid_ns.clone(), z.pid, z.group, z.session));
                false
            } else {
                true
            }
        });
        for (z_ns, z_pid, z_group, z_session) in reaped {
            self.reap_pid_refs(&z_ns, z_pid, z_group, z_session, active);
        }
    }

    fn exit_task(&mut self, task: Task, status: i32, whole_group: bool) -> Option<i32> {
        self.exit_task_with_outer(task, status, whole_group, &[])
    }

    fn exit_task_with_outer(
        &mut self,
        task: Task,
        status: i32,
        whole_group: bool,
        outer_active: &[[usize; 4]],
    ) -> Option<i32> {
        if whole_group {
            self.end_peers(task.tgid);
            runtime::cgroup_hierarchy().reset_process_threads(task.tgid);
        }
        self.end_thread(&task);
        if task.pid == task.tgid {
            task.dead_threads.borrow_mut().leader_status = Some(status);
        }
        if Rc::strong_count(&task.memory) == 1 {
            shm::ShmTable::detach_all_memory(&mut task.memory.borrow_mut(), task.tgid);
        }
        let peer = |t: &&Task| t.tgid == task.tgid;
        let survivor = self
            .ready
            .iter()
            .find(peer)
            .map(|t| (t, runtime::RUNNING))
            .or_else(|| {
                self.blocked.iter().map(|(t, _)| t).find(peer).map(|t| {
                    let state = if t.group_signals.borrow().stopped {
                        runtime::STOPPED
                    } else {
                        runtime::SLEEPING
                    };
                    (t, state)
                })
            });
        if let Some((survivor, state)) = survivor {
            runtime::remove_thread(&task, survivor, state);
        } else if Rc::strong_count(&task.memory) == 1 {
            task.memory.borrow().clear_cgroup_charged();
        } else if task.memory.borrow().cgroup_owner_tgid() == task.tgid
            && let Some(other) = self
                .live()
                .find(|t| t.tgid != task.tgid && Rc::ptr_eq(&t.memory, &task.memory))
        {
            let other_tgid = other.tgid;
            task.memory.borrow().set_cgroup_owner_tgid(other_tgid);
            runtime::cgroup_hierarchy().transfer_process_memory(task.tgid, other_tgid);
        }
        drop(task.memory);
        drop(task.fds);
        drop(task.fs_context);
        drop(task.mount_ns);
        let _ = task.files.mappings.reap();
        if survivor.is_some() {
            runtime::cgroup_hierarchy().unregister_thread(task.tgid);
            return None;
        }
        task.files.locks.release_pid(task.tgid);
        runtime::cgroup_hierarchy().unregister_process(task.tgid);
        let status = if whole_group {
            status
        } else {
            task.dead_threads.borrow().leader_status.unwrap_or(status)
        };
        if task.tgid == 1 {
            runtime::unregister_tgid(1);
            return Some(status);
        }
        let mut active_chain = outer_active.to_vec();
        active_chain.push([task.pid, task.tgid, task.group, task.session]);
        if !task.pid_ns.is_root()
            && task.pid_ns.child_reaper_tgid() == Some(task.tgid)
            && !task.pid_ns.is_dead()
        {
            self.zap_pid_ns(&task.pid_ns, &active_chain);
        }
        // 按每个子进程/僵尸自己的 PID 命名空间选取收养者；仅当子进程本身是其命名空间的
        // `child_reaper` 时，才回退到退出父进程所在命名空间。
        let reaper_of = |this: &Self, child_ns: &Rc<PidNamespace>, child_tgid: usize| -> usize {
            let ns = if !child_ns.is_root() && child_ns.child_reaper_tgid() == Some(child_tgid) {
                &task.pid_ns
            } else {
                child_ns
            };
            this.find_reaper(task.parent, ns)
        };
        let child_reapers: Vec<(usize, usize)> = self
            .live()
            .filter(|c| c.parent == task.tgid)
            .map(|c| (c.tgid, reaper_of(self, &c.pid_ns, c.tgid)))
            .collect();
        let zombie_reapers: Vec<(usize, usize)> = self
            .zombies
            .iter()
            .filter(|z| z.parent == task.tgid)
            .map(|z| (z.pid, reaper_of(self, &z.pid_ns, z.pid)))
            .collect();
        let auto_reapers: Vec<usize> = self
            .live()
            .filter(|t| t.auto_reap_children())
            .map(|t| t.tgid)
            .collect();
        for child in self
            .ready
            .iter_mut()
            .chain(self.blocked.iter_mut().map(|(t, _)| t))
        {
            if child.parent == task.tgid
                && let Some(&(_, reaper)) = child_reapers.iter().find(|(tg, _)| *tg == child.tgid)
            {
                child.parent = reaper;
                runtime::reparent(child.tgid, reaper);
                child.exit_signal = SIGCHLD;
                if child.pdeathsig > 0 {
                    let _ =
                        child.queue_group_signal(signal::Info::kernel(child.pdeathsig as usize));
                }
            }
        }
        let mut reparented_zombies = Vec::new();
        let mut auto_reaped = Vec::new();
        self.zombies.retain_mut(|z| {
            if z.parent == task.tgid
                && let Some(&(_, reaper)) = zombie_reapers.iter().find(|(pid, _)| *pid == z.pid)
            {
                z.parent = reaper;
                z.exit_signal = SIGCHLD;
                if auto_reapers.contains(&reaper) {
                    z.pidfd_state.mark_reaped();
                    runtime::unregister_tgid(z.pid);
                    auto_reaped.push((z.pid_ns.clone(), z.pid, z.group, z.session));
                    return false;
                }
                runtime::reparent(z.pid, reaper);
                reparented_zombies.push((z.pid, z.uid, z.status, reaper));
            }
            true
        });
        for (z_ns, z_pid, z_group, z_session) in auto_reaped {
            self.reap_pid_refs(&z_ns, z_pid, z_group, z_session, &active_chain);
        }
        for (zpid, zuid, zstatus, reaper) in reparented_zombies {
            if let Some(r) = self.live().find(|t| t.tgid == reaper) {
                let _ = r.queue_group_signal(signal::Info::child(
                    SIGCHLD,
                    r.pid_ns.vpid_of(zpid),
                    zuid,
                    zstatus,
                ));
            }
        }
        if task.exit_signal != 0
            && let Some(parent) = self.live().find(|t| t.tgid == task.parent)
        {
            let _ = parent.queue_group_signal(signal::Info::child(
                task.exit_signal,
                parent.pid_ns.vpid_of(task.tgid),
                task.creds.uid,
                status,
            ));
        }
        task.pidfd_state.mark_exited();
        if task.exit_signal == SIGCHLD
            && self
                .live()
                .any(|t| t.tgid == task.parent && t.auto_reap_children())
        {
            self.reap_pid_refs(
                &task.pid_ns,
                task.tgid,
                task.group,
                task.session,
                outer_active,
            );
            task.pidfd_state.mark_reaped();
            runtime::unregister_tgid(task.tgid);
            return None;
        }
        let dead = task.dead_threads.borrow();
        let usage = dead.usage;
        let mut total_usage = usage;
        total_usage.accumulate(dead.children);
        runtime::mark_zombie(task.tgid);
        self.zombies.push(Zombie {
            uid: task.creds.uid,
            pid: task.tgid,
            parent: task.parent,
            group: task.group,
            session: task.session,
            did_exec: task.did_exec,
            exit_signal: task.exit_signal,
            status,
            usage,
            total_usage,
            pid_ns: task.pid_ns,
            pidfd_state: task.pidfd_state.clone(),
            user_ns: task.user_ns.clone(),
        });
        None
    }

    pub(super) fn send_group_signal(
        &mut self,
        pgid: usize,
        sig: usize,
        running: Option<&mut Task>,
    ) {
        if pgid == 0 {
            return;
        }
        let mut sent = alloc::collections::BTreeSet::new();
        let info = signal::Info::kernel(sig);
        for t in self
            .ready
            .iter_mut()
            .chain(self.blocked.iter_mut().map(|(t, _)| t))
            .chain(running)
        {
            if t.group == pgid && sent.insert(t.tgid) {
                let _ = t.queue_group_signal(info);
            }
        }
    }

    fn poll_tty(&mut self) {
        let (pgid, sigs) = runtime::poll_tty();
        for sig in sigs {
            self.send_group_signal(pgid, sig, None);
        }
    }

    fn run(&mut self) -> Result<i32> {
        runtime::reset_tty();
        loop {
            crate::net::poll();
            self.poll_tty();
            while self.wake(None) {}
            let Some(mut task) = self.ready.pop_front() else {
                if !self.blocked.iter().any(|(task, w)| {
                    if task.group_signals.borrow().stopped {
                        task.stopped_wake_timer_deadline(|tid| self.live().any(|t| t.pid == tid))
                            .is_some()
                    } else {
                        w.external_wakeup(&task.fds)
                            || task
                                .timer_deadline(|tid| self.live().any(|t| t.pid == tid))
                                .is_some()
                    }
                }) {
                    hal::console_write_fmt(format_args!(
                        "FocOS deadlock: {} blocked tasks, no wake source\n",
                        self.blocked.len()
                    ));
                    return Err(EDEADLK);
                }
                let alarm = self
                    .blocked
                    .iter()
                    .flat_map(|(task, w)| {
                        if task.group_signals.borrow().stopped {
                            [
                                task.stopped_wake_timer_deadline(|tid| {
                                    self.live().any(|t| t.pid == tid)
                                }),
                                None,
                            ]
                        } else {
                            [
                                task.timer_deadline(|tid| self.live().any(|t| t.pid == tid)),
                                match w {
                                    Wait::Until(d, _) | Wait::SignalSet(_, _, Some(d)) => Some(*d),
                                    Wait::Futex(f) => f.deadline,
                                    Wait::Mq { deadline, .. } => *deadline,
                                    Wait::SemOp(s) => s.deadline,
                                    Wait::TimedRead { deadline, .. } => Some(*deadline),
                                    Wait::TtyRead { deadline, .. } => *deadline,
                                    Wait::Read(fd) => task
                                        .fds
                                        .get(*fd)
                                        .ok()
                                        .and_then(|f| f.timer_deadline_ticks()),
                                    Wait::Pending(Pending::Messages(m)) => m.deadline,
                                    Wait::Pending(Pending::FdRead(r)) => r.deadline(),
                                    Wait::Pending(Pending::Poll(p)) => {
                                        p.deadline_with_fds(&task.fds)
                                    }
                                    Wait::Pending(Pending::Epoll(e)) => e.deadline(),
                                    _ => None,
                                },
                            ]
                        }
                    })
                    .flatten()
                    .min();
                // 控制台使用非阻塞 SBI 读取，在下一个时钟 tick 重新检查输入。
                let next = self.timer.next_tick();
                self.timer.idle_until(alarm.unwrap_or(next).min(next));
                continue;
            };
            if matches!(task.sched_policy, SCHED_NORMAL | SCHED_BATCH)
                && task.rr_ticks <= 0
                && self.ready.has_at_or_above(task.sched_class())
            {
                task.rr_ticks = task.rr_ticks.saturating_add(self.timer.slice() as i64);
                self.ready.push_back(task);
                continue;
            }
            loop {
                task.sync_memory_limits();
                let (proc_ns, thread_ns) = self.task_cpu_clocks_ns(&task);
                let group_mask = self.group_blocked_mask(task.tgid, Some(&task));
                let updates = task.update_timer(proc_ns, thread_ns, group_mask);
                self.dispatch_timer_updates(updates, Some(&mut task));
                self.check_cpu_rlimit(&task, None);
                if let Some(status) = task.deliver_signal() {
                    if let Some(exit) = self.exit_task(task, status, true) {
                        return Ok(exit);
                    }
                    break;
                }
                self.flush_parent_notices(Some(&task));
                if task.group_signals.borrow().stopped {
                    runtime::set_task_state(&task, runtime::STOPPED);
                    self.blocked.push((task, Wait::Stopped));
                    break;
                }
                if let Some(mask) = task.restore_mask.take() {
                    task.signal_mask = mask;
                }
                let token = {
                    let mut m = task.memory.borrow_mut();
                    m.refresh_files(task.files.mappings.revision());
                    task.usage.peak_kib = task.usage.peak_kib.max(m.resident_kib());
                    m.token()
                };
                let start = hal::read_time();
                // SAFETY: task 持有根表、用户数据页和共享内核槽位，返回时已恢复内核页表。
                let event = unsafe { hal::enter_user(&mut task.context, token) };
                let trap_time = hal::read_time();
                let elapsed = trap_time.wrapping_sub(start);
                task.usage.user = task.usage.user.saturating_add(elapsed);
                let user_usec = (u128::from(elapsed) * 1_000_000
                    / u128::from(self.timer.frequency.max(1)))
                    as u64;
                runtime::cgroup_hierarchy().charge_cpu_usec(task.tgid, user_usec);
                // RR 也会频繁进入系统调用。累计这些用户态片段，避免只记最后一段。
                if task.uses_timeslice() && !matches!(event, UserEvent::Timer) {
                    task.charge_timeslice(elapsed, self.timer.slice());
                }
                match event {
                    UserEvent::Timer => {
                        self.timer.rearm();
                        self.wake(Some(&mut task));
                        let rank = task.sched_class();
                        if self.ready.has_higher_than(rank) {
                            self.preemptions += 1;
                            task.usage.involuntary += 1;
                            self.ready.push_front(task);
                            break;
                        }
                        if task.uses_timeslice() {
                            let slice = self.timer.slice();
                            task.charge_timeslice(elapsed.max(1), slice);
                            if task.rr_ticks <= 0 {
                                if self.ready.has_at_or_above(rank) {
                                    if matches!(task.sched_policy, SCHED_NORMAL | SCHED_BATCH) {
                                        task.rr_ticks = task.rr_ticks.saturating_add(slice as i64);
                                    } else {
                                        task.rr_ticks = slice as i64;
                                    }
                                    self.preemptions += 1;
                                    task.usage.involuntary += 1;
                                    self.ready.push_back(task);
                                    break;
                                }
                                task.rr_ticks = slice as i64;
                            }
                        }
                    }
                    UserEvent::Fault {
                        signal,
                        cause,
                        address,
                        instruction_page_fault,
                        load_page_fault,
                        store_page_fault,
                    } => {
                        if store_page_fault && task.memory.borrow().write_fault(address) {
                            task.usage.minor_faults += 1;
                            continue;
                        }
                        if (instruction_page_fault || load_page_fault || store_page_fault)
                            && task.memory.borrow().anon_fault(
                                address,
                                instruction_page_fault,
                                load_page_fault,
                                store_page_fault,
                            )
                        {
                            task.usage.minor_faults += 1;
                            continue;
                        }
                        let signal = if task.memory.borrow().past_file_end(address) {
                            7
                        } else {
                            signal
                        };

                        if instruction_page_fault
                            && task.memory.borrow_mut().finish_relocation(address)
                        {
                            task.usage.minor_faults += 1;
                            continue;
                        }
                        if (load_page_fault || store_page_fault)
                            && task.memory.borrow_mut().grow_stack(
                                address,
                                task.stack_limit.get()[0],
                                task.creds.euid == 0,
                                store_page_fault,
                            )
                        {
                            task.usage.minor_faults += 1;
                            continue;
                        }
                        if task.signal_action(signal as usize).handler > 1
                            && task.signal_mask & signal::bit(signal as usize) == 0
                        {
                            task.queue_thread_signal(signal::Info::fault(signal as usize, address))
                                .expect("standard fault signal");
                            continue;
                        }
                        hal::console_write_fmt(format_args!(
                            "FocOS pid={} fault={} pc={:#x} address={:#x}\n",
                            task.pid,
                            cause,
                            task.context.pc(),
                            address
                        ));
                        if let Some(exit) = self.exit_task(task, signal, true) {
                            return Ok(exit);
                        }
                        break;
                    }
                    UserEvent::Syscall { number, args } => {
                        let (r0, w0) = task.vfs().io_sectors();
                        let result = runtime::with_current_task(&mut task, |task| {
                            self.syscall(task, number, args)
                        });
                        let (r1, w1) = task.vfs().io_sectors();
                        task.usage.input_blocks = task
                            .usage
                            .input_blocks
                            .saturating_add(r1.saturating_sub(r0));
                        task.usage.output_blocks = task
                            .usage
                            .output_blocks
                            .saturating_add(w1.saturating_sub(w0));
                        let sys_elapsed = hal::read_time().wrapping_sub(trap_time);
                        task.usage.system = task.usage.system.saturating_add(sys_elapsed);
                        let sys_usec = (u128::from(sys_elapsed) * 1_000_000
                            / u128::from(self.timer.frequency.max(1)))
                            as u64;
                        runtime::cgroup_hierarchy().charge_cpu_usec(task.tgid, sys_usec);
                        let (proc_ns, thread_ns) = self.task_cpu_clocks_ns(&task);
                        let group_mask = self.group_blocked_mask(task.tgid, Some(&task));
                        let updates = task.update_timer(proc_ns, thread_ns, group_mask);
                        self.dispatch_timer_updates(updates, Some(&mut task));
                        self.check_cpu_rlimit(&task, None);
                        if self.trace {
                            match &result {
                                Err(e) => hal::console_write_fmt(format_args!(
                                    "pid={} sys={} a0={:#x} err={}\n",
                                    task.pid, number, args[0], e
                                )),
                                Ok(Action::Return(n)) => hal::console_write_fmt(format_args!(
                                    "pid={} sys={} -> {:#x}\n",
                                    task.pid, number, n
                                )),
                                _ => {}
                            }
                        }
                        match result {
                            Err(e) => task.finish(-e),
                            Ok(Action::Return(value)) => task.finish(value as isize),
                            Ok(Action::Restored) => {}
                            Ok(Action::Exec) => {
                                self.release_vfork(task.pid);
                            }
                            Ok(Action::Yield) => {
                                task.finish(0);
                                task.rr_ticks = self.timer.slice() as i64;
                                self.wake(Some(&mut task));
                                task.usage.voluntary +=
                                    u64::from(self.ready.has_at_or_above(task.sched_class()));
                                self.ready.push_back(task);
                                break;
                            }
                            Ok(Action::Block(wait)) => {
                                task.usage.voluntary += 1;
                                if let Wait::Vfork(pid) = wait {
                                    task.finish(task.pid_ns.vpid_of(pid) as isize);
                                }
                                runtime::set_task_state(&task, runtime::SLEEPING);
                                self.blocked.push((task, wait));
                                while self.wake(None) {}
                                break;
                            }
                            Ok(action @ (Action::Exit(_) | Action::ExitThread(_))) => {
                                let (status, whole) = match action {
                                    Action::Exit(status) => (status, true),
                                    Action::ExitThread(status) => (status, false),
                                    _ => unreachable!(),
                                };
                                if let Some(exit) = self.exit_task(task, status, whole) {
                                    return Ok(exit);
                                }
                                break;
                            }
                        }
                        while self.wake(Some(&mut task)) {}
                        if self.ready.has_higher_than(task.sched_class()) {
                            self.preemptions += 1;
                            task.usage.involuntary += 1;
                            self.ready.push_front(task);
                            break;
                        }
                    }
                }
            }
        }
    }
}

struct Program {
    memory: Memory,
    context: UserContext,
    exe_file: Arc<OpenFileDescription>,
    comm: [u8; 16],
    creds: Creds,
    dumpable: u8,
}

fn executable_comm(path: &str) -> [u8; 16] {
    let mut comm = [0; 16];
    let name = path.rsplit('/').next().unwrap_or(path).as_bytes();
    let len = name.len().min(comm.len() - 1);
    comm[..len].copy_from_slice(&name[..len]);
    comm
}

fn load_program(
    fs: &BootVolume,
    (mut executable_fs, mut base, path): (&BootVolume, PathBase<'_>, &str),
    mut argv: Vec<Vec<u8>>,
    env: &[Vec<u8>],
    stack_limit: usize,
    (caller_creds, no_new_privs, user_ns): (&Creds, bool, &UserNamespace),
) -> Result<Program> {
    let comm = executable_comm(path);
    let mut name = path.to_string();
    for _ in 0..4 {
        let file = executable_fs.executable_at(base, &name, caller_creds)?;
        let mut prefix = [0u8; 256];
        let len = file.info.size.min(prefix.len() as u64) as usize;
        let bytes = &mut prefix[..len];
        file.read_exact_at(0, bytes)?;
        if !bytes.starts_with(b"#!") {
            let (creds, dumpable) =
                caller_creds.exec_transition(&file.info, no_new_privs, file.is_nosuid(), user_ns);
            let (memory, context) = Memory::load(
                fs,
                &name,
                &file,
                &argv,
                env,
                stack_limit,
                (caller_creds, &creds),
                user_ns,
            )?;
            return Ok(Program {
                memory,
                context,
                exe_file: file.description(),
                comm,
                creds,
                dumpable,
            });
        }
        caller_creds
            .fs_creds()
            .check_access(&file.info, MAY_READ)
            .map_err(FsError::to_errno)?;
        let end = bytes
            .iter()
            .position(|b| *b == b'\n')
            .or_else(|| (file.info.size <= 256).then_some(len))
            .ok_or(ENOEXEC)?;
        let line = bytes[2..end].trim_ascii();
        let split = line
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(line.len());
        let interp = core::str::from_utf8(&line[..split]).map_err(|_| ENOEXEC)?;
        let option = line[split..].trim_ascii();
        if !interp.starts_with('/') {
            return Err(ENOEXEC);
        }
        let mut args = vec![interp.as_bytes().to_vec()];
        if !option.is_empty() {
            args.push(option.to_vec());
        }
        args.push(name.into_bytes());
        args.extend(argv.into_iter().skip(1));
        name = interp.to_string();
        base = PathBase::Root;
        executable_fs = fs;
        argv = args;
    }
    Err(40)
}

/// 在启动文件源上运行真正的 PID 1，返回 Linux wait 状态。所有任务退出后回收其页。
///
/// # Safety
/// 仅限单 hart，调用前必须安装异常向量、初始化内核页表、关闭本核中断并独占时钟。
pub unsafe fn run(
    vfs: Vfs,
    program: &str,
    argv: Vec<String>,
    cwd: &str,
    frequency: u64,
    trace: bool,
) -> Result<i32> {
    let before = mm::available_frames() + mm::tmpfs_allocated_frames();
    let env = vec![
        format!("PATH={cwd}:/bin:/usr/bin").into_bytes(),
        format!("PWD={cwd}").into_bytes(),
        b"HOME=/".to_vec(),
    ];
    let volume = BootVolume::new(vfs);
    let mount_ns = volume.vfs.namespace().clone();
    let root_user_ns = UserNamespace::root();
    let Program {
        mut memory,
        context,
        exe_file,
        comm,
        creds,
        dumpable,
    } = load_program(
        &volume,
        (&volume, PathBase::Root, program),
        argv.into_iter().map(String::into_bytes).collect(),
        &env,
        memory::STACK_CAPACITY,
        (&Creds::default(), false, &root_user_ns),
    )?;
    let init_stack_limit = Rc::new(Cell::new([memory::STACK_CAPACITY; 2]));
    memory.set_stack_limit(init_stack_limit.clone());
    let mut limits = [[usize::MAX; 2]; 16];
    limits[abi::RLIMIT_STACK] = [memory::STACK_CAPACITY; 2];
    limits[abi::RLIMIT_NOFILE] = [fd::FD_LIMIT; 2];
    limits[abi::RLIMIT_NICE] = [0; 2];
    limits[abi::RLIMIT_RTPRIO] = [0; 2];
    let init_rlimits = Rc::new(RefCell::new(limits));
    memory.set_rlimits(init_rlimits.clone());
    memory.set_privileged(creds.euid == 0);
    memory.set_cgroup_owner_tgid(1);
    let files = volume.files.clone();
    let fds = Fds::stdio(&volume)?;
    let cwd = volume.open(cwd, OpenFlags::DIRECTORY, 0)?;
    drop(volume);
    runtime::clear_tgids();
    runtime::cgroup_hierarchy().reset();
    let _ = runtime::cgroup_hierarchy().try_register_process(1, None);
    let mut sched = Scheduler {
        async_files: BTreeMap::new(),
        timer: Timer::start(frequency),
        ready: RunQueue::new(),
        blocked: Vec::new(),
        zombies: Vec::new(),
        next_pid: 2,
        preemptions: 0,
        trace,
    };
    let root_pid_ns = PidNamespace::root();
    let init = Task {
        cgroup_root: None,
        pid: 1,
        tgid: 1,
        parent: 0,
        group: 1,
        session: 1,
        has_ctty: true,
        tty_read_expired: false,
        creds,
        did_exec: true,
        exit_signal: SIGCHLD,
        files: files.clone(),
        mount_ns,
        pid_ns: root_pid_ns.clone(),
        pid_ns_for_children: root_pid_ns,
        user_ns: root_user_ns.clone(),
        uts_ns: Rc::new(RefCell::new(UtsNamespace::new_in(root_user_ns))),
        ipc_ns: Rc::new(RefCell::new(IpcNamespace::default())),
        net_ns: Rc::new(NetNamespace::root()),
        context,
        memory: Rc::new(RefCell::new(memory)),
        fds,
        fs_context: Rc::new(RefCell::new(FsContext {
            root: None,
            cwd,
            umask: 0o022,
        })),
        dead_threads: Rc::default(),
        stack_limit: init_stack_limit,
        rlimits: init_rlimits,
        robust_list: 0,
        clear_tid: 0,
        signal_mask: 0,
        signal_actions: Rc::default(),
        group_signals: Rc::default(),
        pidfd_state: fd::PidFdState::new(1),
        pending: signal::Signals::default(),
        claimed: None,
        restore_mask: None,
        altstack: [0, 2, 0],
        sched_policy: SCHED_NORMAL,
        sched_priority: 0,
        nice: 0,
        sched_deadline_params: [0; 3],
        sched_reset_on_fork: false,
        rr_ticks: sched.timer.slice() as i64,
        comm,
        exe_file,
        pdeathsig: 0,
        dumpable,
        no_new_privs: false,
        personality: 0,
        ioprio: 0,
        timer_slack_ns: 50_000,
        default_timer_slack_ns: 50_000,
        io_context: Rc::new(()),
        sem_undo_id: Rc::new(1),
        usage: Usage::default(),
        children_usage: Usage::default(),
    };
    runtime::register_task(&init);
    sched.ready.push_back(init);
    let result = sched.run();
    sched.timer.stop();
    let reaped_bg = sched.ready.len() + sched.blocked.len();
    let ready = core::iter::from_fn(|| sched.ready.pop_front());
    for task in ready.chain(sched.blocked.drain(..).map(|(task, _)| task)) {
        if Rc::strong_count(&task.memory) == 1 {
            shm::ShmTable::detach_all_memory(&mut task.memory.borrow_mut(), task.tgid);
        }
    }
    sched.zombies.clear();
    if reaped_bg > 0 {
        hal::console_write_fmt(format_args!(
            "FocOS cleanup: reaped {reaped_bg} background tasks\n"
        ));
    }
    hal::console_write_fmt(format_args!(
        "FocOS tasks: preemptions={}\n",
        sched.preemptions
    ));
    drop(sched);
    runtime::clear_tgids();
    runtime::cgroup_hierarchy().reset();
    let reap_result = files.mappings.reap();
    files.locks.clear_all();
    files.flocks.clear_all();
    if let Err(errno) = reap_result {
        hal::console_write_fmt(format_args!(
            "FocOS cleanup: file mapping reap failed errno={errno}\n"
        ));
    }
    let after = mm::available_frames() + mm::tmpfs_allocated_frames();
    if before != after {
        hal::console_write_fmt(format_args!(
            "FocOS cleanup: frame leak before={before} after={after}\n"
        ));
    }
    if before != after || reap_result.is_err() {
        return Err(FsError::Busy.to_errno());
    }
    result
}
