//! QEMU virt 板级启动信息：通过 DTB 动态读取物理内存范围与时钟基频，兼容 128 MiB / 1 GiB+。

use alloc::vec::Vec;
use core::ops::Range;

use crate::mm::PAGE_SIZE;

/// 启动阶段从 DTB 与链接符号汇总的平台内存、时钟与设备信息。
#[derive(Debug, Clone)]
pub struct BootInfo {
    /// 固件 /chosen/bootargs 的副本，在分页开启后仍有效。
    pub bootargs: alloc::string::String,
    pub random_seed: Option<[u8; 32]>,
    pub realtime: Option<(u64, u64)>,
    /// 完整物理 RAM 区间 `[ram_start, ram_end)`。
    pub ram: Range<usize>,
    /// 内核末尾之后可用于页帧分配的物理区间 `[usable_start, usable_end)`。
    pub usable: Range<usize>,
    /// 内核代码、只读、可写段区间。
    pub code: Range<usize>,
    pub rodata: Range<usize>,
    pub writable: Range<usize>,
    /// CPU 时钟基频（Hz），来自 DTB `/cpus/timebase-frequency`。
    pub timebase_hz: u64,
    /// DTB 中发现的 `virtio,mmio` 设备物理基址列表。
    pub virtio_mmio: Vec<usize>,
}

/// 根据 RAM、内核末尾和 DTB 占用区间计算最大连续可用物理页区间。
pub fn compute_usable_range(
    ram_start: usize,
    ram_end: usize,
    kernel_end: usize,
    dtb_start: usize,
    dtb_size: usize,
) -> Option<Range<usize>> {
    if ram_start >= ram_end || kernel_end < ram_start || kernel_end >= ram_end {
        return None;
    }
    let start = kernel_end.div_ceil(PAGE_SIZE).checked_mul(PAGE_SIZE)?;
    let dtb_end = dtb_start.saturating_add(dtb_size);

    // 若 DTB 位于 kernel_end 之后的 RAM 中（如 QEMU 将 DTB 放在 RAM 末尾），
    // 选择避开 DTB 后的较大可用区间。
    let (cand1, cand2) = if dtb_start >= start && dtb_start < ram_end {
        let low_end = dtb_start & !(PAGE_SIZE - 1);
        let high_start = dtb_end.div_ceil(PAGE_SIZE).saturating_mul(PAGE_SIZE);
        let high_end = ram_end & !(PAGE_SIZE - 1);
        (
            if start < low_end {
                Some(start..low_end)
            } else {
                None
            },
            if high_start < high_end {
                Some(high_start..high_end)
            } else {
                None
            },
        )
    } else {
        let end = ram_end & !(PAGE_SIZE - 1);
        (if start < end { Some(start..end) } else { None }, None)
    };

    match (cand1, cand2) {
        (Some(a), Some(b)) => {
            if b.end - b.start > a.end - a.start {
                Some(b)
            } else {
                Some(a)
            }
        }
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

/// 解析 OpenSBI 传入的设备树指针，读取物理 RAM 与时钟基频并汇总内核段布局。
///
/// # Safety
/// 仅在启动阶段单核调用，`dtb_start` 须为固件传入的有效 FDT 物理地址。
#[cfg(focos_platform = "qemu_riscv64")]
pub unsafe fn probe_boot_info(dtb_start: usize) -> BootInfo {
    unsafe extern "C" {
        static __code_start: u8;
        static __code_end: u8;
        static __rodata_start: u8;
        static __rodata_end: u8;
        static __writable_start: u8;
        static __kernel_end: u8;
    }

    let code = (&raw const __code_start).addr()..(&raw const __code_end).addr();
    let rodata = (&raw const __rodata_start).addr()..(&raw const __rodata_end).addr();
    let writable = (&raw const __writable_start).addr()..(&raw const __kernel_end).addr();
    let kernel_end = writable.end;

    // SAFETY: 固件保证 dtb_start 指向合法只读设备树，当前恒等访问有效。
    let fdt = unsafe { fdt::Fdt::from_ptr(dtb_start as *const u8) }
        .expect("failed to parse device tree (DTB)");

    let mut ram_range: Option<Range<usize>> = None;
    for region in fdt.memory().regions() {
        let start = region.starting_address as usize;
        if let Some(size) = region.size {
            let end = start.saturating_add(size);
            if kernel_end >= start && kernel_end < end {
                ram_range = Some(start..end);
                break;
            }
        }
    }
    let ram = ram_range.expect("no RAM region containing kernel found in DTB");
    let dtb_size = fdt.total_size();
    let usable = compute_usable_range(ram.start, ram.end, kernel_end, dtb_start, dtb_size)
        .expect("no usable physical RAM after kernel");
    let timebase_hz = fdt
        .cpus()
        .next()
        .map(|cpu| cpu.timebase_frequency() as u64)
        .unwrap_or(10_000_000);

    let mut virtio_mmio = Vec::new();
    for node in fdt.all_nodes() {
        let is_virtio = node
            .compatible()
            .is_some_and(|c| c.all().any(|s| s == "virtio,mmio"));
        if is_virtio
            && let Some(mut regs) = node.reg()
            && let Some(region) = regs.next()
        {
            virtio_mmio.push(region.starting_address as usize);
        }
    }
    virtio_mmio.sort_unstable();
    virtio_mmio.dedup();

    let random_seed = fdt
        .find_node("/chosen")
        .and_then(|n| n.property("rng-seed"))
        .and_then(|p| p.value.get(..32))
        .and_then(|bytes| bytes.try_into().ok());
    let realtime = fdt
        .find_compatible(&["google,goldfish-rtc"])
        .and_then(|n| n.reg()?.next())
        .filter(|r| {
            r.size.is_some_and(|n| n >= 8) && (r.starting_address as usize).is_multiple_of(4)
        })
        .map(|r| {
            // SAFETY: QEMU 固件提供该控制器的 MMIO，分页尚未开启。
            (
                unsafe {
                    crate::drivers::goldfish_time_ns(
                        r.starting_address as usize,
                        crate::hal::device_read_barrier,
                    )
                },
                crate::hal::read_time(),
            )
        });
    BootInfo {
        random_seed,
        realtime,
        bootargs: fdt
            .find_node("/chosen")
            .and_then(|n| n.property("bootargs"))
            .and_then(|p| p.as_str())
            .unwrap_or_default()
            .into(),
        ram,
        usable,
        code,
        rodata,
        writable,
        timebase_hz,
        virtio_mmio,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usable_range_supports_128m_and_1g_qemu_layouts() {
        // QEMU -m 128M: RAM [0x8000_0000, 0x8800_0000), DTB at 0x87e0_0000
        let r128 = compute_usable_range(0x8000_0000, 0x8800_0000, 0x8120_1000, 0x87e0_0000, 0x2000)
            .unwrap();
        assert_eq!(r128, 0x8120_1000..0x87e0_0000);

        // QEMU -m 1G: RAM [0x8000_0000, 0xc000_0000), DTB at 0xbfe0_0000
        let r1g = compute_usable_range(0x8000_0000, 0xc000_0000, 0x8120_1000, 0xbfe0_0000, 0x2000)
            .unwrap();
        assert_eq!(r1g, 0x8120_1000..0xbfe0_0000);
    }

    #[test]
    fn usable_range_picks_larger_segment_if_dtb_near_start() {
        let r = compute_usable_range(0x8000_0000, 0xc000_0000, 0x8120_0000, 0x8130_0000, 0x4000)
            .unwrap();
        assert_eq!(r, 0x8130_4000..0xc000_0000);
    }
}
