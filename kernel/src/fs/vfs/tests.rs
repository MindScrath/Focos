//! VFS-001 轻量边界单测（仅覆盖纯逻辑：FD 表与路径/符号链接/只读边界；完整文件语义由官方测试回归验收）。

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::block::{BLOCK_SIZE, BlockDevice, BlockError, MemoryDisk, SparseBlockDevice};
use crate::fs::error::FsError;
use crate::fs::ext4::Ext4Fs;
use crate::fs::fat32::Fat32Fs;
use crate::fs::vfs::{
    DevFs, Ext4Filesystem, Fat32Filesystem, FdTable, NullConsole, OpenFlags, SeekFrom, Vfs,
};

struct VecDisk(Vec<u8>);

impl BlockDevice for VecDisk {
    fn block_count(&self) -> u64 {
        (self.0.len() / BLOCK_SIZE) as u64
    }
    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        MemoryDisk::new(&mut self.0)?.read_block(block, buffer)
    }
    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        MemoryDisk::new(&mut self.0)?.write_block(block, buffer)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

fn make_ext4_vfs() -> (Vfs, Arc<Ext4Filesystem<VecDisk>>) {
    let disk = Ext4Fs::format(VecDisk(vec![0u8; 32 * 1024 * 1024])).unwrap();
    let root_fs = Arc::new(Ext4Filesystem::new(Ext4Fs::mount(disk).unwrap()));
    (Vfs::new(root_fs.clone()), root_fs)
}

#[test]
fn fd_table_dup_fork_shared_offset_and_unlink_while_open() {
    let (vfs, root_fs) = make_ext4_vfs();
    let f = vfs
        .open(
            "/",
            "/shared.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(f.write(b"hello world").unwrap(), 11);
    assert_eq!(f.seek(SeekFrom::Start(0)).unwrap(), 0);

    let mut parent = FdTable::new();
    let fd1 = parent.alloc(f, true);
    let fd2 = parent.dup(fd1).unwrap();
    assert!(parent.is_cloexec(fd1).unwrap());
    assert!(!parent.is_cloexec(fd2).unwrap());
    assert_eq!(parent.dup3(fd1, fd1, false), Err(FsError::InvalidInput));

    let mut buf = [0u8; 5];
    assert_eq!(parent.get(fd1).unwrap().read(&mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");

    let mut child = parent.fork_clone();
    let mut rest = [0u8; 6];
    assert_eq!(child.get(fd2).unwrap().read(&mut rest).unwrap(), 6);
    assert_eq!(&rest, b" world");

    child.close_cloexec();
    assert_eq!(child.get(fd1).err(), Some(FsError::BadFd));
    assert!(child.get(fd2).is_ok());

    // unlink-while-open：目录项删除后已打开 FD 仍可读，最后一个 FD 关闭时回收。
    vfs.unlink("/", "/shared.txt").unwrap();
    assert_eq!(vfs.stat("/", "/shared.txt", true), Err(FsError::NotFound));
    assert_eq!(child.get(fd2).unwrap().seek(SeekFrom::Start(0)).unwrap(), 0);
    assert_eq!(child.get(fd2).unwrap().read(&mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");

    drop(child);
    drop(parent);
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

#[test]
fn vfs_symlink_dotdot_trailing_slash_and_mount_boundaries() {
    let (vfs, root_fs) = make_ext4_vfs();
    vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
        .unwrap();
    vfs.mkdir("/", "/real", 0o755).unwrap();
    vfs.mkdir("/", "/real/sub", 0o755).unwrap();

    let f = vfs
        .open("/", "/real/data", OpenFlags::RDWR | OpenFlags::CREAT, 0o644)
        .unwrap();
    f.write(b"ok").unwrap();
    drop(f);

    // 符号链接展开后再处理 `..`，以及普通文件末尾 `/` 返回 ENOTDIR。
    vfs.symlink("/", "/real/sub", "/alias").unwrap();
    assert!(vfs.stat("/", "/alias/../data", true).is_ok());
    assert_eq!(
        vfs.open("/", "/real/data/", OpenFlags::WRONLY | OpenFlags::TRUNC, 0)
            .err(),
        Some(FsError::NotADirectory)
    );
    assert_eq!(vfs.unlink("/", "/real/data/"), Err(FsError::NotADirectory));

    // 悬空符号链接 + CREAT 创建目标；CREAT|EXCL 返回 AlreadyExists。
    vfs.symlink("/", "/created", "/dangling").unwrap();
    assert_eq!(
        vfs.open(
            "/",
            "/dangling",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644
        )
        .err(),
        Some(FsError::AlreadyExists)
    );
    drop(
        vfs.open("/", "/dangling", OpenFlags::RDWR | OpenFlags::CREAT, 0o644)
            .unwrap(),
    );
    assert!(vfs.stat("/", "/created", true).is_ok());

    // 符号链接目标末尾 `/` 同样保留目录要求（不截断原文件），`CREAT|DIRECTORY` 返回 EINVAL 且不建文件。
    vfs.symlink("/", "/real/data/", "/link_slash").unwrap();
    assert_eq!(
        vfs.open("/", "/link_slash", OpenFlags::WRONLY | OpenFlags::TRUNC, 0)
            .err(),
        Some(FsError::NotADirectory)
    );
    assert_eq!(vfs.stat("/", "/real/data", true).unwrap().size, 2);
    assert_eq!(
        vfs.open(
            "/",
            "/new_dir_file",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::DIRECTORY,
            0o644
        )
        .err(),
        Some(FsError::InvalidInput)
    );
    assert_eq!(vfs.stat("/", "/new_dir_file", true), Err(FsError::NotFound));

    // 虚拟挂载点在目录枚举中可见、禁止重复 mkdir，活跃挂载点及祖先目录禁止 rmdir/rename (EBUSY)。
    assert!(
        vfs.read_dir("/", "/")
            .unwrap()
            .iter()
            .any(|e| e.name == "dev")
    );
    assert_eq!(vfs.mkdir("/", "/dev", 0o755), Err(FsError::AlreadyExists));
    assert_eq!(vfs.rmdir("/", "/dev"), Err(FsError::Busy));
    assert_eq!(vfs.unlink("/", "/dev"), Err(FsError::Busy));
    assert_eq!(
        vfs.rename("/", "/real/data", "/dev/x"),
        Err(FsError::CrossDevice)
    );

    // 含活动子挂载的目录禁止 rename，普通文件不能作为挂载点。
    vfs.mount(
        "/real/sub/child",
        Arc::new(DevFs::new(Arc::new(NullConsole))),
    )
    .unwrap();
    assert_eq!(vfs.rename("/", "/real", "/moved"), Err(FsError::Busy));
    assert_eq!(
        vfs.mount("/real/data", Arc::new(DevFs::new(Arc::new(NullConsole)))),
        Err(FsError::NotADirectory)
    );
    vfs.umount("/real/sub/child").unwrap();

    vfs.umount("/dev").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

#[test]
fn vfs_mount_on_case_insensitive_fat32_matches_host_inode_for_all_aliases() {
    let (vfs, root_fs) = make_ext4_vfs();
    vfs.mkdir("/", "/fat", 0o755).unwrap();
    let fat_disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
    let fat_fs = Arc::new(Fat32Filesystem::new(Fat32Fs::mount(fat_disk).unwrap()));
    vfs.mount("/fat", fat_fs).unwrap();

    vfs.mkdir("/", "/fat/Data", 0o755).unwrap();
    vfs.mkdir("/", "/fat/LongMountDir", 0o755).unwrap();
    let under = vfs
        .open(
            "/",
            "/fat/Data/under.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    under.write(b"under").unwrap();
    drop(under);

    // 挂载子文件系统到 /fat/Data（保留大小写拼写），再通过 /fat/data 访问和卸载。
    let sub_disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
    let sub_fs = Arc::new(Fat32Filesystem::new(Fat32Fs::mount(sub_disk).unwrap()));
    vfs.mount_existing_with("/", "/fat/Data", Some(1001), || Ok(sub_fs.clone()))
        .unwrap();

    let mounted = vfs
        .open(
            "/",
            "/fat/Data/mounted.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    mounted.write(b"mounted").unwrap();
    drop(mounted);

    let alias = vfs
        .open("/", "/fat/data/mounted.txt", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut buf = [0u8; 7];
    assert_eq!(alias.read(&mut buf).unwrap(), 7);
    assert_eq!(&buf, b"mounted");
    drop(alias);

    assert_eq!(
        vfs.stat("/", "/fat/data/under.txt", true),
        Err(FsError::NotFound)
    );
    assert_eq!(
        vfs.mount_existing_with("/", "/fat/data", Some(1002), || Ok(sub_fs.clone())),
        Err(FsError::Busy.to_errno())
    );
    assert_eq!(vfs.rmdir("/", "/fat/data"), Err(FsError::Busy));
    assert_eq!(vfs.unlink("/", "/fat/data"), Err(FsError::Busy));
    assert_eq!(
        vfs.read_dir("/", "/fat")
            .unwrap()
            .iter()
            .filter(|e| e.name.eq_ignore_ascii_case("data"))
            .count(),
        1
    );

    vfs.umount_existing("/", "/fat/data", false).unwrap();
    let restored = vfs
        .open("/", "/fat/data/under.txt", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut ubuf = [0u8; 5];
    assert_eq!(restored.read(&mut ubuf).unwrap(), 5);
    assert_eq!(&ubuf, b"under");
    drop(restored);

    // 8.3 短名别名同样受宿主 `(mount_id, ino)` 挂载点识别保护。
    let sub_disk2 = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
    let sub_fs2 = Arc::new(Fat32Filesystem::new(Fat32Fs::mount(sub_disk2).unwrap()));
    vfs.mount_existing_with("/", "/fat/LongMountDir", Some(1003), || Ok(sub_fs2))
        .unwrap();
    let child = vfs
        .open(
            "/",
            "/fat/LONGMO~1/child.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    child.write(b"sfn").unwrap();
    drop(child);
    assert!(vfs.stat("/", "/fat/LongMountDir/child.txt", true).is_ok());

    // 同一 inode 两个独立 O_APPEND FD 并发追加必须按同一锁内原子 EOF 顺序落盘。
    let a1 = vfs
        .open(
            "/",
            "/fat/LONGMO~1/append.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::APPEND,
            0o644,
        )
        .unwrap();
    let a2 = vfs
        .open(
            "/",
            "/fat/LongMountDir/append.txt",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0o644,
        )
        .unwrap();
    assert_eq!(a1.write(b"FIRST").unwrap(), 5);
    assert_eq!(a2.write(b"SECOND").unwrap(), 6);
    drop(a1);
    drop(a2);
    let r = vfs
        .open("/", "/fat/LongMountDir/append.txt", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut abuf = [0u8; 11];
    assert_eq!(r.read(&mut abuf).unwrap(), 11);
    assert_eq!(&abuf, b"FIRSTSECOND");
    drop(r);

    vfs.umount_existing("/", "/fat/LONGMO~1", false).unwrap();

    vfs.umount("/fat").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

#[test]
fn devfs_block_device_sync_and_truncate_semantics() {
    use crate::block::SharedBlockDevice;
    use crate::fs::vfs::Filesystem;

    struct CustomFlushDev {
        flush_res: fn() -> Result<(), BlockError>,
    }

    impl SharedBlockDevice for CustomFlushDev {
        fn read_only(&self) -> bool {
            false
        }
        fn block_count(&self) -> u64 {
            16
        }
        fn read_block(&self, _block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            buffer.fill(0);
            Ok(())
        }
        fn write_block(&self, _block: u64, _buffer: &[u8]) -> Result<(), BlockError> {
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockError> {
            (self.flush_res)()
        }
    }

    let (vfs, root_fs) = make_ext4_vfs();
    let dev_fs = Arc::new(DevFs::with_block_devices(
        Arc::new(NullConsole),
        vec![
            (
                "unsup".into(),
                Arc::new(CustomFlushDev {
                    flush_res: || Err(BlockError::Unsupported),
                }),
            ),
            (
                "iofail".into(),
                Arc::new(CustomFlushDev {
                    flush_res: || Err(BlockError::Io),
                }),
            ),
        ],
    ));
    vfs.mount("/dev", dev_fs.clone()).unwrap();

    let unsup_fd = vfs.open("/", "/dev/unsup", OpenFlags::RDWR, 0).unwrap();
    assert_eq!(unsup_fd.sync(), Ok(()));
    assert_eq!(
        dev_fs.truncate(unsup_fd.ino(), 0),
        Err(FsError::InvalidInput)
    );
    drop(unsup_fd);

    let iofail_fd = vfs.open("/", "/dev/iofail", OpenFlags::RDWR, 0).unwrap();
    assert_eq!(iofail_fd.sync(), Err(FsError::Io));
    drop(iofail_fd);

    vfs.umount("/dev").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

/// 计数熵源：不注册时目录里没有 `urandom`，注册后每次读给出递增字节。
struct CountingRandom(u8);

impl crate::fs::RandomIo for CountingRandom {
    fn fill(&self, buf: &mut [u8]) -> bool {
        buf.fill(self.0);
        true
    }
}

/// 熵池不可用：节点仍在，但读取必须失败，不能返回可预测字节。
struct UnavailableRandom;

impl crate::fs::RandomIo for UnavailableRandom {
    fn fill(&self, _buf: &mut [u8]) -> bool {
        false
    }
}

#[test]
fn devfs_urandom_only_present_with_source() {
    let (vfs, root_fs) = make_ext4_vfs();
    vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
        .unwrap();
    assert_eq!(
        vfs.open("/", "/dev/urandom", OpenFlags::RDONLY, 0).err(),
        Some(FsError::NotFound)
    );
    assert!(
        !vfs.read_dir("/", "/dev")
            .unwrap()
            .iter()
            .any(|e| e.name == "urandom")
    );
    vfs.umount("/dev").unwrap();

    let dev_fs =
        Arc::new(DevFs::new(Arc::new(NullConsole)).with_random(Arc::new(CountingRandom(0x5a))));
    vfs.mount("/dev", dev_fs).unwrap();
    let names: Vec<_> = vfs
        .read_dir("/", "/dev")
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(names.iter().any(|name| name == "urandom"));

    let file = vfs.open("/", "/dev/urandom", OpenFlags::RDONLY, 0).unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(file.read(&mut buf), Ok(4));
    assert_eq!(buf, [0x5a; 4]);
    drop(file);

    vfs.umount("/dev").unwrap();

    // 注册了随机源但熵池为空：节点存在，读失败。
    vfs.mount(
        "/dev",
        Arc::new(DevFs::new(Arc::new(NullConsole)).with_random(Arc::new(UnavailableRandom))),
    )
    .unwrap();
    let file = vfs.open("/", "/dev/urandom", OpenFlags::RDONLY, 0).unwrap();
    assert_eq!(file.read(&mut buf), Err(FsError::Io));
    drop(file);

    vfs.umount("/dev").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}
