#![no_std]
#![no_main]

//! 并行连接验收：三个客户端同一时刻连同一个监听 FD，每条只调用一次 `connect`。
//!
//! 这是无重试用例：只要有一条被拒绝就算失败。握手成功之后还要三条连接各自
//! 独立收发一次，确认数据通路按连接区分。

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
const PORT: u16 = 5011;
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

fn print(text: &str) {
    call(64, 1, text.as_ptr() as usize, text.len());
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
    call(64, 1, buf.as_ptr() as usize, len + 1 - 1);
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

fn send(fd: isize, data: &[u8]) -> isize {
    syscall(206, [fd as usize, data.as_ptr() as usize, data.len(), 0, 0, 0])
}

fn recv(fd: isize, data: &mut [u8]) -> isize {
    syscall(207, [fd as usize, data.as_ptr() as usize, data.len(), 0, 0, 0])
}

fn server() -> ! {
    let listener = socket();
    let addr = sockaddr();
    if call(200, listener as usize, addr.as_ptr() as usize, addr.len()) != 0 {
        print("par: bind failed\n");
        exit(1);
    }
    if call(201, listener as usize, 4, 0) != 0 {
        print("par: listen failed\n");
        exit(1);
    }
    print("par: listening\n");

    let mut accepted = [0isize; 3];
    for (index, slot) in accepted.iter_mut().enumerate() {
        let mut attempts = 0;
        loop {
            let fd = call(202, listener as usize, 0, 0);
            if fd >= 0 {
                *slot = fd;
                print_code("par: accept ok #", index as isize);
                break;
            }
            attempts += 1;
            if attempts > 1000 {
                print_code("par: accept timeout #", index as isize);
                print_code("par: last errno ", fd);
                exit(1);
            }
            nanosleep(2);
        }
    }

    // 三条连接逐个收发，确认握手成功之后的数据通路。
    for (index, fd) in accepted.iter().enumerate() {
        let mut byte = [0u8; 1];
        let mut got = 0;
        while got == 0 {
            let n = recv(*fd, &mut byte);
            if n < 0 {
                print_code("par: recv failed #", index as isize);
                print_code("par: errno ", n);
                exit(1);
            }
            if n == 0 {
                print_code("par: peer closed #", index as isize);
                exit(1);
            }
            got = n as usize;
        }
        print_code("par: got byte from #", (byte[0] - b'A') as isize);
        if send(*fd, &[byte[0] + 32]) != 1 {
            print_code("par: reply failed #", index as isize);
            exit(1);
        }
    }
    print("par: server done\n");
    exit(0);
}

fn client(tag: u8) -> ! {
    // 三个客户端同一时刻出发，让 SYN 落在同一批入包里。
    nanosleep(60);
    let addr = sockaddr();
    let fd = socket();
    // 只有一次 connect，不允许重试。
    let rc = call(203, fd as usize, addr.as_ptr() as usize, addr.len());
    print_code("par: connect rc=", rc);
    if rc != 0 {
        print_code("par: client failed #", tag as isize);
        exit(1);
    }
    let byte = [b'A' + tag];
    if send(fd, &byte) != 1 {
        print("par: client send failed\n");
        exit(1);
    }
    let mut reply = [0u8; 1];
    let mut got = 0;
    while got == 0 {
        let n = recv(fd, &mut reply);
        if n < 0 {
            print_code("par: client recv errno #", n);
            exit(1);
        }
        if n == 0 {
            print_code("par: client got eof #", tag as isize);
            exit(1);
        }
        got = n as usize;
    }
    if reply[0] != byte[0] + 32 {
        print_code("par: client wrong echo #", tag as isize);
        exit(1);
    }
    print_code("par: client echoed #", tag as isize);
    exit(0);
}

#[unsafe(no_mangle)]
pub extern "C" fn start(_sp: usize) -> ! {
    let server_pid = fork();
    if server_pid == 0 {
        server();
    }
    let mut clients = [0isize; 3];
    for (index, slot) in clients.iter_mut().enumerate() {
        let pid = fork();
        if pid == 0 {
            client(index as u8);
        }
        *slot = pid;
    }
    let mut failed = 0;
    for pid in clients {
        if wait(pid) != 0 {
            failed += 1;
        }
    }
    if wait(server_pid) != 0 {
        failed += 1;
    }
    print_code("par: failed children ", failed);
    if failed == 0 {
        print("par: PASS\n");
        exit(0);
    }
    exit(1);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    print("par: panic\n");
    exit(1);
}
