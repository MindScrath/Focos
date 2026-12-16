//! 架构无关、零 `unsafe` 的 Linux `inotify` 事件分发中心与实例队列。

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::fs::error::FsError;

/// Linux `fs.inotify.max_queued_events` 默认上限。
pub const INOTIFY_MAX_QUEUED_EVENTS: usize = 16384;
/// Linux `fs.inotify.max_user_instances` 默认上限。
pub const INOTIFY_MAX_USER_INSTANCES: usize = 128;
/// Linux `fs.inotify.max_user_watches` 默认上限。
pub const INOTIFY_MAX_USER_WATCHES: usize = 8192;

// 支持的事件位（include/uapi/linux/inotify.h）
pub const IN_ACCESS: u32 = 0x0000_0001;
pub const IN_MODIFY: u32 = 0x0000_0002;
pub const IN_ATTRIB: u32 = 0x0000_0004;
pub const IN_CLOSE_WRITE: u32 = 0x0000_0008;
pub const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
pub const IN_OPEN: u32 = 0x0000_0020;
pub const IN_MOVED_FROM: u32 = 0x0000_0040;
pub const IN_MOVED_TO: u32 = 0x0000_0080;
pub const IN_CREATE: u32 = 0x0000_0100;
pub const IN_DELETE: u32 = 0x0000_0200;
pub const IN_DELETE_SELF: u32 = 0x0000_0400;
pub const IN_MOVE_SELF: u32 = 0x0000_0800;

pub const IN_UNMOUNT: u32 = 0x0000_2000;
pub const IN_Q_OVERFLOW: u32 = 0x0000_4000;
pub const IN_IGNORED: u32 = 0x0000_8000;

// 控制标志位
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
pub const IN_EXCL_UNLINK: u32 = 0x0400_0000;
pub const IN_MASK_CREATE: u32 = 0x1000_0000;
pub const IN_MASK_ADD: u32 = 0x2000_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
pub const IN_ONESHOT: u32 = 0x8000_0000;

pub const IN_ALL_EVENTS: u32 = IN_ACCESS
    | IN_MODIFY
    | IN_ATTRIB
    | IN_CLOSE_WRITE
    | IN_CLOSE_NOWRITE
    | IN_OPEN
    | IN_MOVED_FROM
    | IN_MOVED_TO
    | IN_CREATE
    | IN_DELETE
    | IN_DELETE_SELF
    | IN_MOVE_SELF;

/// `inotify_add_watch` 允许传入的全部合法标志位掩码（对齐 Linux `ALL_INOTIFY_BITS`）。
pub const IN_ADD_WATCH_VALID: u32 = IN_ALL_EVENTS
    | IN_UNMOUNT
    | IN_Q_OVERFLOW
    | IN_IGNORED
    | IN_ISDIR
    | IN_ONLYDIR
    | IN_DONT_FOLLOW
    | IN_EXCL_UNLINK
    | IN_MASK_CREATE
    | IN_MASK_ADD
    | IN_ONESHOT;

/// RV64 Linux `struct inotify_event` 固定头（`include/uapi/linux/inotify.h`，16 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct InotifyEventHeader {
    pub wd: i32,
    pub mask: u32,
    pub cookie: u32,
    pub len: u32,
}
const _: () = assert!(core::mem::size_of::<InotifyEventHeader>() == 16);
const _: () = assert!(core::mem::offset_of!(InotifyEventHeader, wd) == 0);
const _: () = assert!(core::mem::offset_of!(InotifyEventHeader, mask) == 4);
const _: () = assert!(core::mem::offset_of!(InotifyEventHeader, cookie) == 8);
const _: () = assert!(core::mem::offset_of!(InotifyEventHeader, len) == 12);

impl InotifyEventHeader {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.wd.to_le_bytes());
        out[4..8].copy_from_slice(&self.mask.to_le_bytes());
        out[8..12].copy_from_slice(&self.cookie.to_le_bytes());
        out[12..16].copy_from_slice(&self.len.to_le_bytes());
        out
    }
}

/// 跨挂载/绑定共享的 inode 身份键 `(fs_key, ino)`。
pub type InotifyKey = (usize, u64);

#[derive(Clone, Debug, PartialEq, Eq)]
struct QueuedEvent {
    wd: i32,
    mask: u32,
    cookie: u32,
    name: String,
}

impl QueuedEvent {
    fn aligned_name_len(&self) -> usize {
        if self.name.is_empty() {
            0
        } else {
            // 包含结尾 NUL 并向上对齐到 16 字节边界（或 4 字节对齐，Linux 按 sizeof(inotify_event)=16 字节对齐）。
            (self.name.len() + 1).next_multiple_of(InotifyEventHeader::SIZE)
        }
    }

    fn encoded_len(&self) -> usize {
        InotifyEventHeader::SIZE + self.aligned_name_len()
    }

    fn write_into(&self, dst: &mut [u8]) -> usize {
        let name_len = self.aligned_name_len();
        let total = InotifyEventHeader::SIZE + name_len;
        let hdr = InotifyEventHeader {
            wd: self.wd,
            mask: self.mask,
            cookie: self.cookie,
            len: name_len as u32,
        };
        dst[..InotifyEventHeader::SIZE].copy_from_slice(&hdr.to_bytes());
        if name_len > 0 {
            let nb = self.name.as_bytes();
            dst[InotifyEventHeader::SIZE..InotifyEventHeader::SIZE + nb.len()].copy_from_slice(nb);
            dst[InotifyEventHeader::SIZE + nb.len()..total].fill(0);
        }
        total
    }
}

/// 将 VFS `st_dev` 编码为 Linux `/proc/<pid>/fdinfo/<fd>` 的内核 `MKDEV`（`new_encode_dev`）格式。
pub fn encode_sdev(dev: u64) -> u32 {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    (((major as u32) & 0xfff) << 20) | ((minor as u32) & 0xfffff)
}

#[derive(Clone, Copy)]
struct WatchEntry {
    key: InotifyKey,
    sdev: u32,
    mask: u32,
}

struct InotifyState {
    next_wd: i32,
    watches: BTreeMap<i32, WatchEntry>,
    by_key: BTreeMap<InotifyKey, i32>,
    events: VecDeque<QueuedEvent>,
    queued_bytes: usize,
    read_gen: u64,
}

/// 单个 `inotify` 实例句柄（对应一个 `inotify_init1` 返回的匿名 fd）。
pub struct InotifyInstance {
    ino: u64,
    owner_uid: u32,
    hub: Weak<InotifyHub>,
    state: Mutex<InotifyState>,
}

static NEXT_INOTIFY_INO: AtomicU64 = AtomicU64::new(1);

impl InotifyInstance {
    pub fn ino(&self) -> u64 {
        self.ino
    }

    pub fn has_events(&self) -> bool {
        !self.state.lock().events.is_empty()
    }

    pub fn queued_bytes(&self) -> usize {
        self.state.lock().queued_bytes
    }

    pub fn read_gen(&self) -> u64 {
        self.state.lock().read_gen
    }

    /// 按 Linux `/proc/<pid>/fdinfo/<fd>` 格式输出当前全部 watch 条目。
    pub fn fdinfo_lines(&self) -> String {
        use core::fmt::Write;
        let st = self.state.lock();
        let mut out = String::new();
        for (&wd, entry) in &st.watches {
            let (_, ino) = entry.key;
            let _ = writeln!(
                out,
                "inotify wd:{:x} ino:{:x} sdev:{:x} mask:{:x} ignored_mask:0",
                wd, ino, entry.sdev, entry.mask
            );
        }
        out
    }

    fn push_event_locked(st: &mut InotifyState, ev: QueuedEvent) {
        // 与队尾完全相同的非溢出事件按 Linux 规则合并去重。
        if ev.mask != IN_Q_OVERFLOW
            && let Some(back) = st.events.back()
            && *back == ev
        {
            return;
        }
        if st.events.len() >= INOTIFY_MAX_QUEUED_EVENTS {
            if st
                .events
                .back()
                .is_none_or(|back| back.mask != IN_Q_OVERFLOW)
            {
                let ovf = QueuedEvent {
                    wd: -1,
                    mask: IN_Q_OVERFLOW,
                    cookie: 0,
                    name: String::new(),
                };
                if st.events.try_reserve(1).is_ok() {
                    st.queued_bytes += ovf.encoded_len();
                    st.events.push_back(ovf);
                    st.read_gen = st.read_gen.wrapping_add(1);
                }
            }
            return;
        }
        if st.events.try_reserve(1).is_err() {
            return;
        }
        st.queued_bytes += ev.encoded_len();
        st.events.push_back(ev);
        st.read_gen = st.read_gen.wrapping_add(1);
    }

    /// 返回队首事件的编码字节数（队列为空时返回 `None`）。
    pub fn next_event_len(&self) -> Option<usize> {
        self.state
            .lock()
            .events
            .front()
            .map(QueuedEvent::encoded_len)
    }

    /// 弹出并编码单条队首 `inotify_event`；队列为空返回 `Ok(0)`，缓冲区不足返回 `InvalidInput` 且不丢弃事件。
    pub fn pop_event(&self, dst: &mut [u8]) -> Result<usize, FsError> {
        let mut st = self.state.lock();
        let Some(front) = st.events.front() else {
            return Ok(0);
        };
        let need = front.encoded_len();
        if dst.len() < need {
            return Err(FsError::InvalidInput);
        }
        let ev = st.events.pop_front().expect("checked front");
        st.queued_bytes = st.queued_bytes.saturating_sub(need);
        Ok(ev.write_into(&mut dst[..need]))
    }

    /// 尝试从队列读取尽可能多的完整 `inotify_event`；
    /// - 队列为空返回 `Ok(0)`（调用方决定阻塞或 `EAGAIN`）；
    /// - 队首单条事件长度大于 `dst.len()` 时返回 `Err(FsError::InvalidInput)`（`-EINVAL`），不丢弃事件。
    pub fn read_events(&self, dst: &mut [u8]) -> Result<usize, FsError> {
        let mut st = self.state.lock();
        let Some(front) = st.events.front() else {
            return Ok(0);
        };
        if dst.len() < front.encoded_len() {
            return Err(FsError::InvalidInput);
        }
        let mut written = 0usize;
        while let Some(front) = st.events.front() {
            let need = front.encoded_len();
            if written + need > dst.len() {
                break;
            }
            let ev = st.events.pop_front().expect("checked front");
            st.queued_bytes = st.queued_bytes.saturating_sub(need);
            written += ev.write_into(&mut dst[written..written + need]);
        }
        Ok(written)
    }

    /// 添加或更新对 `key` 的监听；返回 `(wd, 是否新注册到 Hub)`。
    fn add_watch_local(
        &self,
        key: InotifyKey,
        sdev: u32,
        mask: u32,
        reserve_user_watch: impl FnOnce() -> Result<(), FsError>,
    ) -> Result<(i32, bool), FsError> {
        let mut st = self.state.lock();
        let store_mask = mask & (IN_ALL_EVENTS | IN_EXCL_UNLINK | IN_ONESHOT);
        if let Some(&wd) = st.by_key.get(&key) {
            if mask & IN_MASK_CREATE != 0 {
                return Err(FsError::AlreadyExists);
            }
            if let Some(entry) = st.watches.get_mut(&wd) {
                entry.sdev = sdev;
                if mask & IN_MASK_ADD != 0 {
                    entry.mask |= store_mask;
                } else {
                    entry.mask = store_mask;
                }
            }
            return Ok((wd, false));
        }
        reserve_user_watch()?;
        let mut wd = st.next_wd;
        let mut tries = 0usize;
        while wd <= 0 || st.watches.contains_key(&wd) {
            wd = wd.checked_add(1).unwrap_or(1);
            tries += 1;
            if tries > INOTIFY_MAX_USER_WATCHES + 2 {
                return Err(FsError::NoSpace);
            }
        }
        st.next_wd = wd.checked_add(1).unwrap_or(1);
        st.watches.insert(
            wd,
            WatchEntry {
                key,
                sdev,
                mask: store_mask,
            },
        );
        st.by_key.insert(key, wd);
        Ok((wd, true))
    }

    /// 移除 `wd` 并入队 `IN_IGNORED`；返回被移除的 `InotifyKey`。
    fn remove_watch_local(&self, wd: i32) -> Result<InotifyKey, FsError> {
        let mut st = self.state.lock();
        let Some(entry) = st.watches.remove(&wd) else {
            return Err(FsError::InvalidInput);
        };
        st.by_key.remove(&entry.key);
        Self::push_event_locked(
            &mut st,
            QueuedEvent {
                wd,
                mask: IN_IGNORED,
                cookie: 0,
                name: String::new(),
            },
        );
        Ok(entry.key)
    }

    fn deliver(
        &self,
        key: InotifyKey,
        event_mask: u32,
        cookie: u32,
        name: &str,
        is_dir: bool,
        unlinked_child: bool,
    ) -> DeliverOutcome {
        let mut st = self.state.lock();
        let Some(&wd) = st.by_key.get(&key) else {
            return DeliverOutcome::Stale;
        };
        let Some(&entry) = st.watches.get(&wd) else {
            return DeliverOutcome::Stale;
        };
        if unlinked_child && (entry.mask & IN_EXCL_UNLINK != 0) {
            return DeliverOutcome::Keep;
        }
        let forced = event_mask & (IN_UNMOUNT | IN_IGNORED) != 0;
        let is_delete_self = event_mask & IN_DELETE_SELF != 0;
        let matched = (event_mask & entry.mask & IN_ALL_EVENTS) != 0;
        if !forced && !matched && !is_delete_self {
            return DeliverOutcome::Keep;
        }
        if forced || matched {
            let mut out_mask = event_mask;
            // Linux 不对 IN_DELETE_SELF / IN_MOVE_SELF / IN_UNMOUNT / IN_IGNORED 置 IN_ISDIR。
            if is_dir && !forced && (event_mask & (IN_DELETE_SELF | IN_MOVE_SELF) == 0) {
                out_mask |= IN_ISDIR;
            }
            Self::push_event_locked(
                &mut st,
                QueuedEvent {
                    wd,
                    mask: out_mask,
                    cookie,
                    name: name.to_string(),
                },
            );
        }
        let auto_remove = (matched && (entry.mask & IN_ONESHOT != 0))
            || is_delete_self
            || (event_mask & IN_UNMOUNT != 0);
        if auto_remove {
            st.watches.remove(&wd);
            st.by_key.remove(&key);
            Self::push_event_locked(
                &mut st,
                QueuedEvent {
                    wd,
                    mask: IN_IGNORED,
                    cookie: 0,
                    name: String::new(),
                },
            );
            return DeliverOutcome::AutoRemoved;
        }
        DeliverOutcome::Keep
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliverOutcome {
    Keep,
    Stale,
    AutoRemoved,
}

impl Drop for InotifyInstance {
    fn drop(&mut self) {
        let keys: Vec<InotifyKey> = {
            let mut st = self.state.lock();
            let ks: Vec<InotifyKey> = st.by_key.keys().copied().collect();
            st.watches.clear();
            st.by_key.clear();
            ks
        };
        if let Some(hub) = self.hub.upgrade() {
            hub.on_instance_drop(self.owner_uid, &keys);
        }
    }
}

#[derive(Default)]
struct InotifyLimits {
    user_instances: BTreeMap<u32, usize>,
    user_watches: BTreeMap<u32, usize>,
}

/// 挂在 `SharedVfsCore` 上的全局 `inotify` 事件分发中心（按 `(fs_key, ino)` 路由）。
pub struct InotifyHub {
    watchers: Mutex<BTreeMap<InotifyKey, Vec<Weak<InotifyInstance>>>>,
    limits: Mutex<InotifyLimits>,
    active_watches: AtomicUsize,
    next_cookie: AtomicU32,
}

impl Default for InotifyHub {
    fn default() -> Self {
        Self::new()
    }
}

impl InotifyHub {
    pub fn new() -> Self {
        Self {
            watchers: Mutex::new(BTreeMap::new()),
            limits: Mutex::new(InotifyLimits::default()),
            active_watches: AtomicUsize::new(0),
            next_cookie: AtomicU32::new(1),
        }
    }

    pub fn create_instance(
        self: &Arc<Self>,
        owner_uid: u32,
    ) -> Result<Arc<InotifyInstance>, FsError> {
        {
            let mut lim = self.limits.lock();
            let count = lim.user_instances.entry(owner_uid).or_insert(0);
            if *count >= INOTIFY_MAX_USER_INSTANCES {
                return Err(FsError::TooManyOpenFiles);
            }
            *count += 1;
        }
        Ok(Arc::new(InotifyInstance {
            ino: NEXT_INOTIFY_INO.fetch_add(1, Ordering::Relaxed),
            owner_uid,
            hub: Arc::downgrade(self),
            state: Mutex::new(InotifyState {
                next_wd: 1,
                watches: BTreeMap::new(),
                by_key: BTreeMap::new(),
                events: VecDeque::new(),
                queued_bytes: 0,
                read_gen: 0,
            }),
        }))
    }

    fn release_user_watches(&self, uid: u32, count: usize) {
        if count == 0 {
            return;
        }
        self.active_watches.fetch_sub(count, Ordering::Relaxed);
        let mut lim = self.limits.lock();
        if let Some(cur) = lim.user_watches.get_mut(&uid) {
            *cur = cur.saturating_sub(count);
            if *cur == 0 {
                lim.user_watches.remove(&uid);
            }
        }
    }

    fn on_instance_drop(&self, owner_uid: u32, keys: &[InotifyKey]) {
        if !keys.is_empty() {
            let mut map = self.watchers.lock();
            for key in keys {
                if let Some(list) = map.get_mut(key) {
                    list.retain(|w| w.strong_count() > 0);
                    if list.is_empty() {
                        map.remove(key);
                    }
                }
            }
            drop(map);
            self.release_user_watches(owner_uid, keys.len());
        }
        let mut lim = self.limits.lock();
        if let Some(cur) = lim.user_instances.get_mut(&owner_uid) {
            *cur = cur.saturating_sub(1);
            if *cur == 0 {
                lim.user_instances.remove(&owner_uid);
            }
        }
    }

    pub fn alloc_cookie(&self) -> u32 {
        loop {
            let v = self.next_cookie.fetch_add(1, Ordering::Relaxed);
            if v != 0 {
                return v;
            }
        }
    }

    pub fn add_watch(
        &self,
        instance: &Arc<InotifyInstance>,
        key: InotifyKey,
        sdev: u32,
        mask: u32,
    ) -> Result<i32, FsError> {
        let uid = instance.owner_uid;
        let mut reserved = false;
        let res = instance.add_watch_local(key, sdev, mask, || {
            let mut lim = self.limits.lock();
            let count = lim.user_watches.entry(uid).or_insert(0);
            if *count >= INOTIFY_MAX_USER_WATCHES {
                return Err(FsError::NoSpace);
            }
            *count += 1;
            self.active_watches.fetch_add(1, Ordering::Relaxed);
            reserved = true;
            Ok(())
        });
        let (wd, is_new) = match res {
            Ok(v) => v,
            Err(err) => {
                if reserved {
                    self.release_user_watches(uid, 1);
                }
                return Err(err);
            }
        };
        if is_new {
            let mut map = self.watchers.lock();
            let list = map.entry(key).or_default();
            list.retain(|w| w.strong_count() > 0);
            if !list.iter().any(|w| w.ptr_eq(&Arc::downgrade(instance))) {
                list.push(Arc::downgrade(instance));
            }
        }
        Ok(wd)
    }

    pub fn remove_watch(&self, instance: &Arc<InotifyInstance>, wd: i32) -> Result<(), FsError> {
        let key = instance.remove_watch_local(wd)?;
        {
            let mut map = self.watchers.lock();
            if let Some(list) = map.get_mut(&key) {
                let target = Arc::downgrade(instance);
                list.retain(|w| w.strong_count() > 0 && !w.ptr_eq(&target));
                if list.is_empty() {
                    map.remove(&key);
                }
            }
        }
        self.release_user_watches(instance.owner_uid, 1);
        Ok(())
    }

    pub fn notify(&self, key: InotifyKey, event_mask: u32, cookie: u32, name: &str, is_dir: bool) {
        self.notify_with_unlinked(key, event_mask, cookie, name, is_dir, false);
    }

    pub fn notify_with_unlinked(
        &self,
        key: InotifyKey,
        event_mask: u32,
        cookie: u32,
        name: &str,
        is_dir: bool,
        unlinked_child: bool,
    ) {
        if self.active_watches.load(Ordering::Relaxed) == 0 {
            return;
        }
        let targets: Vec<Arc<InotifyInstance>> = {
            let mut map = self.watchers.lock();
            let Some(list) = map.get_mut(&key) else {
                return;
            };
            let mut alive = Vec::new();
            list.retain(|w| {
                if let Some(inst) = w.upgrade() {
                    alive.push(inst);
                    true
                } else {
                    false
                }
            });
            if list.is_empty() {
                map.remove(&key);
            }
            alive
        };
        let mut drop_refs: Vec<(Weak<InotifyInstance>, u32, bool)> = Vec::new();
        for inst in &targets {
            match inst.deliver(key, event_mask, cookie, name, is_dir, unlinked_child) {
                DeliverOutcome::Keep => {}
                DeliverOutcome::Stale => {
                    drop_refs.push((Arc::downgrade(inst), inst.owner_uid, false));
                }
                DeliverOutcome::AutoRemoved => {
                    drop_refs.push((Arc::downgrade(inst), inst.owner_uid, true));
                }
            }
        }
        if !drop_refs.is_empty() {
            {
                let mut map = self.watchers.lock();
                if let Some(list) = map.get_mut(&key) {
                    list.retain(|w| {
                        w.strong_count() > 0 && !drop_refs.iter().any(|(d, _, _)| w.ptr_eq(d))
                    });
                    if list.is_empty() {
                        map.remove(&key);
                    }
                }
            }
            for (_, uid, removed) in drop_refs {
                if removed {
                    self.release_user_watches(uid, 1);
                }
            }
        }
    }

    /// 卸载某个 `fs_key` 时向该文件系统上全部 watch 发出 `IN_UNMOUNT` + `IN_IGNORED` 并清理。
    pub fn notify_unmount(&self, fs_key: usize) {
        if self.active_watches.load(Ordering::Relaxed) == 0 {
            return;
        }
        let keys: Vec<InotifyKey> = {
            let map = self.watchers.lock();
            map.keys()
                .copied()
                .filter(|(fk, _)| *fk == fs_key)
                .collect()
        };
        for key in keys {
            self.notify(key, IN_UNMOUNT, 0, "", false);
        }
    }
}
