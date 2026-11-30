//! 选择当前目标架构并导出统一接口。

#[cfg(target_arch = "riscv64")]
pub mod riscv64;

#[cfg(target_arch = "riscv64")]
pub use riscv64::{
    activate_satp, console_putchar, device_read_barrier, flush_tlb, flush_tlb_addr,
    local_irqs_enabled, read_time, shutdown, sync_instruction_cache, with_local_irqs_disabled,
};
