#![no_std]
#![no_main]

//! 验证地址族隔离、非阻塞连接和发送缓冲区满时的阻塞与唤醒。
use core::arch::{asm, global_asm};

global_asm!(
    ".section .text.entry",
    ".global _start",
    "_start:",
    "tail start"
);

const AF_INET: usize = 2;
const AF_INET6: usize = 10;
const STREAM: usize = 1;
const DGRAM: usize = 2;
const DONTWAIT: usize = 0x40;
const EAGAIN: isize = -11;
const NONBLOCK: usize = 0x800;

fn call(n: usize, args: [usize; 6]) -> isize {
    let result: isize;
    // SAFETY: 使用 RV64 Linux 系统调用约定。所有输出区在调用期间保持有效，
    // 负例的无效地址只作为数值传给内核，测试程序不解引用。
    unsafe {
        asm!("ecall", inlateout("a0") args[0] => result,
             in("a1") args[1], in("a2") args[2], in("a3") args[3],
             in("a4") args[4], in("a5") args[5], in("a7") n);
    }
    result
}

fn sys(n: usize, a: usize, b: usize, c: usize) -> isize {
    call(n, [a, b, c, 0, 0, 0])
}

fn print(text: &str) {
    sys(64, 1, text.as_ptr() as usize, text.len());
}

fn exit(status: usize) -> ! {
    sys(93, status, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn fd(value: isize) -> usize {
    usize::try_from(value).expect("fd")
}

fn addr(family: usize, port: u16, any: bool) -> [u8; 28] {
    let mut bytes = [0; 28];
    bytes[..2].copy_from_slice(&(family as u16).to_le_bytes());
    bytes[2..4].copy_from_slice(&port.to_be_bytes());
    if !any {
        if family == AF_INET {
            bytes[4..8].copy_from_slice(&[127, 0, 0, 1]);
        } else {
            bytes[23] = 1;
        }
    }
    bytes
}

fn decimal(mut value: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            return &buf[i..];
        }
    }
}

fn monotonic_ns() -> u64 {
    let mut time = [0u64; 2];
    assert_eq!(sys(113, 1, time.as_mut_ptr() as usize, 0), 0);
    time[0] * 1_000_000_000 + time[1]
}

fn endpoint(family: usize, kind: usize, port: u16) -> usize {
    let sock = fd(sys(198, family, kind, 0));
    let local = addr(family, port, true);
    let size = if family == AF_INET { 16 } else { 28 };
    assert_eq!(sys(200, sock, local.as_ptr() as usize, size), 0);
    if kind & 0xf == STREAM {
        assert_eq!(sys(201, sock, 2, 0), 0);
    }
    sock
}

fn close(sock: usize) {
    assert_eq!(sys(57, sock, 0, 0), 0);
}

fn send_to(sock: usize, to: &[u8; 28], byte: u8) -> isize {
    let len = if to[0] == AF_INET as u8 { 16 } else { 28 };
    call(
        206,
        [
            sock,
            &raw const byte as usize,
            1,
            0,
            to.as_ptr() as usize,
            len,
        ],
    )
}

fn family_checks() {
    let v4 = addr(AF_INET, 5260, false);
    let v6 = addr(AF_INET6, 5260, false);
    let s = fd(sys(198, AF_INET, STREAM, 0));
    let u = fd(sys(198, AF_INET, DGRAM, 0));
    let v = fd(sys(198, AF_INET6, DGRAM, 0));
    assert_eq!(sys(203, s, v6.as_ptr() as usize, 28), -97);
    assert_eq!(sys(203, u, v6.as_ptr() as usize, 28), -97);
    assert_eq!(send_to(u, &v6, 1), -97);
    assert_eq!(send_to(v, &v4, 2), -97);
    print("io: family errors ok\n");
}

fn tcp_family() {
    let listener = endpoint(AF_INET, STREAM | NONBLOCK, 5261);
    let v6 = addr(AF_INET6, 5261, false);
    let c6 = fd(sys(198, AF_INET6, STREAM, 0));
    assert_eq!(sys(203, c6, v6.as_ptr() as usize, 28), -111);
    assert_eq!(sys(202, listener, 0, 0), EAGAIN);
    let v4 = addr(AF_INET, 5261, false);
    let c4 = fd(sys(198, AF_INET, STREAM, 0));
    assert_eq!(sys(203, c4, v4.as_ptr() as usize, 16), 0);
    let mut name = [0xa5u8; 28];
    let mut len = 28u32;
    let _ = fd(sys(
        202,
        listener,
        name.as_mut_ptr() as usize,
        &raw mut len as usize,
    ));
    assert_eq!(len, 16);
    assert_eq!(name[16], 0xa5);
    print("io: IPv4 TCP wildcard ok\n");
}

fn udp_family() {
    let receiver = endpoint(AF_INET, DGRAM | NONBLOCK, 5262);
    let v6 = fd(sys(198, AF_INET6, DGRAM, 0));
    let v4 = fd(sys(198, AF_INET, DGRAM, 0));
    let mut byte = 0u8;
    let data = &raw mut byte as usize;
    assert_eq!(send_to(v6, &addr(AF_INET6, 5262, false), 6), 1);
    assert_eq!(poll_for(receiver, 1, 5), 0);
    assert_eq!(sys(207, receiver, data, 1), EAGAIN);
    assert_eq!(send_to(v4, &addr(AF_INET, 5262, false), 4), 1);
    assert_eq!(poll(receiver, 1), 1);
    let mut name = [0xa5u8; 28];
    let mut len = 28u32;
    let out = name.as_mut_ptr() as usize;
    let size = &raw mut len as usize;
    assert_eq!(call(207, [receiver, data, 1, 0, usize::MAX, size]), -14);
    assert_eq!(call(207, [receiver, data, 1, 0, out, size]), 1);
    assert_eq!((byte, len, name[16]), (4, 16, 0xa5));
    // 双栈监听返回映射地址，用户可原样传回作为回复地址。
    let dual = endpoint(AF_INET6, DGRAM, 5263);
    assert_eq!(send_to(v4, &addr(AF_INET, 5263, false), 8), 1);
    len = 28;
    assert_eq!(call(207, [dual, data, 1, 0, out, size]), 1);
    assert_eq!((len, name[0]), (28, 10));
    assert_eq!(&name[18..24], &[255, 255, 127, 0, 0, 1]);
    assert_eq!(send_to(dual, &name, 9), 1);
    assert_eq!(poll(v4, 1), 1);
    assert_eq!(call(207, [v4, data, 1, DONTWAIT, 0, 0]), 1);
    assert_eq!(byte, 9);
    print("io: UDP families ok\n");
}

fn poll_for(sock: usize, interest: u16, millis: u64) -> u16 {
    let mut entry = [sock as u32, interest as u32];
    let timeout = [millis / 1000, (millis % 1000) * 1_000_000];
    let rc = call(
        73,
        [
            entry.as_mut_ptr() as usize,
            1,
            timeout.as_ptr() as usize,
            0,
            0,
            0,
        ],
    );
    assert!(rc == 0 || rc == 1);
    (entry[1] >> 16) as u16
}

fn poll(sock: usize, interest: u16) -> u16 {
    let result = poll_for(sock, interest, 1000);
    assert_ne!(result, 0);
    result
}

fn async_connect() {
    let s = endpoint(AF_INET, STREAM, 5264);
    let c = fd(sys(198, AF_INET, STREAM | NONBLOCK, 0));
    let dest = addr(AF_INET, 5264, false);
    let rc = sys(203, c, dest.as_ptr() as usize, 16);
    assert!(rc == 0 || rc == -115);
    if rc == -115 {
        print("io: EINPROGRESS\n");
    }
    assert_eq!(poll(c, 4) & (4 | 8 | 16), 4);
    let accepted = fd(sys(202, s, 0, 0));
    // 不调用 SO_ERROR。先让对端关闭写方向，主动连接端最后发 FIN 并走完 LastAck。
    assert_eq!(sys(64, c, b"x".as_ptr() as usize, 1), 1);
    let mut byte = 0u8;
    let p = &raw mut byte as usize;
    assert_eq!(sys(63, accepted, p, 1), 1);
    assert_eq!(byte, b'x');
    assert_eq!(sys(210, accepted, 1, 0), 0);
    assert_eq!(poll(c, 1) & 8, 0);
    assert_eq!(sys(63, c, p, 1), 0);
    assert_eq!(sys(210, c, 1, 0), 0);
    assert_eq!(sys(63, accepted, p, 1), 0);
    for _ in 0..3 {
        assert_eq!(poll(c, 1) & 8, 0);
        assert_eq!(sys(207, c, p, 1), 0);
    }
    print("io: EOF without SO_ERROR ok\n");
}

fn wait_for(child: usize) -> bool {
    let mut status = -1i32;
    sys(260, child, &raw mut status as usize, 0) == child as isize && status == 0
}

fn push_one(nr: usize, sender: usize) -> isize {
    let data = b"z".as_ptr() as usize;
    let iov = [data, 1];
    sys(
        nr,
        sender,
        if nr == 66 {
            iov.as_ptr() as usize
        } else {
            data
        },
        1,
    )
}

fn backpressure(nr: usize) {
    let port = 5300 + nr as u16;
    let server = endpoint(AF_INET, STREAM, port);
    let address = addr(AF_INET, port, false);
    let sender = fd(sys(198, AF_INET, STREAM, 0));
    assert_eq!(sys(203, sender, address.as_ptr() as usize, 16), 0);
    let reader = fd(sys(202, server, 0, 0));
    close(server);
    let bytes = [b'x'; 2048];
    let mut sent = 0usize;
    // 等待延迟 ACK。直到连续 50 ms 不可写，才认为两端的缓冲区都已填满。
    loop {
        let n = call(
            206,
            [sender, bytes.as_ptr() as usize, bytes.len(), DONTWAIT, 0, 0],
        );
        if n == EAGAIN {
            if poll_for(sender, 4, 50) == 0 {
                break;
            }
        } else {
            assert!(n > 0);
            sent += n as usize;
            assert!(sent <= 512 * 1024);
        }
    }
    assert!(sent > 0);
    assert_eq!(sys(25, sender, 4, NONBLOCK), 0);
    assert_eq!(push_one(nr, sender), EAGAIN);
    assert_eq!(sys(25, sender, 4, 0), 0);
    let start = monotonic_ns();
    let pid = fd(sys(220, 17, 0, 0));
    if pid == 0 {
        close(sender);
        let delay = [0u64, 30_000_000];
        assert_eq!(sys(101, delay.as_ptr() as usize, 0, 0), 0);
        let mut buf = [0u8; 1024];
        let mut left = sent;
        while left > 0 {
            let n = fd(sys(
                63,
                reader,
                buf.as_mut_ptr() as usize,
                left.min(buf.len()),
            ));
            assert!(n > 0 && buf[..n].iter().all(|&b| b == b'x'));
            left -= n;
        }
        assert_eq!(sys(63, reader, buf.as_mut_ptr() as usize, 1), 1);
        assert_eq!(buf[0], b'z');
        exit(0);
    }
    close(reader);
    let rc = push_one(nr, sender);
    let elapsed = monotonic_ns() - start;
    if rc != 1 {
        close(sender);
    }
    let child_ok = wait_for(pid);
    assert_eq!(rc, 1);
    close(sender);
    assert!(elapsed >= 30_000_000);
    assert!(child_ok);
    print("io: blocking write resumed\n");
}

#[unsafe(no_mangle)]
pub extern "C" fn start() -> ! {
    let mut failures = 0;
    let cases: [fn(); 7] = [
        family_checks,
        tcp_family,
        udp_family,
        async_connect,
        || backpressure(206),
        || backpressure(64),
        || backpressure(66),
    ];
    for test in cases {
        let pid = fd(sys(220, 17, 0, 0));
        if pid == 0 {
            test();
            exit(0);
        }
        if !wait_for(pid) {
            failures += 1;
        }
    }
    if failures != 0 {
        exit(1);
    }
    print("io: PASS\n");
    exit(0)
}
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    print("io: FAIL line ");
    if let Some(loc) = info.location() {
        let mut buf = [0; 20];
        let digits = decimal(loc.line() as u64, &mut buf);
        sys(64, 1, digits.as_ptr() as usize, digits.len());
    }
    print("\n");
    exit(1)
}
