//! 架构无关、零 `unsafe` 的 Linux cgroup v2 统一层级文件系统（`CgroupFs`）。
//!
//! 支持 `pids`、`memory`、`cpu` 三个核心控制器：
//! - 目录即 cgroup 节点（`mkdir` 创建子组、`rmdir` 删除空且无存活进程的子组）；
//! - 统一暴露 `cgroup.{controllers,subtree_control,procs,events,type}`、
//!   `pids.{current,max}`、`memory.{current,max}` 与 `cpu.{max,stat}`；
//! - 同一 `Arc<CgroupHierarchy>` 跨挂载共享并与进程调度器/内存分配器联动。

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;
use spin::Mutex;

use super::{DirEntry, Filesystem, FsStats, Metadata, NodeKind};
use crate::fs::error::FsError;

/// Linux `CGROUP2_SUPER_MAGIC`。
pub const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;

pub const CTRL_PIDS: u8 = 1 << 0;
pub const CTRL_MEMORY: u8 = 1 << 1;
pub const CTRL_CPU: u8 = 1 << 2;
const CTRL_CPUSET: u8 = 1 << 3;
pub const CTRL_ALL: u8 = CTRL_CPUSET | CTRL_PIDS | CTRL_MEMORY | CTRL_CPU;

const ROOT_DIR_INO: u64 = 1;
const FILE_INO_FLAG: u64 = 1u64 << 63;
const FILE_TAG_MASK: u64 = 0xff;
const FILE_SHIFT: u32 = 8;

const TAG_CONTROLLERS: u64 = 1;
const TAG_SUBTREE_CONTROL: u64 = 2;
const TAG_PROCS: u64 = 3;
const TAG_EVENTS: u64 = 4;
const TAG_TYPE: u64 = 5;
const TAG_PIDS_CURRENT: u64 = 6;
const TAG_PIDS_MAX: u64 = 7;
const TAG_MEMORY_CURRENT: u64 = 8;
const TAG_MEMORY_MAX: u64 = 9;
const TAG_CPU_MAX: u64 = 10;
const TAG_CPU_STAT: u64 = 11;

const TAG_KILL: u64 = 12;
const TAG_CPUS: u64 = 13;
const TAG_MEMS: u64 = 14;
const TAG_CPUS_EFFECTIVE: u64 = 15;
const TAG_MEMS_EFFECTIVE: u64 = 16;
const MAX_CGROUP_NODES: usize = 512;

/// 进程层回调接口，用于 `cgroup.procs` 解析 `0`（当前进程）、校验目标 TGID 存活与 LCA 写权限。
pub trait CgroupTaskBridge: Send + Sync {
    fn kill_processes(&self, _targets: &[usize]) -> Result<(), FsError> {
        Err(FsError::PermissionDenied)
    }
    fn opener_root(&self) -> Option<u64> {
        None
    }
    fn current_tgid(&self) -> Option<usize>;
    fn tgid_exists(&self, tgid: usize) -> bool;
    /// 将调用者 PID 命名空间内的局部 PID 翻译为全局 TGID。
    fn resolve_pid(&self, pid: usize) -> Option<usize> {
        Some(pid)
    }
    /// 将全局 TGID 翻译为调用者 PID 命名空间内的局部 PID（不可见时返 `None`）。
    fn format_pid(&self, global_tgid: usize) -> Option<usize> {
        Some(global_tgid)
    }
    /// 返回打开文件时的 `(FsCreds, has_cap_sys_admin)`，供 `cgroup.procs` LCA 委派权限校验。
    fn current_fs_creds(&self) -> Option<(super::FsCreds, bool)> {
        None
    }
    /// 校验打开者是否有权迁移目标进程 `tgid`（对齐 Linux `cgroup_procs_write_permission`）。
    fn can_move_target(&self, _tgid: usize) -> Result<(), FsError> {
        Ok(())
    }
}

struct NoopTaskBridge;
impl CgroupTaskBridge for NoopTaskBridge {
    fn current_tgid(&self) -> Option<usize> {
        None
    }
    fn tgid_exists(&self, _tgid: usize) -> bool {
        true
    }
}

struct CgroupNode {
    parent: Option<u64>,
    name: String,
    children: BTreeMap<String, u64>,
    controllers_available: u8,
    subtree_control: u8,
    procs: BTreeSet<usize>,
    pids_max: Option<usize>,
    memory_max: Option<u64>,
    memory_current: u64,
    cpu_max_quota_us: Option<u64>,
    cpu_max_period_us: u64,
    cpuset: [bool; 2],
    cpu_usage_usec: u64,
    /// `mkdir` 创建节点时的初始属主，用作未单独 `chown` 的控制文件默认属主（不随目录 `chown` 变动）。
    default_owner: (u32, u32),
    owner: BTreeMap<u64, (u32, u32)>,
    modes: BTreeMap<u64, u16>,
}

impl CgroupNode {
    fn new(parent: Option<u64>, name: String, available: u8) -> Self {
        Self {
            parent,
            name,
            children: BTreeMap::new(),
            controllers_available: available,
            subtree_control: 0,
            procs: BTreeSet::new(),
            pids_max: None,
            memory_max: None,
            memory_current: 0,
            cpu_max_quota_us: None,
            cpu_max_period_us: 100_000,
            cpuset: [false; 2],
            cpu_usage_usec: 0,
            default_owner: (0, 0),
            owner: BTreeMap::new(),
            modes: BTreeMap::new(),
        }
    }
}

struct HierarchyInner {
    next_ino: u64,
    nodes: BTreeMap<u64, CgroupNode>,
    /// 记录已被 `rmdir` 删除的节点的父节点，以便被用作 `cgroup_root` 的已删节点仍可回溯至根。
    removed_parents: BTreeMap<u64, u64>,
    proc_to_node: BTreeMap<usize, u64>,
    proc_threads: BTreeMap<usize, usize>,
    proc_memory: BTreeMap<usize, u64>,
}

impl HierarchyInner {
    fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(ROOT_DIR_INO, CgroupNode::new(None, String::new(), CTRL_ALL));
        Self {
            next_ino: ROOT_DIR_INO + 1,
            nodes,
            removed_parents: BTreeMap::new(),
            proc_to_node: BTreeMap::new(),
            proc_threads: BTreeMap::new(),
            proc_memory: BTreeMap::new(),
        }
    }

    fn ancestors(&self, mut dir_ino: u64) -> Vec<u64> {
        let mut out = Vec::new();
        while let Some(node) = self.nodes.get(&dir_ino) {
            out.push(dir_ino);
            let Some(p) = node.parent else { break };
            dir_ino = p;
        }
        out
    }

    fn ancestors_with_removed(&self, mut dir_ino: u64) -> Vec<u64> {
        let mut out = Vec::new();
        let mut guard = 0usize;
        while guard <= MAX_CGROUP_NODES + 2 {
            guard += 1;
            if let Some(node) = self.nodes.get(&dir_ino) {
                out.push(dir_ino);
                let Some(p) = node.parent else { break };
                dir_ino = p;
            } else if let Some(&p) = self.removed_parents.get(&dir_ino) {
                out.push(dir_ino);
                dir_ino = p;
            } else {
                break;
            }
        }
        if out.is_empty() {
            out.push(ROOT_DIR_INO);
        }
        out
    }

    fn subtree_pids_count(&self, dir_ino: u64) -> usize {
        let Some(node) = self.nodes.get(&dir_ino) else {
            return 0;
        };
        let mut total: usize = node
            .procs
            .iter()
            .map(|tgid| self.proc_threads.get(tgid).copied().unwrap_or(1))
            .sum();
        for &child in node.children.values() {
            total = total.saturating_add(self.subtree_pids_count(child));
        }
        total
    }

    fn subtree_memory_bytes(&self, dir_ino: u64) -> u64 {
        let Some(node) = self.nodes.get(&dir_ino) else {
            return 0;
        };
        let mut total = node.memory_current;
        for &child in node.children.values() {
            total = total.saturating_add(self.subtree_memory_bytes(child));
        }
        total
    }

    fn subtree_cpu_usec(&self, dir_ino: u64) -> u64 {
        let Some(node) = self.nodes.get(&dir_ino) else {
            return 0;
        };
        let mut total = node.cpu_usage_usec;
        for &child in node.children.values() {
            total = total.saturating_add(self.subtree_cpu_usec(child));
        }
        total
    }

    fn path_of_node(&self, dir_ino: u64) -> String {
        let mut parts = Vec::new();
        let mut cur = dir_ino;
        while let Some(node) = self.nodes.get(&cur) {
            if let Some(p) = node.parent {
                parts.push(node.name.as_str());
                cur = p;
            } else {
                break;
            }
        }

        if parts.is_empty() {
            return String::from("/");
        }
        let mut out = String::new();
        for part in parts.into_iter().rev() {
            out.push('/');
            out.push_str(part);
        }
        out
    }
}

/// 跨挂载共享的 cgroup v2 层级状态（供 `CgroupFs` 与进程调度器共用）。
pub struct CgroupHierarchy {
    inner: Mutex<HierarchyInner>,
    bridge: Arc<dyn CgroupTaskBridge>,
}

impl Default for CgroupHierarchy {
    fn default() -> Self {
        Self::new(Arc::new(NoopTaskBridge))
    }
}

impl CgroupHierarchy {
    pub fn new(bridge: Arc<dyn CgroupTaskBridge>) -> Self {
        Self {
            inner: Mutex::new(HierarchyInner::new()),
            bridge,
        }
    }

    /// 清空并重置层级（供测试重启 init 环境时复用）。
    pub fn reset(&self) {
        *self.inner.lock() = HierarchyInner::new();
    }

    /// 登记新进程（`parent_tgid` 为 `None` 时归入根 cgroup）；若任一祖先超出 `pids.max` 则返 `FsError::WouldBlock`。
    pub fn try_register_process(
        &self,
        tgid: usize,
        parent_tgid: Option<usize>,
    ) -> Result<(), FsError> {
        let mut inner = self.inner.lock();
        let target_ino = parent_tgid
            .and_then(|p| inner.proc_to_node.get(&p).copied())
            .filter(|ino| inner.nodes.contains_key(ino))
            .unwrap_or(ROOT_DIR_INO);
        for anc in inner.ancestors(target_ino) {
            if let Some(node) = inner.nodes.get(&anc)
                && node.controllers_available & CTRL_PIDS != 0
                && let Some(limit) = node.pids_max
                && inner.subtree_pids_count(anc) >= limit
            {
                return Err(FsError::WouldBlock);
            }
        }
        if let Some(node) = inner.nodes.get_mut(&target_ino) {
            node.procs.insert(tgid);
        }
        inner.proc_to_node.insert(tgid, target_ino);
        inner.proc_threads.insert(tgid, 1);
        Ok(())
    }

    /// 登记同线程组的新线程（`CLONE_THREAD`），受任一祖先 `pids.max` 约束。
    pub fn try_register_thread(&self, tgid: usize) -> Result<(), FsError> {
        let mut inner = self.inner.lock();
        let target_ino = inner
            .proc_to_node
            .get(&tgid)
            .copied()
            .filter(|ino| inner.nodes.contains_key(ino))
            .unwrap_or(ROOT_DIR_INO);
        for anc in inner.ancestors(target_ino) {
            if let Some(node) = inner.nodes.get(&anc)
                && node.controllers_available & CTRL_PIDS != 0
                && let Some(limit) = node.pids_max
                && inner.subtree_pids_count(anc) >= limit
            {
                return Err(FsError::WouldBlock);
            }
        }
        let count = inner.proc_threads.entry(tgid).or_insert(1);
        *count = count.saturating_add(1);
        Ok(())
    }

    pub fn unregister_thread(&self, tgid: usize) {
        let mut inner = self.inner.lock();
        if let Some(count) = inner.proc_threads.get_mut(&tgid)
            && *count > 1
        {
            *count -= 1;
        }
    }

    pub fn reset_process_threads(&self, tgid: usize) {
        let mut inner = self.inner.lock();
        if inner.proc_to_node.contains_key(&tgid) {
            inner.proc_threads.insert(tgid, 1);
        }
    }

    pub fn unregister_process(&self, tgid: usize) {
        let mut inner = self.inner.lock();
        let mem = inner.proc_memory.remove(&tgid).unwrap_or(0);
        inner.proc_threads.remove(&tgid);
        if let Some(ino) = inner.proc_to_node.remove(&tgid)
            && let Some(node) = inner.nodes.get_mut(&ino)
        {
            node.procs.remove(&tgid);
            node.memory_current = node.memory_current.saturating_sub(mem);
        }
    }

    /// 将共享地址空间的匿名内存记账从退出属主转移给仍在存活的 `CLONE_VM` 共享者。
    pub fn transfer_process_memory(&self, from_tgid: usize, to_tgid: usize) {
        if from_tgid == to_tgid {
            return;
        }
        let mut inner = self.inner.lock();
        let mem = inner.proc_memory.remove(&from_tgid).unwrap_or(0);
        if mem == 0 {
            return;
        }
        let old_ino = inner
            .proc_to_node
            .get(&from_tgid)
            .copied()
            .filter(|ino| inner.nodes.contains_key(ino))
            .unwrap_or(ROOT_DIR_INO);
        let new_ino = inner
            .proc_to_node
            .get(&to_tgid)
            .copied()
            .filter(|ino| inner.nodes.contains_key(ino))
            .unwrap_or(ROOT_DIR_INO);
        if old_ino != new_ino {
            if let Some(old) = inner.nodes.get_mut(&old_ino) {
                old.memory_current = old.memory_current.saturating_sub(mem);
            }
            if let Some(dst) = inner.nodes.get_mut(&new_ino) {
                dst.memory_current = dst.memory_current.saturating_add(mem);
            }
        }
        let entry = inner.proc_memory.entry(to_tgid).or_insert(0);
        *entry = entry.saturating_add(mem);
    }

    pub fn move_process(&self, tgid: usize, target_dir_ino: u64) -> Result<(), FsError> {
        let mut inner = self.inner.lock();
        let dst_subtree_ctrl = inner
            .nodes
            .get(&target_dir_ino)
            .ok_or(FsError::NotFound)?
            .subtree_control;
        let old_ino = inner
            .proc_to_node
            .get(&tgid)
            .copied()
            .ok_or(FsError::NoSuchProcess)?;
        // Linux `cgroup_procs_write_permission`：非特权调用者只能迁移与自身 euid 匹配的进程（uid/suid）。
        // 打开者必须能在自己的 cgroup 命名空间中看到迁移两端。
        if let Some(root) = self.bridge.opener_root()
            && (!inner.ancestors(old_ino).contains(&root)
                || !inner.ancestors(target_dir_ino).contains(&root))
        {
            return Err(FsError::NotFound);
        }
        self.bridge.can_move_target(tgid)?;
        if old_ino == target_dir_ino {
            return Ok(());
        }
        // Linux cgroup v2 委派校验：非特权迁移进程必须同时对源与目标最低公共祖先（LCA）的 cgroup.procs 具备写权限。
        if let Some((creds, has_sys_admin)) = self.bridge.current_fs_creds()
            && !has_sys_admin
        {
            let old_anc = inner.ancestors(old_ino);
            let dst_anc = inner.ancestors(target_dir_ino);
            let lca = dst_anc
                .into_iter()
                .find(|ino| old_anc.contains(ino))
                .unwrap_or(ROOT_DIR_INO);
            if let Some(lca_node) = inner.nodes.get(&lca) {
                let (uid, gid) = lca_node
                    .owner
                    .get(&TAG_PROCS)
                    .copied()
                    .unwrap_or(lca_node.default_owner);
                let mode = lca_node.modes.get(&TAG_PROCS).copied().unwrap_or(0o100644);
                let mut meta = CgroupFs::meta(
                    CgroupFs::encode_file_ino(lca, TAG_PROCS),
                    NodeKind::RegularFile,
                    mode,
                    1,
                    0,
                );
                meta.uid = uid;
                meta.gid = gid;
                creds.check_access(&meta, super::MAY_WRITE)?;
            }
        }
        // Linux cgroup v2 "无内部进程"约束：非根 cgroup 启用了 subtree_control 时禁止迁入进程。
        if target_dir_ino != ROOT_DIR_INO && dst_subtree_ctrl != 0 {
            return Err(FsError::Busy);
        }
        let mem = inner.proc_memory.get(&tgid).copied().unwrap_or(0);
        if let Some(old) = inner.nodes.get_mut(&old_ino) {
            old.procs.remove(&tgid);
            old.memory_current = old.memory_current.saturating_sub(mem);
        }
        if let Some(dst) = inner.nodes.get_mut(&target_dir_ino) {
            dst.procs.insert(tgid);
            dst.memory_current = dst.memory_current.saturating_add(mem);
        }
        inner.proc_to_node.insert(tgid, target_dir_ino);
        Ok(())
    }

    /// 为进程所在 cgroup 扣减/退还内存配额；超出任一祖先 `memory.max` 时返回 `FsError::NoMemory`。
    pub fn try_charge_memory(&self, tgid: usize, delta_bytes: i64) -> Result<(), FsError> {
        if delta_bytes == 0 {
            return Ok(());
        }
        let mut inner = self.inner.lock();
        let node_ino = inner
            .proc_to_node
            .get(&tgid)
            .copied()
            .filter(|ino| inner.nodes.contains_key(ino))
            .unwrap_or(ROOT_DIR_INO);
        if delta_bytes > 0 {
            let add = delta_bytes as u64;
            for anc in inner.ancestors(node_ino) {
                if let Some(node) = inner.nodes.get(&anc)
                    && node.controllers_available & CTRL_MEMORY != 0
                    && let Some(limit) = node.memory_max
                    && inner.subtree_memory_bytes(anc).saturating_add(add) > limit
                {
                    return Err(FsError::NoMemory);
                }
            }
            if let Some(node) = inner.nodes.get_mut(&node_ino) {
                node.memory_current = node.memory_current.saturating_add(add);
            }
            let entry = inner.proc_memory.entry(tgid).or_insert(0);
            *entry = entry.saturating_add(add);
        } else {
            let cur = inner.proc_memory.get(&tgid).copied().unwrap_or(0);
            let sub = delta_bytes.unsigned_abs().min(cur);
            if sub > 0 {
                if let Some(node) = inner.nodes.get_mut(&node_ino) {
                    node.memory_current = node.memory_current.saturating_sub(sub);
                }
                if let Some(entry) = inner.proc_memory.get_mut(&tgid) {
                    *entry = entry.saturating_sub(sub);
                }
            }
        }
        Ok(())
    }

    pub fn charge_cpu_usec(&self, tgid: usize, delta_usec: u64) {
        if delta_usec == 0 {
            return;
        }
        let mut inner = self.inner.lock();
        let node_ino = inner
            .proc_to_node
            .get(&tgid)
            .copied()
            .filter(|ino| inner.nodes.contains_key(ino))
            .unwrap_or(ROOT_DIR_INO);
        if let Some(node) = inner.nodes.get_mut(&node_ino) {
            node.cpu_usage_usec = node.cpu_usage_usec.saturating_add(delta_usec);
        }
    }

    pub fn process_node(&self, tgid: usize) -> u64 {
        self.inner
            .lock()
            .proc_to_node
            .get(&tgid)
            .copied()
            .unwrap_or(ROOT_DIR_INO)
    }

    pub fn relative_path(&self, tgid: usize, root: u64) -> String {
        let inner = self.inner.lock();
        let target = inner
            .proc_to_node
            .get(&tgid)
            .copied()
            .filter(|ino| inner.nodes.contains_key(ino))
            .unwrap_or(ROOT_DIR_INO);
        let mut src = inner.ancestors_with_removed(root);
        let mut dst = inner.ancestors_with_removed(target);
        while !src.is_empty() && src.last() == dst.last() {
            src.pop();
            dst.pop();
        }
        let mut parts = vec![".."; src.len()];
        for id in dst.into_iter().rev() {
            if id != ROOT_DIR_INO
                && let Some(node) = inner.nodes.get(&id)
            {
                parts.push(node.name.as_str())
            }
        }
        format!("/{}", parts.join("/"))
    }
    pub fn path_of_process(&self, tgid: usize) -> String {
        let inner = self.inner.lock();
        let ino = inner
            .proc_to_node
            .get(&tgid)
            .copied()
            .filter(|i| inner.nodes.contains_key(i))
            .unwrap_or(ROOT_DIR_INO);
        inner.path_of_node(ino)
    }

    pub fn cgroup_count(&self) -> usize {
        self.inner.lock().nodes.len()
    }
}

/// cgroup v2 虚拟文件系统实例。
pub struct CgroupFs {
    hierarchy: Arc<CgroupHierarchy>,
}

impl CgroupFs {
    pub fn new(hierarchy: Arc<CgroupHierarchy>) -> Arc<Self> {
        Arc::new(Self { hierarchy })
    }

    fn encode_file_ino(dir_ino: u64, tag: u64) -> u64 {
        FILE_INO_FLAG | ((dir_ino & 0x00ff_ffff_ffff_ffff) << FILE_SHIFT) | (tag & FILE_TAG_MASK)
    }

    fn decode_ino(ino: u64) -> (u64, u64) {
        if ino & FILE_INO_FLAG != 0 {
            let body = ino & !FILE_INO_FLAG;
            (body >> FILE_SHIFT, body & FILE_TAG_MASK)
        } else {
            (ino, 0)
        }
    }

    fn format_controllers(mask: u8) -> String {
        let mut parts = Vec::new();
        if mask & CTRL_PIDS != 0 {
            parts.push("pids");
        }
        if mask & CTRL_MEMORY != 0 {
            parts.push("memory");
        }
        if mask & CTRL_CPU != 0 {
            parts.push("cpu");
        }
        if mask & CTRL_CPUSET != 0 {
            parts.push("cpuset");
        }
        if parts.is_empty() {
            String::from("\n")
        } else {
            format!("{}\n", parts.join(" "))
        }
    }

    fn file_mode(tag: u64) -> u16 {
        match tag {
            TAG_CONTROLLERS | TAG_EVENTS | TAG_TYPE | TAG_PIDS_CURRENT | TAG_MEMORY_CURRENT
            | TAG_CPU_STAT => 0o100444,
            TAG_KILL => 0o100200,
            TAG_CPUS | TAG_MEMS | TAG_SUBTREE_CONTROL | TAG_PROCS | TAG_PIDS_MAX
            | TAG_MEMORY_MAX | TAG_CPU_MAX => 0o100644,
            _ => 0o100444,
        }
    }

    fn control_files(is_root: bool, available: u8) -> Vec<(&'static str, u64)> {
        let mut files = vec![
            ("cgroup.controllers", TAG_CONTROLLERS),
            ("cgroup.subtree_control", TAG_SUBTREE_CONTROL),
            ("cgroup.procs", TAG_PROCS),
            ("cgroup.events", TAG_EVENTS),
            ("cgroup.type", TAG_TYPE),
            ("cpu.stat", TAG_CPU_STAT),
        ];
        if available & CTRL_CPUSET != 0 {
            files.extend([
                ("cpuset.cpus.effective", TAG_CPUS_EFFECTIVE),
                ("cpuset.mems.effective", TAG_MEMS_EFFECTIVE),
            ]);
            if !is_root {
                files.extend([("cpuset.cpus", TAG_CPUS), ("cpuset.mems", TAG_MEMS)]);
            }
        }
        if !is_root {
            files.push(("cgroup.kill", TAG_KILL));
            if available & CTRL_PIDS != 0 {
                files.push(("pids.current", TAG_PIDS_CURRENT));
                files.push(("pids.max", TAG_PIDS_MAX));
            }
            if available & CTRL_MEMORY != 0 {
                files.push(("memory.current", TAG_MEMORY_CURRENT));
                files.push(("memory.max", TAG_MEMORY_MAX));
            }
            if available & CTRL_CPU != 0 {
                files.push(("cpu.max", TAG_CPU_MAX));
            }
        }
        files
    }

    fn meta(ino: u64, kind: NodeKind, mode: u16, nlink: u16, size: u64) -> Metadata {
        Metadata {
            dev: 5,
            ino,
            kind,
            mode,
            rdev: 0,
            uid: 0,
            gid: 0,
            nlink,
            size,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        }
    }

    fn render_file(&self, dir_ino: u64, tag: u64) -> Result<String, FsError> {
        let inner = self.hierarchy.inner.lock();
        let node = inner.nodes.get(&dir_ino).ok_or(FsError::NotFound)?;
        let is_root = node.parent.is_none();
        match tag {
            TAG_CONTROLLERS => Ok(Self::format_controllers(node.controllers_available)),
            TAG_SUBTREE_CONTROL => Ok(Self::format_controllers(node.subtree_control)),
            TAG_PROCS => {
                let mut out = String::new();
                for &pid in &node.procs {
                    if let Some(vpid) = self.hierarchy.bridge.format_pid(pid) {
                        let _ = writeln!(out, "{vpid}");
                    }
                }
                Ok(out)
            }
            TAG_EVENTS => {
                let populated = usize::from(inner.subtree_pids_count(dir_ino) > 0);
                Ok(format!("populated {populated}\nfrozen 0\n"))
            }
            TAG_TYPE => Ok(String::from("domain\n")),
            TAG_CPUS_EFFECTIVE | TAG_MEMS_EFFECTIVE
                if node.controllers_available & CTRL_CPUSET != 0 =>
            {
                Ok(String::from("0\n"))
            }
            TAG_CPUS | TAG_MEMS if !is_root && node.controllers_available & CTRL_CPUSET != 0 => {
                Ok(String::from(if node.cpuset[(tag - TAG_CPUS) as usize] {
                    "0\n"
                } else {
                    "\n"
                }))
            }
            TAG_PIDS_CURRENT if !is_root && node.controllers_available & CTRL_PIDS != 0 => {
                Ok(format!("{}\n", inner.subtree_pids_count(dir_ino)))
            }
            TAG_PIDS_MAX if !is_root && node.controllers_available & CTRL_PIDS != 0 => {
                match node.pids_max {
                    Some(v) => Ok(format!("{v}\n")),
                    None => Ok(String::from("max\n")),
                }
            }
            TAG_MEMORY_CURRENT if !is_root && node.controllers_available & CTRL_MEMORY != 0 => {
                Ok(format!("{}\n", inner.subtree_memory_bytes(dir_ino)))
            }
            TAG_MEMORY_MAX if !is_root && node.controllers_available & CTRL_MEMORY != 0 => {
                match node.memory_max {
                    Some(v) => Ok(format!("{v}\n")),
                    None => Ok(String::from("max\n")),
                }
            }
            TAG_CPU_MAX if !is_root && node.controllers_available & CTRL_CPU != 0 => {
                match node.cpu_max_quota_us {
                    Some(q) => Ok(format!("{q} {}\n", node.cpu_max_period_us)),
                    None => Ok(format!("max {}\n", node.cpu_max_period_us)),
                }
            }
            TAG_CPU_STAT => Ok(format!("usage_usec {}\n", inner.subtree_cpu_usec(dir_ino))),
            _ => Err(FsError::NotFound),
        }
    }
}

impl Filesystem for CgroupFs {
    fn stats(&self) -> Result<FsStats, FsError> {
        Ok(FsStats::pseudo(CGROUP2_SUPER_MAGIC, 5, false))
    }

    fn name(&self) -> &'static str {
        "cgroup2"
    }

    fn root_inode(&self) -> u64 {
        ROOT_DIR_INO
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        let (dir_ino, tag) = Self::decode_ino(ino);
        let inner = self.hierarchy.inner.lock();
        let node = inner.nodes.get(&dir_ino).ok_or(FsError::NotFound)?;
        let (uid, gid) = node.owner.get(&tag).copied().unwrap_or(node.default_owner);
        if tag == 0 {
            let nlink = 2u16.saturating_add(u16::try_from(node.children.len()).unwrap_or(u16::MAX));
            let mode = node.modes.get(&0).copied().unwrap_or(0o040755);
            let mut m = Self::meta(ino, NodeKind::Directory, mode, nlink, 0);
            m.uid = uid;
            m.gid = gid;
            return Ok(m);
        }
        let is_root = node.parent.is_none();
        let exists = Self::control_files(is_root, node.controllers_available)
            .iter()
            .any(|&(_, t)| t == tag);
        if !exists {
            return Err(FsError::NotFound);
        }
        let mode = node
            .modes
            .get(&tag)
            .copied()
            .unwrap_or_else(|| Self::file_mode(tag));
        let mut m = Self::meta(ino, NodeKind::RegularFile, mode, 1, 0);
        m.uid = uid;
        m.gid = gid;
        Ok(m)
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        let (dir_ino, tag) = Self::decode_ino(parent);
        if tag != 0 {
            return Err(FsError::NotADirectory);
        }
        if name == "." {
            return self.stat(dir_ino).map(Some);
        }
        if name == ".." {
            let inner = self.hierarchy.inner.lock();
            let node = inner.nodes.get(&dir_ino).ok_or(FsError::NotFound)?;
            let target = node.parent.unwrap_or(ROOT_DIR_INO);
            drop(inner);
            return self.stat(target).map(Some);
        }
        let found_ino = {
            let inner = self.hierarchy.inner.lock();
            let node = inner.nodes.get(&dir_ino).ok_or(FsError::NotFound)?;
            if let Some(&child_ino) = node.children.get(name) {
                Some(child_ino)
            } else {
                let is_root = node.parent.is_none();
                Self::control_files(is_root, node.controllers_available)
                    .iter()
                    .find(|&&(fname, _)| fname == name)
                    .map(|&(_, t)| Self::encode_file_ino(dir_ino, t))
            }
        };
        match found_ino {
            Some(ino) => self.stat(ino).map(Some),
            None => Ok(None),
        }
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        let (ino, tag) = Self::decode_ino(dir_ino);
        if tag != 0 {
            return Err(FsError::NotADirectory);
        }
        let inner = self.hierarchy.inner.lock();
        let node = inner.nodes.get(&ino).ok_or(FsError::NotFound)?;
        let parent = node.parent.unwrap_or(ROOT_DIR_INO);
        let mut entries = vec![
            DirEntry {
                ino,
                kind: NodeKind::Directory,
                name: String::from("."),
            },
            DirEntry {
                ino: parent,
                kind: NodeKind::Directory,
                name: String::from(".."),
            },
        ];
        for (cname, &cino) in &node.children {
            entries.push(DirEntry {
                ino: cino,
                kind: NodeKind::Directory,
                name: cname.clone(),
            });
        }
        let is_root = node.parent.is_none();
        for (fname, ftag) in Self::control_files(is_root, node.controllers_available) {
            entries.push(DirEntry {
                ino: Self::encode_file_ino(ino, ftag),
                kind: NodeKind::RegularFile,
                name: fname.to_string(),
            });
        }
        Ok(entries)
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let (dir_ino, tag) = Self::decode_ino(ino);
        if tag == 0 {
            return Err(FsError::IsADirectory);
        }
        let text = self.render_file(dir_ino, tag)?;
        let bytes = text.as_bytes();
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= bytes.len() {
            return Ok(0);
        }
        let n = buf.len().min(bytes.len() - start);
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }

    fn write_at(&self, ino: u64, _offset: u64, data: &[u8]) -> Result<usize, FsError> {
        let (dir_ino, tag) = Self::decode_ino(ino);
        if tag == 0 {
            return Err(FsError::IsADirectory);
        }
        let text = core::str::from_utf8(data)
            .map_err(|_| FsError::InvalidInput)?
            .trim();
        match tag {
            TAG_KILL => {
                if dir_ino == ROOT_DIR_INO || text != "1" {
                    return Err(FsError::InvalidInput);
                }
                // 先保存子树快照，投递信号时不持有层级锁。
                let targets: Vec<_> = {
                    let inner = self.hierarchy.inner.lock();
                    if !inner.nodes.contains_key(&dir_ino) {
                        return Err(FsError::NotFound);
                    }
                    inner
                        .proc_to_node
                        .iter()
                        .filter_map(|(&pid, &ino)| {
                            inner.ancestors(ino).contains(&dir_ino).then_some(pid)
                        })
                        .collect()
                };
                self.hierarchy.bridge.kill_processes(&targets)?;
                Ok(data.len())
            }
            TAG_CPUS | TAG_MEMS => {
                // 单核、单内存节点。空集合继承父组。
                let mut inner = self.hierarchy.inner.lock();
                let node = inner.nodes.get_mut(&dir_ino).ok_or(FsError::NotFound)?;
                if node.parent.is_none() || node.controllers_available & CTRL_CPUSET == 0 {
                    return Err(FsError::NotFound);
                }
                node.cpuset[(tag - TAG_CPUS) as usize] = match text {
                    "" => false,
                    "0" | "0-0" => true,
                    _ => return Err(FsError::InvalidInput),
                };
                Ok(data.len())
            }
            TAG_SUBTREE_CONTROL => {
                let mut inner = self.hierarchy.inner.lock();
                let node = inner.nodes.get(&dir_ino).ok_or(FsError::NotFound)?;
                let is_root = node.parent.is_none();
                let has_procs = !node.procs.is_empty();
                let cur = node.subtree_control;
                let mut next = cur;
                let avail = node.controllers_available;
                for tok in text.split_ascii_whitespace() {
                    let (add, name) = if let Some(rest) = tok.strip_prefix('+') {
                        (true, rest)
                    } else if let Some(rest) = tok.strip_prefix('-') {
                        (false, rest)
                    } else {
                        return Err(FsError::InvalidInput);
                    };
                    let bit = match name {
                        "pids" => CTRL_PIDS,
                        "memory" => CTRL_MEMORY,
                        "cpu" => CTRL_CPU,
                        "cpuset" => CTRL_CPUSET,
                        _ => return Err(FsError::InvalidInput),
                    };
                    if add {
                        if avail & bit == 0 {
                            return Err(FsError::NotFound);
                        }
                        next |= bit;
                    } else {
                        next &= !bit;
                    }
                }
                let added = next & !cur;
                let removed = cur & !next;
                // 非根 cgroup 有存活进程时禁止启用子控制器（"无内部进程"约束）。
                if !is_root && added != 0 && has_procs {
                    return Err(FsError::Busy);
                }
                let child_inos: Vec<u64> = node.children.values().copied().collect();
                // 任意直接子组仍在 subtree_control 中使用待禁用控制器时拒绝禁用。
                if removed != 0 {
                    for &cino in &child_inos {
                        if inner
                            .nodes
                            .get(&cino)
                            .is_some_and(|c| c.subtree_control & removed != 0)
                        {
                            return Err(FsError::Busy);
                        }
                    }
                }
                if let Some(node) = inner.nodes.get_mut(&dir_ino) {
                    node.subtree_control = next;
                }
                for cino in child_inos {
                    if let Some(child) = inner.nodes.get_mut(&cino) {
                        child.controllers_available = next;
                        if removed & CTRL_PIDS != 0 {
                            child.pids_max = None;
                        }
                        if removed & CTRL_MEMORY != 0 {
                            child.memory_max = None;
                        }
                        if removed & CTRL_CPUSET != 0 {
                            child.cpuset = [false; 2];
                        }
                        if removed & CTRL_CPU != 0 {
                            child.cpu_max_quota_us = None;
                        }
                    }
                }
                Ok(data.len())
            }
            TAG_PROCS => {
                let raw: usize = text.parse().map_err(|_| FsError::InvalidInput)?;
                let tgid = if raw == 0 {
                    self.hierarchy
                        .bridge
                        .current_tgid()
                        .ok_or(FsError::InvalidInput)?
                } else {
                    self.hierarchy
                        .bridge
                        .resolve_pid(raw)
                        .ok_or(FsError::NoSuchProcess)?
                };
                self.hierarchy.move_process(tgid, dir_ino)?;
                Ok(data.len())
            }
            TAG_PIDS_MAX => {
                let mut inner = self.hierarchy.inner.lock();
                let node = inner.nodes.get_mut(&dir_ino).ok_or(FsError::NotFound)?;
                if node.parent.is_none() || node.controllers_available & CTRL_PIDS == 0 {
                    return Err(FsError::NotFound);
                }
                node.pids_max = if text == "max" {
                    None
                } else {
                    Some(text.parse::<usize>().map_err(|_| FsError::InvalidInput)?)
                };
                Ok(data.len())
            }
            TAG_MEMORY_MAX => {
                let mut inner = self.hierarchy.inner.lock();
                let node = inner.nodes.get_mut(&dir_ino).ok_or(FsError::NotFound)?;
                if node.parent.is_none() || node.controllers_available & CTRL_MEMORY == 0 {
                    return Err(FsError::NotFound);
                }
                node.memory_max = if text == "max" {
                    None
                } else {
                    Some(text.parse::<u64>().map_err(|_| FsError::InvalidInput)?)
                };
                Ok(data.len())
            }
            TAG_CPU_MAX => {
                let mut inner = self.hierarchy.inner.lock();
                let node = inner.nodes.get_mut(&dir_ino).ok_or(FsError::NotFound)?;
                if node.parent.is_none() || node.controllers_available & CTRL_CPU == 0 {
                    return Err(FsError::NotFound);
                }
                let mut parts = text.split_ascii_whitespace();
                let q_str = parts.next().ok_or(FsError::InvalidInput)?;
                let quota = if q_str == "max" {
                    None
                } else {
                    let q: u64 = q_str.parse().map_err(|_| FsError::InvalidInput)?;
                    if q < 1_000 {
                        return Err(FsError::InvalidInput);
                    }
                    Some(q)
                };
                let period = if let Some(p_str) = parts.next() {
                    let p: u64 = p_str.parse().map_err(|_| FsError::InvalidInput)?;
                    if !(1_000..=1_000_000).contains(&p) {
                        return Err(FsError::InvalidInput);
                    }
                    p
                } else {
                    node.cpu_max_period_us
                };
                if parts.next().is_some() {
                    return Err(FsError::InvalidInput);
                }
                node.cpu_max_quota_us = quota;
                node.cpu_max_period_us = period;
                Ok(data.len())
            }
            _ => Err(FsError::PermissionDenied),
        }
    }

    fn truncate(&self, ino: u64, _size: u64) -> Result<(), FsError> {
        let (_, tag) = Self::decode_ino(ino);
        if tag == 0 {
            return Err(FsError::IsADirectory);
        }
        Ok(())
    }

    fn create_file(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::PermissionDenied)
    }

    fn create_dir(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        let (parent_ino, tag) = Self::decode_ino(parent);
        if tag != 0 {
            return Err(FsError::NotADirectory);
        }
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err(FsError::InvalidInput);
        }
        let mut inner = self.hierarchy.inner.lock();
        if inner.nodes.len() >= MAX_CGROUP_NODES {
            return Err(FsError::NoSpace);
        }
        let parent_node = inner.nodes.get(&parent_ino).ok_or(FsError::NotFound)?;
        if parent_node.children.contains_key(name) {
            return Err(FsError::AlreadyExists);
        }
        let avail = parent_node.subtree_control;
        let parent_sgid = parent_node.modes.get(&0).copied().unwrap_or(0o040755) & 0o2000;
        let new_ino = inner.next_ino;
        inner.next_ino = inner.next_ino.checked_add(1).ok_or(FsError::NoSpace)?;
        let mut child_node = CgroupNode::new(Some(parent_ino), name.to_string(), avail);
        child_node
            .modes
            .insert(0, 0o040000 | (mode & 0o7777) | parent_sgid);
        inner.nodes.insert(new_ino, child_node);
        if let Some(p) = inner.nodes.get_mut(&parent_ino) {
            p.children.insert(name.to_string(), new_ino);
        }
        drop(inner);
        self.stat(new_ino)
    }

    fn create_symlink(
        &self,
        _parent: u64,
        _name: &str,
        _target: &str,
    ) -> Result<Metadata, FsError> {
        Err(FsError::PermissionDenied)
    }

    fn read_symlink(&self, _ino: u64) -> Result<String, FsError> {
        Err(FsError::InvalidInput)
    }

    fn hard_link(&self, _target: u64, _parent: u64, _name: &str) -> Result<Metadata, FsError> {
        Err(FsError::PermissionDenied)
    }

    fn unlink(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        let (parent_ino, tag) = Self::decode_ino(parent);
        if tag != 0 {
            return Err(FsError::NotADirectory);
        }
        let inner = self.hierarchy.inner.lock();
        let parent_node = inner.nodes.get(&parent_ino).ok_or(FsError::NotFound)?;
        if parent_node.children.contains_key(name) {
            return Err(FsError::IsADirectory);
        }
        let is_root = parent_node.parent.is_none();
        if Self::control_files(is_root, parent_node.controllers_available)
            .iter()
            .any(|&(fname, _)| fname == name)
        {
            return Err(FsError::NotPermitted);
        }
        Err(FsError::NotFound)
    }

    fn rmdir(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        let (parent_ino, tag) = Self::decode_ino(parent);
        if tag != 0 {
            return Err(FsError::NotADirectory);
        }
        let mut inner = self.hierarchy.inner.lock();
        let parent_node = inner.nodes.get(&parent_ino).ok_or(FsError::NotFound)?;
        let Some(&child_ino) = parent_node.children.get(name) else {
            let is_root = parent_node.parent.is_none();
            if Self::control_files(is_root, parent_node.controllers_available)
                .iter()
                .any(|&(fname, _)| fname == name)
            {
                return Err(FsError::NotADirectory);
            }
            return Err(FsError::NotFound);
        };
        let child = inner.nodes.get(&child_ino).ok_or(FsError::NotFound)?;
        if !child.children.is_empty() || !child.procs.is_empty() {
            return Err(FsError::Busy);
        }
        let removed = inner.nodes.remove(&child_ino).ok_or(FsError::NotFound)?;
        inner.removed_parents.insert(child_ino, parent_ino);
        if let Some(p) = inner.nodes.get_mut(&parent_ino) {
            p.children.remove(name);
            // 将已删除空子组的历史 CPU 用量归并到父组，防止父组与根组 cpu.stat 倒退。
            p.cpu_usage_usec = p.cpu_usage_usec.saturating_add(removed.cpu_usage_usec);
        }
        Ok((child_ino, false))
    }

    fn reap_unlinked(&self, _ino: u64) -> Result<(), FsError> {
        Ok(())
    }

    fn rename(
        &self,
        _old_parent: u64,
        _old_name: &str,
        _new_parent: u64,
        _new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError> {
        Err(FsError::PermissionDenied)
    }

    fn set_owner_as(
        &self,
        ino: u64,
        uid: Option<u32>,
        gid: Option<u32>,
        creds: &super::FsCreds,
    ) -> Result<(), FsError> {
        let (dir_ino, tag) = Self::decode_ino(ino);
        let mut inner = self.hierarchy.inner.lock();
        let node = inner.nodes.get_mut(&dir_ino).ok_or(FsError::NotFound)?;
        let default_owner = node.default_owner;
        let (cur_uid, cur_gid) = node.owner.get(&tag).copied().unwrap_or(default_owner);
        if creds.uid != 0 {
            if cur_uid != creds.uid {
                return Err(FsError::NotPermitted);
            }
            if let Some(u) = uid
                && u != cur_uid
            {
                return Err(FsError::NotPermitted);
            }
            if let Some(g) = gid
                && g != cur_gid
                && !creds.in_group(g)
            {
                return Err(FsError::NotPermitted);
            }
        }
        let entry = node.owner.entry(tag).or_insert(default_owner);
        if let Some(u) = uid {
            entry.0 = u;
        }
        if let Some(g) = gid {
            entry.1 = g;
        }
        Ok(())
    }

    fn init_owner(&self, ino: u64, uid: u32, gid: u32) -> Result<(), FsError> {
        let (dir_ino, tag) = Self::decode_ino(ino);
        let mut inner = self.hierarchy.inner.lock();
        let node = inner.nodes.get_mut(&dir_ino).ok_or(FsError::NotFound)?;
        if tag == 0 {
            node.default_owner = (uid, gid);
        }
        node.owner.insert(tag, (uid, gid));
        Ok(())
    }

    fn set_mode(&self, ino: u64, mode: u16) -> Result<(), FsError> {
        let (dir_ino, tag) = Self::decode_ino(ino);
        let mut inner = self.hierarchy.inner.lock();
        let node = inner.nodes.get_mut(&dir_ino).ok_or(FsError::NotFound)?;
        let type_bits = if tag == 0 { 0o040000 } else { 0o100000 };
        node.modes.insert(tag, type_bits | (mode & 0o7777));
        Ok(())
    }

    fn sync(&self) -> Result<(), FsError> {
        Ok(())
    }
}
