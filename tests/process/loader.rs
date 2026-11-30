//! 测试用 ELF 解释器。执行一次跨段共享页的重定位，再跳到主程序的原始入口。
#![no_std]
#![no_main]
use core::arch::{asm, global_asm};

global_asm!(
    ".globl _start",
    ".hidden relocate",
    "_start:",
    "mv a0, sp",
    "call relocate",
    "jr a0"
);

#[repr(C)]
struct ProgramHeader {
    kind: u32,
    flags: u32,
    file_offset: u64,
    address: usize,
    physical: usize,
    file_size: u64,
    memory_size: usize,
    alignment: usize,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn relocate(stack: *const usize) -> usize {
    // 跳过 argc、argv 和 envp，从初始栈读取内核提供的辅助向量。
    unsafe {
        let mut p = stack.add(*stack + 2);
        while *p != 0 {
            p = p.add(1);
        }
        p = p.add(1);
        let (mut headers, mut count, mut entry) = (core::ptr::null::<ProgramHeader>(), 0, 0);
        while *p != 0 {
            match *p {
                3 => headers = *p.add(1) as *const ProgramHeader, // AT_PHDR
                5 => count = *p.add(1),                           // AT_PHNUM
                9 => entry = *p.add(1),                           // AT_ENTRY
                _ => {}
            }
            p = p.add(2);
        }
        assert!(!headers.is_null() && entry != 0);
        for ph in core::slice::from_raw_parts(headers, count) {
            if ph.kind == 1 && ph.flags == 6 && ph.memory_size == 1 {
                let byte = ph.address as *mut u8;
                byte.write_volatile(byte.read_volatile());
                return entry;
            }
        }
    }
    fail()
}

fn fail() -> ! {
    unsafe { asm!("ecall", in("a7") 93, in("a0") 117, options(noreturn)) }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    fail()
}
