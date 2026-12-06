#![no_std]
#![no_main]

use core::arch::asm;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicUsize, Ordering::SeqCst};

const OTHER: usize = 0;
const FIFO: usize = 1;
const RR: usize = 2;
const BATCH: usize = 3;
const IDLE: usize = 5;
const RESET: usize = 0x4000_0000;
const RTPRIO: usize = 14;
const MISSING: usize = 1 << 30;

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

fn serial(mut text: &[u8]) -> fmt::Result {
    while !text.is_empty() {
        let n = call(64, 1, text.as_ptr() as usize, text.len());
        if n == -4 {
            continue;
        }
        if n <= 0 {
            return Err(fmt::Error);
        }
        text = &text[n as usize..];
    }
    Ok(())
}

struct Line {
    buf: [u8; 96],
    len: usize,
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len + text.len();
        let dest = self.buf.get_mut(self.len..end).ok_or(fmt::Error)?;
        dest.copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn case(name: &str, result: isize) {
    let mut line = Line {
        buf: [0; 96],
        len: 0,
    };
    writeln!(&mut line, "CASE {name} = {result}").unwrap();
    serial(&line.buf[..line.len]).unwrap();
}

fn exit(code: usize) -> ! {
    call(94, code, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    let _ = serial(b"SCHED_DIFF_FAILED\n");
    exit(111);
}

fn setsched(pid: isize, policy: usize, priority: i32) -> isize {
    call(119, pid as usize, policy, &raw const priority as usize)
}

fn setparam(pid: isize, priority: i32) -> isize {
    call(118, pid as usize, &raw const priority as usize, 0)
}

fn getparam() -> isize {
    let mut priority = -1i32;
    assert_eq!(call(121, 0, &raw mut priority as usize, 0), 0);
    priority as isize
}

fn getattr() -> [u64; 7] {
    let mut attr = [0u64; 7];
    assert_eq!(call(275, 0, attr.as_mut_ptr() as usize, 56), 0);
    attr
}

fn attr_flags() -> isize {
    getattr()[1] as isize
}

fn setattr(policy: usize, priority: i32, flags: u64) -> isize {
    let attr = [
        48 | ((policy as u64) << 32),
        flags,
        u64::from(priority as u32) << 32,
        0,
        0,
        0,
    ];
    call(274, 0, attr.as_ptr() as usize, 0)
}

fn rr_interval() -> [i64; 2] {
    let mut time = [-1i64; 2];
    assert_eq!(call(127, 0, time.as_mut_ptr() as usize, 0), 0);
    time
}

fn fork() -> isize {
    let pid = call(220, 17, 0, 0);
    assert!(pid >= 0);
    pid
}

fn reap(pid: isize) {
    let mut status = -1i32;
    assert_eq!(call(260, pid as usize, &raw mut status as usize, 0), pid);
    assert_eq!(status, 0);
}

fn rlimit(pid: usize, new: Option<[u64; 2]>, old: Option<&mut [u64; 2]>) -> isize {
    syscall(
        261,
        [
            pid,
            RTPRIO,
            new.as_ref().map_or(0, |limits| limits.as_ptr() as usize),
            old.map_or(0, |limits| limits.as_mut_ptr() as usize),
            0,
            0,
        ],
    )
}

fn drop_credentials() {
    assert_eq!(call(149, 65534, 65534, 65534), 0);
    assert_eq!(call(147, 65534, 65534, 65534), 0);
}

fn check_abi() {
    for (name, nr, policy) in [
        ("priority_min_fifo", 126, FIFO),
        ("priority_max_fifo", 125, FIFO),
        ("priority_min_rr", 126, RR),
        ("priority_max_rr", 125, RR),
        ("priority_max_other", 125, OTHER),
        ("priority_max_batch", 125, BATCH),
        ("priority_max_idle", 125, IDLE),
        ("priority_bad_pol", 125, 4),
    ] {
        case(name, call(nr, policy, 0, 0));
    }
    let mut time = [0i64; 2];
    let ptr = time.as_mut_ptr() as usize;
    case("rr_neg_pid", call(127, usize::MAX, ptr, 0));
    case("rr_missing_pid", call(127, MISSING, ptr, 0));
    case("rr_null_tp", call(127, 0, 0, 0));
    assert_eq!(setsched(0, FIFO, 10), 0);
    case("rr_fifo_ns_eq0", (rr_interval() == [0, 0]) as isize);
    assert_eq!(setsched(0, RR, 10), 0);
    let [secs, ns] = rr_interval();
    case("rr_rr_ns_gt0", (secs >= 0 && ns > 0) as isize);
    case("missing_pid_setsched", setsched(MISSING as isize, FIFO, 10));
    case("missing_pid_bad_prio", setsched(MISSING as isize, FIFO, 0));
    case("null_param_setsched", call(119, 0, FIFO, 0));
    case(
        "neg_pol_setsched",
        setsched(MISSING as isize, usize::MAX, 0),
    );
    case("bad_pointer_setsched", call(119, MISSING, FIFO, usize::MAX));
    case("getattr_null_uattr_einval", call(275, 0, 0, 48));

    let mut limits = [u64::MAX; 2];
    assert_eq!(rlimit(0, None, Some(&mut limits)), 0);
    case("init_rtprio_soft", limits[0] as isize);
    case("init_rtprio_hard", limits[1] as isize);
    case("set_fifo_reset", setsched(0, FIFO | RESET, 10));
    case("getsched_with_reset", call(120, 0, 0, 0));
    case("getattr_flags_reset", attr_flags());
    let pid = fork();
    if pid == 0 {
        case("child_policy_after_reset", call(120, 0, 0, 0));
        case("child_prio_after_reset", getparam());
        case("child_getattr_flags", attr_flags());
        exit(0);
    }
    reap(pid);
    case("setattr_unknown_flag", setattr(FIFO, 10, 1 << 63));
    case("setattr_reset_ok", setattr(RR, 10, 1));
    let attr = getattr();
    case("getattr_flags_after_setattr", attr[1] as isize);
    case("getattr_priority_after_setattr", (attr[2] >> 32) as isize);
    assert_eq!(setsched(0, OTHER, 0), 0);
}

fn check_permissions() {
    let root_pid = call(172, 0, 0, 0);
    let pid = fork();
    if pid == 0 {
        assert_eq!(call(147, usize::MAX, 65534, usize::MAX), 0);
        assert_eq!(call(174, 0, 0, 0), 0);
        assert_eq!(call(175, 0, 0, 0), 65534);
        case("seteuid_unpriv_other_eperm", setparam(root_pid, 0));
        exit(0);
    }
    reap(pid);

    let pid = fork();
    if pid == 0 {
        drop_credentials();
        case("unpriv_fifo_eperm", setsched(0, FIFO, 10));
        case("unpriv_fifo_badprio_einval", setsched(0, FIFO, 100));
        case("unpriv_badpol_einval", setsched(0, 4, 0));
        case("unpriv_raise_rlimit_eperm", rlimit(0, Some([20; 2]), None));
        let limit = [20u64; 2];
        case(
            "unpriv_setrlimit_raise_eperm",
            call(164, RTPRIO, limit.as_ptr() as usize, 0),
        );
        case("unpriv_batch_ok", setsched(0, BATCH, 0));
        case("unpriv_idle_ok", setsched(0, IDLE, 0));
        case("unpriv_idle_to_other_eperm", setsched(0, OTHER, 0));
        exit(0);
    }
    reap(pid);

    assert_eq!(rlimit(0, Some([20; 2]), None), 0);
    let pid = fork();
    if pid == 0 {
        drop_credentials();
        case("rtprio20_fifo_20_ok", setsched(0, FIFO, 20));
        case("rtprio20_fifo_21_eperm", setsched(0, FIFO, 21));
        case("rtprio20_other_uid_eperm", setsched(root_pid, FIFO, 20));
        case(
            "rtprio20_other_uid_prlimit_eperm",
            rlimit(root_pid as usize, Some([20; 2]), None),
        );
        let mask = [1u64];
        let empty_mask = [0u64];
        let empty_ptr = empty_mask.as_ptr() as usize;
        assert_eq!(call(122, MISSING, 8, usize::MAX), -14);
        assert_eq!(call(122, MISSING, 8, empty_ptr), -3);
        assert_eq!(call(122, root_pid as usize, 8, empty_ptr), -1);
        assert_eq!(call(122, 0, 8, empty_ptr), -22);
        case(
            "rtprio20_other_uid_setaffinity_eperm",
            call(122, root_pid as usize, 8, mask.as_ptr() as usize),
        );
        assert_eq!(setsched(0, FIFO | RESET, 20), 0);
        case("rtprio20_clear_reset_eperm", setsched(0, FIFO, 20));
        case("rtprio20_keep_reset_ok", setsched(0, FIFO | RESET, 20));
        case("rtprio20_setparam_ok", setparam(0, 19));
        case("rtprio20_setparam_keeps_reset", attr_flags());
        case("rtprio20_setattr_over_limit", setattr(RR, 21, 1));
        exit(0);
    }
    reap(pid);
    assert_eq!(rlimit(0, Some([0; 2]), None), 0);
}

// 所有测试进程共享匿名映射。事件槽记录实际用户态执行顺序。
struct Shared {
    next: AtomicUsize,
    events: [AtomicUsize; 4],
    started: AtomicUsize,
    ran: AtomicUsize,
    finished: AtomicUsize,
}

impl Shared {
    fn new() -> &'static Self {
        let addr = syscall(222, [0, 4096, 3, 0x21, usize::MAX, 0]);
        assert!(addr > 0);
        // mmap 返回零填充且页对齐的共享页，字段只通过原子操作访问。
        unsafe { &*(addr as *const Self) }
    }

    fn clear(&self) {
        self.next.store(0, SeqCst);
        for event in &self.events {
            event.store(0, SeqCst);
        }
        self.started.store(0, SeqCst);
        self.ran.store(0, SeqCst);
        self.finished.store(0, SeqCst);
    }

    fn record(&self, value: usize) {
        let index = self.next.fetch_add(1, SeqCst);
        self.events[index].store(value, SeqCst);
    }

    fn sequence(&self, len: usize) -> isize {
        assert_eq!(self.next.load(SeqCst), len);
        self.events[..len]
            .iter()
            .fold(0, |digits, event| digits * 10 + event.load(SeqCst) as isize)
    }
}

fn spawn_at(policy: usize, priority: i32, child: impl FnOnce()) -> isize {
    // 父进程以 FIFO 60 运行并设置了 RESET，子进程以 OTHER 入队。
    let pid = fork();
    if pid == 0 {
        child();
        exit(0);
    }
    assert_eq!(setsched(pid, policy, priority), 0);
    pid
}

fn now_ns() -> u64 {
    let mut time = [0u64; 2];
    assert_eq!(call(113, 1, time.as_mut_ptr() as usize, 0), 0);
    time[0] * 1_000_000_000 + time[1]
}

fn spin_with_timeout(timeout_ns: u64, done: impl Fn() -> bool) {
    let deadline = now_ns() + timeout_ns;
    loop {
        for _ in 0..1024 {
            if done() {
                return;
            }
            core::hint::spin_loop();
        }
        assert!(now_ns() < deadline);
    }
}

fn check_fifo_order(shared: &Shared) {
    assert_eq!(setsched(0, FIFO | RESET, 60), 0);
    let a = spawn_at(FIFO, 10, || shared.record(1));
    let b = spawn_at(FIFO, 30, || shared.record(2));
    let c = spawn_at(FIFO, 20, || shared.record(3));
    assert_eq!(setsched(0, OTHER, 0), 0);
    shared.record(9);
    for pid in [a, b, c] {
        reap(pid);
    }
    case("fifo_strict_prio_order", shared.sequence(4));
    shared.clear();
}

fn check_fifo_yield(shared: &Shared) {
    assert_eq!(setsched(0, FIFO | RESET, 60), 0);
    let a = spawn_at(FIFO, 25, || {
        let deadline = now_ns() + 25_000_000;
        while now_ns() < deadline {
            core::hint::spin_loop();
        }
        shared.record(1);
        assert_eq!(call(124, 0, 0, 0), 0);
        shared.record(3);
    });
    let b = spawn_at(FIFO, 25, || shared.record(2));
    reap(a);
    reap(b);
    case("fifo_no_timeslice_and_yield", shared.sequence(3));
    shared.clear();
}

fn check_rr(shared: &Shared) {
    let a = spawn_at(RR, 20, || {
        shared.started.store(1, SeqCst);
        spin_with_timeout(500_000_000, || {
            assert_eq!(shared.finished.load(SeqCst), 0);
            shared.ran.load(SeqCst) == 1
        });
        // 此时低优先级进程已是唯一就绪伙伴。
        assert_eq!(call(124, 0, 0, 0), 0);
        assert_eq!(shared.finished.load(SeqCst), 0);
    });
    let b = spawn_at(RR, 20, || {
        assert_eq!(shared.started.load(SeqCst), 1);
        assert_eq!(shared.finished.load(SeqCst), 0);
        shared.ran.store(1, SeqCst);
    });
    let other = spawn_at(OTHER, 0, || shared.finished.store(1, SeqCst));
    for pid in [a, b, other] {
        reap(pid);
    }
    case(
        "rr_timeslice_and_starve_other",
        shared.finished.load(SeqCst) as isize,
    );
    shared.clear();
}

fn check_timer_wakeup(shared: &Shared) {
    let high = spawn_at(FIFO, 40, || {
        let time = [0u64, 20_000_000];
        assert_eq!(call(101, time.as_ptr() as usize, 0, 0), 0);
        assert_eq!(shared.started.load(SeqCst), 1);
        assert_eq!(shared.finished.load(SeqCst), 0);
        shared.ran.store(1, SeqCst);
    });
    let low = spawn_at(FIFO, 15, || {
        shared.started.store(1, SeqCst);
        spin_with_timeout(300_000_000, || shared.ran.load(SeqCst) == 1);
        shared.finished.store(1, SeqCst);
    });
    reap(high);
    reap(low);
    case(
        "wakeup_preempts_lower_fifo",
        shared.finished.load(SeqCst) as isize,
    );
    shared.clear();
}

fn check_pipe_wakeup(shared: &Shared) {
    let mut pipe = [0i32; 2];
    assert_eq!(call(59, pipe.as_mut_ptr() as usize, 0, 0), 0);
    let [read, write] = pipe.map(|fd| fd as usize);
    let high = spawn_at(FIFO, 40, || {
        let mut byte = 0u8;
        assert_eq!(call(63, read, &raw mut byte as usize, 1), 1);
        assert_eq!(byte, 42);
        shared.record(2);
    });
    let writer = spawn_at(FIFO, 15, || {
        shared.record(1);
        assert_eq!(call(64, write, [42u8].as_ptr() as usize, 1), 1);
        shared.record(3);
    });
    let peer = spawn_at(FIFO, 15, || shared.record(4));
    for pid in [high, writer, peer] {
        reap(pid);
    }
    assert_eq!(call(57, read, 0, 0), 0);
    assert_eq!(call(57, write, 0, 0), 0);
    case("syscall_wakeup_preempts_and_keeps_head", shared.sequence(4));
    shared.clear();
}

fn check_demotion_to_equal_peer(shared: &Shared) {
    assert_eq!(setsched(0, FIFO | RESET, 60), 0);
    let peer = spawn_at(FIFO, 20, || shared.record(2));
    let actor = spawn_at(FIFO, 30, || {
        shared.record(1);
        assert_eq!(setsched(0, FIFO, 20), 0);
        shared.record(3);
    });
    reap(actor);
    reap(peer);
    case("self_demote_to_equal_peer", shared.sequence(3));
    shared.clear();
}

fn check_demotion_below_peer(shared: &Shared) {
    assert_eq!(setsched(0, FIFO | RESET, 60), 0);
    let higher_peer = spawn_at(FIFO, 20, || shared.record(2));
    let equal_peer = spawn_at(FIFO, 10, || shared.record(3));
    let actor = spawn_at(FIFO, 30, || {
        shared.record(1);
        assert_eq!(setsched(0, FIFO, 10), 0);
        shared.record(4);
    });
    for pid in [actor, higher_peer, equal_peer] {
        reap(pid);
    }
    case("self_demote_below_peer_keeps_head", shared.sequence(4));
}

#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    check_abi();
    check_permissions();
    let shared = Shared::new();
    check_fifo_order(shared);
    check_fifo_yield(shared);
    check_rr(shared);
    check_timer_wakeup(shared);
    check_pipe_wakeup(shared);
    check_demotion_to_equal_peer(shared);
    check_demotion_below_peer(shared);
    serial(b"SCHED_DIFF_DONE\n").unwrap();
    exit(0);
}
