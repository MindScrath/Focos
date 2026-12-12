#![no_std]
#![no_main]

//! 从用户态核对回环 socket 的地址长度、FD 身份、错误路径与半关闭。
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
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENOTCONN: isize = -107;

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

fn stat(sock: usize) -> (u64, u64) {
    let mut buf = [0u64; 16];
    assert_eq!(sys(80, sock, buf.as_mut_ptr() as usize, 0), 0);
    (buf[0], buf[1])
}

fn check_identity(sock: usize) {
    let (dev, ino) = stat(sock);
    assert_eq!(dev, 7);
    assert_eq!(stat(sock), (dev, ino));
    let copy = fd(sys(23, sock, 0, 0));
    assert_eq!(stat(copy), (dev, ino));
    let mut path = [0u8; 32];
    path[..14].copy_from_slice(b"/proc/self/fd/");
    let mut digits = [0; 20];
    let number = decimal(copy as u64, &mut digits);
    path[14..14 + number.len()].copy_from_slice(number);
    let mut target = [0u8; 48];
    let n = fd(call(
        78,
        [
            (-100isize) as usize,
            path.as_ptr() as usize,
            target.as_mut_ptr() as usize,
            target.len(),
            0,
            0,
        ],
    ));
    let number = decimal(ino, &mut digits);
    assert_eq!(n, 9 + number.len());
    assert_eq!(&target[..8], b"socket:[");
    assert_eq!(&target[8..n - 1], number);
    assert_eq!(target[n - 1], b']');
    let path_fd = fd(sys(
        56,
        (-100isize) as usize,
        path.as_ptr() as usize,
        0x20_0000,
    ));
    assert_eq!(stat(path_fd), (dev, ino));
    assert_eq!(sys(57, path_fd, 0, 0), 0);
    assert_eq!(sys(57, copy, 0, 0), 0);
    print("abi: socket identity ok\n");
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

fn check_options(sock: usize) {
    let mut opt = [0xa5u8; 5];
    let ptr = opt.as_mut_ptr() as usize;
    let mut len = 1u32;
    let len_ptr = &raw mut len as usize;
    assert_eq!(call(209, [sock, 1, 3, ptr, 0, 0]), EFAULT);
    assert_eq!(call(209, [sock, 1, 3, ptr, len_ptr, 0]), 0);
    assert_eq!(len, 1);
    assert_eq!(opt, [1, 0xa5, 0xa5, 0xa5, 0xa5]);
    len = 5;
    assert_eq!(call(209, [sock, 1, 3, ptr, len_ptr, 0]), 0);
    assert_eq!(len, 4);
    assert_eq!(opt, [1, 0, 0, 0, 0xa5]);
    print("abi: optlen ok\n");
}

fn monotonic_ns() -> u64 {
    let mut time = [0u64; 2];
    assert_eq!(sys(113, 1, time.as_mut_ptr() as usize, 0), 0);
    time[0] * 1_000_000_000 + time[1]
}

fn set_timeout(sock: usize, time: [i64; 2]) -> isize {
    call(208, [sock, 1, 20, time.as_ptr() as usize, 16, 0])
}

fn get_timeout(sock: usize) -> [i64; 2] {
    let mut output = [0i64; 2];
    let mut len = 16u32;
    assert_eq!(
        call(
            209,
            [
                sock,
                1,
                66,
                output.as_mut_ptr() as usize,
                &raw mut len as usize,
                0
            ]
        ),
        0
    );
    assert_eq!(len, 16);
    output
}

fn check_recv_timeout() {
    let receiver = fd(sys(198, AF_INET, DGRAM, 17));
    let local = addr(AF_INET, 5230, false);
    assert_eq!(sys(200, receiver, local.as_ptr() as usize, 16), 0);
    assert_eq!(get_timeout(receiver), [0, 0]);
    let copy = fd(sys(23, receiver, 0, 0));
    assert_eq!(set_timeout(copy, [0, 5_000]), 0);
    assert_eq!(call(208, [receiver, 1, 20, 0, 15, 0]), EINVAL);
    assert_eq!(call(208, [receiver, 1, 20, 0, 16, 0]), EFAULT);
    assert_eq!(set_timeout(receiver, [0, 1_000_000]), -33);
    assert_eq!(set_timeout(receiver, [0, -1]), -33);
    assert_eq!(get_timeout(receiver), [0, 5_000]);
    let mut byte = 0u8;
    let buf = &raw mut byte as usize;
    for syscall in [207, 63] {
        let start = monotonic_ns();
        assert_eq!(sys(syscall, receiver, buf, 1), EAGAIN);
        assert!(monotonic_ns() - start >= 5_000_000);
    }
    let sender = fd(sys(198, AF_INET, DGRAM, 17));
    assert_eq!(set_timeout(receiver, [0, 1]), 0);
    assert_eq!(
        call(
            206,
            [
                sender,
                b"x".as_ptr() as usize,
                1,
                0,
                local.as_ptr() as usize,
                16
            ]
        ),
        1
    );
    assert_eq!(sys(207, receiver, buf, 1), 1);
    assert_eq!(byte, b'x');
    assert_eq!(set_timeout(receiver, [0, 0]), 0);
    assert_eq!(get_timeout(copy), [0, 0]);
    for sock in [sender, copy, receiver] {
        assert_eq!(sys(57, sock, 0, 0), 0);
    }
    print("abi: recv timeout ok\n");
}

#[repr(C)]
struct Event {
    events: u32,
    pad: u32,
    data: u64,
}

fn check_epoll(sender: usize, receiver: usize) {
    let ep = fd(sys(20, 0, 0, 0));
    let mut ev = Event {
        events: 1 | 1 << 31,
        pad: 0,
        data: 42,
    };
    let ptr = &raw mut ev as usize;
    assert_eq!(call(21, [ep, 1, receiver, ptr, 0, 0]), 0);
    let mut byte = 0u8;
    let data = &raw mut byte as usize;
    for sent in [b'x', b'y'] {
        assert_eq!(sys(64, sender, &raw const sent as usize, 1), 1);
        assert_eq!(call(22, [ep, ptr, 1, 2000, 0, 0]), 1);
        assert_eq!(ev.events & 1, 1);
        assert_eq!(ev.data, 42);
        assert_eq!(call(22, [ep, ptr, 1, 0, 0, 0]), 0);
        assert_eq!(sys(63, receiver, data, 1), 1);
        assert_eq!(byte, sent);
    }
    assert_eq!(sys(57, ep, 0, 0), 0);
    print("abi: epoll edges ok\n");
}

fn check_tcp(family: usize, port: u16) {
    let size = if family == AF_INET { 16 } else { 28 };
    let listen_addr = addr(family, port, true);
    let server_addr = addr(family, port, false);
    let client_addr = addr(family, port + 1, false);
    let server = fd(sys(198, family, STREAM, 0));
    let client = fd(sys(198, family, STREAM, 0));
    let mut byte = 0u8;
    let buf = &raw mut byte as usize;
    assert_eq!(sys(63, client, buf, 1), ENOTCONN);
    assert_eq!(sys(207, client, buf, 1), ENOTCONN);
    assert_eq!(sys(210, client, 1, 0), ENOTCONN);
    if family == AF_INET {
        check_identity(client);
        check_options(client);
        assert_ne!(stat(client), stat(server));
    }
    assert_eq!(sys(200, server, listen_addr.as_ptr() as usize, size), 0);
    // 绑定冲突不能改变客户端状态，换一个端口后仍可主动连接。
    assert_eq!(sys(200, client, server_addr.as_ptr() as usize, size), -98);
    assert_eq!(sys(200, client, client_addr.as_ptr() as usize, size), 0);
    assert_eq!(sys(201, server, 2, 0), 0);
    assert_eq!(set_timeout(server, [0, 5_000]), 0);
    let start = monotonic_ns();
    assert_eq!(sys(202, server, 0, 0), EAGAIN);
    assert!(monotonic_ns() - start >= 5_000_000);
    assert_eq!(sys(207, server, buf, 1), ENOTCONN);
    assert_eq!(sys(210, server, 1, 0), ENOTCONN);
    assert_eq!(sys(203, client, server_addr.as_ptr() as usize, size), 0);
    let mut name = [0xa5u8; 32];
    let ptr = name.as_mut_ptr() as usize;
    let mut len = 32u32;
    let len_ptr = &raw mut len as usize;
    assert_eq!(call(242, [server, ptr, len_ptr, 8, 0, 0]), EINVAL);
    assert_eq!(sys(202, server, ptr, 0), EFAULT);
    let accepted = fd(sys(202, server, ptr, len_ptr));
    assert_eq!(get_timeout(accepted), [0, 5_000]);
    assert_eq!(set_timeout(accepted, [0, 0]), 0);
    assert_eq!(len as usize, size);
    assert_eq!(&name[..size], &client_addr[..size]);
    assert_eq!(name[size], 0xa5);
    assert_eq!(sys(204, accepted, ptr, len_ptr), 0);
    assert_eq!(len as usize, size);
    assert_eq!(&name[..size], &server_addr[..size]);
    len = 3;
    name.fill(0xa5);
    assert_eq!(sys(205, client, ptr, len_ptr), 0);
    assert_eq!(len as usize, size);
    assert_eq!(&name[..3], &server_addr[..3]);
    assert_eq!(name[3], 0xa5);
    assert_eq!(call(207, [accepted, buf, 1, DONTWAIT, 0, 0]), EAGAIN);
    assert_eq!(sys(206, client, 0, 0), 0);
    assert_eq!(sys(210, client, 3, 0), EINVAL);
    if family == AF_INET {
        check_epoll(client, accepted);
    }
    assert_eq!(sys(210, client, 0, 0), 0);
    assert_eq!(sys(63, client, buf, 1), 0);
    assert_eq!(sys(206, client, b"k".as_ptr() as usize, 1), 1);
    assert_eq!(sys(207, accepted, usize::MAX, 1), EFAULT);
    len = 32;
    assert_eq!(call(207, [accepted, buf, 1, 0, ptr, 0]), EFAULT);
    assert_eq!(call(207, [accepted, buf, 1, 0, ptr, len_ptr]), 1);
    assert_eq!(byte, b'k');
    assert_eq!(len as usize, size);
    assert_eq!(&name[..size], &client_addr[..size]);
    assert_eq!(sys(210, client, 1, 0), 0);
    assert_eq!(sys(207, accepted, buf, 1), 0);
    assert_eq!(sys(210, accepted, 2, 0), 0);
    for sock in [client, accepted, server] {
        assert_eq!(sys(57, sock, 0, 0), 0);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn start() -> ! {
    check_recv_timeout();
    check_tcp(AF_INET, 5210);
    print("abi: IPv4 ok\n");
    check_tcp(AF_INET6, 5220);
    print("abi: IPv6 ok\n");
    print("abi: PASS\n");
    exit(0)
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    print("abi: FAIL line ");
    if let Some(loc) = info.location() {
        let mut buf = [0; 20];
        let digits = decimal(loc.line() as u64, &mut buf);
        sys(64, 1, digits.as_ptr() as usize, digits.len());
    }
    print("\n");
    exit(1)
}
