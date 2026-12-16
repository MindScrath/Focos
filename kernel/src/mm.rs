//! FocOS 内存管理：内核堆、O(1) 物理页帧分配与简洁 Sv39 页表。

pub mod address;
pub mod frame;
pub mod heap;
pub mod page_table;

pub use address::{
    HUGE_PAGE_1G, HUGE_PAGE_2M, KERNEL_MMIO_OFFSET, PAGE_SIZE, PhysAddr, PhysPageNum, VirtAddr,
    VirtPageNum,
};
#[cfg(target_arch = "riscv64")]
pub use frame::PhysicalTmpPageStore;
pub use frame::{
    FrameTracker, alloc_frame, alloc_frames, available_frames, init_frame_allocator,
    tmpfs_allocated_frames, total_frames,
};
pub use heap::{available_heap_bytes, init_heap};
pub use page_table::{PTEFlags, PageTable, PageTableEntry, UserCopyError};

#[cfg(target_arch = "riscv64")]
use spin::Mutex;

#[cfg(target_arch = "riscv64")]
static KERNEL_PAGE_TABLE: Mutex<Option<PageTable>> = Mutex::new(None);

/// 构建并激活内核 Sv39 页表：
/// - 内核 `.text` / `.rodata` / `.data+.bss` 按 4 KiB 精细权限恒等映射；
/// - 剩余可用 RAM 使用 2 MiB 大页 + 边界 4 KiB 恒等映射（兼容 128 MiB / 1 GiB+）；
/// - 低 1 GiB MMIO 区间映射到 `KERNEL_MMIO_OFFSET`（不占用户态低地址槽位）。
///
/// # Safety
/// 仅在早期单核关中断阶段调用一次，且各段边界须与链接脚本和 DTB 物理 RAM 匹配。
#[cfg(target_arch = "riscv64")]
pub unsafe fn init_kernel_paging(
    code: core::ops::Range<usize>,
    rodata: core::ops::Range<usize>,
    writable: core::ops::Range<usize>,
    ram_end: usize,
) -> PhysPageNum {
    let mut pt = PageTable::new().expect("failed to allocate kernel root page table");

    map_identity_4k(&mut pt, code.start, code.end, PTEFlags::R | PTEFlags::X);
    map_identity_4k(&mut pt, rodata.start, rodata.end, PTEFlags::R);
    map_identity_4k(
        &mut pt,
        writable.start,
        writable.end,
        PTEFlags::R | PTEFlags::W,
    );
    map_identity_fast(&mut pt, writable.end, ram_end, PTEFlags::R | PTEFlags::W);

    // 映射低 1 GiB MMIO（UART / PLIC / CLINT / VirtIO）到高地址，保留用户低地址空间干净。
    assert!(pt.map_huge_1g(
        VirtAddr(KERNEL_MMIO_OFFSET).floor(),
        PhysAddr(0).floor(),
        PTEFlags::R | PTEFlags::W,
    ));

    let root_ppn = pt.root_ppn();
    // SAFETY: 当前代码、栈与数据段均已恒等映射。
    unsafe { pt.activate() };
    *KERNEL_PAGE_TABLE.lock() = Some(pt);
    root_ppn
}

/// 获取已激活内核页表的根页号（供创建用户页表共享内核槽位）。
#[cfg(target_arch = "riscv64")]
pub fn kernel_root_ppn() -> PhysPageNum {
    KERNEL_PAGE_TABLE
        .lock()
        .as_ref()
        .expect("kernel paging not initialized")
        .root_ppn()
}

/// 在内核页表中翻译虚拟地址（用于调试或冒烟检查）。
#[cfg(target_arch = "riscv64")]
pub fn translate_kernel_va(va: VirtAddr) -> Option<(PhysAddr, PTEFlags)> {
    KERNEL_PAGE_TABLE
        .lock()
        .as_ref()
        .and_then(|pt| pt.translate_va(va))
}

#[cfg(target_arch = "riscv64")]
fn map_identity_4k(pt: &mut PageTable, start: usize, end: usize, flags: PTEFlags) {
    let mut addr = start & !(PAGE_SIZE - 1);
    let end = end.div_ceil(PAGE_SIZE) * PAGE_SIZE;
    while addr < end {
        let vpn = VirtAddr(addr).floor();
        let ppn = PhysAddr(addr).floor();
        assert!(
            pt.map(vpn, ppn, flags),
            "map_identity_4k failed at {addr:#x}"
        );
        addr += PAGE_SIZE;
    }
}

#[cfg(target_arch = "riscv64")]
fn map_identity_fast(pt: &mut PageTable, start: usize, end: usize, flags: PTEFlags) {
    let mut addr = start & !(PAGE_SIZE - 1);
    let end = end.div_ceil(PAGE_SIZE) * PAGE_SIZE;
    while addr < end {
        if addr.is_multiple_of(HUGE_PAGE_2M) && addr + HUGE_PAGE_2M <= end {
            assert!(
                pt.map_huge_2m(VirtAddr(addr).floor(), PhysAddr(addr).floor(), flags),
                "map_huge_2m failed at {addr:#x}"
            );
            addr += HUGE_PAGE_2M;
        } else {
            assert!(
                pt.map(VirtAddr(addr).floor(), PhysAddr(addr).floor(), flags),
                "map_identity_fast 4k failed at {addr:#x}"
            );
            addr += PAGE_SIZE;
        }
    }
}
