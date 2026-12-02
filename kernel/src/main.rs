#![no_std]
#![no_main]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use alloc::{
    format,
    string::{String, ToString},
    vec,
};
use core::sync::atomic::{AtomicU64, Ordering};
use focos_kernel::block::{
    BLOCK_SIZE, BlockDevice, BlockError, MutexBlockDevice, SharedBlockDevice, SparseBlockDevice,
    probe_mbr_partition,
};
use focos_kernel::drivers::virtio_blk::VirtIOBlock;
use focos_kernel::fs::{
    DevFs, Ext4Filesystem, Ext4Fs, Fat32Fs, FsClock, FsError, NullConsole, OpenFlags, ProcFs,
    ProcStateProvider, TmpFs, Vfs,
};
use focos_kernel::process::{self, BootVolume};
use focos_kernel::{hal, mm, platform};

static BOOT_TIMEBASE_HZ: AtomicU64 = AtomicU64::new(0);

const ALL_OFFICIAL_SUITES: &[&str] = &["musl", "glibc"];
const ALL_OFFICIAL_GROUPS: &[&str] = &[
    "basic",
    "busybox",
    "lua",
    "libctest",
    "libcbench",
    "iozone",
    "unixbench",
    "lmbench",
    "iperf",
    "netperf",
    "cyclictest",
    "ltp",
];

/// 提供给文件系统层的时间戳回调：优先使用 RTC 实时时间，无 RTC 时退化为单调时钟，保证增量 `make` 语义。
fn kernel_fs_timespec() -> (i64, u32) {
    let ns = process::runtime::realtime_ns().unwrap_or_else(|| {
        let freq = BOOT_TIMEBASE_HZ.load(Ordering::Relaxed);
        if freq == 0 {
            0
        } else {
            let ns = u128::from(hal::read_time()) * 1_000_000_000 / u128::from(freq);
            u64::try_from(ns).unwrap_or(u64::MAX)
        }
    });
    ((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as u32)
}

#[derive(Default)]
struct KernelConsole {
    pending: spin::Mutex<Option<u8>>,
}

impl focos_kernel::fs::ConsoleIo for KernelConsole {
    fn read_ready(&self) -> bool {
        let mut pending = self.pending.lock();
        if pending.is_none() {
            *pending = hal::console_try_read();
        }
        pending.is_some()
    }

    fn read(&self, buf: &mut [u8]) -> Result<usize, FsError> {
        let mut pending = self.pending.lock();
        let mut n = 0;
        for out in buf.iter_mut() {
            let Some(byte) = pending.take().or_else(hal::console_try_read) else {
                break;
            };
            *out = if byte == b'\r' { b'\n' } else { byte };
            n += 1;
            if *out == b'\n' {
                break;
            }
        }
        if n == 0 && !buf.is_empty() {
            Err(FsError::WouldBlock)
        } else {
            Ok(n)
        }
    }

    fn write(&self, data: &[u8]) -> Result<usize, FsError> {
        hal::console_write_bytes(data);
        Ok(data.len())
    }
}

struct KernelProcProvider {
    vfs: Vfs,
    total_kib: u64,
}

impl ProcStateProvider for KernelProcProvider {
    fn mounts_text(&self) -> String {
        self.vfs.mounts_text()
    }

    fn memory_kib(&self) -> (u64, u64) {
        let free_kib = (mm::available_frames() as u64) * 4;
        (free_kib, self.total_kib)
    }

    fn pid_exists(&self, pid: u64) -> bool {
        usize::try_from(pid).is_ok_and(process::runtime::tgid_exists)
    }
}

#[cfg(not(target_arch = "riscv64"))]
compile_error!("FocOS currently supports only riscv64; LoongArch is a future milestone");

/// 内核早期启动入口：初始化堆、解析 DTB 动态内存、初始化 O(1) 页帧分配与 Sv39 页表。
#[unsafe(no_mangle)]
extern "C" fn kernel_main(_hart_id: usize, dtb_start: usize) -> ! {
    // SAFETY: 单核启动早期初始化全局静态堆，仅调用一次。
    unsafe { mm::init_heap() };

    // SAFETY: entry.S 保持 a1 为 OpenSBI 传入的设备树地址，当前恒等访问有效。
    let boot = unsafe { platform::probe_boot_info(dtb_start) };
    BOOT_TIMEBASE_HZ.store(boot.timebase_hz, Ordering::Relaxed);
    process::runtime::init(boot.random_seed, boot.realtime, boot.timebase_hz);
    hal::console_write_fmt(format_args!(
        "FocOS RAM: [{:#x}, {:#x}) ({} MiB), usable: [{:#x}, {:#x}), timebase: {} Hz\n",
        boot.ram.start,
        boot.ram.end,
        (boot.ram.end - boot.ram.start) / (1024 * 1024),
        boot.usable.start,
        boot.usable.end,
        boot.timebase_hz,
    ));

    mm::init_frame_allocator(
        mm::PhysAddr(boot.usable.start),
        mm::PhysAddr(boot.usable.end),
    );

    // SAFETY: 单核关中断，按实际链接段与 DTB RAM 上界建立内核 Sv39 页表并激活。
    let root_ppn =
        unsafe { mm::init_kernel_paging(boot.code, boot.rodata, boot.writable, boot.ram.end) };
    // SAFETY: 启动 hart 已有有效栈及内核恒等映射，此时 SIE 仍关闭。
    unsafe { hal::install_traps() };
    if boot
        .bootargs
        .split_whitespace()
        .take_while(|word| *word != "--")
        .any(|s| s == "focos.check-irq")
    {
        // SAFETY: 启动 hart 处于关中断状态，向量已安装，尚无任务使用定时器。
        unsafe { hal::check_irq_delivery(boot.timebase_hz) };
    }

    // 轻量底座冒烟：验证堆、O(1) 页帧回收与 Sv39 地址翻译。
    let frames_before = mm::available_frames();
    {
        let mut v = Vec::new();
        for i in 0..64usize {
            v.push(i);
        }
        assert_eq!(v.iter().sum::<usize>(), 63 * 64 / 2);

        let f1 = mm::alloc_frame().expect("alloc frame failed");
        let f2 = mm::alloc_frame().expect("alloc second frame failed");
        assert_ne!(f1.ppn, f2.ppn);
        let (pa, flags) = mm::translate_kernel_va(mm::VirtAddr(f1.ppn.start_addr().0))
            .expect("kernel identity translation missing");
        assert_eq!(pa, f1.ppn.start_addr());
        assert!(flags.contains(mm::PTEFlags::R | mm::PTEFlags::W));
    }
    assert_eq!(mm::available_frames(), frames_before);

    hal::console_write_fmt(format_args!(
        "FocOS Sv39 active: root={:#x}, free_frames={}\n",
        root_ppn.start_addr().0,
        frames_before,
    ));

    // SAFETY: 内核 Sv39 与高地址 MMIO 映射已激活，单核启动期探测全部 VirtIO 块设备。
    let mut disks =
        unsafe { VirtIOBlock::probe_all(&boot.virtio_mmio, boot.timebase_hz) }.into_iter();
    if let Some(mut blk) = disks.next() {
        let extra_disks: Vec<VirtIOBlock> = disks.collect();
        let blocks = blk.block_count();
        hal::console_write_fmt(format_args!("FocOS virtio-blk: {blocks} blocks\n"));
        if blocks == 0 {
            hal::console_write("FocOS virtio-blk: empty device, skip probe\n");
        } else {
            let mut sec0 = [0u8; BLOCK_SIZE];
            blk.read_block(0, &mut sec0)
                .expect("virtio-blk read sector 0 failed");
            // 仅当挂载的是专用测试盘（扇区 0 带魔数）时执行写/flush/边界验证，避免破坏真实镜像。
            if &sec0[..16] == b"FOCOS_BLK_TEST00" {
                let mut pattern = [0u8; BLOCK_SIZE];
                pattern[..16].copy_from_slice(b"FOCOS_BLK_WRIT01");
                for (i, byte) in pattern[16..].iter_mut().enumerate() {
                    *byte = ((i * 7 + 3) & 0xff) as u8;
                }
                blk.write_block(1, &pattern)
                    .expect("virtio-blk write sector 1 failed");
                blk.flush().expect("virtio-blk flush failed");
                let mut readback = [0u8; BLOCK_SIZE];
                blk.read_block(1, &mut readback)
                    .expect("virtio-blk readback sector 1 failed");
                assert_eq!(readback, pattern, "virtio-blk readback mismatch");
                assert_eq!(
                    blk.read_block(blocks, &mut readback),
                    Err(BlockError::OutOfBounds)
                );
                assert_eq!(
                    blk.read_block(0, &mut readback[..16]),
                    Err(BlockError::InvalidBufferLength)
                );
                hal::console_write("FOCOS_BLK_OK\n");
            } else if blocks > 2 {
                let mut superblock = [0; BLOCK_SIZE];
                blk.read_block(2, &mut superblock)
                    .expect("root disk read failed");
                if superblock[56..58] == [0x53, 0xef] {
                    if boot
                        .bootargs
                        .split_whitespace()
                        .take_while(|word| *word != "--")
                        .any(|s| s == "focos.ext4-smoke")
                    {
                        run_ext4_smoke(blk, (boot.ram.end - boot.ram.start) / 1024);
                    } else {
                        let ro = blk.read_only();
                        let fs = Arc::new(Ext4Filesystem::new(
                            Ext4Fs::mount_with_clock(blk, FsClock::new(kernel_fs_timespec), ro)
                                .expect("Ext4 boot volume mount failed"),
                        ));
                        let mut dev_blocks: Vec<(String, Arc<dyn SharedBlockDevice>)> = Vec::new();
                        if let Some(blk2) = extra_disks.into_iter().next() {
                            let ro2 = blk2.read_only();
                            let dev2: Arc<dyn SharedBlockDevice> =
                                Arc::new(MutexBlockDevice::new(blk2, ro2));
                            dev_blocks.push(("vdb".to_string(), dev2.clone()));
                            let vda2 = probe_mbr_partition(&dev2, 1)
                                .ok()
                                .flatten()
                                .or_else(|| probe_mbr_partition(&dev2, 0).ok().flatten())
                                .unwrap_or(dev2);
                            dev_blocks.push(("vda2".to_string(), vda2));
                        } else {
                            let sparse = SparseBlockDevice::new(67_072, 8_192);
                            let formatted =
                                Fat32Fs::format(sparse).expect("format fallback /dev/vda2 failed");
                            dev_blocks.push((
                                "vda2".to_string(),
                                Arc::new(MutexBlockDevice::new(formatted, false)),
                            ));
                        }
                        let vfs = Vfs::with_clock(fs.clone(), FsClock::new(kernel_fs_timespec));
                        vfs.mount(
                            "/dev",
                            Arc::new(
                                DevFs::with_block_devices(
                                    Arc::new(KernelConsole::default()),
                                    dev_blocks,
                                )
                                .with_rng(process::runtime::fill_urandom),
                            ),
                        )
                        .expect("mount /dev");
                        vfs.mount(
                            "/proc",
                            Arc::new(ProcFs::new(Arc::new(KernelProcProvider {
                                vfs: vfs.clone(),
                                total_kib: ((boot.ram.end - boot.ram.start) / 1024) as u64,
                            }))),
                        )
                        .expect("mount /proc");
                        let fs_clock = FsClock::new(kernel_fs_timespec);
                        vfs.mount("/tmp", Arc::new(TmpFs::with_clock(5, fs_clock)))
                            .expect("mount /tmp");
                        vfs.mount("/dev/shm", Arc::new(TmpFs::with_clock(6, fs_clock)))
                            .expect("mount /dev/shm");
                        run_init(
                            &BootVolume::new(vfs.clone()),
                            &vfs,
                            &boot.bootargs,
                            boot.timebase_hz,
                        );
                        vfs.umount_all_non_root().expect("unmount submounts");
                        vfs.sync_all().expect("sync root");
                        fs.unmount().expect("unmount root");
                    }
                }
            }
        }
    } else {
        hal::console_write("FocOS virtio-blk: none\n");
    }

    hal::console_write("FocOS: early S-mode boot\nFOCOS_BOOT_OK\n");
    hal::shutdown(false)
}

/// DTB 启动参数以空白分词；双引号保留单个参数内的空白，例如传给 sh -c 的命令。
fn boot_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && quoted && matches!(chars.peek(), Some('"' | '\\')) {
            word.push(chars.next().expect("peeked escape"));
            started = true;
        } else if ch == '"' {
            quoted = !quoted;
            started = true;
        } else if ch.is_whitespace() && !quoted {
            if started {
                words.push(core::mem::take(&mut word));
                started = false;
            }
        } else {
            word.push(ch);
            started = true;
        }
    }
    assert!(!quoted, "unclosed quote in bootargs");
    if started {
        words.push(word);
    }
    words
}

fn basic_nonexec_wrapper_cmd(suite: &str) -> String {
    format!(
        "./busybox echo \"#### OS COMP TEST GROUP START basic-{suite} ####\"\n\
         if cd ./basic; then\n\
             ../busybox sh ./run-all.sh\n\
             rc=$?\n\
             if ! cd .. && [ \"$rc\" -eq 0 ]; then\n\
                 rc=1\n\
             fi\n\
         else\n\
             rc=$?\n\
         fi\n\
         ./busybox echo \"#### OS COMP TEST GROUP END basic-{suite} ####\"\n\
         exit $rc"
    )
}

fn reset_group_environment(vfs: &Vfs) -> Result<(), FsError> {
    vfs.umount_mounts_except(&["/", "/dev", "/proc", "/tmp", "/dev/shm"])?;
    vfs.umount("/dev/shm")?;
    vfs.umount("/tmp")?;
    let clock = FsClock::new(kernel_fs_timespec);
    vfs.mount("/tmp", Arc::new(TmpFs::with_clock(5, clock)))?;
    vfs.mount("/dev/shm", Arc::new(TmpFs::with_clock(6, clock)))
}

fn select_official<'a>(csv: &'a str, allowed: &[&str], name: &str) -> Vec<&'a str> {
    let mut selected = Vec::new();
    for value in csv.split(',') {
        assert!(
            allowed.contains(&value),
            "unknown official {name}: {value:?}"
        );
        if !selected.contains(&value) {
            selected.push(value);
        }
    }
    selected
}

fn run_init(root: &BootVolume, vfs: &Vfs, bootargs: &str, frequency: u64) {
    let words = boot_words(bootargs);
    let mut parts = words.splitn(2, |word| word == "--");
    let options = parts.next().unwrap_or_default();
    let user_args = parts.next().unwrap_or_default();
    let option = |name: &str| options.iter().find_map(|word| word.strip_prefix(name));
    let init = option("init=");
    let repeats = option("focos.repeat-init=").map_or(1, |value| {
        assert!(init.is_some(), "focos.repeat-init requires init=");
        value
            .parse::<usize>()
            .ok()
            .filter(|&n| n >= 1)
            .expect("focos.repeat-init must be a positive integer")
    });
    let suites = option("focos.suites=").map_or_else(
        || ALL_OFFICIAL_SUITES.to_vec(),
        |csv| select_official(csv, ALL_OFFICIAL_SUITES, "suite"),
    );
    let groups_option = option("focos.groups=");
    let groups = match groups_option {
        None => vec!["basic"],
        Some("all") => ALL_OFFICIAL_GROUPS.to_vec(),
        Some(csv) => select_official(csv, ALL_OFFICIAL_GROUPS, "group"),
    };
    let trace = options.iter().any(|a| a == "focos.trace");
    if options.iter().any(|a| a == "focos.check-mm") {
        process::check_user_memory();
    }
    let exists = |path: &str| {
        root.exists(path)
            .unwrap_or_else(|e| panic!("cannot inspect {path}: errno {e}"))
    };
    let launch = |path: &str, argv: Vec<String>, cwd: &str| {
        hal::console_write_fmt(format_args!("FocOS exec {path} cwd={cwd}\n"));
        // SAFETY: 进入单 hart 调度前已安装异常向量、建立内核映射并关闭本核中断。
        let status = unsafe {
            process::run(
                alloc::rc::Rc::new(root.clone()),
                path,
                argv,
                cwd,
                frequency,
                trace,
            )
        }?;
        if status & 127 != 0 {
            hal::console_write_fmt(format_args!("FocOS init signal={}\n", status & 127));
        } else {
            hal::console_write_fmt(format_args!("FocOS init exit={}\n", status >> 8));
        }
        Ok(status)
    };
    if let Some(path) = init {
        let mut args = vec![path.to_string()];
        args.extend_from_slice(user_args);
        for round in 1..=repeats {
            let result = launch(path, args.clone(), option("cwd=").unwrap_or("/"));
            reset_group_environment(vfs)
                .unwrap_or_else(|err| panic!("init cleanup failed after round {round}: {err:?}"));
            let status = result.unwrap_or_else(|e| panic!("cannot run {path}: errno {e}"));
            assert_eq!(status, 0, "init failed");
        }
    } else if exists("/init") {
        let status = launch("/init", vec!["/init".into()], "/")
            .unwrap_or_else(|e| panic!("cannot run /init: errno {e}"));
        assert_eq!(status, 0, "init failed");
    } else {
        let mut ran = 0;
        let mut ok_count = 0;
        let mut fail_count = 0;
        let mut launched = false;
        for suite in suites {
            let dir = format!("/{suite}");
            let shell = format!("{dir}/busybox");
            for group in &groups {
                let script = format!("{dir}/{group}_testcode.sh");
                if !exists(&script) {
                    hal::console_write_fmt(format_args!(
                        "FocOS group missing {suite}/{group} script={script}\n"
                    ));
                    fail_count += 1;
                    continue;
                }
                let mut args = vec![shell.clone(), "sh".into(), script.clone()];
                if *group == "basic" {
                    let inner = format!("{dir}/basic/run-all.sh");
                    if exists(&inner) && !root.is_executable_file(&inner).unwrap_or(false) {
                        // 固定比赛盘的 run-all.sh 为 0644，由 shell 读取执行。
                        args[2] = "-c".into();
                        args.push(basic_nonexec_wrapper_cmd(suite));
                    }
                }
                hal::console_write_fmt(format_args!(
                    "FocOS group start {suite}/{group} script={script}\n"
                ));
                launched = true;
                ran += 1;
                let result = launch(&shell, args, &dir);
                match result {
                    Ok(status) => hal::console_write_fmt(format_args!(
                        "FocOS group done {suite}/{group} status={status}\n"
                    )),
                    Err(errno) => hal::console_write_fmt(format_args!(
                        "FocOS group error {suite}/{group} script={script} errno={errno}\n"
                    )),
                }
                if result == Ok(0) {
                    ok_count += 1;
                } else {
                    fail_count += 1;
                }
                let cleanup = reset_group_environment(vfs);
                // process::run 使用 EBUSY 报告任务资源未完成回收。
                if let Some(err) = cleanup
                    .err()
                    .or_else(|| (result == Err(FsError::Busy.to_errno())).then_some(FsError::Busy))
                {
                    hal::console_write_fmt(format_args!(
                        "FocOS cleanup failed after {suite}/{group}: {err:?}; stopping remaining groups\n"
                    ));
                    panic!("group cleanup failed after {suite}/{group}");
                }
            }
        }
        assert!(
            launched,
            "Ext4 boot volume has no init or official test script"
        );
        if groups_option.is_some() {
            hal::console_write_fmt(format_args!(
                "FocOS groups summary: ran={ran} ok={ok_count} failed={fail_count}\n"
            ));
        } else {
            assert!(fail_count == 0, "basic shell exited unsuccessfully");
        }
    }
}

/// 输出失败标记和具体原因，再请求失败关机。
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    hal::console_write("FOCOS_PANIC\n");
    hal::console_write_fmt(format_args!("{info}\n"));
    hal::shutdown(true)
}

/// 临时 VirtIO-Ext4 落盘冒烟（仅在 `focos.ext4-smoke` 且盘带 `/.focos_ext4_test` 标记时运行；
/// 待系统调用接入统一 VFS 后由官方测试替代）。
fn run_ext4_smoke(mut blk: VirtIOBlock, total_kib: usize) {
    let is_test_disk = {
        let mut ro = Ext4Fs::mount_readonly(&mut blk).expect("ext4 ro probe failed");
        let has_marker = match ro.resolve_path("/.focos_ext4_test", true) {
            Ok(_) => true,
            Err(FsError::NotFound) => false,
            Err(err) => panic!("ext4 ro marker probe failed: {err:?}"),
        };
        ro.unmount().expect("ext4 ro unmount failed");
        has_marker
    };
    if !is_test_disk {
        return;
    }
    let root_fs = Arc::new(Ext4Filesystem::new(
        Ext4Fs::mount_with_clock(blk, FsClock::new(kernel_fs_timespec), false)
            .expect("ext4 mount failed"),
    ));
    let vfs = Vfs::new(root_fs.clone());
    vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
        .expect("mount /dev failed");
    vfs.mount(
        "/proc",
        Arc::new(ProcFs::new(Arc::new(KernelProcProvider {
            vfs: vfs.clone(),
            total_kib: total_kib as u64,
        }))),
    )
    .expect("mount /proc failed");

    let seed_f = vfs
        .open("/", "/seed.txt", OpenFlags::RDONLY, 0)
        .expect("open /seed.txt failed");
    let mut seed = [0u8; 32];
    let sn = seed_f.read(&mut seed).expect("read /seed.txt failed");
    assert_eq!(&seed[..sn], b"FOCOS_EXT4_SEED_V1\n");
    drop(seed_f);

    vfs.mkdir("/", "/out", 0o755).expect("mkdir /out failed");
    let payload: Vec<u8> = (0..8192usize)
        .map(|i| ((i * 11 + 5) & 0xff) as u8)
        .collect();
    let f = vfs
        .open(
            "/out",
            "hello.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .expect("create /out/hello.txt failed");
    assert_eq!(f.write(&payload).expect("write failed"), payload.len());
    drop(f);
    vfs.rename("/out", "hello.txt", "renamed.txt")
        .expect("rename failed");
    assert_eq!(
        vfs.stat("/", "/out/hello.txt", false),
        Err(FsError::NotFound)
    );
    if process::runtime::realtime_ns().is_some() {
        assert!(
            vfs.stat("/", "/out/renamed.txt", true)
                .expect("stat renamed failed")
                .mtime
                > 0
        );
    }

    let mf = vfs
        .open("/", "/proc/mounts", OpenFlags::RDONLY, 0)
        .expect("open /proc/mounts failed");
    let mut mbuf = [0u8; 128];
    let mn = mf.read(&mut mbuf).unwrap();
    let mstr = core::str::from_utf8(&mbuf[..mn]).unwrap();
    assert!(mstr.contains("ext4 / ext4 rw") && mstr.contains("proc /proc proc ro"));
    drop(mf);

    vfs.sync_all().expect("vfs sync failed");
    root_fs.unmount().expect("ext4 unmount failed");
    hal::console_write("FOCOS_EXT4_OK\n");
}
