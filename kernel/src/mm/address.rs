//! 物理/虚拟地址与 Sv39 页号基础类型。

pub const PAGE_SIZE: usize = 4096;
pub const PAGE_SIZE_BITS: usize = 12;
/// 用户根页表私有的两个低地址槽位。2 GiB 及以上与内核共享。
pub const USER_END: usize = 2 * HUGE_PAGE_1G;

/// 2 MiB 大页大小（Sv39 Level 1）。
pub const HUGE_PAGE_2M: usize = 1 << 21;
/// 1 GiB 大页大小（Sv39 Level 2）。
pub const HUGE_PAGE_1G: usize = 1 << 30;

/// 内核高地址 MMIO 线性映射基址（Sv39 槽位 256，不与用户低地址空间冲突）。
pub const KERNEL_MMIO_OFFSET: usize = 0xffff_ffc0_0000_0000;

#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Debug)]
pub struct PhysAddr(pub usize);

#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Debug)]
pub struct VirtAddr(pub usize);

#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Debug)]
pub struct PhysPageNum(pub usize);

#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Debug)]
pub struct VirtPageNum(pub usize);

impl PhysAddr {
    #[inline]
    pub const fn floor(self) -> PhysPageNum {
        PhysPageNum(self.0 >> PAGE_SIZE_BITS)
    }

    #[inline]
    pub const fn ceil(self) -> PhysPageNum {
        PhysPageNum(self.0.div_ceil(PAGE_SIZE))
    }

    #[inline]
    pub const fn page_offset(self) -> usize {
        self.0 & (PAGE_SIZE - 1)
    }

    #[inline]
    pub const fn is_aligned(self) -> bool {
        self.page_offset() == 0
    }
}

impl VirtAddr {
    #[inline]
    pub const fn floor(self) -> VirtPageNum {
        VirtPageNum(self.0 >> PAGE_SIZE_BITS)
    }

    #[inline]
    pub const fn ceil(self) -> VirtPageNum {
        VirtPageNum(self.0.div_ceil(PAGE_SIZE))
    }

    #[inline]
    pub const fn page_offset(self) -> usize {
        self.0 & (PAGE_SIZE - 1)
    }
}

impl PhysPageNum {
    #[inline]
    pub const fn start_addr(self) -> PhysAddr {
        PhysAddr(self.0 << PAGE_SIZE_BITS)
    }

    /// 以恒等映射直接获取该物理页的 4 KiB 字节切片。
    ///
    /// # Safety
    /// 调用者须保证该物理页在当前地址空间中可读写且无别名可变引用。
    #[cfg(target_arch = "riscv64")]
    #[inline]
    pub unsafe fn as_bytes_mut(self) -> &'static mut [u8; PAGE_SIZE] {
        let ptr = self.start_addr().0 as *mut [u8; PAGE_SIZE];
        unsafe { &mut *ptr }
    }

    /// 以恒等映射直接获取该物理页作为 Sv39 页表的 512 个表项。
    ///
    /// # Safety
    /// 调用者须保证该物理页是有效页表页且当前无别名可变引用。
    #[cfg(target_arch = "riscv64")]
    #[inline]
    pub unsafe fn as_pte_array_mut(self) -> &'static mut [super::page_table::PageTableEntry; 512] {
        let ptr = self.start_addr().0 as *mut [super::page_table::PageTableEntry; 512];
        unsafe { &mut *ptr }
    }

    /// 清零整页物理内存。
    ///
    /// # Safety
    /// 调用者须独占该物理页。
    #[cfg(target_arch = "riscv64")]
    #[inline]
    pub unsafe fn clear(self) {
        unsafe {
            core::ptr::write_bytes(self.start_addr().0 as *mut u8, 0, PAGE_SIZE);
        }
    }
}

impl VirtPageNum {
    #[inline]
    pub const fn start_addr(self) -> VirtAddr {
        VirtAddr(self.0 << PAGE_SIZE_BITS)
    }

    /// 返回 Sv39 三级页表索引 `[VPN[2], VPN[1], VPN[0]]`。
    #[inline]
    pub const fn indexes(self) -> [usize; 3] {
        let mut vpn = self.0;
        let idx0 = vpn & 0x1ff;
        vpn >>= 9;
        let idx1 = vpn & 0x1ff;
        vpn >>= 9;
        let idx2 = vpn & 0x1ff;
        [idx2, idx1, idx0]
    }
}
