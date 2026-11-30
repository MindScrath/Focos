//! fork/dup 共享打开文件描述，最后一个管道端关闭后唤醒读写者。
use super::{
    error::*,
    files::{Info, InputFile, ProgramFiles},
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    string::String,
};
use core::cell::{Cell, RefCell};

pub const CLOEXEC: usize = 0x80000;
pub const NONBLOCK: usize = 0x800;
pub(super) const FD_LIMIT: usize = 1024;
pub const PIPE_BUF: usize = 4096;

struct Pipe {
    bytes: VecDeque<u8>,
    reader: bool,
    writer: bool,
}

enum Kind {
    Input(Cell<Option<u8>>),
    Console,
    Regular(RefCell<Box<dyn InputFile>>),
    Directory(String),
    ReadPipe(Rc<RefCell<Pipe>>),
    WritePipe(Rc<RefCell<Pipe>>),
}

pub struct OpenFile {
    kind: Kind,
    pub info: Info,
    flags: Cell<usize>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        match &self.kind {
            Kind::ReadPipe(p) => p.borrow_mut().reader = false,
            Kind::WritePipe(p) => p.borrow_mut().writer = false,
            _ => {}
        }
    }
}

impl OpenFile {
    pub fn is_console_input(&self) -> bool {
        matches!(self.kind, Kind::Input(_))
    }
    pub fn pipe_space(&self) -> Option<Result<usize>> {
        let Kind::WritePipe(pipe) = &self.kind else {
            return None;
        };
        let p = pipe.borrow();
        Some(if p.reader {
            Ok(PIPE_BUF - p.bytes.len())
        } else {
            Err(EPIPE)
        })
    }

    pub fn poll_events(&self, requested: i16) -> i16 {
        use super::poll::{ERR, HUP, IN, OUT, RDNORM, WRNORM};
        let (read, write) = (IN | RDNORM, OUT | WRNORM);
        let available = match &self.kind {
            Kind::Input(_) if requested & read != 0 && self.read_ready() => read,
            Kind::Input(_) => 0,
            Kind::Console => write,
            Kind::Regular(_) | Kind::Directory(_) => read | write,
            Kind::ReadPipe(pipe) => {
                let p = pipe.borrow();
                (if p.bytes.is_empty() { 0 } else { read }) | (if p.writer { 0 } else { HUP })
            }
            Kind::WritePipe(pipe) => {
                let p = pipe.borrow();
                (if p.bytes.len() < PIPE_BUF { write } else { 0 })
                    | (if p.reader { 0 } else { ERR })
            }
        };
        available & (requested | HUP | ERR)
    }
    fn new(kind: Kind, mode: u32, flags: usize) -> Rc<Self> {
        Rc::new(Self {
            kind,
            info: Info {
                mode,
                ..Info::default()
            },
            flags: Cell::new(flags),
        })
    }
    pub fn path(&self) -> Result<&str> {
        match &self.kind {
            Kind::Directory(path) => Ok(path),
            _ => Err(ENOTDIR),
        }
    }
    pub fn flags(&self) -> usize {
        self.flags.get()
    }
    pub fn set_flags(&self, flags: usize) {
        self.flags
            .set((self.flags.get() & !NONBLOCK) | (flags & NONBLOCK));
    }
    pub fn pipe_read_len(&self) -> Option<usize> {
        let Kind::ReadPipe(pipe) = &self.kind else {
            return None;
        };
        Some(pipe.borrow().bytes.len())
    }
    pub fn read_ready(&self) -> bool {
        match &self.kind {
            Kind::Input(next) => {
                if next.get().is_none() {
                    next.set(crate::hal::console_try_read());
                }
                next.get().is_some()
            }
            Kind::ReadPipe(p) => {
                let p = p.borrow();
                !p.bytes.is_empty() || !p.writer
            }
            _ => true,
        }
    }
    pub fn read(&self, dst: &mut [u8]) -> Result<usize> {
        match &self.kind {
            Kind::Input(next) => {
                let mut n = 0;
                for out in dst.iter_mut() {
                    let Some(byte) = next.take().or_else(crate::hal::console_try_read) else {
                        break;
                    };
                    *out = if byte == b'\r' { b'\n' } else { byte };
                    n += 1;
                    if *out == b'\n' {
                        break;
                    }
                }
                if n == 0 && !dst.is_empty() {
                    Err(EAGAIN)
                } else {
                    Ok(n)
                }
            }
            Kind::Directory(_) => Err(EISDIR),
            Kind::Regular(f) => f.borrow_mut().read(dst),
            Kind::ReadPipe(p) => {
                let mut p = p.borrow_mut();
                if p.bytes.is_empty() && p.writer && !dst.is_empty() {
                    return Err(EAGAIN);
                }
                let n = dst.len().min(p.bytes.len());
                for (out, byte) in dst[..n].iter_mut().zip(p.bytes.drain(..n)) {
                    *out = byte;
                }
                Ok(n)
            }
            _ => Err(EBADF),
        }
    }
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        match &self.kind {
            Kind::Console => {
                crate::hal::console_write_bytes(data);
                Ok(data.len())
            }
            Kind::WritePipe(p) => {
                let mut p = p.borrow_mut();
                if !p.reader && !data.is_empty() {
                    return Err(EPIPE);
                }
                let n = (PIPE_BUF - p.bytes.len()).min(data.len());
                if n == 0 && !data.is_empty() {
                    return Err(EAGAIN);
                }
                p.bytes.extend(&data[..n]);
                Ok(n)
            }
            _ => Err(EBADF),
        }
    }
    pub fn seek(&self, offset: i64, whence: usize) -> Result<usize> {
        let Kind::Regular(f) = &self.kind else {
            return Err(ESPIPE);
        };
        let mut f = f.borrow_mut();
        let base = match whence {
            0 => 0,
            1 => f.position(),
            2 => self.info.size,
            _ => return Err(EINVAL),
        };
        let pos = base
            .checked_add_signed(offset)
            .filter(|n| *n <= isize::MAX as u64)
            .ok_or(EINVAL)?;
        f.seek(pos)?;
        Ok(pos as usize)
    }
}

#[derive(Clone)]
pub struct Fds(BTreeMap<usize, (Rc<OpenFile>, bool)>);

impl Fds {
    pub fn stdio() -> Self {
        let mut fds = Self(BTreeMap::new());
        let out = OpenFile::new(Kind::Console, 0o020222, 1);
        fds.0.insert(
            0,
            (
                OpenFile::new(Kind::Input(Cell::new(None)), 0o020444, 0),
                false,
            ),
        );
        fds.0.insert(1, (out.clone(), false));
        fds.0.insert(2, (out, false));
        fds
    }
    fn add(&mut self, file: Rc<OpenFile>, from: usize, cloexec: bool) -> Result<usize> {
        let fd = (from..FD_LIMIT)
            .find(|i| !self.0.contains_key(i))
            .ok_or(EMFILE)?;
        self.0.insert(fd, (file, cloexec));
        Ok(fd)
    }
    pub fn get(&self, n: usize) -> Result<&Rc<OpenFile>> {
        Ok(&self.0.get(&n).ok_or(EBADF)?.0)
    }
    pub fn close(&mut self, n: usize) -> Result<()> {
        self.0.remove(&n).map(|_| ()).ok_or(EBADF)
    }
    pub fn on_exec(&mut self) {
        self.0.retain(|_, (_, flag)| !*flag);
    }
    pub fn dup(&mut self, old: usize, from: usize, cloexec: bool) -> Result<usize> {
        if from >= FD_LIMIT {
            return Err(EINVAL);
        }
        self.add(self.get(old)?.clone(), from, cloexec)
    }
    pub fn dup3(&mut self, old: usize, new: usize, flags: usize) -> Result<usize> {
        if old == new || flags & !CLOEXEC != 0 {
            return Err(EINVAL);
        }
        if new >= FD_LIMIT {
            return Err(EBADF);
        }
        self.0.insert(new, (self.get(old)?.clone(), flags != 0));
        Ok(new)
    }
    pub fn fcntl(&mut self, fd: usize, cmd: usize, arg: usize) -> Result<usize> {
        let (file, close) = self.0.get_mut(&fd).ok_or(EBADF)?;
        match cmd {
            0 | 1030 => self.dup(fd, arg, cmd == 1030),
            1 => Ok(usize::from(*close)),
            2 => {
                *close = arg & 1 != 0;
                Ok(0)
            }
            3 => Ok(file.flags()),
            4 => {
                file.set_flags(arg);
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }
    pub fn pipe(&mut self, flags: usize) -> Result<[i32; 2]> {
        if flags & !(CLOEXEC | NONBLOCK) != 0 {
            return Err(EINVAL);
        }
        let mut bytes = VecDeque::new();
        bytes.try_reserve_exact(PIPE_BUF).map_err(|_| ENOMEM)?;
        let shared = Rc::new(RefCell::new(Pipe {
            bytes,
            reader: true,
            writer: true,
        }));
        let r = self.add(
            OpenFile::new(Kind::ReadPipe(shared.clone()), 0o010400, flags & NONBLOCK),
            0,
            flags & CLOEXEC != 0,
        )?;
        match self.add(
            OpenFile::new(Kind::WritePipe(shared), 0o010200, 1 | (flags & NONBLOCK)),
            0,
            flags & CLOEXEC != 0,
        ) {
            Ok(w) => Ok([r as i32, w as i32]),
            Err(e) => {
                self.close(r)?;
                Err(e)
            }
        }
    }
    pub fn open(&mut self, fs: &dyn ProgramFiles, path: &str, flags: usize) -> Result<usize> {
        if flags & 3 != 0 || flags & (0o100 | 0o1000) != 0 {
            return Err(EROFS);
        }
        let info = fs.info(path)?;
        let kind = if info.directory() {
            Kind::Directory(fs.canonical(path)?)
        } else {
            if flags & 0o200000 != 0 {
                return Err(ENOTDIR);
            }
            Kind::Regular(RefCell::new(fs.open(path)?))
        };
        self.add(
            Rc::new(OpenFile {
                kind,
                info,
                flags: Cell::new(flags & !CLOEXEC),
            }),
            0,
            flags & CLOEXEC != 0,
        )
    }
}
