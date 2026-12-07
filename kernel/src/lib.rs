#![no_std]

//! FocOS 内核组件与平台接口。

extern crate alloc;

pub mod arch;
pub mod block;
pub mod drivers;
pub mod fs;
pub mod hal;
pub mod klog;
pub mod mm;
pub mod net;
pub mod platform;
#[cfg(target_arch = "riscv64")]
pub mod process;
pub mod sched;
