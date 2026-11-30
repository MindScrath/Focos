//! 硬件设备驱动层：控制器协议、收发与统一设备接口适配。

#[cfg(target_arch = "riscv64")]
pub mod virtio_blk;

/// Goldfish RTC 先读低字以锁存高字，返回 Unix 时间（纳秒）。
///
/// # Safety
/// base 必须是板级 DTB 验证过的 RTC 寄存器地址，起始 8 字节可读且对齐。
#[cfg(target_arch = "riscv64")]
pub unsafe fn goldfish_time_ns(base: usize) -> u64 {
    let reg = base as *const u32;
    unsafe {
        let low = reg.read_volatile();
        core::arch::asm!("fence i,i", options(nostack));
        (u64::from(reg.add(1).read_volatile()) << 32) | u64::from(low)
    }
}
