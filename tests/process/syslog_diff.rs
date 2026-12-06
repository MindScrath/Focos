#![no_std]
#![no_main]

use core::arch::asm;
use core::fmt::{self, Write};

fn syscall(number: usize, args: [usize; 5]) -> isize {
    let result: isize;
    unsafe {
        asm!("ecall", inlateout("a0") args[0] => result, in("a1") args[1], in("a2") args[2],
             in("a3") args[3], in("a4") args[4], in("a7") number);
    }
    result
}

fn call(number: usize, a: usize, b: usize, c: usize) -> isize {
    syscall(number, [a, b, c, 0, 0])
}

fn syslog(action: i32, buf: usize, len: i32) -> isize {
    call(116, action as usize, buf, len as usize)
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
    let _ = serial(b"SYSLOG_DIFF_FAILED\n");
    exit(111);
}

fn root_cases(log: &mut [u8; 4096]) {
    let ptr = log.as_mut_ptr() as usize;
    case("root_invalid_neg", syslog(-1, 0, 0));
    case("root_invalid_11", syslog(11, 0, 0));
    case("root_close_0", syslog(0, 0, 0));
    case("root_open_1", syslog(1, 0, 0));
    let size = syslog(10, 0, 0);
    case(
        "root_size_buf_pow2",
        (size > 0 && (size & (size - 1)) == 0) as isize,
    );
    case("root_unread_initial_gt0", (syslog(9, 0, 0) > 0) as isize);
    case("root_read_all_null_zero", syslog(3, 0, 0));
    case("root_read_all_null_16", syslog(3, 0, 16));
    case("root_read_all_neg_len", syslog(3, ptr, -1));
    case("root_read_all_valid_zero", syslog(3, ptr, 0));
    case("root_read_all_bad_ptr", syslog(3, usize::MAX - 7, 16));
    let all0 = syslog(3, ptr, 4096);
    case(
        "root_read_all_initial_gt0",
        (all0 > 0 && log[..all0 as usize].contains(&b'\n')) as isize,
    );

    let u0 = syslog(9, 0, 0);
    case("root_read_16", syslog(2, ptr, 16));
    let u1 = syslog(9, 0, 0);
    case("root_unread_delta_16", u0 - u1);
    let all1 = syslog(3, ptr, 4096);
    case("root_read_all_unchanged_by_read", (all1 == all0) as isize);
    case("root_clear_5", syslog(5, 0, 0));
    case("root_read_all_after_clear", syslog(3, ptr, 4096));
    let u2 = syslog(9, 0, 0);
    case("root_unread_preserved_by_clear", (u2 == u1) as isize);

    case("root_lvl_0", syslog(8, 0, 0));
    case("root_lvl_9", syslog(8, 0, 9));
    case("root_lvl_1", syslog(8, 0, 1));
    case("root_lvl_7", syslog(8, 0, 7));
    case("root_off_6", syslog(6, 0, 0));
    case("root_on_7", syslog(7, 0, 0));
}

fn unpriv_cases(ptr: usize) {
    assert_eq!(call(149, 65534, 65534, 65534), 0); // setresgid
    assert_eq!(call(147, 65534, 65534, 65534), 0); // setresuid
    case("unpriv_invalid_11", syslog(11, 0, 0));
    case("unpriv_close_0", syslog(0, 0, 0));
    case("unpriv_open_1", syslog(1, 0, 0));
    case("unpriv_read_2", syslog(2, ptr, 16));
    case("unpriv_read_all_3_ok", (syslog(3, ptr, 64) >= 0) as isize);
    case("unpriv_read_clear_4", syslog(4, ptr, 16));
    case("unpriv_clear_5", syslog(5, 0, 0));
    case("unpriv_off_6", syslog(6, 0, 0));
    case("unpriv_on_7", syslog(7, 0, 0));
    case("unpriv_lvl_8_ok", syslog(8, 0, 7));
    case("unpriv_lvl_8_bad", syslog(8, 0, 9));
    case("unpriv_size_unread_9", syslog(9, 0, 0));
    case("unpriv_size_buf_10_ok", (syslog(10, 0, 0) > 0) as isize);
}

#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    let mut log = [0u8; 4096];
    root_cases(&mut log);
    let pid = syscall(220, [17, 0, 0, 0, 0]);
    assert!(pid >= 0);
    if pid == 0 {
        unpriv_cases(log.as_mut_ptr() as usize);
        exit(0);
    }
    let mut status = -1i32;
    assert_eq!(call(260, pid as usize, &raw mut status as usize, 0), pid);
    assert_eq!(status, 0);
    serial(b"SYSLOG_DIFF_DONE\n").unwrap();
    exit(0);
}
