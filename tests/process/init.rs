#![no_std]
#![no_main]

use core::arch::{asm, global_asm};

global_asm!(
    ".section .text.entry",
    ".global _start",
    "_start:",
    "mv a0, sp",
    "tail start",
    // vfork 子进程复用父栈，只在寄存器中运行到 exit。
    ".global check_vfork",
    "check_vfork:",
    "mv t0, a0",
    "li a0, 0x4111",
    "li a1, 0",
    "li a2, 0",
    "li a3, 0",
    "li a4, 0",
    "li a7, 220",
    "ecall",
    "bnez a0, 1f",
    "li t1, 57",
    "sb t1, 0(t0)",
    "li a0, 24",
    "li a7, 93",
    "ecall",
    "unimp",
    "1: ret",
    // 两个进程使用不同标记。覆盖用户 tp、调用者和被调用者浮点寄存器及 fcsr。
    ".global check_registers",
    "check_registers:",
    "addi sp, sp, -32",
    "sd tp, 0(sp)",
    "fsd fs0, 8(sp)",
    "frcsr t0",
    "sd t0, 16(sp)",
    "sd a0, 24(sp)",
    "mv tp, a0",
    "mv t6, a0",
    "fmv.d.x ft0, a0",
    "fmv.d.x fs0, a0",
    "fscsr a0",
    "li a7, 124",
    "ecall",
    "rdtime t0",
    "li t1, 400000",
    "add t1, t0, t1",
    "2: rdtime t0",
    "bltu t0, t1, 2b",
    "ld t0, 24(sp)",
    "li a0, 0",
    "bne tp, t0, 3f",
    "bne t6, t0, 3f",
    "fmv.x.d t1, ft0",
    "bne t1, t0, 3f",
    "fmv.x.d t1, fs0",
    "bne t1, t0, 3f",
    "frcsr t1",
    "bne t1, t0, 3f",
    "li a0, 1",
    "3: ld t0, 16(sp)",
    "fscsr t0",
    "fld fs0, 8(sp)",
    "ld tp, 0(sp)",
    "addi sp, sp, 32",
    "ret",
);

unsafe extern "C" {
    fn check_vfork(shared: *mut u8) -> isize;
    fn check_registers(tag: usize) -> usize;
}

fn syscall(number: usize, args: [usize; 6]) -> isize {
    let result: isize;
    unsafe {
        asm!("ecall", inlateout("a0") args[0] => result, in("a1") args[1], in("a2") args[2],
             in("a3") args[3], in("a4") args[4], in("a5") args[5], in("a7") number);
    }
    result
}

fn call(number: usize, a: usize, b: usize, c: usize) -> isize {
    syscall(number, [a, b, c, 0, 0, 0])
}

fn write(fd: usize, data: &[u8]) -> isize {
    call(64, fd, data.as_ptr() as usize, data.len())
}

fn read(fd: usize, data: &mut [u8]) -> isize {
    call(63, fd, data.as_mut_ptr() as usize, data.len())
}

fn exit(code: usize) -> ! {
    call(93, code, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    write(2, b"user: assertion failed\n");
    exit(111)
}

fn fork() -> isize {
    let pid = call(220, 17, 0, 0);
    assert!(pid >= 0);
    pid
}

fn wait(pid: isize) -> i32 {
    let mut status = -1i32;
    assert_eq!(
        call(260, pid as usize, (&mut status as *mut i32) as usize, 0),
        pid
    );
    status
}

fn check_pipe_writev() {
    let mut pipe = [-1i32; 2];
    assert_eq!(call(59, pipe.as_mut_ptr() as usize, 0x800, 0), 0);
    let [rd, wr] = pipe.map(|n| n as usize);
    let mut bytes = [b'A'; 4096];
    assert_eq!(write(wr, &bytes[..4094]), 4094);
    let iov = [[b"bc".as_ptr() as usize, 2], [b"de".as_ptr() as usize, 2]];
    // 四字节写入须一起提交。管道只剩两个空位时不能写入前半段。
    assert_eq!(call(66, wr, iov.as_ptr() as usize, iov.len()), -11);
    assert_eq!(read(rd, &mut bytes), 4094);
    assert!(bytes[..4094].iter().all(|&byte| byte == b'A'));
    assert_eq!(read(rd, &mut bytes), -11);
    assert_eq!(call(66, wr, iov.as_ptr() as usize, iov.len()), 4);
    assert_eq!(read(rd, &mut bytes), 4);
    assert_eq!(&bytes[..4], b"bcde");
    // 阻塞写在腾出足够空间后重试，父进程先读到完整旧数据，再读到四字节。
    bytes.fill(b'A');
    assert_eq!(write(wr, &bytes[..4094]), 4094);
    assert_eq!(call(25, wr, 4, 0), 0);
    let child = fork();
    if child == 0 {
        assert_eq!(call(66, wr, iov.as_ptr() as usize, iov.len()), 4);
        exit(0);
    }
    assert_eq!(call(124, 0, 0, 0), 0);
    assert_eq!(read(rd, &mut bytes), 4094);
    assert_eq!(wait(child), 0);
    let (mut first, mut last) = ([0u8; 2], [0u8; 2]);
    let dst = [
        [first.as_mut_ptr() as usize, 2],
        [last.as_mut_ptr() as usize, 2],
    ];
    assert_eq!(call(65, rd, dst.as_ptr() as usize, dst.len()), 4);
    assert_eq!((&first, &last), (b"bc", b"de"));
    assert_eq!(call(57, wr, 0, 0), 0);
    assert_eq!(call(57, rd, 0, 0), 0);
    assert_eq!(call(66, wr, 0, 0), -9);
    assert_eq!(call(65, rd, 0, 0), -9);
    write(1, b"user: atomic pipe writev\n");
}

fn large_pipe_write(vectored: bool) {
    let mut fds = [0i32; 2];
    assert_eq!(call(59, fds.as_mut_ptr() as usize, 0, 0), 0);
    let [rd, wr] = fds.map(|n| n as usize);
    let data: [u8; 8192] = core::array::from_fn(|i| ((i * 13 + i / 251) % 251) as u8);
    let child = fork();
    if child == 0 {
        assert_eq!(call(57, wr, 0, 0), 0);
        let mut buf = [0; 971];
        let mut offset = 0;
        loop {
            let n = read(rd, &mut buf);
            if n == 0 {
                break;
            }
            assert!(n > 0);
            let end = offset + n as usize;
            assert_eq!(&buf[..n as usize], &data[offset..end]);
            offset = end;
        }
        assert_eq!(offset, data.len());
        exit(0);
    }
    assert_eq!(call(57, rd, 0, 0), 0);
    let written = if vectored {
        let iov = [
            [data.as_ptr() as usize, 1733],
            [0, 0],
            [data[1733..].as_ptr() as usize, 4711],
            [data[6444..].as_ptr() as usize, 1748],
        ];
        call(66, wr, iov.as_ptr() as usize, iov.len())
    } else {
        write(wr, &data)
    };
    assert_eq!(call(57, wr, 0, 0), 0);
    let status = wait(child);
    assert_eq!(written, 8192);
    assert_eq!(status, 0);
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

fn check_pipe_edges() {
    let mut pipe = [0i32; 2];
    assert_eq!(call(59, pipe.as_mut_ptr() as usize, 0x800, 0), 0);
    let [rd, wr] = pipe.map(|fd| fd as usize);
    let data = [0x5a; 8192];
    assert_eq!(write(wr, &data), 4096);
    assert_eq!(write(wr, &data), -11);
    let mut p = PollFd {
        fd: wr as i32,
        events: 4,
        revents: -1,
    };
    let mut zero = [0u64; 2];
    let mut poll = |p: &mut PollFd| {
        syscall(
            73,
            [
                p as *mut PollFd as usize,
                1,
                (&raw mut zero) as usize,
                0,
                8,
                0,
            ],
        )
    };
    assert_eq!(poll(&mut p), 0);
    assert_eq!(read(rd, &mut [0; 4096]), 4096);
    assert_eq!(poll(&mut p), 1);
    assert_eq!(p.revents, 4);
    let page = syscall(222, [0, 8192, 3, 0x22, usize::MAX, 0]) as usize;
    assert!((page as isize) > 0);
    assert_eq!(call(226, page + 4096, 4096, 0), 0);
    assert_eq!(write(wr, b"Q"), 1);
    // 实际只会读一个字节，后一字节落在保护页不能使这次短读失败。
    assert_eq!(call(63, rd, page + 4095, 2), 1);
    assert_eq!(unsafe { *((page + 4095) as *const u8) }, b'Q');
    assert_eq!(call(215, page, 8192, 0), 0);
    assert_eq!(call(25, wr, 4, 0), 0);
    let ignore = [1usize, 0, 0];
    assert_eq!(syscall(134, [13, ignore.as_ptr() as usize, 0, 8, 0, 0]), 0);
    let child = fork();
    if child == 0 {
        call(57, wr, 0, 0);
        let mut input = PollFd {
            fd: rd as i32,
            events: 1,
            revents: 0,
        };
        assert_eq!(syscall(73, [(&raw mut input) as usize, 1, 0, 0, 8, 0]), 1);
        // 已经有一页数据。保持缓冲区全满直到读端关闭。
        call(57, rd, 0, 0);
        exit(0);
    }
    call(57, rd, 0, 0);
    assert_eq!(write(wr, &data), 4096);
    assert_eq!(wait(child), 0);
    assert_eq!(write(wr, b"x"), -32);
    p.events = 0;
    assert_eq!(poll(&mut p), 1);
    assert_eq!(p.revents, 8);
    call(57, wr, 0, 0);
}

fn check_poll() {
    let mut fds = [0i32; 2];
    assert_eq!(call(59, fds.as_mut_ptr() as usize, 0, 0), 0);
    let [rd, wr] = fds.map(|n| n as usize);
    let mut p = [
        PollFd {
            fd: fds[0],
            events: 1,
            revents: -1,
        },
        PollFd {
            fd: -1,
            events: 1,
            revents: -1,
        },
        PollFd {
            fd: 999,
            events: 0,
            revents: -1,
        },
    ];
    let ppoll = |p: &mut [PollFd], timeout| {
        syscall(73, [p.as_mut_ptr() as usize, p.len(), timeout, 0, 8, 0])
    };
    let mut zero = [0u64; 2];
    assert_eq!(ppoll(&mut p, zero.as_mut_ptr() as usize), 1);
    assert_eq!((p[0].revents, p[1].revents, p[2].revents), (0, 0, 32));
    let mut rset = 1u64 << rd;
    let mut wset = 1u64 << wr;
    let temp_mask = 1u64 << 12;
    let packed = [(&raw const temp_mask) as usize, 8];
    assert_eq!(
        syscall(
            72,
            [
                wr + 1,
                (&raw mut rset) as usize,
                (&raw mut wset) as usize,
                0,
                zero.as_mut_ptr() as usize,
                packed.as_ptr() as usize
            ]
        ),
        1
    );
    assert_eq!((rset, wset), (0, 1 << wr));
    let mut restored = u64::MAX;
    assert_eq!(
        syscall(135, [2, 0, (&raw mut restored) as usize, 8, 0, 0]),
        0
    );
    assert_eq!(restored, 0);
    let child = fork();
    if child == 0 {
        call(57, rd, 0, 0);
        assert_eq!(write(wr, b"x"), 1);
        exit(0);
    }
    call(57, wr, 0, 0);
    assert_eq!(ppoll(&mut p[..1], 0), 1);
    assert_ne!(p[0].revents & 1, 0);
    assert_eq!(wait(child), 0);
    assert_eq!(ppoll(&mut p[..1], 0), 1);
    assert_eq!(p[0].revents, 1 | 16);
    assert_eq!(read(rd, &mut [0]), 1);
    p[0].events = 0;
    assert_eq!(ppoll(&mut p[..1], 0), 1);
    assert_eq!(p[0].revents, 16);
    let mut bits = 1u64 << rd;
    assert_eq!(
        syscall(72, [rd + 1, (&raw mut bits) as usize, 0, 0, 0, 0]),
        1
    );
    assert_eq!(bits, 1u64 << rd);
    call(57, rd, 0, 0);
    assert_eq!(
        syscall(72, [rd + 1, (&raw mut bits) as usize, 0, 0, 0, 0]),
        -9
    );
    let mut timeout = [0i64, 3_000_000];
    let before = ticks();
    assert_eq!(ppoll(&mut [], timeout.as_mut_ptr() as usize), 0);
    assert!(ticks() - before >= 30_000); // QEMU virt 的时钟为 10 MHz。
    assert_eq!(timeout, [0, 0]);
}

fn check_byte_exec() {
    assert_eq!(call(221, c"/long-shebang".as_ptr() as usize, 0, 0), -8);
    for path in [c"/init", c"/byte-script", c"/no-newline"] {
        let child = fork();
        if child == 0 {
            let args = [
                path.as_ptr() as usize,
                b"arg\xff\0".as_ptr() as usize,
                c"".as_ptr() as usize,
                0,
            ];
            let env = [b"X=\x80\xff\0".as_ptr() as usize, 0];
            syscall(
                221,
                [
                    path.as_ptr() as usize,
                    args.as_ptr() as usize,
                    env.as_ptr() as usize,
                    0,
                    0,
                    0,
                ],
            );
            exit(115);
        }
        assert_eq!(wait(child), 38 << 8);
    }
}

fn exec_check(path: &core::ffi::CStr, arg: &core::ffi::CStr, expected: i32) {
    let child = fork();
    if child == 0 {
        let name = path.as_ptr() as usize;
        let argv = [name, arg.as_ptr() as usize, 0];
        call(221, name, argv.as_ptr() as usize, 0);
        exit(115);
    }
    assert_eq!(wait(child), expected << 8);
}

fn check_review_abi() {
    for fd in [0, u32::MAX as usize, usize::MAX] {
        let page = syscall(222, [0, 4096, 3, 0x22, fd, 0]);
        assert!(page > 0);
        assert_eq!(call(215, page as usize, 4096, 0), 0);
    }
    let high = 1usize << 40;
    let pid = call(172, 0, 0, 0) as usize;
    assert_eq!(call(154, high | pid, high | pid, 0), 0);
    assert_eq!(call(155, high | pid, 0, 0), pid as isize);
    assert_eq!(call(154, pid, u32::MAX as usize, 0), -22);
    let dirfd = (-100isize) as usize;
    assert_eq!(call(34, dirfd, c"/new".as_ptr() as usize, 0o755), -30);
    assert_eq!(call(34, dirfd, c"/letters".as_ptr() as usize, 0o755), -17);
    assert_eq!(
        call(34, dirfd, c"/missing/new".as_ptr() as usize, 0o755),
        -2
    );
}

fn check_clone_wait() {
    for options in [0x8000_0000, 0x4000_0000] {
        if options == 0x4000_0000 {
            // 无退出信号的子进程不受父进程忽略 SIGCHLD 的自动回收规则影响。
            let ignore = [1usize, 0, 0];
            assert_eq!(syscall(134, [17, ignore.as_ptr() as usize, 0, 8, 0, 0]), 0);
        }
        let child = call(220, 0, 0, 0);
        if child == 0 {
            exit(42);
        }
        assert!(child > 0);
        assert_eq!(call(260, child as usize, 0, 0), -10);
        let mut status = 0i32;
        assert_eq!(
            call(260, child as usize, (&raw mut status) as usize, options),
            child
        );
        assert_eq!(status, 42 << 8);
    }
}

static mut LAYOUT_DATA: u8 = 1;

fn probe(label: &[u8], test: fn()) -> bool {
    let child = fork();
    if child == 0 {
        test();
        exit(0);
    }
    let ok = wait(child) == 0;
    write(1, label);
    write(1, if ok { b" PASS\n" } else { b" FAIL\n" });
    ok
}

fn check_child_reaping() {
    // 显式忽略 SIGCHLD 或指定 SA_NOCLDWAIT 时，子进程退出应唤醒 wait 并返回 ECHILD。
    let default = [0usize; 3];
    for action in [[1usize, 0, 4], [0, 2, 0]] {
        let mut old = [usize::MAX; 3];
        let act = |new, old| syscall(134, [17, new, old, 8, 0, 0]);
        assert_eq!(act(action.as_ptr() as usize, old.as_mut_ptr() as usize), 0);
        assert_eq!(old, default);
        let child = fork();
        if child == 0 {
            // fork 保留父进程的信号处置。
            assert_eq!(act(0, old.as_mut_ptr() as usize), 0);
            assert_eq!(old, action);
            exit(25);
        }
        assert_eq!(call(260, child as usize, 0, 0), -10);
        assert_eq!(act(default.as_ptr() as usize, old.as_mut_ptr() as usize), 0);
        assert_eq!(old, action);
    }
    let mut gate = [0i32; 2];
    assert_eq!(call(59, gate.as_mut_ptr() as usize, 0, 0), 0);
    let child = fork();
    if child == 0 {
        assert_eq!(read(gate[0] as usize, &mut [0]), 1);
        exit(26);
    }
    assert_eq!(call(154, child as usize, child as usize, 0), 0);
    assert_eq!(call(155, child as usize, 0, 0), child);
    assert_eq!(call(260, 0, 0, 1), -10);
    assert_eq!(write(gate[1] as usize, b"x"), 1);
    assert_eq!(call(260, (-child) as usize, 0, 0), child);
    let middle = fork();
    if middle == 0 {
        if fork() == 0 {
            assert_eq!(read(gate[0] as usize, &mut [0]), 1);
            assert_eq!(call(173, 0, 0, 0), 1);
            exit(32);
        }
        exit(31);
    }
    assert_eq!(wait(middle), 31 << 8);
    assert_eq!(write(gate[1] as usize, b"x"), 1);
    let mut adopted_status = 0i32;
    assert!(call(260, usize::MAX, (&raw mut adopted_status) as usize, 0) > 0);
    assert_eq!(adopted_status, 32 << 8);
    assert_eq!(call(260, usize::MAX, 0, 0), -10);
    assert_eq!(call(57, gate[0] as usize, 0, 0), 0);
    assert_eq!(call(57, gate[1] as usize, 0, 0), 0);
    write(1, b"user: child groups and automatic reaping\n");
}

#[unsafe(no_mangle)]
extern "C" fn start(stack: *const usize) -> ! {
    // argc 和 argv 来自内核建立的、16 字节对齐的初始用户栈。
    assert!((stack as usize).is_multiple_of(16));
    let argc = unsafe { *stack };
    let string = |i: usize| unsafe {
        core::ffi::CStr::from_ptr(*stack.add(i) as *const core::ffi::c_char).to_bytes()
    };
    if argc == 2 {
        match string(2) {
            b"layout" => {
                let data = &raw mut LAYOUT_DATA;
                unsafe {
                    data.write_volatile(42);
                    assert_eq!(data.read_volatile(), 42);
                }
                exit(39);
            }
            b"suite" => {
                let fd = call(
                    56,
                    (-100isize) as usize,
                    c"/lib/suite-id".as_ptr() as usize,
                    0,
                );
                assert!(fd >= 0);
                let mut id = [0];
                assert_eq!(read(fd as usize, &mut id), 1);
                if string(1) == b"/musl/app" {
                    assert_eq!(id, *b"M");
                    exec_check(c"/glibc/app", c"suite", 40);
                    let again = call(
                        56,
                        (-100isize) as usize,
                        c"/lib/suite-id".as_ptr() as usize,
                        0,
                    );
                    assert_eq!(read(again as usize, &mut id), 1);
                    assert_eq!(id, *b"M");
                } else {
                    assert_eq!(id, *b"G");
                }
                exit(40);
            }
            b"deadlock" => {
                let mut fds = [0i32; 2];
                assert_eq!(call(59, fds.as_mut_ptr() as usize, 0, 0), 0);
                write(1, b"user: waiting on own empty pipe\n");
                read(fds[0] as usize, &mut [0]);
                exit(116);
            }
            b"seedless" => {
                let mut p = unsafe { stack.add(argc + 2) };
                unsafe {
                    while *p != 0 {
                        p = p.add(1);
                    }
                    p = p.add(1);
                    while *p != 0 && *p != 25 {
                        p = p.add(2);
                    }
                    assert_eq!(*p, 25);
                    let bytes = core::slice::from_raw_parts(*p.add(1) as *const u8, 16);
                    assert!(bytes.iter().any(|&b| b != 0));
                }
                let mut bytes = [0xa5; 8];
                assert_eq!(call(278, bytes.as_mut_ptr() as usize, 8, 0), -38);
                assert_eq!(bytes, [0xa5; 8]);
                write(1, b"user: seedless auxv and getrandom PASS\n");
                exit(0);
            }
            _ => {}
        }
    }
    if argc == 3 || argc == 4 {
        assert_eq!(string(argc - 1), b"arg\xff");
        assert!(string(argc).is_empty());
        assert_eq!(unsafe { *stack.add(argc + 1) }, 0);
        assert_eq!(string(argc + 2), b"X=\x80\xff");
        if argc == 4 {
            assert!(matches!(string(2), b"/byte-script" | b"/no-newline"));
        }
        exit(38);
    }
    if unsafe { *stack } == 2 {
        assert_eq!(unsafe { *(stack.add(2).read() as *const u8) }, b'c');
        assert_eq!(write(1, b"exec"), 4);
        assert_eq!(call(25, 100, 1, 0), -9); // FD_CLOEXEC
        exit(37);
    }
    assert_eq!(call(9999, 0, 0, 0), -38);
    let checks = [
        probe(b"user: mmap pid and mkdir ABI", check_review_abi),
        probe(b"user: clone exit signal", check_clone_wait),
        probe(b"user: stripped ELF", || {
            exec_check(c"/stripped", c"layout", 39)
        }),
        probe(b"user: shared ELF page and loader placement", || {
            exec_check(c"/overlap", c"layout", 39);
            exec_check(c"/high-app", c"layout", 39)
        }),
        probe(b"user: cross-suite exec", || {
            exec_check(c"/musl/app", c"suite", 40)
        }),
        probe(b"user: large write", || large_pipe_write(false)),
        probe(b"user: large writev", || large_pipe_write(true)),
        probe(b"user: pipe edges", check_pipe_edges),
        probe(b"user: poll and select", check_poll),
        probe(b"user: byte argv/envp", check_byte_exec),
    ];
    assert!(checks.into_iter().all(|ok| ok));
    check_pipe_writev();
    check_child_reaping();
    assert_eq!(call(64, 1, usize::MAX, 4), -14);
    // 同时申请可写和可执行页必须失败，随后保护普通匿名页也遵守同一约定。
    assert_eq!(syscall(222, [0, 4096, 7, 0x22, usize::MAX, 0]), -13);
    let page = syscall(222, [0, 4096, 3, 0x22, usize::MAX, 0]);
    assert!(page > 0);
    assert_eq!(call(226, page as usize, 4096, 7), -13);
    assert_eq!(call(215, page as usize, 4096, 0), 0);
    let mut pipes = [-1i32; 2];
    assert_eq!(call(59, pipes.as_mut_ptr() as usize, 0, 0), 0);
    let (rd, wr) = (pipes[0] as usize, pipes[1] as usize);
    let file = call(56, (-100isize) as usize, c"/letters".as_ptr() as usize, 0);
    assert!(file >= 0);
    assert_eq!(call(24, file as usize, 100, 0x80000), 100);
    let mut stat = [0u8; 256];
    assert_eq!(
        syscall(
            291,
            [
                file as usize,
                c"".as_ptr() as usize,
                0x1000,
                0x7ff,
                stat.as_mut_ptr() as usize,
                0
            ]
        ),
        0
    );
    let mask = u32::from_le_bytes(stat[..4].try_into().unwrap());
    assert!(mask & 0x200 != 0 && mask & 0x100 == 0);
    assert_eq!(u64::from_le_bytes(stat[40..48].try_into().unwrap()), 2);
    let mut private = 19u8;
    let child = fork();
    if child == 0 {
        unsafe {
            (&raw mut private).write_volatile(42);
        }
        let mut first = [0u8];
        assert_eq!(read(file as usize, &mut first), 1);
        assert_eq!(&first, b"A");
        call(57, rd, 0, 0);
        assert_eq!(call(24, wr, 1, 0), 1);
        call(57, wr, 0, 0);
        let name = c"/init".as_ptr() as usize;
        let argv = [name, c"child".as_ptr() as usize, 0];
        assert_eq!(
            call(221, c"/broken".as_ptr() as usize, argv.as_ptr() as usize, 0),
            -8
        );
        assert_eq!(
            call(
                221,
                c"/wrong-machine".as_ptr() as usize,
                argv.as_ptr() as usize,
                0
            ),
            -8
        );
        assert_eq!(call(25, 100, 1, 0), 1);
        call(221, name, argv.as_ptr() as usize, 0);
        exit(112);
    }
    call(57, wr, 0, 0);
    let mut data = [0u8; 4];
    assert_eq!(call(63, rd, usize::MAX, 4), -14);
    assert_eq!(read(rd, &mut data), 4);
    assert_eq!(&data, b"exec");
    assert_eq!(read(rd, &mut data), 0);
    assert_eq!(call(260, child as usize, usize::MAX, 0), -14);
    let mut usage = [0u64; 18];
    assert_eq!(call(165, usize::MAX, usage.as_mut_ptr() as usize, 0), 0);
    let previous_blocks = usage[11];
    let mut exit_status = -1i32;
    assert_eq!(
        syscall(
            260,
            [
                child as usize,
                (&raw mut exit_status) as usize,
                0,
                usage.as_mut_ptr() as usize,
                0,
                0
            ]
        ),
        child
    );
    assert_eq!(exit_status, 37 << 8);
    assert!(usage[4] > 0 && usage[11] > 0); // 实际驻留页及 exec 的块读取
    let child_blocks = usage[11];
    assert_eq!(call(165, usize::MAX, usage.as_mut_ptr() as usize, 0), 0);
    assert_eq!(usage[11] - previous_blocks, child_blocks);
    assert_eq!(call(25, 100, 1, 0), 1);
    assert_eq!(unsafe { (&raw const private).read_volatile() }, 19);
    assert_eq!(read(file as usize, &mut data[..1]), 1);
    assert_eq!(data[0], b'B');
    assert_eq!(call(260, child as usize, 0, 0), -10);
    let mut shared = 0u8;
    let vchild = unsafe { check_vfork(&mut shared) };
    assert!(vchild > 0);
    assert_eq!(shared, 57);
    assert_eq!(wait(vchild), 24 << 8);
    write(1, b"user: fork/exec/pipe/wait\n");

    let other = fork();
    if other == 0 {
        assert_eq!(unsafe { check_registers(1) }, 1);
        exit(0);
    }
    assert_eq!(unsafe { check_registers(2) }, 1);
    assert_eq!(wait(other), 0);
    write(1, b"user: registers, TLS and FCSR restored\n");

    // 父任务一直占用 CPU，子任务只有在硬件时钟抢占后才能先退出。
    let child = fork();
    if child == 0 {
        exit(23);
    }
    let mut status = 0i32;
    let deadline = ticks() + 100_000_000;
    let mut observed = false;
    while ticks() < deadline {
        // 给父任务一个不经过内核的忙等窗口，再用 WNOHANG 检查子任务。
        let until = ticks() + 1_000_000;
        while ticks() < until {
            core::hint::spin_loop();
        }
        let result = call(260, child as usize, (&mut status as *mut i32) as usize, 1);
        if result == child {
            observed = true;
            break;
        }
        assert_eq!(result, 0);
    }
    assert!(observed && status == 23 << 8);
    write(1, b"user: preempted\n");
    let child = fork();
    if child == 0 {
        unsafe {
            asm!("unimp", options(noreturn));
        }
    }
    assert_eq!(wait(child) & 0x7f, 4);
    let child = fork();
    if child == 0 {
        // 用实际 load 访问 S 模式的内核段。内核应通知父进程 SIGSEGV。
        unsafe {
            asm!("ld zero, 0({})", in(reg) 0x8020_0000usize, options(nostack));
        }
        exit(113);
    }
    assert_eq!(wait(child) & 0x7f, 11);
    let child = fork();
    if child == 0 {
        let mut fds = [0i32; 2];
        assert_eq!(call(59, fds.as_mut_ptr() as usize, 0, 0), 0);
        call(57, fds[0] as usize, 0, 0);
        assert_eq!(write(fds[1] as usize, b""), 0);
        write(fds[1] as usize, b"broken");
        exit(114);
    }
    assert_eq!(wait(child) & 0x7f, 13);
    write(1, b"user: fault isolated\n");
    write(1, b"user: process checks passed\n");
    exit(0);
}

fn ticks() -> usize {
    let value;
    unsafe {
        asm!("rdtime {}", out(reg) value, options(nomem, nostack));
    }
    value
}
