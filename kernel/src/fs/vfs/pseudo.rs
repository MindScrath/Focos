//! 架构无关的 `/dev` 与 `/proc` 伪文件系统后端。

use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::block::{BLOCK_SIZE, SharedBlockDevice};
use crate::fs::error::FsError;
use crate::fs::vfs::{DirEntry, Filesystem, Metadata, NodeKind};

const DEV_FS_DEV_ID: u64 = 2;
const DEV_ROOT_INO: u64 = 1;
const DEV_NULL_INO: u64 = 2;
const DEV_ZERO_INO: u64 = 3;
const DEV_CONSOLE_INO: u64 = 4;
const DEV_RTC_INO: u64 = 5;
const DEV_URANDOM_INO: u64 = 6;
const DEV_RANDOM_INO: u64 = 7;
const DEV_MISC_INO: u64 = 8;
const DEV_BLOCK_INO_BASE: u64 = 16;

/// 控制台 I/O 回调接口，用于隔离 `/dev/console` 与底层架构/驱动。
pub trait ConsoleIo: Send + Sync {
    /// 查询不能消耗下一次 read 可取得的字节。
    fn read_ready(&self) -> bool;
    fn read(&self, buf: &mut [u8]) -> Result<usize, FsError>;
    fn write(&self, data: &[u8]) -> Result<usize, FsError>;
}

/// 默认无输入、丢弃输出的占位控制台（供 host 单测或早期启动使用）。
pub struct NullConsole;

impl ConsoleIo for NullConsole {
    fn read_ready(&self) -> bool {
        true // read 立即返回 EOF
    }

    fn read(&self, _buf: &mut [u8]) -> Result<usize, FsError> {
        Ok(0)
    }

    fn write(&self, data: &[u8]) -> Result<usize, FsError> {
        Ok(data.len())
    }
}

/// `/dev` 伪文件系统：提供 `null`、`zero`、`console`、`tty`、`rtc0`/`misc/rtc`、`urandom`/`random` 及注册的块设备节点。
pub struct DevFs {
    console: Arc<dyn ConsoleIo>,
    block_devices: Vec<(String, Arc<dyn SharedBlockDevice>)>,
    rng: Option<fn(&mut [u8])>,
}

impl DevFs {
    pub fn new(console: Arc<dyn ConsoleIo>) -> Self {
        Self {
            console,
            block_devices: Vec::new(),
            rng: None,
        }
    }

    pub fn with_block_devices(
        console: Arc<dyn ConsoleIo>,
        block_devices: Vec<(String, Arc<dyn SharedBlockDevice>)>,
    ) -> Self {
        Self {
            console,
            block_devices,
            rng: None,
        }
    }

    pub fn with_rng(mut self, rng: fn(&mut [u8])) -> Self {
        self.rng = Some(rng);
        self
    }

    fn block_slot(&self, ino: u64) -> Option<(&str, &Arc<dyn SharedBlockDevice>)> {
        let idx = usize::try_from(ino.checked_sub(DEV_BLOCK_INO_BASE)?).ok()?;
        let (name, dev) = self.block_devices.get(idx)?;
        Some((name.as_str(), dev))
    }

    /// 判断元数据是否指向本伪文件系统提供的 RTC 字符设备节点。
    pub fn is_rtc_node(meta: &Metadata) -> bool {
        meta.kind == NodeKind::CharDevice && meta.dev == DEV_FS_DEV_ID && meta.ino == DEV_RTC_INO
    }

    fn dev_meta(ino: u64, kind: NodeKind, mode: u16) -> Metadata {
        Metadata {
            dev: DEV_FS_DEV_ID,
            ino,
            kind,
            mode,
            uid: 0,
            gid: 0,
            nlink: if kind == NodeKind::Directory { 2 } else { 1 },
            size: 0,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        }
    }
}

impl Filesystem for DevFs {
    fn console_io(&self, ino: u64) -> Option<&dyn ConsoleIo> {
        (ino == DEV_CONSOLE_INO).then_some(self.console.as_ref())
    }

    fn block_device(&self, ino: u64) -> Option<Arc<dyn SharedBlockDevice>> {
        self.block_slot(ino).map(|(_, dev)| dev.clone())
    }

    fn stats(&self) -> Result<super::FsStats, FsError> {
        Ok(super::FsStats::devtmpfs())
    }

    fn name(&self) -> &'static str {
        "devtmpfs"
    }

    fn root_inode(&self) -> u64 {
        DEV_ROOT_INO
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        match ino {
            DEV_ROOT_INO | DEV_MISC_INO => Ok(Self::dev_meta(ino, NodeKind::Directory, 0o040755)),
            DEV_NULL_INO | DEV_ZERO_INO | DEV_URANDOM_INO | DEV_RANDOM_INO => {
                Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020666))
            }
            DEV_CONSOLE_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020620)),
            DEV_RTC_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020644)),
            _ => {
                let (_, dev) = self.block_slot(ino).ok_or(FsError::NotFound)?;
                let mut meta = Self::dev_meta(ino, NodeKind::BlockDevice, 0o060660);
                let blocks = dev.block_count();
                meta.blocks = blocks;
                meta.size = blocks.saturating_mul(BLOCK_SIZE as u64);
                Ok(meta)
            }
        }
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        if parent == DEV_MISC_INO {
            let ino = match name {
                "." => DEV_MISC_INO,
                ".." => DEV_ROOT_INO,
                "rtc" => DEV_RTC_INO,
                _ => return Ok(None),
            };
            return self.stat(ino).map(Some);
        }
        if parent != DEV_ROOT_INO {
            return Err(FsError::NotADirectory);
        }
        let ino = match name {
            "." | ".." => DEV_ROOT_INO,
            "null" => DEV_NULL_INO,
            "zero" => DEV_ZERO_INO,
            "console" | "tty" => DEV_CONSOLE_INO,
            "rtc0" | "rtc" => DEV_RTC_INO,
            "urandom" => DEV_URANDOM_INO,
            "random" => DEV_RANDOM_INO,
            "misc" => DEV_MISC_INO,
            other => {
                let Some(idx) = self.block_devices.iter().position(|(n, _)| n == other) else {
                    return Ok(None);
                };
                DEV_BLOCK_INO_BASE + idx as u64
            }
        };
        self.stat(ino).map(Some)
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        if dir_ino == DEV_MISC_INO {
            return Ok(vec![
                DirEntry {
                    ino: DEV_MISC_INO,
                    kind: NodeKind::Directory,
                    name: ".".to_string(),
                },
                DirEntry {
                    ino: DEV_ROOT_INO,
                    kind: NodeKind::Directory,
                    name: "..".to_string(),
                },
                DirEntry {
                    ino: DEV_RTC_INO,
                    kind: NodeKind::CharDevice,
                    name: "rtc".to_string(),
                },
            ]);
        }
        if dir_ino != DEV_ROOT_INO {
            return Err(FsError::NotADirectory);
        }
        let mut entries = vec![
            DirEntry {
                ino: DEV_ROOT_INO,
                kind: NodeKind::Directory,
                name: ".".to_string(),
            },
            DirEntry {
                ino: DEV_ROOT_INO,
                kind: NodeKind::Directory,
                name: "..".to_string(),
            },
            DirEntry {
                ino: DEV_NULL_INO,
                kind: NodeKind::CharDevice,
                name: "null".to_string(),
            },
            DirEntry {
                ino: DEV_ZERO_INO,
                kind: NodeKind::CharDevice,
                name: "zero".to_string(),
            },
            DirEntry {
                ino: DEV_CONSOLE_INO,
                kind: NodeKind::CharDevice,
                name: "console".to_string(),
            },
            DirEntry {
                ino: DEV_CONSOLE_INO,
                kind: NodeKind::CharDevice,
                name: "tty".to_string(),
            },
            DirEntry {
                ino: DEV_RTC_INO,
                kind: NodeKind::CharDevice,
                name: "rtc0".to_string(),
            },
            DirEntry {
                ino: DEV_URANDOM_INO,
                kind: NodeKind::CharDevice,
                name: "urandom".to_string(),
            },
            DirEntry {
                ino: DEV_RANDOM_INO,
                kind: NodeKind::CharDevice,
                name: "random".to_string(),
            },
            DirEntry {
                ino: DEV_MISC_INO,
                kind: NodeKind::Directory,
                name: "misc".to_string(),
            },
        ];
        for (idx, (name, _)) in self.block_devices.iter().enumerate() {
            entries.push(DirEntry {
                ino: DEV_BLOCK_INO_BASE + idx as u64,
                kind: NodeKind::BlockDevice,
                name: name.clone(),
            });
        }
        Ok(entries)
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        match ino {
            DEV_NULL_INO => Ok(0),
            DEV_ZERO_INO => {
                buf.fill(0);
                Ok(buf.len())
            }
            DEV_CONSOLE_INO => self.console.read(buf),
            DEV_RTC_INO => Err(FsError::InvalidInput),
            DEV_URANDOM_INO | DEV_RANDOM_INO => {
                if let Some(fill) = self.rng {
                    fill(buf);
                } else {
                    static FALLBACK: spin::Mutex<u64> = spin::Mutex::new(0x9e37_79b9_7f4a_7c15);
                    let mut st = FALLBACK.lock();
                    for chunk in buf.chunks_mut(8) {
                        *st = st.wrapping_add(0x9e37_79b9_7f4a_7c15);
                        let mut z = *st;
                        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                        z ^= z >> 31;
                        let bytes = z.to_le_bytes();
                        chunk.copy_from_slice(&bytes[..chunk.len()]);
                    }
                }
                Ok(buf.len())
            }
            DEV_ROOT_INO | DEV_MISC_INO => Err(FsError::IsADirectory),
            _ => {
                let (_, dev) = self.block_slot(ino).ok_or(FsError::NotFound)?;
                let total = dev.block_count().saturating_mul(BLOCK_SIZE as u64);
                if buf.is_empty() || offset >= total {
                    return Ok(0);
                }
                let to_read = (total - offset).min(buf.len() as u64) as usize;
                let mut sec = [0u8; BLOCK_SIZE];
                let mut done = 0;
                while done < to_read {
                    let pos = offset + done as u64;
                    let blk = pos / BLOCK_SIZE as u64;
                    let off = (pos % BLOCK_SIZE as u64) as usize;
                    let take = (BLOCK_SIZE - off).min(to_read - done);
                    dev.read_block(blk, &mut sec)?;
                    buf[done..done + take].copy_from_slice(&sec[off..off + take]);
                    done += take;
                }
                Ok(to_read)
            }
        }
    }

    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        match ino {
            DEV_NULL_INO | DEV_ZERO_INO | DEV_URANDOM_INO | DEV_RANDOM_INO => Ok(data.len()),
            DEV_CONSOLE_INO => self.console.write(data),
            DEV_RTC_INO => Err(FsError::InvalidInput),
            DEV_ROOT_INO | DEV_MISC_INO => Err(FsError::IsADirectory),
            _ => {
                let (_, dev) = self.block_slot(ino).ok_or(FsError::NotFound)?;
                if dev.read_only() {
                    return Err(FsError::ReadOnly);
                }
                let total = dev.block_count().saturating_mul(BLOCK_SIZE as u64);
                if data.is_empty() {
                    return Ok(0);
                }
                if offset >= total {
                    return Err(FsError::NoSpace);
                }
                let to_write = (total - offset).min(data.len() as u64) as usize;
                let mut sec = [0u8; BLOCK_SIZE];
                let mut done = 0;
                while done < to_write {
                    let pos = offset + done as u64;
                    let blk = pos / BLOCK_SIZE as u64;
                    let off = (pos % BLOCK_SIZE as u64) as usize;
                    let put = (BLOCK_SIZE - off).min(to_write - done);
                    if off != 0 || put != BLOCK_SIZE {
                        dev.read_block(blk, &mut sec)?;
                    }
                    sec[off..off + put].copy_from_slice(&data[done..done + put]);
                    dev.write_block(blk, &sec)?;
                    done += put;
                }
                Ok(to_write)
            }
        }
    }

    fn truncate(&self, ino: u64, _size: u64) -> Result<(), FsError> {
        match ino {
            DEV_NULL_INO | DEV_ZERO_INO | DEV_CONSOLE_INO | DEV_RTC_INO | DEV_URANDOM_INO
            | DEV_RANDOM_INO => Err(FsError::InvalidInput),
            DEV_ROOT_INO | DEV_MISC_INO => Err(FsError::IsADirectory),
            _ if self.block_slot(ino).is_some() => Err(FsError::InvalidInput),
            _ => Err(FsError::NotFound),
        }
    }

    fn create_file(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_dir(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_symlink(
        &self,
        _parent: u64,
        _name: &str,
        _target: &str,
    ) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn read_symlink(&self, _ino: u64) -> Result<String, FsError> {
        Err(FsError::InvalidInput)
    }

    fn hard_link(&self, _target: u64, _parent: u64, _name: &str) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn unlink(&self, _parent: u64, _name: &str) -> Result<(u64, bool), FsError> {
        Err(FsError::ReadOnly)
    }

    fn rmdir(&self, _parent: u64, _name: &str) -> Result<(u64, bool), FsError> {
        Err(FsError::ReadOnly)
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
        Err(FsError::ReadOnly)
    }

    fn sync(&self) -> Result<(), FsError> {
        Ok(())
    }
}

const PROC_ROOT_INO: u64 = 1;
const PROC_MOUNTS_INO: u64 = 2;
const PROC_MEMINFO_INO: u64 = 3;
const PROC_VERSION_INO: u64 = 4;
const PROC_CPUINFO_INO: u64 = 5;
const PROC_SYS_INO: u64 = 6;
const PROC_SYS_KERNEL_INO: u64 = 7;
const PROC_PID_MAX_INO: u64 = 8;
const PROC_SELF_INO: u64 = 9;
const PROC_SELF_STAT_INO: u64 = 10;
const PROC_SELF_STATUS_INO: u64 = 11;
const PROC_PASSWD_INO: u64 = 12;
const PROC_GROUP_INO: u64 = 13;
const PROC_PID_DIR_BASE: u64 = 0x10000;
const PROC_PID_STAT_BASE: u64 = 0x20000;
const PROC_PID_STATUS_BASE: u64 = 0x30000;
const PROC_PID_LIMIT: u64 = 32768;

/// `/proc` 动态状态提供方，返回真实的内核运行时状态。
pub trait ProcStateProvider: Send + Sync {
    /// 返回 `/proc/mounts` 的实时挂载表文本。
    fn mounts_text(&self) -> String;
    /// 返回当前可用物理内存（KiB）与总物理内存（KiB）。
    fn memory_kib(&self) -> (u64, u64);
    /// 查询给定 TGID 的进程是否真实存在（存活或尚未回收的僵尸）。
    fn pid_exists(&self, _pid: u64) -> bool {
        false
    }
}

/// `/proc` 伪文件系统：提供 `mounts`、`meminfo`、`version`、`cpuinfo`、`sys/kernel/pid_max` 及 `self`/`<pid>` 基础视图。
pub struct ProcFs {
    provider: Arc<dyn ProcStateProvider>,
}

impl ProcFs {
    pub fn new(provider: Arc<dyn ProcStateProvider>) -> Self {
        Self { provider }
    }

    fn is_dir_ino(ino: u64) -> bool {
        matches!(
            ino,
            PROC_ROOT_INO | PROC_SYS_INO | PROC_SYS_KERNEL_INO | PROC_SELF_INO
        ) || (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&ino)
    }

    fn render_file(&self, ino: u64) -> Result<String, FsError> {
        match ino {
            PROC_MOUNTS_INO => Ok(self.provider.mounts_text()),
            PROC_MEMINFO_INO => {
                let (free_kib, total_kib) = self.provider.memory_kib();
                Ok(format!(
                    "MemTotal:       {total_kib} kB\nMemFree:        {free_kib} kB\nMemAvailable:   {free_kib} kB\n"
                ))
            }
            PROC_VERSION_INO => Ok("FocOS version 0.1.0 (Rust no_std)\n".to_string()),
            PROC_CPUINFO_INO => {
                Ok("processor\t: 0\nhart\t\t: 0\nisa\t\t: rv64imafdc\nmmu\t\t: sv39\n\n".to_string())
            }
            PROC_PID_MAX_INO => Ok(format!("{PROC_PID_LIMIT}\n")),
            PROC_SELF_STAT_INO => Ok(
                "1 (focos) R 0 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n"
                    .to_string(),
            ),
            PROC_SELF_STATUS_INO => Ok(
                "Name:\tfocos\nState:\tR (running)\nTgid:\t1\nPid:\t1\nPPid:\t0\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nThreads:\t1\n"
                    .to_string(),
            ),
            PROC_PASSWD_INO => Ok(
                "root:x:0:0:root:/root:/bin/sh\ndaemon:x:1:1:daemon:/usr/sbin:/bin/false\nbin:x:2:2:bin:/bin:/bin/false\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\n"
                    .to_string(),
            ),
            PROC_GROUP_INO => Ok(
                "root:x:0:\ndaemon:x:1:\nbin:x:2:\nusers:x:100:\nnogroup:x:65534:\nnobody:x:65534:\n"
                    .to_string(),
            ),
            ino if (PROC_PID_STAT_BASE + 1..=PROC_PID_STAT_BASE + PROC_PID_LIMIT).contains(&ino) => {
                let pid = ino - PROC_PID_STAT_BASE;
                if !self.provider.pid_exists(pid) {
                    return Err(FsError::NotFound);
                }
                Ok(format!(
                    "{pid} (focos) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n"
                ))
            }
            ino if (PROC_PID_STATUS_BASE + 1..=PROC_PID_STATUS_BASE + PROC_PID_LIMIT)
                .contains(&ino) =>
            {
                let pid = ino - PROC_PID_STATUS_BASE;
                if !self.provider.pid_exists(pid) {
                    return Err(FsError::NotFound);
                }
                Ok(format!(
                    "Name:\tfocos\nState:\tS (sleeping)\nTgid:\t{pid}\nPid:\t{pid}\nPPid:\t1\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nThreads:\t1\n"
                ))
            }
            _ => Err(FsError::NotFound),
        }
    }

    fn proc_meta(ino: u64, kind: NodeKind, mode: u16, size: u64) -> Metadata {
        Metadata {
            dev: 3,
            ino,
            kind,
            mode,
            uid: 0,
            gid: 0,
            nlink: if kind == NodeKind::Directory { 2 } else { 1 },
            size,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        }
    }
}

impl Filesystem for ProcFs {
    fn stats(&self) -> Result<super::FsStats, FsError> {
        Ok(super::FsStats::pseudo(0x9fa0, 3, true))
    }

    fn name(&self) -> &'static str {
        "proc"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn root_inode(&self) -> u64 {
        PROC_ROOT_INO
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&ino)
            && !self.provider.pid_exists(ino - PROC_PID_DIR_BASE)
        {
            return Err(FsError::NotFound);
        }
        if Self::is_dir_ino(ino) {
            return Ok(Self::proc_meta(ino, NodeKind::Directory, 0o040555, 0));
        }
        let content = self.render_file(ino)?;
        Ok(Self::proc_meta(
            ino,
            NodeKind::RegularFile,
            0o100444,
            content.len() as u64,
        ))
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        if !Self::is_dir_ino(parent) {
            return Err(FsError::NotADirectory);
        }
        if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&parent)
            && !self.provider.pid_exists(parent - PROC_PID_DIR_BASE)
        {
            return Err(FsError::NotFound);
        }
        let ino = match (parent, name) {
            (p, ".") => p,
            (PROC_ROOT_INO | PROC_SYS_INO | PROC_SELF_INO, "..") => PROC_ROOT_INO,
            (PROC_SYS_KERNEL_INO, "..") => PROC_SYS_INO,
            (p, "..")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                PROC_ROOT_INO
            }
            (PROC_ROOT_INO, "mounts") => PROC_MOUNTS_INO,
            (PROC_ROOT_INO, "meminfo") => PROC_MEMINFO_INO,
            (PROC_ROOT_INO, "version") => PROC_VERSION_INO,
            (PROC_ROOT_INO, "cpuinfo") => PROC_CPUINFO_INO,
            (PROC_ROOT_INO, "sys") => PROC_SYS_INO,
            (PROC_ROOT_INO, "self") => PROC_SELF_INO,
            (PROC_ROOT_INO, "passwd") => PROC_PASSWD_INO,
            (PROC_ROOT_INO, "group") => PROC_GROUP_INO,
            (PROC_ROOT_INO, s) => {
                let Ok(pid) = s.parse::<u64>() else {
                    return Ok(None);
                };
                if pid == 0 || pid > PROC_PID_LIMIT || !self.provider.pid_exists(pid) {
                    return Ok(None);
                }
                PROC_PID_DIR_BASE + pid
            }
            (PROC_SYS_INO, "kernel") => PROC_SYS_KERNEL_INO,
            (PROC_SYS_KERNEL_INO, "pid_max") => PROC_PID_MAX_INO,
            (PROC_SELF_INO, "stat") => PROC_SELF_STAT_INO,
            (PROC_SELF_INO, "status") => PROC_SELF_STATUS_INO,
            (p, "stat")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                PROC_PID_STAT_BASE + (p - PROC_PID_DIR_BASE)
            }
            (p, "status")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                PROC_PID_STATUS_BASE + (p - PROC_PID_DIR_BASE)
            }
            _ => return Ok(None),
        };
        self.stat(ino).map(Some)
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        let entry = |ino: u64, kind: NodeKind, name: &str| DirEntry {
            ino,
            kind,
            name: name.to_string(),
        };
        match dir_ino {
            PROC_ROOT_INO => Ok(vec![
                entry(PROC_ROOT_INO, NodeKind::Directory, "."),
                entry(PROC_ROOT_INO, NodeKind::Directory, ".."),
                entry(PROC_MOUNTS_INO, NodeKind::RegularFile, "mounts"),
                entry(PROC_MEMINFO_INO, NodeKind::RegularFile, "meminfo"),
                entry(PROC_VERSION_INO, NodeKind::RegularFile, "version"),
                entry(PROC_CPUINFO_INO, NodeKind::RegularFile, "cpuinfo"),
                entry(PROC_SYS_INO, NodeKind::Directory, "sys"),
                entry(PROC_SELF_INO, NodeKind::Directory, "self"),
            ]),
            PROC_SYS_INO => Ok(vec![
                entry(PROC_SYS_INO, NodeKind::Directory, "."),
                entry(PROC_ROOT_INO, NodeKind::Directory, ".."),
                entry(PROC_SYS_KERNEL_INO, NodeKind::Directory, "kernel"),
            ]),
            PROC_SYS_KERNEL_INO => Ok(vec![
                entry(PROC_SYS_KERNEL_INO, NodeKind::Directory, "."),
                entry(PROC_SYS_INO, NodeKind::Directory, ".."),
                entry(PROC_PID_MAX_INO, NodeKind::RegularFile, "pid_max"),
            ]),
            PROC_SELF_INO => Ok(vec![
                entry(PROC_SELF_INO, NodeKind::Directory, "."),
                entry(PROC_ROOT_INO, NodeKind::Directory, ".."),
                entry(PROC_SELF_STAT_INO, NodeKind::RegularFile, "stat"),
                entry(PROC_SELF_STATUS_INO, NodeKind::RegularFile, "status"),
            ]),
            p if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) => {
                let pid = p - PROC_PID_DIR_BASE;
                if !self.provider.pid_exists(pid) {
                    return Err(FsError::NotFound);
                }
                Ok(vec![
                    entry(p, NodeKind::Directory, "."),
                    entry(PROC_ROOT_INO, NodeKind::Directory, ".."),
                    entry(PROC_PID_STAT_BASE + pid, NodeKind::RegularFile, "stat"),
                    entry(PROC_PID_STATUS_BASE + pid, NodeKind::RegularFile, "status"),
                ])
            }
            _ => Err(FsError::NotADirectory),
        }
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        if Self::is_dir_ino(ino) {
            return Err(FsError::IsADirectory);
        }
        let content = self.render_file(ino)?;
        let bytes = content.as_bytes();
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

    fn write_at(&self, _ino: u64, _offset: u64, _data: &[u8]) -> Result<usize, FsError> {
        Err(FsError::ReadOnly)
    }

    fn truncate(&self, _ino: u64, _size: u64) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_file(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_dir(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_symlink(
        &self,
        _parent: u64,
        _name: &str,
        _target: &str,
    ) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn read_symlink(&self, _ino: u64) -> Result<String, FsError> {
        Err(FsError::InvalidInput)
    }

    fn hard_link(&self, _target: u64, _parent: u64, _name: &str) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn unlink(&self, _parent: u64, _name: &str) -> Result<(u64, bool), FsError> {
        Err(FsError::ReadOnly)
    }

    fn rmdir(&self, _parent: u64, _name: &str) -> Result<(u64, bool), FsError> {
        Err(FsError::ReadOnly)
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
        Err(FsError::ReadOnly)
    }

    fn sync(&self) -> Result<(), FsError> {
        Ok(())
    }
}
