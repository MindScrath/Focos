#![no_std]
#![no_main]

//! 双进程 TCP 回环冒烟：子进程当服务端，父进程当客户端，走真实 socket 系统调用。
//!
//! 覆盖：建立连接、双向载荷、dup 后关掉原 fd 仍能读到数据、双方关闭后资源回收。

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

/// 打印 `前缀=值`，便于定位是哪一步返回了什么。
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

/// 拼一个 `sockaddr_in`：family 小端，端口和地址是网络字节序。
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

fn listen(fd: isize) -> isize {
    call(201, fd as usize, 1, 0)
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

fn dup(fd: isize) -> isize {
    call(23, fd as usize, 0, 0)
}

fn server() -> ! {
    let listener = socket();
    if listener < 0 {
        print("net: server socket failed\n");
        exit(1);
    }
    let addr = sockaddr();
    if bind(listener, &addr) != 0 {
        print("net: server bind failed\n");
        exit(1);
    }
    if listen(listener) != 0 {
        print("net: server listen failed\n");
        exit(1);
    }
    print("net: server listening\n");

    // 没有阻塞型 accept：轮询到连接建立为止。
    let mut connection = -1;
    for _ in 0..500 {
        let accepted = accept(listener);
        if accepted >= 0 {
            connection = accepted;
            break;
        }
        nanosleep(5);
    }
    if connection < 0 {
        print("net: server accept timeout\n");
        exit(1);
    }
    print("net: server accepted\n");

    let mut request = [0u8; 4];
    let mut got = 0;
    while got < request.len() {
        let n = recv(connection, &mut request[got..]);
        if n <= 0 {
            print("net: server recv failed\n");
            exit(1);
        }
        got += n as usize;
    }
    if &request != b"ping" {
        print("net: server payload mismatch\n");
        exit(1);
    }
    print("net: server got ping\n");
    let sent = send(connection, b"pong");
    if sent != 4 {
        print_code("net: server send failed rc=", sent);
        exit(1);
    }
    close(connection);
    close(listener);
    print("net: server done\n");
    exit(0);
}

fn client() -> ! {
    // 给服务端一点时间完成 bind/listen，随后每次重试用新 socket。
    nanosleep(50);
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
    if connection < 0 {
        print("net: client connect failed\n");
        exit(1);
    }
    print("net: client connected\n");

    let sent = send(connection, b"ping");
    if sent != 4 {
        print_code("net: client send failed rc=", sent);
        exit(1);
    }

    // dup 之后再关掉原 fd，剩下的引用必须仍然能读到回复。
    let duplicate = dup(connection);
    if duplicate < 0 {
        print("net: client dup failed\n");
        exit(1);
    }
    // 关掉原 fd 之后只剩 dup 出来的引用，读数据必须仍然可用。
    close(connection);
    print("net: client closed original fd\n");

    let mut reply = [0u8; 4];
    let mut got = 0;
    while got < reply.len() {
        let n = recv(duplicate, &mut reply[got..]);
        if n < 0 {
            print("net: client recv failed\n");
            exit(1);
        }
        if n == 0 {
            break;
        }
        got += n as usize;
    }
    if &reply != b"pong" {
        print("net: client payload mismatch\n");
        exit(1);
    }
    print("net: client got pong through dup\n");
    close(duplicate);

    let status = wait(-1);
    if status != 0 {
        print("net: server exited with error\n");
        exit(1);
    }
    print("net: PASS\n");
    exit(0);
}

#[unsafe(no_mangle)]
pub extern "C" fn start(_sp: usize) -> ! {
    let pid = fork();
    if pid == 0 {
        server();
    }
    if pid < 0 {
        print("net: fork failed\n");
        exit(1);
    }
    client();
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    print("net: panic\n");
    exit(1);
}
