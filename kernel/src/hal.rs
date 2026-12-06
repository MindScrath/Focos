//! 公共内核使用的硬件抽象入口：控制台、关机、本核中断开关与 TLB/页表切换。

#[cfg(target_arch = "riscv64")]
pub use crate::arch::{
    activate_satp, device_read_barrier, flush_tlb, flush_tlb_addr, local_irqs_enabled, read_time,
    sync_instruction_cache, with_local_irqs_disabled,
};

#[cfg(not(target_arch = "riscv64"))]
pub(crate) fn with_local_irqs_disabled<R>(f: impl FnOnce() -> R) -> R {
    // 宿主构建没有内核中断上下文。
    f()
}

#[cfg(target_arch = "riscv64")]
pub use crate::arch::riscv64::{ELF_MACHINE, MACHINE_NAME, USER_HWCAP, console_try_read};

#[cfg(target_arch = "riscv64")]
pub use crate::arch::riscv64::trap::{
    SIGNAL_FRAME_BYTES, SIGNAL_RETURN_CODE, Timer, UserContext, UserEvent, UserSignalAction,
    check_irq_delivery, enter_user, install_traps,
};

#[cfg(target_arch = "riscv64")]
pub fn console_write_bytes(bytes: &[u8]) {
    for &byte in bytes {
        crate::arch::console_putchar(byte);
    }
}

/// 按字节输出字符串，不申请堆内存。
#[cfg(target_arch = "riscv64")]
pub fn console_write(message: &str) {
    crate::klog::append(message.as_bytes());
    console_write_bytes(message.as_bytes());
}

/// 将格式化文本写到控制台。
#[cfg(target_arch = "riscv64")]
pub fn console_write_fmt(arguments: core::fmt::Arguments<'_>) {
    let _ = core::fmt::Write::write_fmt(&mut Console, arguments);
}

#[cfg(target_arch = "riscv64")]
struct Console;

#[cfg(target_arch = "riscv64")]
impl core::fmt::Write for Console {
    fn write_str(&mut self, message: &str) -> core::fmt::Result {
        console_write(message);
        Ok(())
    }
}

/// 请求正常或失败关机，不再返回内核调用点。
#[cfg(target_arch = "riscv64")]
pub fn shutdown(failed: bool) -> ! {
    crate::arch::shutdown(failed)
}
