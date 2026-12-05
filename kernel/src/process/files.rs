//! 进程和 ELF 加载器共用同一 VFS。比赛盘的库目录别名只属于当前进程。
use super::{error::*, filemap::FileMappings, shm::ShmTable};
use crate::fs::{FsError, Metadata, NodeKind, OpenFileDescription, OpenFlags, Vfs};
use alloc::{borrow::Cow, format, rc::Rc, string::String, sync::Arc, vec::Vec};

#[derive(Clone)]
pub struct BootVolume {
    pub(super) vfs: Vfs,
    pub(super) mappings: Rc<FileMappings>,
    pub(super) shm: Rc<ShmTable>,
    suite: Option<&'static str>,
}

impl BootVolume {
    pub fn new(vfs: Vfs) -> Self {
        Self {
            vfs,
            mappings: Rc::default(),
            shm: Rc::default(),
            suite: None,
        }
    }

    pub(super) fn for_program(self: Rc<Self>, canonical: &str) -> Rc<Self> {
        let suite = ["/musl", "/glibc"].into_iter().find(|dir| {
            canonical
                .strip_prefix(dir)
                .is_some_and(|s| s.starts_with('/'))
        });
        if suite.is_some() && self.suite != suite {
            Rc::new(Self {
                suite,
                ..(*self).clone()
            })
        } else {
            self
        }
    }

    pub(super) fn resolve<'a>(&self, path: &'a str) -> Result<Cow<'a, str>> {
        if matches!(path, "/etc/passwd" | "/etc/group") {
            let fallback = if path == "/etc/passwd" {
                "/proc/passwd"
            } else {
                "/proc/group"
            };
            return match self.vfs.stat("/", path, false) {
                Ok(_) => Ok(Cow::Borrowed(path)),
                Err(FsError::NotFound) => Ok(Cow::Borrowed(fallback)),
                Err(e) => Err(e.to_errno()),
            };
        }
        let Some(dir) = self.suite else {
            return Ok(Cow::Borrowed(path));
        };
        let alias = match path {
            "/bin/sh" | "/bin/bash" | "/bin/busybox" | "/bin/true" | "/bin/false" | "/bin/cp"
            | "/bin/ls" | "/bin/cat" | "/bin/echo" | "/bin/rm" | "/bin/mkdir" | "/bin/mv"
            | "/bin/touch" | "/bin/sleep" | "/bin/grep" | "/bin/sed" | "/bin/awk"
            | "/bin/basename" | "/bin/dirname" | "/bin/test" | "/bin/env" | "/bin/uname"
            | "/bin/pwd" | "/bin/wc" | "/bin/sort" | "/bin/head" | "/bin/tail" | "/bin/cut"
            | "/bin/tr" | "/bin/chmod" | "/bin/ln" | "/bin/stat" | "/bin/date" | "/bin/kill"
            | "/bin/dd" | "/bin/od" | "/bin/tee" | "/bin/printf" | "/bin/which"
            | "/bin/timeout" => format!("{dir}/busybox"),
            "/lib/ld-linux-riscv64-lp64d.so.1" => "/glibc/lib/ld-linux-riscv64-lp64d.so.1".into(),
            "/lib/ld-musl-riscv64.so.1" | "/lib/ld-musl-riscv64-sf.so.1" => {
                "/musl/lib/libc.so".into()
            }
            s if s.starts_with("/lib/") => format!("{dir}{s}"),
            _ => return Ok(Cow::Borrowed(path)),
        };
        match self.vfs.stat("/", path, false) {
            Ok(_) => Ok(Cow::Borrowed(path)),
            Err(FsError::NotFound) => Ok(Cow::Owned(alias)),
            Err(e) => Err(e.to_errno()),
        }
    }
    pub fn exists(&self, path: &str) -> Result<bool> {
        match self.info(path) {
            Ok(_) => Ok(true),
            Err(ENOENT) => Ok(false),
            Err(e) => Err(e),
        }
    }
    pub fn is_executable_file(&self, path: &str) -> Result<bool> {
        match self.info(path) {
            Ok(info) => Ok(info.kind == NodeKind::RegularFile && info.mode & 0o111 != 0),
            Err(ENOENT) => Ok(false),
            Err(e) => Err(e),
        }
    }
    pub(super) fn info(&self, path: &str) -> Result<Metadata> {
        self.vfs
            .stat("/", &self.resolve(path)?, true)
            .map_err(FsError::to_errno)
    }
    pub(super) fn read_only_with_follow(&self, path: &str, follow: bool) -> Result<bool> {
        self.vfs
            .read_only_with_follow(&self.resolve(path)?, follow)
            .map_err(FsError::to_errno)
    }
    pub(super) fn symlink_info(&self, path: &str) -> Result<Metadata> {
        self.vfs
            .stat("/", &self.resolve(path)?, false)
            .map_err(FsError::to_errno)
    }
    pub(super) fn canonical(&self, path: &str) -> Result<String> {
        self.vfs
            .canonical("/", &self.resolve(path)?)
            .map_err(FsError::to_errno)
    }
    pub(super) fn open(
        &self,
        path: &str,
        flags: OpenFlags,
        mode: u16,
    ) -> Result<Arc<OpenFileDescription>> {
        let node = self
            .vfs
            .open("/", &self.resolve(path)?, flags, mode)
            .map_err(FsError::to_errno)?;
        if flags.contains(OpenFlags::TRUNC) && flags.intersects(OpenFlags::WRONLY | OpenFlags::RDWR)
        {
            self.mappings.truncated(&node, 0);
        }
        Ok(node)
    }
    pub(super) fn executable(&self, path: &str) -> Result<Executable> {
        let node = self.open(path, OpenFlags::RDONLY, 0)?;
        let info = node.stat().map_err(FsError::to_errno)?;
        if info.kind != NodeKind::RegularFile || info.mode & 0o111 == 0 {
            return Err(EACCES);
        }
        Ok(Executable {
            node,
            size: info.size,
            mappings: self.mappings.clone(),
        })
    }
}

/// 装载期间保持 inode 打开。定位读取不改变描述符偏移，并能看到尚未同步的共享页。
pub(super) struct Executable {
    node: Arc<OpenFileDescription>,
    pub size: u64,
    mappings: Rc<FileMappings>,
}

impl Executable {
    pub fn check_range(&self, offset: u64, size: usize) -> Result<()> {
        offset
            .checked_add(size as u64)
            .filter(|end| *end <= self.size)
            .map(|_| ())
            .ok_or(ENOEXEC)
    }

    pub fn read_exact_at(&self, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
        self.check_range(offset, buf.len())?;
        while !buf.is_empty() {
            let n = self.node.read_at(offset, buf).map_err(FsError::to_errno)?;
            if n == 0 {
                return Err(EIO);
            }
            self.mappings
                .overlay_read(&self.node, offset, &mut buf[..n]);
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    pub fn read_bytes(&self, offset: u64, size: usize) -> Result<Vec<u8>> {
        self.check_range(offset, size)?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(size).map_err(|_| ENOMEM)?;
        buf.resize(size, 0);
        self.read_exact_at(offset, &mut buf)?;
        Ok(buf)
    }
}
