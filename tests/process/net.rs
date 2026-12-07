#![no_std]
#![no_main]

//! 双进程 TCP 回环冒烟：子进程当服务端，父进程当客户端，走真实 socket 系统调用。
//!
//! 覆盖：空队列非阻塞 accept、阻塞 accept 被唤醒、监听可读随队列变化、
//! 同一监听 FD 连续接受两条连接并核对身份、关闭监听后已接受连接仍能收发、
//! 关监听时把没人取走的连接回收。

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
const PORT: u16 = 5007;
const LOCAL: [u8; 4] = [127, 0, 0, 1];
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

fn write(fd: usize, data: &[u8]) -> isize {
    call(64, fd, data.as_ptr() as usize, data.len())
}

fn print(text: &str) {
    write(1, text.as_bytes());
}

fn print_code(prefix: &str, value: isize) {
    let mut buf = [0u8; 64];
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
    len += 1;
    write(1, &buf[..len]);
}

fn exit(code: usize) -> ! {
    call(93, code, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn fail(message: &str) -> ! {
    print(message);
    exit(1);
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

fn sockaddr() -> [u8; 16] {
    let mut addr = [0u8; 16];
    addr[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    addr[2..4].copy_from_slice(&PORT.to_be_bytes());
    addr[4..8].copy_from_slice(&LOCAL);
    addr
}

fn socket() -> isize {
    call(198, AF_INET, SOCK_STREAM, 0)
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

fn send(fd: isize, data: &[u8]) -> isize {
    syscall(206, [fd as usize, data.as_ptr() as usize, data.len(), 0, 0, 0])
}

fn recv(fd: isize, data: &mut [u8]) -> isize {
    syscall(207, [fd as usize, data.as_ptr() as usize, data.len(), 0, 0, 0])
}

fn close(fd: isize) -> isize {
    call(57, fd as usize, 0, 0)
}

fn fcntl(fd: isize, cmd: usize, arg: usize) -> isize {
    call(25, fd as usize, cmd, arg)
}

fn set_nonblocking(fd: isize, on: bool) {
    let flags = fcntl(fd, F_GETFL, 0) as usize;
    let flags = if on {
        flags | O_NONBLOCK
    } else {
        flags & !O_NONBLOCK
    };
    assert!(fcntl(fd, F_SETFL, flags) == 0);
}

/// 返回 poll 的事件位；`timeout` 为 0 表示只查一次。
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

fn connect_client() -> isize {
    let addr = sockaddr();
    let mut connection = -1;
    for _ in 0..200 {
        let fd = socket();
        if fd < 0 {
            break;
        }
        if connect(fd, &addr) == 0 {
            connection = fd;
            break;
        }
        close(fd);
        nanosleep(5);
    }
    connection
}

/// 读满 `expected.len()` 字节并比对。
fn expect_payload(fd: isize, expected: &[u8], who: &str) -> bool {
    let mut buffer = [0u8; 8];
    let mut got = 0;
    while got < expected.len() {
        let n = recv(fd, &mut buffer[got..expected.len()]);
        if n <= 0 {
            print_code(who, n);
            return false;
        }
        got += n as usize;
    }
    &buffer[..expected.len()] == expected
}

fn server() -> ! {
    let listener = socket();
    if listener < 0 {
        fail("net: server socket failed\n");
    }
    let addr = sockaddr();
    if bind(listener, &addr) != 0 {
        fail("net: server bind failed\n");
    }
    if listen(listener, 4) != 0 {
        fail("net: server listen failed\n");
    }
    print("net: server listening\n");

    // 1. 空队列：非阻塞 accept 必须返回 EAGAIN，poll 不应报可读。
    set_nonblocking(listener, true);
    let empty = accept(listener);
    if empty != -11 {
        print_code("net: empty accept should be EAGAIN, got ", empty);
        exit(1);
    }
    if poll_in(listener, 0) != 0 {
        fail("net: listener reported readable with empty queue\n");
    }
    print("net: empty accept EAGAIN ok\n");

    // 2. 阻塞 accept 等第一个客户端，靠 socket 唤醒源醒来。
    set_nonblocking(listener, false);
    let first = accept(listener);
    if first < 0 {
        print_code("net: blocking accept failed ", first);
        exit(1);
    }
    print("net: accepted first connection\n");

    // 3. 第二个客户端连上后，监听 fd 的 poll 应该报可读。
    let mut second = -1;
    for _ in 0..400 {
        if poll_in(listener, 0) & POLLIN != 0 {
            second = accept(listener);
            if second >= 0 {
                break;
            }
        }
        nanosleep(5);
    }
    if second < 0 {
        fail("net: listener never became readable for second client\n");
    }
    print("net: accepted second connection\n");

    // 4. 留出时间让第三个客户端连上但不 accept，再关监听把它回收。
    nanosleep(200);
    close(listener);
    print("net: listener closed\n");

    if !expect_payload(first, b"ping-one", "net: first recv failed ") {
        fail("net: first payload mismatch\n");
    }
    if send(first, b"pong-one") != 8 {
        fail("net: first reply failed\n");
    }
    if !expect_payload(second, b"ping-two", "net: second recv failed ") {
        fail("net: second payload mismatch\n");
    }
    if send(second, b"pong-two") != 8 {
        fail("net: second reply failed\n");
    }
    close(first);
    close(second);
    print("net: server done\n");
    exit(0);
}

fn client(tag: u8, payload: &[u8], reply: &[u8]) -> i32 {
    // 让服务端先把监听和空队列检查做完，两个客户端按 60/140ms 依次到达。
    nanosleep(if tag == 1 { 60 } else { 140 });
    let connection = connect_client();
    if connection < 0 {
        print_code("net: client connect failed ", connection);
        return 1;
    }
    if tag == 1 {
        print("net: client one connected\n");
    } else {
        print("net: client two connected\n");
    }
    if send(connection, payload) != payload.len() as isize {
        print("net: client send failed\n");
        return 1;
    }
    // 关监听之后连接仍然要能用，所以这里等回复。
    if !expect_payload(connection, reply, "net: client recv failed ") {
        print("net: client payload mismatch\n");
        return 1;
    }
    close(connection);
    if tag == 1 {
        print("net: client one got pong after listener closed\n");
    } else {
        print("net: client two got pong after listener closed\n");
    }
    0
}

/// 连接上但从不发送，服务端也不会 accept 它；监听关闭后应被回收。
fn pending_client() -> ! {
    // 排在两个正式客户端之后，服务端关监听时它还没被 accept。
    nanosleep(260);
    let connection = connect_client();
    if connection < 0 {
        print_code("net: pending connect failed ", connection);
        exit(1);
    }
    // 对端关闭后读应该拿到 0（EOF），不能一直挂着。
    let mut byte = [0u8; 1];
    let n = recv(connection, &mut byte);
    if n != 0 {
        print_code("net: pending connection not reclaimed, recv=", n);
        exit(1);
    }
    print("net: pending connection reclaimed\n");
    close(connection);
    exit(0);
}

#[unsafe(no_mangle)]
pub extern "C" fn start(_sp: usize) -> ! {
    let server_pid = fork();
    if server_pid == 0 {
        server();
    }
    if server_pid < 0 {
        fail("net: fork server failed\n");
    }
    let pending_pid = fork();
    if pending_pid == 0 {
        pending_client();
    }
    let second_pid = fork();
    if second_pid == 0 {
        exit(client(2, b"ping-two", b"pong-two") as usize);
    }

    if client(1, b"ping-one", b"pong-one") != 0 {
        exit(1);
    }

    let mut status = wait(server_pid);
    if status != 0 {
        print_code("net: server exited with ", status as isize);
        exit(1);
    }
    status = wait(second_pid);
    if status != 0 {
        print_code("net: second client exited with ", status as isize);
        exit(1);
    }
    status = wait(pending_pid);
    if status != 0 {
        print_code("net: pending client exited with ", status as isize);
        exit(1);
    }
    print("net: PASS\n");
    exit(0);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    print("net: panic\n");
    exit(1);
}
