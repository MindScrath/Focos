//! 文件系统与统一 VFS 层（架构无关，严禁包含 `#[cfg(target_arch)]`）。

pub mod error;
pub mod ext4;
pub mod fat32;
pub mod vfs;

pub use error::FsError;
pub use ext4::{Ext4DirEntry, Ext4Fs, Ext4NodeKind, Ext4Stat, Ext4UnlinkOutcome, FsClock};
pub use fat32::{Fat32DirEntry, Fat32Fs, Fat32Stat};
pub use vfs::{
    ConsoleIo, DevFs, DirEntry, Ext4Filesystem, Fat32Filesystem, FdTable, FileTime, Filesystem,
    FsStats, Metadata, NodeKind, NullConsole, OpenFileDescription, OpenFlags, ProcFs,
    ProcStateProvider, RandomIo, SeekFrom, Vfs,
};
