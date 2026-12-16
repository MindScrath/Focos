//! 文件系统与统一 VFS 层（架构无关，严禁包含 `#[cfg(target_arch)]`）。

pub mod cpio;
pub mod error;
pub mod ext4;
pub mod fat32;
pub mod sysfs;
pub mod vfs;

pub use cpio::unpack_newc_cpio;
pub use error::FsError;
pub use ext4::{Ext4DirEntry, Ext4Fs, Ext4NodeKind, Ext4Stat, Ext4UnlinkOutcome, FsClock};
pub use fat32::{Fat32DirEntry, Fat32Fs, Fat32Stat};
pub use sysfs::SysFs;
pub use vfs::{
    CGROUP2_SUPER_MAGIC, CTRL_ALL, CTRL_CPU, CTRL_MEMORY, CTRL_PIDS, CgroupFs, CgroupHierarchy,
    CgroupTaskBridge, ConsoleIo, DevFs, DirEntry, Ext4Filesystem, Fat32Filesystem, FdTable,
    FileTime, Filesystem, FsCreds, FsStats, HeapPageStore, IN_ACCESS, IN_ADD_WATCH_VALID,
    IN_ALL_EVENTS, IN_ATTRIB, IN_CLOSE_NOWRITE, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE,
    IN_DELETE_SELF, IN_DONT_FOLLOW, IN_EXCL_UNLINK, IN_IGNORED, IN_ISDIR, IN_MASK_ADD,
    IN_MASK_CREATE, IN_MODIFY, IN_MOVE_SELF, IN_MOVED_FROM, IN_MOVED_TO, IN_ONESHOT, IN_ONLYDIR,
    IN_OPEN, IN_Q_OVERFLOW, IN_UNMOUNT, INOTIFY_MAX_QUEUED_EVENTS, INOTIFY_MAX_USER_INSTANCES,
    INOTIFY_MAX_USER_WATCHES, InotifyEventHeader, InotifyHub, InotifyInstance, InotifyKey,
    LoopConfig, LoopControl, LoopDevice, LoopInfo, LoopInfo64, MAY_EXEC, MAY_READ, MAY_WRITE,
    MagicLinkTarget, Metadata, Mount, MountId, MountNamespace, NodeKind, NullConsole,
    OpenFileDescription, OpenFlags, PathBase, ProcFs, ProcStateProvider, ProcTaskStatus, SeekFrom,
    SerialBackend, SharedVfsCore, Termios, Termios2, TmpFs, TmpPageStore, TtyConsole, TtyReadWait,
    Vfs, Winsize, dev_major, dev_minor, encode_sdev, stat_bytes, statx_bytes,
};
