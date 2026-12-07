#![no_std]
#![no_main]

//! 监听边界用例。
//!
//! A. 客户端建连后立刻发数据并半关闭，服务端过一会儿才 accept：
//!    必须还能读到原数据，再读到 EOF。
//! B. backlog = 1：第一条占满队列后，第二条要有明确结果；第一条仍可接受，
//!    取走之后新连接又能进来。

use core::arch::{asm, global_asm};

global_asm!(
    ".section .text.entry",
    ".global _start",
    "_start:",
    "mv a0, sp",
    "tail start",
);

const AF_INET: usize = 2;
const SOCK_STREAM: usize = 1;
const LOCAL: [u8; 4] = [127, 0, 0, 1];
const PORT_HALFCLOSE: u16 = 5021;
const PORT_BACKLOG: u16 = 5022;
const SHUT_WR: usize = 1;
const O_NONBLOCK: usize = 0x800;
const F_GETFL: usize = 3;
const F_SETFL: usize = 4;
const POLLIN: i16 = 1;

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

fn print(text: &str) {
    call(64, 1, text.as_ptr() as usize, text.len());
}

fn print_code(prefix: &str, value: isize) {
    let mut buf = [0u8; 72];
    let mut len = 0;
    for byte in prefix.as_bytes() {
        buf[len] = *byte;
        len += 1;
    }
    let mut digits = [0u8; 20];
    let mut count = 0;
    let negative = value < 0;
    let mut rest = value.unsigned_abs();
    if rest == 0 {
        digits[0] = b'0';
        count = 1;
    }
    while rest > 0 {
        digits[count] = b'0' + (rest % 10) as u8;
        rest /= 10;
        count += 1;
    }
    if negative {
        buf[len] = b'-';
        len += 1;
    }
    while count > 0 {
        count -= 1;
        buf[len] = digits[count];
        len += 1;
    }
    buf[len] = b'\n';
    call(64, 1, buf.as_ptr() as usize, len + 1);
}

fn exit(code: usize) -> ! {
    call(93, code, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn fork() -> isize {
    call(220, 17, 0, 0)
}

fn wait(pid: isize) -> i32 {
    let mut status = -1i32;
    let _ = call(260, pid as usize, (&mut status as *mut i32) as usize, 0);
    status
}

fn nanosleep(millis: usize) {
    let request = (millis / 1000) as u64;
    let remainder = ((millis % 1000) * 1_000_000) as u64;
    let mut spec = [0u8; 16];
    spec[..8].copy_from_slice(&request.to_le_bytes());
    spec[8..].copy_from_slice(&remainder.to_le_bytes());
    call(101, spec.as_ptr() as usize, 0, 0);
}

fn sockaddr(port: u16) -> [u8; 16] {
    let mut addr = [0u8; 16];
    addr[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    addr[2..4].copy_from_slice(&port.to_be_bytes());
    addr[4..8].copy_from_slice(&LOCAL);
    addr
}

fn socket() -> isize {
    call(198, AF_INET, SOCK_STREAM, 0)
}

fn send(fd: isize, data: &[u8]) -> isize {
    syscall(206, [fd as usize, data.as_ptr() as usize, data.len(), 0, 0, 0])
}

fn recv(fd: isize, data: &mut [u8]) -> isize {
    syscall(207, [fd as usize, data.as_ptr() as usize, data.len(), 0, 0, 0])
}

fn bind(fd: isize, addr: &[u8; 16]) -> isize {
    call(200, fd as usize, addr.as_ptr() as usize, addr.len())
}

fn listen(fd: isize, backlog: usize) -> isize {
    call(201, fd as usize, backlog, 0)
}

fn connect(fd: isize, addr: &[u8; 16]) -> isize {
    call(203, fd as usize, addr.as_ptr() as usize, addr.len())
}

fn accept(fd: isize) -> isize {
    call(202, fd as usize, 0, 0)
}

fn poll_in(fd: isize, timeout: i32) -> i16 {
    let mut entry = [0u8; 8];
    entry[..4].copy_from_slice(&(fd as i32).to_le_bytes());
    entry[4..6].copy_from_slice(&POLLIN.to_le_bytes());
    let mut spec = [0u8; 16];
    spec[..8].copy_from_slice(&(timeout as i64).to_le_bytes());
    let n = syscall(73, [entry.as_ptr() as usize, 1, spec.as_ptr() as usize, 0, 0, 0]);
    if n <= 0 {
        return 0;
    }
    i16::from_le_bytes([entry[6], entry[7]])
}

fn set_nonblocking(fd: isize, on: bool) {
    let flags = call(25, fd as usize, F_GETFL, 0) as usize;
    let flags = if on {
        flags | O_NONBLOCK
    } else {
        flags & !O_NONBLOCK
    };
    let _ = call(25, fd as usize, F_SETFL, flags);
}

fn connect_to(port: u16) -> isize {
    let addr = sockaddr(port);
    let fd = socket();
    if fd < 0 {
        return fd;
    }
    if connect(fd, &addr) != 0 {
        return -1;
    }
    fd
}

/// A. 半关闭的连接要能等到 accept 并读到 EOF。
fn server_halfclose() -> ! {
    let listener = socket();
    let addr = sockaddr(PORT_HALFCLOSE);
    if bind(listener, &addr) != 0 || listen(listener, 4) != 0 {
        print("edge: halfclose listen failed\n");
        exit(1);
    }
    print("edge: halfclose listening\n");

    // 故意晚一点才 accept，让客户端的 FIN 先到。
    nanosleep(300);
    // 连接已经收到 FIN，监听 FD 仍然必须报可读，否则阻塞的 accept 醒不过来。
    if poll_in(listener, 0) & POLLIN == 0 {
        print("edge: halfclose listener not readable after FIN\n");
        exit(1);
    }
    print("edge: halfclose listener readable\n");
    let mut connection = -1;
    for _ in 0..200 {
        let fd = accept(listener);
        if fd >= 0 {
            connection = fd;
            break;
        }
        nanosleep(5);
    }
    if connection < 0 {
        print_code("edge: halfclose accept failed ", connection);
        exit(1);
    }
    print("edge: halfclose accepted\n");

    let mut buffer = [0u8; 8];
    let mut got = 0;
    while got < 5 {
        let n = recv(connection, &mut buffer[got..]);
        if n <= 0 {
            print_code("edge: halfclose payload read ", n);
            exit(1);
        }
        got += n as usize;
    }
    if &buffer[..5] != b"hello" {
        print("edge: halfclose payload mismatch\n");
        exit(1);
    }
    print("edge: halfclose payload ok\n");
    let n = recv(connection, &mut buffer);
    if n != 0 {
        print_code("edge: halfclose expected EOF, got ", n);
        exit(1);
    }
    print("edge: halfclose EOF ok\n");
    exit(0);
}

/// B. backlog=1：占满后第二条要有明确结果，取走第一条后新连接能进来。
///
/// 每条连接都带一个标记字节，服务端读到什么就说明接受的是谁。
fn server_backlog() -> ! {
    let listener = socket();
    let addr = sockaddr(PORT_BACKLOG);
    if bind(listener, &addr) != 0 || listen(listener, 1) != 0 {
        print("edge: backlog listen failed\n");
        exit(1);
    }
    print("edge: backlog listening\n");

    // 第一条在队列里等着，第二条此时到达、应当被明确拒绝。
    nanosleep(250);
    let first = accept_when_ready(listener);
    if first < 0 {
        print_code("edge: backlog first accept failed ", first);
        exit(1);
    }
    let mut byte = [0u8; 1];
    if read_one(first, &mut byte) != 1 || byte[0] != b'A' {
        print("edge: backlog first identity wrong\n");
        exit(1);
    }
    if send(first, b"a") != 1 {
        print("edge: backlog first echo failed\n");
        exit(1);
    }
    print("edge: backlog first identified A\n");

    // 第一条取走后槽位已释放，晚到的第三条必须能建连并被接受。
    nanosleep(400);
    let third = accept_when_ready(listener);
    if third < 0 {
        print_code("edge: backlog later accept failed ", third);
        exit(1);
    }
    if read_one(third, &mut byte) != 1 || byte[0] != b'C' {
        print("edge: backlog later identity wrong\n");
        exit(1);
    }
    if send(third, b"c") != 1 {
        print("edge: backlog later echo failed\n");
        exit(1);
    }
    print("edge: backlog later identified C\n");
    exit(0);
}

fn accept_when_ready(listener: isize) -> isize {
    for _ in 0..400 {
        let fd = accept(listener);
        if fd >= 0 {
            return fd;
        }
        nanosleep(5);
    }
    -1
}

fn read_one(fd: isize, byte: &mut [u8; 1]) -> isize {
    let mut got = 0;
    while got == 0 {
        let n = recv(fd, byte);
        if n <= 0 {
            return n;
        }
        got = n;
    }
    got
}

fn client_halfclose() -> ! {
    nanosleep(60);
    let fd = connect_to(PORT_HALFCLOSE);
    if fd < 0 {
        print_code("edge: halfclose connect failed ", fd);
        exit(1);
    }
    if send(fd, b"hello") != 5 {
        print("edge: halfclose send failed\n");
        exit(1);
    }
    // 发完就半关闭，FIN 会先于服务端 accept 到达。
    if call(210, fd as usize, SHUT_WR, 0) != 0 {
        print("edge: halfclose shutdown failed\n");
        exit(1);
    }
    print("edge: halfclose client done\n");
    nanosleep(400);
    exit(0);
}

fn client_backlog(tag: u8) -> ! {
    let (delay, blocking) = match tag {
        1 => (60, true),
        2 => (110, true),
        4 => (140, false),
        _ => (700, false),
    };
    nanosleep(delay);
    let addr = sockaddr(PORT_BACKLOG);
    let fd = socket();
    if !blocking {
        set_nonblocking(fd, true);
    }
    let mut rc = connect(fd, &addr);
    let mark = match tag {
        1 => b'A',
        2 => b'B',
        _ => b'C',
    };
    if !blocking {
        // 非阻塞：先拿 EINPROGRESS，再重试到最终成功或失败。
        let mut attempts = 0;
        while rc == -115 && attempts < 400 {
            nanosleep(5);
            rc = connect(fd, &addr);
            attempts += 1;
        }
        if rc == 0 {
            print_code("edge: nonblocking connected #", tag as isize);
        } else {
            print_code("edge: nonblocking final errno #", rc);
        }
    }
    if rc != 0 {
        match (tag, rc) {
            // 阻塞的溢出连接必须拿到明确拒绝，不能是 EINPROGRESS 或别的模糊值。
            (2, -111) => {
                print("edge: blocking overflow refused\n");
                exit(0);
            }
            // 非阻塞的溢出连接跟到终态后失败，也必须是一个确定错误。
            (4, -111) | (4, -104) => {
                print("edge: nonblocking overflow failed\n");
                exit(0);
            }
            _ => {
                print_code("edge: unexpected connect rc #", tag as isize);
                print_code("edge: unexpected errno ", rc);
                exit(1);
            }
        }
    }
    if send(fd, &[mark]) != 1 {
        print_code("edge: backlog client send rejected #", tag as isize);
        exit(1);
    }
    let mut reply = [0u8; 1];
    // 非阻塞客户端先等 poll 报可读，再去读，跟真实程序的做法一致。
    if !blocking {
        let mut waited = 0;
        while poll_in(fd, 20) & POLLIN == 0 && waited < 200 {
            nanosleep(5);
            waited += 1;
        }
    }
    let n = read_one(fd, &mut reply);
    if n != 1 || reply[0] != mark + 32 {
        print_code("edge: backlog client echo rc #", tag as isize);
        print_code("edge: backlog client echo bytes ", n);
        print_code("edge: backlog client echo value ", reply[0] as isize);
        exit(1);
    }
    print_code("edge: backlog client ok #", tag as isize);
    exit(0);
}

#[unsafe(no_mangle)]
pub extern "C" fn start(_sp: usize) -> ! {
    let half_server = fork();
    if half_server == 0 {
        server_halfclose();
    }
    let backlog_server = fork();
    if backlog_server == 0 {
        server_backlog();
    }
    let half_client = fork();
    if half_client == 0 {
        client_halfclose();
    }
    let mut client_pids = [0isize; 4];
    for (index, tag) in [1u8, 2, 4, 3].into_iter().enumerate() {
        let pid = fork();
        if pid == 0 {
            client_backlog(tag);
        }
        client_pids[index] = pid;
    }

    let mut failed = 0;
    for pid in [half_server, backlog_server, half_client]
        .into_iter()
        .chain(client_pids)
    {
        if wait(pid) != 0 {
            failed += 1;
        }
    }
    print_code("edge: failed children ", failed);
    if failed == 0 {
        print("edge: PASS\n");
        exit(0);
    }
    exit(1);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    print("edge: panic\n");
    exit(1);
}
