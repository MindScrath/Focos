//! fork/dup 共享打开文件描述，最后一个管道端关闭后唤醒读写者。
use super::{BootVolume, error::*};
use crate::fs::{FdTable, FsError, Metadata, NodeKind, OpenFileDescription, OpenFlags, SeekFrom};
use alloc::{collections::VecDeque, rc::Rc, sync::Arc};
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU64, Ordering};

const APPEND: usize = 0x400;
static NEXT_PIPE: AtomicU64 = AtomicU64::new(1);

pub const CLOEXEC: usize = 0x80000;
pub const NONBLOCK: usize = 0x800;
pub(super) const FD_LIMIT: usize = 1024;
pub const PIPE_BUF: usize = 4096;

struct Pipe {
    ino: u64,
    bytes: VecDeque<u8>,
    reader: bool,
    writer: bool,
}

enum Kind {
    Node(Arc<OpenFileDescription>),
    ReadPipe(Rc<RefCell<Pipe>>),
    WritePipe(Rc<RefCell<Pipe>>),
    /// 多个 FD 可以指向同一个连接（dup、fork、accept），最后一个引用关闭时才拆栈。
    Socket(Rc<crate::net::Socket>),
}

pub struct OpenFile {
    kind: Kind,
    mode: u16,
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
        matches!(&self.kind, Kind::Node(f) if f.readable() && f.console_io().is_some())
    }
    pub fn is_socket(&self) -> bool {
        matches!(&self.kind, Kind::Socket(_))
    }
    pub fn socket(&self) -> Result<&Rc<crate::net::Socket>> {
        match &self.kind {
            Kind::Socket(socket) => Ok(socket),
            _ => Err(ENOTSOCK),
        }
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
            Kind::Node(f) => match f.console_io() {
                Some(console) => {
                    let input = requested & read != 0 && f.readable() && console.read_ready();
                    (if input { read } else { 0 }) | (if f.writable() { write } else { 0 })
                }
                None => read | write,
            },
            Kind::ReadPipe(pipe) => {
                let p = pipe.borrow();
                (if p.bytes.is_empty() { 0 } else { read }) | (if p.writer { 0 } else { HUP })
            }
            Kind::WritePipe(pipe) => {
                let p = pipe.borrow();
                (if p.bytes.len() < PIPE_BUF { write } else { 0 })
                    | (if p.reader { 0 } else { ERR })
            }
            Kind::Socket(socket) => {
                let mut events = 0;
                if requested & read != 0 && socket.read_ready() {
                    events |= read;
                }
                if requested & write != 0 {
                    events |= write;
                }
                events
            }
        };
        available & (requested | HUP | ERR)
    }
    fn new(kind: Kind, mode: u16, flags: usize) -> Rc<Self> {
        Rc::new(Self {
            kind,
            mode,
            flags: Cell::new(flags),
        })
    }
    pub fn flags(&self) -> usize {
        self.flags.get()
    }
    pub fn set_flags(&self, flags: usize) {
        self.flags
            .set((self.flags.get() & !(NONBLOCK | APPEND)) | (flags & (NONBLOCK | APPEND)));
    }
    pub fn pipe_read_len(&self) -> Option<usize> {
        let Kind::ReadPipe(pipe) = &self.kind else {
            return None;
        };
        Some(pipe.borrow().bytes.len())
    }
    pub fn read_ready(&self) -> bool {
        match &self.kind {
            Kind::Node(f) => !f.readable() || f.console_io().is_none_or(|c| c.read_ready()),
            Kind::ReadPipe(p) => {
                let p = p.borrow();
                !p.bytes.is_empty() || !p.writer
            }
            Kind::Socket(socket) => socket.read_ready(),
            _ => true,
        }
    }
    pub fn read(&self, dst: &mut [u8]) -> Result<usize> {
        match &self.kind {
            Kind::Node(f) => f.read(dst).map_err(FsError::to_errno),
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
            Kind::Socket(socket) => socket.read(dst),
            _ => Err(EBADF),
        }
    }
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        match &self.kind {
            Kind::Node(f) => f
                .write_with_append(data, self.flags() & APPEND != 0)
                .map_err(FsError::to_errno),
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
            Kind::Socket(socket) => socket.write(data, None),
            _ => Err(EBADF),
        }
    }
    pub fn seek(&self, offset: i64, whence: usize) -> Result<usize> {
        let f = self.node().map_err(|_| ESPIPE)?;
        let pos = match whence {
            0 => SeekFrom::Start(u64::try_from(offset).map_err(|_| EINVAL)?),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return Err(EINVAL),
        };
        Ok(f.seek(pos).map_err(FsError::to_errno)? as usize)
    }
    pub fn node(&self) -> Result<&Arc<OpenFileDescription>> {
        match &self.kind {
            Kind::Node(f) => Ok(f),
            _ => Err(ENODEV),
        }
    }
    pub fn fs_stats(&self) -> Result<crate::fs::FsStats> {
        use crate::fs::FsStats;
        match &self.kind {
            Kind::Node(f) => f.stats().map_err(FsError::to_errno),
            Kind::ReadPipe(_) | Kind::WritePipe(_) => Ok(FsStats::pseudo(0x50495045, 4, false)),
            Kind::Socket(_) => Ok(FsStats::pseudo(0x534f434b, 4, false)),
        }
    }

    pub fn metadata(&self) -> Result<Metadata> {
        let (dev, ino, kind) = match &self.kind {
            Kind::Node(f) => return f.stat().map_err(FsError::to_errno),
            Kind::ReadPipe(p) | Kind::WritePipe(p) => (4, p.borrow().ino, NodeKind::Fifo),
            Kind::Socket(_) => (
                4,
                NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
                NodeKind::Socket,
            ),
        };
        Ok(Metadata {
            dev,
            ino,
            kind,
            mode: self.mode,
            uid: 0,
            gid: 0,
            nlink: 1,
            size: 0,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        })
    }
}

#[derive(Clone)]
pub struct Fds(FdTable<Rc<OpenFile>>);

impl Fds {
    pub fn stdio(fs: &BootVolume) -> Result<Self> {
        let mut fds = Self(FdTable::new());
        fds.open(fs, "/dev/console", 0, 0)?;
        let out = fds.open(fs, "/dev/console", 1, 0)?;
        fds.dup(out, 2, false)?;
        Ok(fds)
    }
    fn add(&mut self, file: Rc<OpenFile>, from: usize, cloexec: bool) -> Result<usize> {
        let fd = self.0.free_from(from, FD_LIMIT).ok_or(EMFILE)?;
        self.0.install(fd, file, cloexec);
        Ok(fd)
    }
    pub fn get(&self, n: usize) -> Result<&Rc<OpenFile>> {
        self.0.get_ref(n).map_err(FsError::to_errno)
    }
    pub fn close(&mut self, n: usize) -> Result<()> {
        self.0.close(n).map_err(FsError::to_errno)
    }
    pub fn on_exec(&mut self) {
        self.0.close_cloexec();
    }
    pub fn dup(&mut self, old: usize, from: usize, cloexec: bool) -> Result<usize> {
        if from >= FD_LIMIT {
            return Err(EINVAL);
        }
        self.add(self.get(old)?.clone(), from, cloexec)
    }
    pub fn dup3(&mut self, old: usize, new: usize, flags: usize) -> Result<usize> {
        if flags & !CLOEXEC != 0 {
            return Err(EINVAL);
        }
        if new >= FD_LIMIT {
            return Err(EBADF);
        }
        self.0.dup3(old, new, flags != 0).map_err(FsError::to_errno)
    }
    pub fn fcntl(&mut self, fd: usize, cmd: usize, arg: usize) -> Result<usize> {
        let file = self.get(fd)?;
        match cmd {
            0 | 1030 => self.dup(fd, arg, cmd == 1030),
            1 => Ok(usize::from(
                self.0.is_cloexec(fd).map_err(FsError::to_errno)?,
            )),
            2 => {
                self.0
                    .set_cloexec(fd, arg & 1 != 0)
                    .map_err(FsError::to_errno)?;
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
            ino: NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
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
    /// 把新建的 socket 装进空闲 FD。
    pub fn socket(&mut self, socket: Rc<crate::net::Socket>, cloexec: bool) -> Result<usize> {
        let fd = self.0.free_from(0, FD_LIMIT).ok_or(EMFILE)?;
        self.0.install(
            fd,
            OpenFile::new(Kind::Socket(socket), 0o0140777, 0),
            cloexec,
        );
        Ok(fd)
    }

    pub fn open(
        &mut self,
        fs: &BootVolume,
        path: &str,
        flags: usize,
        mode: usize,
    ) -> Result<usize> {
        let fd = self.0.free_from(0, FD_LIMIT).ok_or(EMFILE)?;
        let mut options = match flags & 3 {
            0 => OpenFlags::RDONLY,
            1 => OpenFlags::WRONLY,
            2 => OpenFlags::RDWR,
            _ => return Err(EINVAL),
        };
        const CREAT: usize = 0x40;
        const EXCL: usize = 0x80;
        const TRUNC: usize = 0x200;
        const DIRECTORY: usize = 0x10000;
        const NOFOLLOW: usize = 0x20000;
        const LARGEFILE: usize = 0x8000;
        const NOCTTY: usize = 0x100;
        if flags
            & !(3
                | CREAT
                | EXCL
                | TRUNC
                | APPEND
                | DIRECTORY
                | NOFOLLOW
                | CLOEXEC
                | NONBLOCK
                | LARGEFILE
                | NOCTTY)
            != 0
        {
            return Err(EOPNOTSUPP);
        }
        for (bit, opt) in [
            (CREAT, OpenFlags::CREAT),
            (EXCL, OpenFlags::EXCL),
            (TRUNC, OpenFlags::TRUNC),
            (APPEND, OpenFlags::APPEND),
            (DIRECTORY, OpenFlags::DIRECTORY),
            (NOFOLLOW, OpenFlags::NOFOLLOW),
        ] {
            if flags & bit != 0 {
                options |= opt;
            }
        }
        let node = fs.open(path, options, mode as u16 & 0o7777)?;
        let keep = flags & !(CREAT | EXCL | TRUNC | CLOEXEC | NOCTTY);
        self.0.install(
            fd,
            OpenFile::new(Kind::Node(node), 0, keep),
            flags & CLOEXEC != 0,
        );
        Ok(fd)
    }
}
