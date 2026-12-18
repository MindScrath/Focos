//! Linux 扩展属性。先拷入参数，释放文件系统锁以后再写回用户缓冲区。
use super::{
    Scheduler, Task,
    abi::{self, nr::*},
    error::*,
};
use crate::fs::{FsError, vfs::Xattr};
use alloc::vec::Vec;

const MAX_SIZE: usize = 65536;

impl Scheduler {
    pub(super) fn xattr(
        &self,
        task: &Task,
        nr: usize,
        [target, b, c, d, e, _]: [usize; 6],
    ) -> Result<usize> {
        let by_fd = matches!(nr, FSETXATTR | FGETXATTR | FLISTXATTR | FREMOVEXATTR);
        let follow = !matches!(nr, LSETXATTR | LGETXATTR | LLISTXATTR | LREMOVEXATTR);
        let mem = task.memory.borrow();
        let name = || {
            let n = mem
                .c_bytes(b, 256)
                .map_err(|err| if err == ENAMETOOLONG { ERANGE } else { err })?;
            if n.is_empty() {
                return Err(ERANGE);
            }
            Ok(n)
        };
        let (op, buf, size) = match nr {
            SETXATTR | LSETXATTR | FSETXATTR => {
                let flags = e as u32;
                if flags & !3 != 0 {
                    return Err(EINVAL);
                }
                let key = name()?;
                if d > MAX_SIZE {
                    return Err(E2BIG);
                }
                let mut value = Vec::new();
                value.try_reserve_exact(d).map_err(|_| ENOMEM)?;
                value.resize(d, 0);
                if d != 0 {
                    mem.read(c, &mut value)?;
                }
                (Xattr::Set(key, value, flags), 0, 0)
            }
            GETXATTR | LGETXATTR | FGETXATTR => (Xattr::Get(name()?), c, d),
            LISTXATTR | LLISTXATTR | FLISTXATTR => (Xattr::List, b, c),
            REMOVEXATTR | LREMOVEXATTR | FREMOVEXATTR => (Xattr::Remove(name()?), 0, 0),
            _ => return Err(ENOSYS),
        };
        let admin = task.has_init_cap(abi::CAP_SYS_ADMIN);
        let creds = task.fs_creds();
        let result = if by_fd {
            let fd = task.fds.get(target)?;
            let file = fd
                .node()
                .map_err(|err| if err == ENODEV { EOPNOTSUPP } else { err })?;
            file.xattr(op, &creds, admin)
        } else {
            let path = task.path(-100isize as usize, &mem.string(target, 4096)?)?;
            self.with_proc_view(task, || {
                task.volume()
                    .vfs
                    .xattr_as(path.base(), &path.name, follow, op, &creds, admin)
            })
        }
        .map_err(FsError::to_errno)?;
        if size != 0 && !result.is_empty() {
            if size < result.len() {
                return Err(ERANGE);
            }
            mem.write(buf, &result)?;
        }
        Ok(result.len())
    }
}
