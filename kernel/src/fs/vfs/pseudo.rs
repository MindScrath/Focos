//! 架构无关的 `/dev` 与 `/proc` 伪文件系统后端。

use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::block::{BLOCK_SIZE, SharedBlockDevice};
use crate::fs::error::FsError;
use crate::fs::vfs::{DirEntry, Filesystem, Metadata, NodeKind};

const DEV_ROOT_INO: u64 = 1;
const DEV_NULL_INO: u64 = 2;
const DEV_ZERO_INO: u64 = 3;
const DEV_CONSOLE_INO: u64 = 4;
const DEV_URANDOM_INO: u64 = 5;
const DEV_BLOCK_INO_BASE: u64 = 16;

/// 控制台 I/O 回调接口，用于隔离 `/dev/console` 与底层架构/驱动。
pub trait ConsoleIo: Send + Sync {
    /// 查询不能消耗下一次 read 可取得的字节。
    fn read_ready(&self) -> bool;
    fn read(&self, buf: &mut [u8]) -> Result<usize, FsError>;
    fn write(&self, data: &[u8]) -> Result<usize, FsError>;
}

/// `/dev/urandom` 的随机源回调接口。返回 `false` 表示熵池不可用。
pub trait RandomIo: Send + Sync {
    fn fill(&self, buf: &mut [u8]) -> bool;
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

/// `/dev` 伪文件系统：提供 `null`、`zero`、`console`、`tty`、可选的 `urandom`
/// 及注册的块设备节点。未注册随机源时不暴露 `urandom`，避免给出伪造的随机数。
pub struct DevFs {
    console: Arc<dyn ConsoleIo>,
    random: Option<Arc<dyn RandomIo>>,
    block_devices: Vec<(String, Arc<dyn SharedBlockDevice>)>,
}

impl DevFs {
    pub fn new(console: Arc<dyn ConsoleIo>) -> Self {
        Self {
            console,
            random: None,
            block_devices: Vec::new(),
        }
    }

    pub fn with_block_devices(
        console: Arc<dyn ConsoleIo>,
        block_devices: Vec<(String, Arc<dyn SharedBlockDevice>)>,
    ) -> Self {
        Self {
            console,
            random: None,
            block_devices,
        }
    }

    /// 注册 `/dev/urandom` 的随机源。未调用时该节点不存在。
    pub fn with_random(mut self, random: Arc<dyn RandomIo>) -> Self {
        self.random = Some(random);
        self
    }

    fn block_slot(&self, ino: u64) -> Option<(&str, &Arc<dyn SharedBlockDevice>)> {
        let idx = usize::try_from(ino.checked_sub(DEV_BLOCK_INO_BASE)?).ok()?;
        let (name, dev) = self.block_devices.get(idx)?;
        Some((name.as_str(), dev))
    }

    fn dev_meta(ino: u64, kind: NodeKind, mode: u16) -> Metadata {
        Metadata {
            dev: 2,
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
            DEV_ROOT_INO => Ok(Self::dev_meta(ino, NodeKind::Directory, 0o040755)),
            DEV_NULL_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020666)),
            DEV_ZERO_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020666)),
            DEV_CONSOLE_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020620)),
            DEV_URANDOM_INO if self.random.is_some() => {
                Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020666))
            }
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
        if parent != DEV_ROOT_INO {
            return Err(FsError::NotADirectory);
        }
        let ino = match name {
            "." | ".." => DEV_ROOT_INO,
            "null" => DEV_NULL_INO,
            "zero" => DEV_ZERO_INO,
            "console" | "tty" => DEV_CONSOLE_INO,
            "urandom" if self.random.is_some() => DEV_URANDOM_INO,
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
        ];
        if self.random.is_some() {
            entries.push(DirEntry {
                ino: DEV_URANDOM_INO,
                kind: NodeKind::CharDevice,
                name: "urandom".to_string(),
            });
        }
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
            DEV_URANDOM_INO => {
                let Some(random) = self.random.as_ref() else {
                    return Err(FsError::NotFound);
                };
                if !random.fill(buf) {
                    return Err(FsError::Io);
                }
                Ok(buf.len())
            }
            DEV_ROOT_INO => Err(FsError::IsADirectory),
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
            DEV_NULL_INO | DEV_ZERO_INO => Ok(data.len()),
            DEV_CONSOLE_INO => self.console.write(data),
            DEV_ROOT_INO => Err(FsError::IsADirectory),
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
            DEV_NULL_INO | DEV_ZERO_INO | DEV_CONSOLE_INO => Err(FsError::InvalidInput),
            DEV_ROOT_INO => Err(FsError::IsADirectory),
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

/// `/proc` 动态状态提供方，返回真实的内核运行时状态。
pub trait ProcStateProvider: Send + Sync {
    /// 返回 `/proc/mounts` 的实时挂载表文本。
    fn mounts_text(&self) -> String;
    /// 返回当前可用物理内存（KiB）与总物理内存（KiB）。
    fn memory_kib(&self) -> (u64, u64);
}

/// `/proc` 伪文件系统：提供 `mounts`、`meminfo`、`version`。
pub struct ProcFs {
    provider: Arc<dyn ProcStateProvider>,
}

impl ProcFs {
    pub fn new(provider: Arc<dyn ProcStateProvider>) -> Self {
        Self { provider }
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
        match ino {
            PROC_ROOT_INO => Ok(Self::proc_meta(ino, NodeKind::Directory, 0o040555, 0)),
            PROC_MOUNTS_INO | PROC_MEMINFO_INO | PROC_VERSION_INO => {
                let content = self.render_file(ino)?;
                Ok(Self::proc_meta(
                    ino,
                    NodeKind::RegularFile,
                    0o100444,
                    content.len() as u64,
                ))
            }
            _ => Err(FsError::NotFound),
        }
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        if parent != PROC_ROOT_INO {
            return Err(FsError::NotADirectory);
        }
        let ino = match name {
            "." | ".." => PROC_ROOT_INO,
            "mounts" => PROC_MOUNTS_INO,
            "meminfo" => PROC_MEMINFO_INO,
            "version" => PROC_VERSION_INO,
            _ => return Ok(None),
        };
        self.stat(ino).map(Some)
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        if dir_ino != PROC_ROOT_INO {
            return Err(FsError::NotADirectory);
        }
        Ok(vec![
            DirEntry {
                ino: PROC_ROOT_INO,
                kind: NodeKind::Directory,
                name: ".".to_string(),
            },
            DirEntry {
                ino: PROC_ROOT_INO,
                kind: NodeKind::Directory,
                name: "..".to_string(),
            },
            DirEntry {
                ino: PROC_MOUNTS_INO,
                kind: NodeKind::RegularFile,
                name: "mounts".to_string(),
            },
            DirEntry {
                ino: PROC_MEMINFO_INO,
                kind: NodeKind::RegularFile,
                name: "meminfo".to_string(),
            },
            DirEntry {
                ino: PROC_VERSION_INO,
                kind: NodeKind::RegularFile,
                name: "version".to_string(),
            },
        ])
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        if ino == PROC_ROOT_INO {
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
