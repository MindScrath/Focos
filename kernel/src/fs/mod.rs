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
    FileTime, Filesystem, FsCreds, FsStats, HeapPageStore, LoopConfig, LoopControl, LoopDevice,
    LoopInfo, LoopInfo64, MAY_EXEC, MAY_READ, MAY_WRITE, MagicLinkTarget, Metadata, Mount, MountId,
    MountNamespace, NodeKind, NullConsole, OpenFileDescription, OpenFlags, PathBase, ProcFs,
    ProcStateProvider, ProcTaskStatus, SeekFrom, SerialBackend, SharedVfsCore, Termios, Termios2,
    TmpFs, TmpPageStore, TtyConsole, TtyReadWait, Vfs, Winsize, dev_major, dev_minor, stat_bytes,
    statx_bytes,
};
