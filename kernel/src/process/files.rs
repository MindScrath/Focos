//! #5 通过只读文件接口取得程序和脚本，后续由统一 VFS 提供同一入口。
use super::error::*;
use crate::block::{BLOCK_SIZE, BlockDevice, BlockError};
use alloc::{
    boxed::Box,
    rc::Rc,
    string::{String, ToString},
    vec::Vec,
};
use core::{cell::Cell, error::Error, fmt};
use ext4_view::{Ext4, Ext4Error, Ext4Read};

#[derive(Clone, Copy, Default)]
pub struct Info {
    pub mode: u32,
    pub size: u64,
    pub uid: u32,
    pub gid: u32,
    /// 时间用 Linux timespec 的秒、纳秒表示。
    pub accessed: (i64, u32),
    pub modified: (i64, u32),
}

impl Info {
    pub fn directory(self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
    fn from_ext4(m: ext4_view::Metadata) -> Result<Self> {
        let kind = if m.is_dir() {
            0o040000
        } else if m.is_symlink() {
            0o120000
        } else if m.file_type().is_regular_file() {
            0o100000
        } else {
            return Err(EACCES);
        };
        Ok(Self {
            mode: kind | u32::from(m.mode()),
            size: m.len(),
            uid: m.uid(),
            gid: m.gid(),
            accessed: (m.accessed().seconds(), m.accessed().nanoseconds()),
            modified: (m.modified().seconds(), m.modified().nanoseconds()),
        })
    }
}

pub trait InputFile {
    fn read(&mut self, dst: &mut [u8]) -> Result<usize>;
    fn position(&self) -> u64;
    fn seek(&mut self, pos: u64) -> Result<()>;
}

pub trait ProgramFiles {
    /// 按已解析的可执行文件选择运行时，返回值属于这个进程。
    fn for_program(self: Rc<Self>, canonical: &str) -> Rc<dyn ProgramFiles>;
    /// 文件源完成的 512 字节块读取数，供当前执行系统调用的进程记账。
    fn sectors_read(&self) -> u64;
    fn info(&self, path: &str) -> Result<Info>;
    fn symlink_info(&self, path: &str) -> Result<Info>;
    fn exists(&self, path: &str) -> Result<bool> {
        match self.info(path) {
            Ok(_) => Ok(true),
            Err(ENOENT) => Ok(false),
            Err(e) => Err(e),
        }
    }
    fn open(&self, path: &str) -> Result<Box<dyn InputFile>>;
    fn canonical(&self, path: &str) -> Result<String>;
    fn mkdir(&self, path: &str, mode: usize) -> Result<()>;

    fn executable(&self, path: &str) -> Result<Vec<u8>> {
        // TODO(#22): 统一 VFS 接入后按 PT_LOAD 读取文件区间，共用块缓存以减少重复读盘。
        let info = self.info(path)?;
        if info.directory() || info.mode & 0o111 == 0 {
            return Err(EACCES);
        }
        let len = usize::try_from(info.size).map_err(|_| ENOMEM)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| ENOMEM)?;
        data.resize(len, 0);
        let mut input = self.open(path)?;
        let mut pos = 0;
        while pos < len {
            let n = input.read(&mut data[pos..])?;
            if n == 0 {
                return Err(EIO);
            }
            pos += n;
        }
        Ok(data)
    }
}

#[derive(Debug)]
struct DiskError(BlockError);
impl fmt::Display for DiskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}
impl Error for DiskError {}

struct Reader<D>(D, Rc<Cell<u64>>);
impl<D: BlockDevice> Ext4Read for Reader<D> {
    fn read(
        &mut self,
        start: u64,
        dst: &mut [u8],
    ) -> core::result::Result<(), Box<dyn Error + Send + Sync>> {
        let end = start
            .checked_add(dst.len() as u64)
            .ok_or(DiskError(BlockError::OutOfBounds))?;
        if end.div_ceil(BLOCK_SIZE as u64) > self.0.block_count() {
            return Err(Box::new(DiskError(BlockError::OutOfBounds)));
        }
        let mut sector = [0u8; BLOCK_SIZE];
        let mut done = 0;
        while done < dst.len() {
            let pos = start + done as u64;
            let offset = (pos % BLOCK_SIZE as u64) as usize;
            let n = (BLOCK_SIZE - offset).min(dst.len() - done);
            self.0
                .read_block(pos / BLOCK_SIZE as u64, &mut sector)
                .map_err(DiskError)?;
            self.1.set(self.1.get().saturating_add(1));
            dst[done..done + n].copy_from_slice(&sector[offset..offset + n]);
            done += n;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct BootVolume(Ext4, Option<&'static str>, Rc<Cell<u64>>);

impl BootVolume {
    pub fn mount(device: impl BlockDevice + 'static) -> core::result::Result<Self, Ext4Error> {
        let sectors = Rc::new(Cell::new(0));
        Ext4::load(Box::new(Reader(device, sectors.clone()))).map(|fs| Self(fs, None, sectors))
    }

    fn resolve<'a>(&self, path: &'a str) -> Result<alloc::borrow::Cow<'a, str>> {
        use alloc::borrow::Cow;
        let Some(dir) = self.1 else {
            return Ok(Cow::Borrowed(path));
        };
        let alias = match path {
            "/bin/sh" | "/bin/busybox" => alloc::format!("{dir}/busybox"),
            "/lib/ld-linux-riscv64-lp64d.so.1" => "/glibc/lib/ld-linux-riscv64-lp64d.so.1".into(),
            // 这份比赛镜像的 musl libc 与 UnixBench 都使用 RISC-V 软浮点 ABI。
            "/lib/ld-musl-riscv64-sf.so.1" => "/musl/lib/libc.so".into(),
            s if s.starts_with("/lib/") => alloc::format!("{dir}{s}"),
            _ => return Ok(Cow::Borrowed(path)),
        };
        if self.0.exists(path).map_err(errno)? {
            Ok(Cow::Borrowed(path))
        } else {
            Ok(Cow::Owned(alias))
        }
    }
}

fn errno(error: Ext4Error) -> isize {
    match error {
        Ext4Error::NotFound => ENOENT,
        Ext4Error::NotADirectory => ENOTDIR,
        Ext4Error::IsADirectory => EISDIR,
        Ext4Error::PathTooLong => ENAMETOOLONG,
        Ext4Error::MalformedPath | Ext4Error::NotAbsolute => EINVAL,
        Ext4Error::TooManySymlinks => 40,
        _ => EIO,
    }
}

impl InputFile for ext4_view::File {
    fn read(&mut self, dst: &mut [u8]) -> Result<usize> {
        self.read_bytes(dst).map_err(errno)
    }
    fn position(&self) -> u64 {
        ext4_view::File::position(self)
    }
    fn seek(&mut self, pos: u64) -> Result<()> {
        self.seek_to(pos).map_err(errno)
    }
}

impl ProgramFiles for BootVolume {
    fn for_program(self: Rc<Self>, canonical: &str) -> Rc<dyn ProgramFiles> {
        // 仅用于比赛盘的别名。fork 继承视图，exec 成功后再切换当前进程的视图。
        let suite = ["/musl", "/glibc"].into_iter().find(|dir| {
            canonical
                .strip_prefix(dir)
                .is_some_and(|tail| tail.starts_with('/'))
        });
        match suite {
            Some(dir) if self.1 != Some(dir) => {
                Rc::new(Self(self.0.clone(), Some(dir), self.2.clone()))
            }
            _ => self,
        }
    }
    fn mkdir(&self, path: &str, _mode: usize) -> Result<()> {
        let path = path.trim_end_matches('/');
        if path.is_empty() {
            return Err(EEXIST);
        }
        let (parent, _) = path.rsplit_once('/').ok_or(EINVAL)?;
        if !self
            .info(if parent.is_empty() { "/" } else { parent })?
            .directory()
        {
            return Err(ENOTDIR);
        }
        match self.symlink_info(path) {
            Ok(_) => Err(EEXIST),
            Err(ENOENT) => Err(EROFS),
            Err(e) => Err(e),
        }
    }
    fn sectors_read(&self) -> u64 {
        self.2.get()
    }
    fn info(&self, path: &str) -> Result<Info> {
        Info::from_ext4(
            self.0
                .metadata(self.resolve(path)?.as_ref())
                .map_err(errno)?,
        )
    }
    fn symlink_info(&self, path: &str) -> Result<Info> {
        Info::from_ext4(
            self.0
                .symlink_metadata(self.resolve(path)?.as_ref())
                .map_err(errno)?,
        )
    }
    fn open(&self, path: &str) -> Result<Box<dyn InputFile>> {
        Ok(Box::new(
            self.0.open(self.resolve(path)?.as_ref()).map_err(errno)?,
        ))
    }
    fn canonical(&self, path: &str) -> Result<String> {
        let path = self
            .0
            .canonicalize(self.resolve(path)?.as_ref())
            .map_err(errno)?;
        Ok(path.as_path().to_str().map_err(|_| EINVAL)?.to_string())
    }
}
