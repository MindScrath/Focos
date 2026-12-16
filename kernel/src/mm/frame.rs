//! O(1) 物理页帧分配器与 RAII 页帧句柄。

use alloc::vec::Vec;
use spin::Mutex;

use super::address::{PhysAddr, PhysPageNum};

/// 基于水位线 + 回收栈的 O(1) 物理页帧分配器。
pub struct StackFrameAllocator {
    start: usize,
    current: usize,
    end: usize,
    recycled: Vec<usize>,
}

impl StackFrameAllocator {
    pub const fn empty() -> Self {
        Self {
            start: 0,
            current: 0,
            end: 0,
            recycled: Vec::new(),
        }
    }

    /// 初始化可分配物理页号区间 `[start, end)`。
    pub fn init(&mut self, start: PhysPageNum, end: PhysPageNum) {
        self.start = start.0;
        self.current = start.0;
        self.end = end.0;
        self.recycled.clear();
    }

    /// O(1) 分配单个物理页（在从线性区间切出新页时预留 `recycled` 容量，避免后续 `dealloc` 触发堆 OOM）。
    pub fn alloc_checked(&mut self) -> Option<PhysPageNum> {
        if let Some(ppn) = self.recycled.pop() {
            Some(PhysPageNum(ppn))
        } else if self.current < self.end {
            let needed = (self.current - self.start) + 1;
            if self.recycled.capacity() < needed {
                self.recycled
                    .try_reserve(needed - self.recycled.len())
                    .ok()?;
            }
            let ppn = self.current;
            self.current += 1;
            Some(PhysPageNum(ppn))
        } else {
            None
        }
    }

    /// O(1) 分配单个物理页。
    pub fn alloc(&mut self) -> Option<PhysPageNum> {
        if let Some(ppn) = self.recycled.pop() {
            Some(PhysPageNum(ppn))
        } else if self.current < self.end {
            let ppn = self.current;
            self.current += 1;
            Some(PhysPageNum(ppn))
        } else {
            None
        }
    }

    /// O(1) 分配 `count` 个物理连续页（用于 DMA / VirtIO 队列等）。
    pub fn alloc_contiguous(&mut self, count: usize) -> Option<PhysPageNum> {
        if count == 0 {
            return None;
        }
        let next = self.current.checked_add(count)?;
        if next <= self.end {
            let start = self.current;
            self.current = next;
            Some(PhysPageNum(start))
        } else {
            None
        }
    }

    /// O(1) 归还单个物理页。
    pub fn dealloc(&mut self, ppn: PhysPageNum) {
        debug_assert!(ppn.0 < self.current, "frame {:#x} was not allocated", ppn.0);
        self.recycled.push(ppn.0);
    }

    /// 当前剩余可分配页数。
    pub fn available_pages(&self) -> usize {
        self.end.saturating_sub(self.current) + self.recycled.len()
    }

    /// 初始化时托管的总物理页数。
    pub fn total_pages(&self) -> usize {
        self.end.saturating_sub(self.start)
    }
}

/// 拥有单个物理页所有权的 RAII 句柄；Drop 时自动归还全局分配器。
#[derive(Debug)]
pub struct FrameTracker {
    pub ppn: PhysPageNum,
}

impl FrameTracker {
    fn new(ppn: PhysPageNum) -> Self {
        #[cfg(target_arch = "riscv64")]
        // SAFETY: 新分配的物理页由本句柄独占，清零避免信息泄漏。
        unsafe {
            ppn.clear();
        }
        Self { ppn }
    }
}

impl Drop for FrameTracker {
    fn drop(&mut self) {
        dealloc_frame(self.ppn);
    }
}

static FRAME_ALLOCATOR: Mutex<StackFrameAllocator> = Mutex::new(StackFrameAllocator::empty());

/// 初始化全局物理页帧分配器，管理 `[start, end)` 物理地址内的完整页。
pub fn init_frame_allocator(start: PhysAddr, end: PhysAddr) {
    let start_ppn = start.ceil();
    let end_ppn = end.floor();
    assert!(start_ppn < end_ppn, "no usable physical frames");
    FRAME_ALLOCATOR.lock().init(start_ppn, end_ppn);
}

/// 分配一个已清零的物理页（RAII 自动回收）。
pub fn alloc_frame() -> Option<FrameTracker> {
    FRAME_ALLOCATOR.lock().alloc().map(FrameTracker::new)
}

/// 分配 `count` 个连续已清零的物理页（供 DMA 等场景使用）。
pub fn alloc_frames(count: usize) -> Option<Vec<FrameTracker>> {
    let base = FRAME_ALLOCATOR.lock().alloc_contiguous(count)?;
    let mut frames = Vec::with_capacity(count);
    for i in 0..count {
        frames.push(FrameTracker::new(PhysPageNum(base.0 + i)));
    }
    Some(frames)
}

/// 归还一个物理页给全局分配器。
pub fn dealloc_frame(ppn: PhysPageNum) {
    FRAME_ALLOCATOR.lock().dealloc(ppn);
}

/// 分配 `count` 个连续已清零的原始物理页（供 DMA 手动配对释放使用）。
pub fn alloc_raw_frames(count: usize) -> Option<PhysPageNum> {
    let base = FRAME_ALLOCATOR.lock().alloc_contiguous(count)?;
    #[cfg(target_arch = "riscv64")]
    for i in 0..count {
        // SAFETY: 新分配的连续物理页由调用者独占，清零避免信息泄漏。
        unsafe {
            PhysPageNum(base.0 + i).clear();
        }
    }
    Some(base)
}

/// 归还由 `alloc_raw_frames` 分配的 `count` 个连续物理页。
pub fn dealloc_raw_frames(base: PhysPageNum, count: usize) {
    let mut alloc = FRAME_ALLOCATOR.lock();
    for i in 0..count {
        alloc.dealloc(PhysPageNum(base.0 + i));
    }
}

/// 查询全局分配器剩余可用页数。
pub fn available_frames() -> usize {
    FRAME_ALLOCATOR.lock().available_pages()
}

/// 查询全局分配器初始化时托管的总物理页数。
pub fn total_frames() -> usize {
    FRAME_ALLOCATOR.lock().total_pages()
}

#[cfg(target_arch = "riscv64")]
static TMPFS_ALLOCATED_FRAMES: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// 查询当前由 `PhysicalTmpPageStore` 持有的物理页帧数（供进程退出页帧守恒核对）。
pub fn tmpfs_allocated_frames() -> usize {
    #[cfg(target_arch = "riscv64")]
    {
        TMPFS_ALLOCATED_FRAMES.load(core::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        0
    }
}

#[cfg(target_arch = "riscv64")]
#[derive(Clone, Copy)]
enum TmpfsPageLimit {
    Default,
    Unlimited,
    Limit(usize),
}

/// 基于物理页帧分配器的 `TmpFs` 存储后端（绕开内核静态堆，按全局物理内存 50% 预算并预留安全水位，支持用户 `size=`/`nr_blocks=` 与 remount）。
#[cfg(target_arch = "riscv64")]
pub struct PhysicalTmpPageStore {
    limit: Mutex<TmpfsPageLimit>,
}

#[cfg(target_arch = "riscv64")]
impl PhysicalTmpPageStore {
    /// 始终为内核页表与进程保留至少 512 页（2 MiB）物理页帧。
    const RESERVE_FRAMES: usize = 512;
    /// 写入新页前要求内核堆至少保留 512 KiB 余量（防止极端大文件 `BTreeMap` 触发堆 OOM）。
    const MIN_HEAP_BYTES: usize = 512 * 1024;
    /// 每页在 `TmpFs` `BTreeMap` 与 `recycled` 中估算的堆开销（字节）。
    const HEAP_BYTES_PER_PAGE: usize = 64;

    pub const fn new() -> Self {
        Self {
            limit: Mutex::new(TmpfsPageLimit::Default),
        }
    }

    pub const fn with_max_pages(max_pages: Option<usize>) -> Self {
        Self {
            limit: Mutex::new(match max_pages {
                None => TmpfsPageLimit::Unlimited,
                Some(n) => TmpfsPageLimit::Limit(n),
            }),
        }
    }

    fn global_budget(total_pages: usize) -> usize {
        (total_pages / 2)
            .max(2048)
            .min(total_pages.saturating_sub(Self::RESERVE_FRAMES))
    }
}

#[cfg(target_arch = "riscv64")]
impl Default for PhysicalTmpPageStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_arch = "riscv64")]
impl crate::fs::TmpPageStore for PhysicalTmpPageStore {
    fn check_batch_budget(&self, count: usize) -> Result<(), crate::fs::FsError> {
        let need =
            Self::MIN_HEAP_BYTES.saturating_add(count.saturating_mul(Self::HEAP_BYTES_PER_PAGE));
        if super::available_heap_bytes() < need {
            return Err(crate::fs::FsError::NoSpace);
        }
        Ok(())
    }

    fn alloc_zero_page(&self) -> Result<u64, crate::fs::FsError> {
        if super::available_heap_bytes() < Self::MIN_HEAP_BYTES {
            return Err(crate::fs::FsError::NoSpace);
        }
        let ppn = {
            let mut alloc = FRAME_ALLOCATOR.lock();
            let budget = Self::global_budget(alloc.total_pages());
            if TMPFS_ALLOCATED_FRAMES.load(core::sync::atomic::Ordering::Relaxed) >= budget
                || alloc.available_pages() <= Self::RESERVE_FRAMES
            {
                return Err(crate::fs::FsError::NoSpace);
            }
            let ppn = alloc.alloc_checked().ok_or(crate::fs::FsError::NoSpace)?;
            TMPFS_ALLOCATED_FRAMES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            ppn
        };
        // SAFETY: 新分配的物理页由本 TmpFs 条目独占，清零避免信息泄漏。
        unsafe {
            ppn.clear();
        }
        Ok(ppn.0 as u64)
    }

    fn free_page(&self, handle: u64) {
        TMPFS_ALLOCATED_FRAMES.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
        dealloc_frame(PhysPageNum(handle as usize));
    }

    fn read_page(&self, handle: u64, offset: usize, dst: &mut [u8]) {
        // SAFETY: 该物理页由 TmpFs 互斥锁保护且恒等映射可读写。
        let page = unsafe { PhysPageNum(handle as usize).as_bytes_mut() };
        dst.copy_from_slice(&page[offset..offset + dst.len()]);
    }

    fn write_page(&self, handle: u64, offset: usize, src: &[u8]) {
        // SAFETY: 该物理页由 TmpFs 互斥锁保护且恒等映射可读写。
        let page = unsafe { PhysPageNum(handle as usize).as_bytes_mut() };
        page[offset..offset + src.len()].copy_from_slice(src);
    }

    fn zero_range(&self, handle: u64, offset: usize, len: usize) {
        // SAFETY: 该物理页由 TmpFs 互斥锁保护且恒等映射可读写。
        let page = unsafe { PhysPageNum(handle as usize).as_bytes_mut() };
        page[offset..offset + len].fill(0);
    }

    fn max_pages(&self) -> Option<usize> {
        match *self.limit.lock() {
            TmpfsPageLimit::Default => Some((total_frames() / 2).max(2048)),
            TmpfsPageLimit::Unlimited => None,
            TmpfsPageLimit::Limit(n) => Some(n),
        }
    }

    fn set_max_pages(&self, max_pages: Option<usize>) -> Result<(), crate::fs::FsError> {
        *self.limit.lock() = match max_pages {
            None => TmpfsPageLimit::Unlimited,
            Some(n) => TmpfsPageLimit::Limit(n),
        };
        Ok(())
    }

    fn free_pages(&self, used_pages: usize) -> usize {
        // 对齐 Linux shmem_statfs：按本挂载点自身配额报告剩余页数，避免跨挂载点互相干扰。
        self.max_pages()
            .map_or(0, |limit| limit.saturating_sub(used_pages))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_allocator_alloc_recycle_and_exhaust() {
        let mut alloc = StackFrameAllocator::empty();
        alloc.init(PhysPageNum(0x100), PhysPageNum(0x103));
        assert_eq!(alloc.available_pages(), 3);
        assert_eq!(alloc.total_pages(), 3);

        let a = alloc.alloc().unwrap();
        let b = alloc.alloc().unwrap();
        let c = alloc.alloc().unwrap();
        assert_eq!((a.0, b.0, c.0), (0x100, 0x101, 0x102));
        assert_eq!(alloc.alloc(), None);
        assert_eq!(alloc.total_pages(), 3);

        alloc.dealloc(b);
        assert_eq!(alloc.available_pages(), 1);
        assert_eq!(alloc.alloc(), Some(b));
        assert_eq!(alloc.alloc(), None);
    }

    #[test]
    fn stack_allocator_contiguous() {
        let mut alloc = StackFrameAllocator::empty();
        alloc.init(PhysPageNum(0x200), PhysPageNum(0x208));
        let base = alloc.alloc_contiguous(4).unwrap();
        assert_eq!(base.0, 0x200);
        assert_eq!(alloc.available_pages(), 4);
        assert_eq!(alloc.alloc_contiguous(5), None);
        assert_eq!(alloc.alloc_contiguous(0), None);
    }
}
