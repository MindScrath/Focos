//! RISC-V 64 架构底座：启动入口、SBI 控制台/关机、本核中断开关与页表切换。

use core::arch::{asm, global_asm};

mod irq;
pub mod trap;

global_asm!(include_str!("entry.S"));

pub use irq::{local_irqs_enabled, with_local_irqs_disabled};

pub const ELF_MACHINE: u16 = elf::abi::EM_RISCV;
pub const MACHINE_NAME: &str = "riscv64";
/// Linux AT_HWCAP 的字母位，对应内核目标 rv64gc 支持的 I/M/A/F/D/C。
pub const USER_HWCAP: usize = (1 << 8) | (1 << 12) | 1 | (1 << 5) | (1 << 3) | (1 << 2);

/// 通过 OpenSBI 控制台输出一个字节。
pub fn console_putchar(byte: u8) {
    // SAFETY: 在 S 模式调用 OpenSBI legacy console putchar，无指针参数。
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") usize::from(byte) => _,
            lateout("a1") _,
            in("a7") 1usize,
            options(nostack),
        );
    }
}

/// 从 SBI 控制台非阻塞读取一个字节。
pub fn console_try_read() -> Option<u8> {
    let value: isize;
    // SBI legacy console_getchar 以 -1 表示当前无输入，没有指针参数。
    unsafe {
        asm!("ecall", lateout("a0") value, lateout("a1") _, in("a7") 2usize, options(nostack));
    }
    u8::try_from(value).ok()
}

/// 读取 RISC-V 硬件单调时钟计数器（`time` CSR），关中断时仍持续递增。
#[inline]
pub fn read_time() -> u64 {
    let ticks: u64;
    // SAFETY: 只读 `time` CSR，不访问内存也不改变 CPU 状态。
    unsafe {
        asm!("csrr {t}, time", t = out(reg) ticks, options(nomem, nostack));
    }
    ticks
}

/// 使本 hart 后续取指可见刚写入的代码。
#[inline]
pub fn sync_instruction_cache() {
    unsafe { asm!("fence.i", options(nostack)) };
}

/// 先前的设备输入须先于随后的设备输入，由 RISC-V I/O 域保证顺序。
#[inline]
pub fn device_read_barrier() {
    unsafe { asm!("fence i, i", options(nostack)) };
}

/// 切换 `satp` 页表根并刷新本核 TLB。
///
/// # Safety
/// 调用者须保证 `satp` 指向有效的 Sv39 根页表，且当前代码、栈与数据在新页表中有效。
#[inline]
pub unsafe fn activate_satp(satp: usize) {
    unsafe {
        asm!(
            "csrw satp, {satp}",
            "sfence.vma",
            satp = in(reg) satp,
            options(nostack),
        );
    }
}

/// 刷新当前 hart 的全部 TLB 条目。
#[inline]
pub fn flush_tlb() {
    // SAFETY: sfence.vma 仅同步地址翻译缓存。
    unsafe {
        asm!("sfence.vma", options(nostack));
    }
}

/// 刷新当前 hart 指定虚拟地址的 TLB 条目。
#[inline]
pub fn flush_tlb_addr(va: usize) {
    // SAFETY: sfence.vma 仅同步指定虚拟地址的翻译缓存。
    unsafe {
        asm!("sfence.vma {va}, zero", va = in(reg) va, options(nostack));
    }
}

/// 请求固件正常或失败关机；不支持关机时停机等待。
pub fn shutdown(failed: bool) -> ! {
    // SAFETY: SBI SRST 的类型 0 为关机，原因 0/1 分别为正常/失败。
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") 0usize => _,
            inlateout("a1") usize::from(failed) => _,
            in("a6") 0usize,
            in("a7") 0x5352_5354usize,
            options(nostack),
        );
    }
    loop {
        // SAFETY: 当前 hart 不再执行其他内核逻辑。
        unsafe { asm!("wfi", options(nomem, nostack)) }
    }
}
