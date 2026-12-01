//! 简洁高效的 Sv39 页表实现：直接物理映射 O(1) 访问，动态持有页表页，支持 4K/2M/1G 映射。

use alloc::vec;
use alloc::vec::Vec;
use bitflags::bitflags;

use super::address::PhysPageNum;
#[cfg(target_arch = "riscv64")]
use super::address::{PhysAddr, VirtAddr, VirtPageNum};
use super::frame::{FrameTracker, alloc_frame};

bitflags! {
    /// RISC-V Sv39 页表项权限与状态位。
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub struct PTEFlags: usize {
        const V = 1 << 0;
        const R = 1 << 1;
        const W = 1 << 2;
        const X = 1 << 3;
        const U = 1 << 4;
        const G = 1 << 5;
        const A = 1 << 6;
        const D = 1 << 7;
    }
}

/// Sv39 页表项（64 位）。
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct PageTableEntry(pub usize);

impl PageTableEntry {
    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub const fn new(ppn: PhysPageNum, flags: PTEFlags) -> Self {
        Self((ppn.0 << 10) | flags.bits())
    }

    #[inline]
    pub const fn ppn(self) -> PhysPageNum {
        PhysPageNum((self.0 >> 10) & ((1usize << 44) - 1))
    }

    #[inline]
    pub const fn flags(self) -> PTEFlags {
        PTEFlags::from_bits_truncate(self.0 & 0xff)
    }

    #[inline]
    pub const fn is_valid(self) -> bool {
        self.flags().contains(PTEFlags::V)
    }

    #[inline]
    pub const fn is_leaf(self) -> bool {
        let rwx = PTEFlags::R.union(PTEFlags::W).union(PTEFlags::X);
        self.is_valid() && self.flags().intersects(rwx)
    }
}

/// 经页表访问用户缓冲区失败（地址溢出、未映射或缺少对应 U/R/W 权限）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserCopyError;

/// Sv39 三级页表；动态持有所有私有页表页，无固定容量上限。
pub struct PageTable {
    root_ppn: PhysPageNum,
    #[allow(dead_code)]
    frames: Vec<FrameTracker>,
}

impl PageTable {
    /// 创建空页表（分配 1 张清零根页表）。
    pub fn new() -> Option<Self> {
        let root = alloc_frame()?;
        let root_ppn = root.ppn;
        Some(Self {
            root_ppn,
            frames: vec![root],
        })
    }

    /// 创建用户页表：共享内核根页表中 `[2..512)` 槽位（DRAM 恒等区与高地址 MMIO），
    /// 槽位 `0..2`（`0x0..0x8000_0000`）完全留给用户地址空间。
    #[cfg(target_arch = "riscv64")]
    pub fn new_user(kernel_root_ppn: PhysPageNum) -> Option<Self> {
        let table = Self::new()?;
        // SAFETY: 内核根页表只读共享，用户根页表刚分配且独占。
        unsafe {
            let kernel_root = kernel_root_ppn.as_pte_array_mut();
            let user_root = table.root_ppn.as_pte_array_mut();
            user_root[2..512].copy_from_slice(&kernel_root[2..512]);
        }
        Some(table)
    }

    #[inline]
    pub const fn root_ppn(&self) -> PhysPageNum {
        self.root_ppn
    }

    /// 生成 Sv39 模式的 `satp` 寄存器值（MODE = 8, ASID = 0）。
    #[inline]
    pub const fn token(&self) -> usize {
        (8usize << 60) | self.root_ppn.0
    }

    /// 激活当前页表并刷新本核 TLB。
    ///
    /// # Safety
    /// 调用者须保证当前执行流、栈与数据在该页表中有效映射。
    #[cfg(target_arch = "riscv64")]
    pub unsafe fn activate(&self) {
        unsafe {
            crate::hal::activate_satp(self.token());
        }
    }

    /// 按需创建中间页表，定位到目标层级（`target_level`: 0=4K, 1=2M, 2=1G）的表项。
    #[cfg(target_arch = "riscv64")]
    fn find_pte_create(
        &mut self,
        vpn: VirtPageNum,
        target_level: usize,
    ) -> Option<&mut PageTableEntry> {
        let idxs = vpn.indexes();
        let mut ppn = self.root_ppn;
        for (depth, &idx) in idxs.iter().enumerate() {
            let level = 2 - depth;
            // SAFETY: 页表物理页处于内核恒等映射区。
            let pte = unsafe { &mut ppn.as_pte_array_mut()[idx] };
            if level == target_level {
                return Some(pte);
            }
            if !pte.is_valid() {
                self.frames.try_reserve(1).ok()?;
                let frame = alloc_frame()?;
                *pte = PageTableEntry::new(frame.ppn, PTEFlags::V);
                self.frames.push(frame);
            } else if pte.is_leaf() {
                return None;
            }
            ppn = pte.ppn();
        }
        None
    }

    /// 在替换用户映射前预留中间页表，保留原叶项。
    #[cfg(target_arch = "riscv64")]
    pub fn prepare_user_leaf(&mut self, vpn: VirtPageNum) -> bool {
        self.find_pte_create(vpn, 0).is_some()
    }

    /// 只回收用户槽位中完全空的下级页表。每个候选子表均由当前根独占。
    #[cfg(target_arch = "riscv64")]
    pub fn prune_user_path(&mut self, vpn: VirtPageNum) {
        if vpn.start_addr().0 >= super::address::USER_END {
            return;
        }
        let mut parent = self.root_ppn;
        let mut path = [None; 2];
        for (slot, idx) in path.iter_mut().zip(vpn.indexes()) {
            // SAFETY: 只读当前根或已拥有的下级页表，单 hart 在内核态。
            let entry = unsafe { parent.as_pte_array_mut()[idx] };
            if !entry.is_valid() || entry.is_leaf() {
                break;
            }
            let child = entry.ppn();
            *slot = Some((parent, idx, child));
            parent = child;
        }
        for (parent, idx, child) in path.into_iter().flatten().rev() {
            // SAFETY: 没有子项之后先断开父引用，再归还子表。
            unsafe {
                if child.as_pte_array_mut().iter().any(|p| p.is_valid()) {
                    break;
                }
                parent.as_pte_array_mut()[idx] = PageTableEntry::empty();
            }
            let pos = self
                .frames
                .iter()
                .position(|f| f.ppn == child)
                .expect("owned user page table");
            self.frames.swap_remove(pos);
        }
    }

    /// 映射单个 4 KiB 页。
    #[cfg(target_arch = "riscv64")]
    pub fn map(&mut self, vpn: VirtPageNum, ppn: PhysPageNum, flags: PTEFlags) -> bool {
        let Some(pte) = self.find_pte_create(vpn, 0) else {
            return false;
        };
        *pte = PageTableEntry::new(ppn, flags | PTEFlags::V | PTEFlags::A | PTEFlags::D);
        true
    }

    /// 映射单个 2 MiB 大页（`vpn` 与 `ppn` 须按 512 页对齐）。
    #[cfg(target_arch = "riscv64")]
    pub fn map_huge_2m(&mut self, vpn: VirtPageNum, ppn: PhysPageNum, flags: PTEFlags) -> bool {
        debug_assert!(vpn.0.is_multiple_of(512) && ppn.0.is_multiple_of(512));
        let Some(pte) = self.find_pte_create(vpn, 1) else {
            return false;
        };
        *pte = PageTableEntry::new(ppn, flags | PTEFlags::V | PTEFlags::A | PTEFlags::D);
        true
    }

    /// 映射单个 1 GiB 大页（`vpn` 与 `ppn` 须按 512*512 页对齐）。
    #[cfg(target_arch = "riscv64")]
    pub fn map_huge_1g(&mut self, vpn: VirtPageNum, ppn: PhysPageNum, flags: PTEFlags) -> bool {
        debug_assert!(vpn.0.is_multiple_of(512 * 512) && ppn.0.is_multiple_of(512 * 512));
        let Some(pte) = self.find_pte_create(vpn, 2) else {
            return false;
        };
        *pte = PageTableEntry::new(ppn, flags | PTEFlags::V | PTEFlags::A | PTEFlags::D);
        true
    }

    /// 取消 4 KiB 页映射。
    #[cfg(target_arch = "riscv64")]
    pub fn unmap(&mut self, vpn: VirtPageNum) -> bool {
        let idxs = vpn.indexes();
        let mut ppn = self.root_ppn;
        for (depth, &idx) in idxs.iter().enumerate() {
            let pte = unsafe { &mut ppn.as_pte_array_mut()[idx] };
            if !pte.is_valid() {
                return false;
            }
            if depth == 2 {
                *pte = PageTableEntry::empty();
                return true;
            }
            if pte.is_leaf() {
                return false;
            }
            ppn = pte.ppn();
        }
        false
    }

    /// 翻译虚拟地址，支持 1G / 2M / 4K 三级叶项；返回 `(物理地址, 叶项标志)`。
    #[cfg(target_arch = "riscv64")]
    pub fn translate_va(&self, va: VirtAddr) -> Option<(PhysAddr, PTEFlags)> {
        let idxs = va.floor().indexes();
        let mut ppn = self.root_ppn;
        for (depth, &idx) in idxs.iter().enumerate() {
            let level = 2 - depth;
            let pte = unsafe { ppn.as_pte_array_mut()[idx] };
            if !pte.is_valid() {
                return None;
            }
            if pte.is_leaf() {
                let offset_mask = match level {
                    2 => (1usize << 30) - 1,
                    1 => (1usize << 21) - 1,
                    _ => (1usize << 12) - 1,
                };
                let pa = (pte.ppn().start_addr().0 & !offset_mask) | (va.0 & offset_mask);
                return Some((PhysAddr(pa), pte.flags()));
            }
            ppn = pte.ppn();
        }
        None
    }

    /// 经页表逐页权限检查后从用户虚拟地址拷贝数据到内核缓冲区。
    #[cfg(target_arch = "riscv64")]
    pub fn copy_from_user(&self, user_va: usize, dst: &mut [u8]) -> Result<(), UserCopyError> {
        if !dst.is_empty()
            && user_va
                .checked_add(dst.len())
                .is_none_or(|end| end > super::address::USER_END)
        {
            return Err(UserCopyError);
        }
        let mut copied = 0;
        while copied < dst.len() {
            let va = user_va.checked_add(copied).ok_or(UserCopyError)?;
            let (pa, flags) = self.translate_va(VirtAddr(va)).ok_or(UserCopyError)?;
            if !flags.contains(PTEFlags::U | PTEFlags::R) {
                return Err(UserCopyError);
            }
            let page_rem = super::address::PAGE_SIZE - pa.page_offset();
            let chunk = page_rem.min(dst.len() - copied);
            // SAFETY: 已核对用户页映射有效且可读，通过内核恒等映射直接读取物理字节。
            unsafe {
                core::ptr::copy_nonoverlapping(
                    pa.0 as *const u8,
                    dst.as_mut_ptr().add(copied),
                    chunk,
                );
            }
            copied += chunk;
        }
        Ok(())
    }

    /// 经页表逐页权限检查后将内核缓冲区写入用户虚拟地址。
    #[cfg(target_arch = "riscv64")]
    pub fn copy_to_user(&self, user_va: usize, src: &[u8]) -> Result<(), UserCopyError> {
        if !src.is_empty()
            && user_va
                .checked_add(src.len())
                .is_none_or(|end| end > super::address::USER_END)
        {
            return Err(UserCopyError);
        }
        let mut copied = 0;
        while copied < src.len() {
            let va = user_va.checked_add(copied).ok_or(UserCopyError)?;
            let (pa, flags) = self.translate_va(VirtAddr(va)).ok_or(UserCopyError)?;
            if !flags.contains(PTEFlags::U | PTEFlags::W) {
                return Err(UserCopyError);
            }
            let page_rem = super::address::PAGE_SIZE - pa.page_offset();
            let chunk = page_rem.min(src.len() - copied);
            // SAFETY: 已核对用户页映射有效且可写，通过内核恒等映射直接写入物理字节。
            unsafe {
                core::ptr::copy_nonoverlapping(src.as_ptr().add(copied), pa.0 as *mut u8, chunk);
            }
            copied += chunk;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pte_roundtrip_and_leaf_detection() {
        let pte = PageTableEntry::new(
            PhysPageNum(0x80200),
            PTEFlags::V | PTEFlags::R | PTEFlags::X,
        );
        assert!(pte.is_valid());
        assert!(pte.is_leaf());
        assert_eq!(pte.ppn(), PhysPageNum(0x80200));
        assert!(pte.flags().contains(PTEFlags::R | PTEFlags::X));

        let branch = PageTableEntry::new(PhysPageNum(0x80300), PTEFlags::V);
        assert!(branch.is_valid());
        assert!(!branch.is_leaf());
    }
}
