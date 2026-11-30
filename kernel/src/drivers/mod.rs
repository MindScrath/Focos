//! 硬件设备驱动层：控制器协议、收发与统一设备接口适配。

#[cfg(target_arch = "riscv64")]
pub mod virtio_blk;

/// Goldfish RTC 先读低字以锁存高字，返回 Unix 时间（纳秒）。
///
/// # Safety
/// base 的起始 8 字节须为对齐的 RTC 寄存器，read_barrier 须按当前平台的 MMIO 语义排序两次读。
pub unsafe fn goldfish_time_ns(base: usize, read_barrier: impl FnOnce()) -> u64 {
    let reg = base as *const u32;
    unsafe {
        let low = reg.read_volatile();
        read_barrier();
        (u64::from(reg.add(1).read_volatile()) << 32) | u64::from(low)
    }
}
