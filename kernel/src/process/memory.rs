//! 进程独占的数据页、按 ELF 段权限装载及 Linux 初始用户栈。
use super::{
    elf::Headers,
    error::*,
    filemap::{FileMappings, FilePage},
    files::Executable,
};
use crate::fs::{FsError, NodeKind, OpenFileDescription, OpenFlags};
use crate::hal::UserContext;
use crate::mm::address::PhysPageNum;
use crate::mm::address::USER_END;
use crate::mm::{
    self, FrameTracker, PAGE_SIZE, PTEFlags as Flags, PageTable, VirtAddr, VirtPageNum,
};
use alloc::{rc::Rc, sync::Arc};
use alloc::{string::String, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    ops::Range,
};
use elf::abi;

pub(super) const SIGNAL_RETURN: usize = USER_END - PAGE_SIZE;
const STACK_TOP: usize = SIGNAL_RETURN;
const INITIAL_STACK: usize = 32 * 1024;
pub(super) const STACK_CAPACITY: usize = 8 * 1024 * 1024;
const STACK_LIMIT_BASE: usize = STACK_TOP - STACK_CAPACITY;
const MMAP_END: usize = STACK_LIMIT_BASE - PAGE_SIZE;
const ARG_MAX: usize = 128 * 1024;
const USER_MIN: usize = 64 * 1024;
const PIE_BASE: usize = 0x40_0000;

/// 旧版 basic 把代码和数据放进同一 PT_LOAD。用已分配的 ELF 节缩小页权限；
/// 没有节表时保留段的权限需求。混合页在装载时可写，第一次取指时单页切换为 RX。
fn elf_page_flags(elf: &Headers, page: u64, flags: Flags) -> Result<Flags> {
    if !flags.contains(Flags::W | Flags::X) {
        return Ok(flags);
    }
    let Some(sections) = elf.section_headers() else {
        return Ok(flags);
    };
    let mut page_flags = Flags::R;
    for s in sections.iter() {
        if s.sh_size == 0 || s.sh_flags & u64::from(abi::SHF_ALLOC) == 0 {
            continue;
        }
        let end = s.sh_addr.checked_add(s.sh_size).ok_or(ENOEXEC)?;
        if s.sh_addr < page + PAGE_SIZE as u64 && end > page {
            if s.sh_flags & u64::from(abi::SHF_WRITE) != 0 {
                page_flags |= Flags::W;
            }
            if s.sh_flags & u64::from(abi::SHF_EXECINSTR) != 0 {
                page_flags |= Flags::X;
            }
        }
    }
    Ok(page_flags)
}

#[derive(Clone)]
enum PageFrame {
    Private(RefCell<Rc<FrameTracker>>),
    SharedAnon(Rc<FrameTracker>),
    Shared {
        page: Rc<FilePage>,
        may_write: bool,
    },
    FilePrivate {
        page: Rc<FilePage>,
        copy: RefCell<Option<Rc<FrameTracker>>>,
    },
}
impl PageFrame {
    fn zeroed() -> Result<Self> {
        Ok(Self::Private(RefCell::new(Rc::new(
            mm::alloc_frame().ok_or(ENOMEM)?,
        ))))
    }
    fn ppn(&self) -> PhysPageNum {
        match self {
            Self::Private(f) => f.borrow().ppn,
            Self::SharedAnon(f) => f.ppn,
            Self::Shared { page, .. } => page.frame.ppn,
            Self::FilePrivate { page, copy } => {
                copy.borrow().as_ref().map_or(page.frame.ppn, |f| f.ppn)
            }
        }
    }
    fn present(&self) -> bool {
        match self {
            Self::Private(_) | Self::SharedAnon(_) => true,
            Self::Shared { page, .. } | Self::FilePrivate { page, .. } => page.present(),
        }
    }
    fn needs_copy(&self) -> bool {
        match self {
            Self::Private(f) => Rc::strong_count(&f.borrow()) > 1,
            Self::Shared { .. } | Self::SharedAnon(_) => false,
            Self::FilePrivate { copy, .. } => copy
                .borrow()
                .as_ref()
                .is_none_or(|f| Rc::strong_count(f) > 1),
        }
    }
    fn pte_flags(&self, flags: Flags) -> Flags {
        if flags.contains(Flags::W) && self.needs_copy() {
            flags - Flags::W
        } else {
            flags
        }
    }
    fn make_private(&self) -> Result<()> {
        if !self.needs_copy() {
            return Ok(());
        }
        let dst = Rc::new(mm::alloc_frame().ok_or(ENOMEM)?);
        // SAFETY: 单 hart 已退出用户态。新帧尚未发布，与源帧互不重叠。
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.ppn().start_addr().0 as *const u8,
                dst.ppn.start_addr().0 as *mut u8,
                PAGE_SIZE,
            );
        }
        match self {
            Self::Private(f) => {
                f.replace(dst);
            }
            Self::FilePrivate { copy, .. } => {
                copy.replace(Some(dst));
            }
            Self::Shared { .. } | Self::SharedAnon(_) => unreachable!(),
        }
        Ok(())
    }
}
struct Page {
    vpn: VirtPageNum,
    frame: PageFrame,
    flags: Flags,
    text_reloc: bool,
}

struct LoadedElf {
    entry: usize,
    base: usize,
    end: usize,
    phdr: usize,
    phent: usize,
    phnum: usize,
    interpreter: Option<String>,
}

#[derive(Clone)]
struct ShmAttachment {
    base: usize,
    ranges: Vec<Range<usize>>,
    shmid: i32,
}

pub struct Memory {
    table: RefCell<PageTable>,
    pages: RefCell<Vec<Page>>,
    file_revision: u64,
    heap_base: usize,
    brk: usize,
    stack_limit: Rc<Cell<[usize; 2]>>,
    /// 每个混合页独立完成 RW -> RX；其余尚未执行的页仍可重定位。
    relocation_pages: Vec<VirtPageNum>,
    shm_attachments: Vec<ShmAttachment>,
    detached_shm: Vec<i32>,
}

impl Memory {
    fn empty() -> Result<Self> {
        Ok(Self {
            table: RefCell::new(PageTable::new_user(mm::kernel_root_ppn()).ok_or(ENOMEM)?),
            pages: RefCell::new(Vec::new()),
            file_revision: 0,
            heap_base: 0,
            brk: 0,
            stack_limit: Rc::new(Cell::new([STACK_CAPACITY; 2])),
            relocation_pages: Vec::new(),
            shm_attachments: Vec::new(),
            detached_shm: Vec::new(),
        })
    }

    pub fn set_stack_limit(&mut self, limit: Rc<Cell<[usize; 2]>>) {
        self.stack_limit = limit;
    }

    pub fn token(&self) -> usize {
        self.table.borrow().token()
    }

    pub fn resident_kib(&self) -> u64 {
        (self.pages.borrow().len() * (PAGE_SIZE / 1024)) as u64
    }

    fn index(&self, vpn: VirtPageNum) -> core::result::Result<usize, usize> {
        self.pages.borrow().binary_search_by_key(&vpn, |p| p.vpn)
    }

    fn insert(&mut self, vpn: VirtPageNum, flags: Flags) -> Result<()> {
        if !(USER_MIN..USER_END).contains(&vpn.start_addr().0) {
            return Err(EINVAL);
        }
        let frame = PageFrame::zeroed()?;
        self.insert_frame(vpn, flags, frame)
    }

    fn insert_frame(&mut self, vpn: VirtPageNum, flags: Flags, frame: PageFrame) -> Result<()> {
        let address = vpn.start_addr().0;
        if !(USER_MIN..USER_END).contains(&address) {
            return Err(EINVAL);
        }
        let at = self.index(vpn).err().ok_or(EINVAL)?;
        self.pages.get_mut().try_reserve(1).map_err(|_| ENOMEM)?;
        let pte_flags = if flags.is_empty() { Flags::R } else { flags };
        if !self
            .table
            .get_mut()
            .map(vpn, frame.ppn(), frame.pte_flags(pte_flags) | Flags::U)
        {
            return Err(ENOMEM);
        }
        if flags.is_empty() || !frame.present() {
            assert!(self.table.get_mut().unmap(vpn));
        }
        self.pages.get_mut().insert(
            at,
            Page {
                vpn,
                frame,
                flags,
                text_reloc: false,
            },
        );
        Ok(())
    }

    pub fn fork(&self) -> Result<Self> {
        let mut new = Self::empty()?;
        new.heap_base = self.heap_base;
        new.brk = self.brk;
        new.stack_limit = Rc::new(Cell::new(self.stack_limit.get()));
        new.relocation_pages = self.relocation_pages.clone();
        new.shm_attachments = self.shm_attachments.clone();
        let pages = self.pages.borrow();
        new.pages
            .get_mut()
            .try_reserve_exact(pages.len())
            .map_err(|_| ENOMEM)?;
        new.file_revision = self.file_revision;
        for p in pages.iter() {
            new.insert_frame(p.vpn, p.flags, p.frame.clone())?;
            new.pages
                .get_mut()
                .last_mut()
                .expect("fork inserts in VPN order")
                .text_reloc = p.text_reloc;
            if p.flags.contains(Flags::W) && p.frame.present() && p.frame.needs_copy() {
                assert!(self.table.borrow_mut().map(
                    p.vpn,
                    p.frame.ppn(),
                    p.frame.pte_flags(p.flags) | Flags::U
                ));
            }
        }
        Ok(new)
    }

    /// 从用户栈保护页向下选 ET_DYN 解释器的空闲区间，保持每个 PT_LOAD 的对齐。
    fn interpreter_bias(&self, elf: &Headers) -> Result<usize> {
        let mut low = usize::MAX;
        let mut high = 0;
        let mut align = PAGE_SIZE;
        for h in elf
            .segments()
            .iter()
            .filter(|h| h.p_type == abi::PT_LOAD && h.p_memsz != 0)
        {
            if h.p_align > 1 && !h.p_align.is_power_of_two() {
                return Err(ENOEXEC);
            }
            align = align.max(h.p_align as usize);
            low = low.min(h.p_vaddr as usize & !(PAGE_SIZE - 1));
            high = high.max(
                h.p_vaddr
                    .checked_add(h.p_memsz)
                    .and_then(|v| v.checked_next_multiple_of(PAGE_SIZE as u64))
                    .ok_or(ENOEXEC)? as usize,
            );
        }
        if high == 0 {
            return Err(ENOEXEC);
        }
        let bias = |ceiling: usize| {
            ceiling
                .checked_sub(high)
                .map(|b| b & !(align - 1))
                .ok_or(ENOEXEC)
        };
        let mut base = bias(MMAP_END)?;
        for p in self.pages.borrow().iter().rev() {
            let at = p.vpn.start_addr().0;
            if at + PAGE_SIZE <= base + low {
                break;
            }
            if at < base + high {
                base = bias(at)?;
            }
        }
        if base + low < USER_MIN {
            return Err(ENOEXEC);
        }
        Ok(base)
    }

    fn map_elf(&mut self, file: &Executable, interpreter_image: bool) -> Result<LoadedElf> {
        let elf = Headers::read(file)?;
        let base: usize = match elf.ehdr.e_type {
            abi::ET_EXEC => 0,
            abi::ET_DYN if interpreter_image => self.interpreter_bias(&elf)?,
            abi::ET_DYN => PIE_BASE,
            _ => return Err(ENOEXEC),
        };
        let entry = base.checked_add(elf.ehdr.e_entry as usize).ok_or(ENOEXEC)?;
        let text_relocations = elf.text_relocations(file)?;
        let headers = elf.segments();
        let space = self;
        let mut image_end = 0;
        let mut interpreter = None;
        // 同一 ELF 的段可以共享一页，解释器不能覆盖主程序已发布的页。
        let occupied: Vec<_> = space.pages.borrow().iter().map(|p| p.vpn).collect();
        let mut phdr = 0;
        let mut has_entry = false;
        for segment in headers.iter() {
            if segment.p_type == abi::PT_INTERP {
                if segment.p_filesz == 0 || segment.p_filesz > 4096 {
                    return Err(ENOEXEC);
                }
                let data = file.read_bytes(segment.p_offset, segment.p_filesz as usize)?;
                let path = core::ffi::CStr::from_bytes_with_nul(&data)
                    .map_err(|_| ENOEXEC)?
                    .to_str()
                    .map_err(|_| ENOEXEC)?;
                if !path.starts_with('/') || interpreter.replace(String::from(path)).is_some() {
                    return Err(ENOEXEC);
                }
                continue;
            }
            if segment.p_type != abi::PT_LOAD {
                continue;
            }
            if segment.p_filesz > segment.p_memsz {
                return Err(ENOEXEC);
            }
            if segment.p_memsz == 0 {
                continue;
            }
            let begin = base.checked_add(segment.p_vaddr as usize).ok_or(ENOEXEC)?;
            let end = begin.checked_add(segment.p_memsz as usize).ok_or(ENOEXEC)?;
            if begin < USER_MIN
                || end > MMAP_END
                || (segment.p_align > 1
                    && (!segment.p_align.is_power_of_two()
                        || segment.p_vaddr % segment.p_align != segment.p_offset % segment.p_align))
            {
                return Err(ENOEXEC);
            }
            let mut flags = Flags::empty();
            if segment.p_flags & abi::PF_R != 0 {
                flags |= Flags::R;
            }
            if segment.p_flags & abi::PF_W != 0 {
                flags |= Flags::R | Flags::W;
            }
            if segment.p_flags & abi::PF_X != 0 {
                flags |= Flags::X;
            }
            if flags.is_empty() {
                return Err(ENOEXEC);
            }
            let file_size = usize::try_from(segment.p_filesz).map_err(|_| ENOEXEC)?;
            file.check_range(segment.p_offset, file_size)?;
            has_entry |= (begin..end).contains(&entry) && flags.contains(Flags::X);
            let file_end = segment
                .p_offset
                .checked_add(segment.p_filesz)
                .ok_or(ENOEXEC)?;
            let ph_end = elf
                .ehdr
                .e_phoff
                .checked_add(u64::from(elf.ehdr.e_phentsize) * headers.len() as u64)
                .ok_or(ENOEXEC)?;
            if elf.ehdr.e_phoff >= segment.p_offset && ph_end <= file_end {
                phdr = begin + (elf.ehdr.e_phoff - segment.p_offset) as usize;
            }
            for n in begin / PAGE_SIZE..end.div_ceil(PAGE_SIZE) {
                let vpn = VirtPageNum(n);
                if occupied.binary_search(&vpn).is_ok() {
                    return Err(ENOEXEC);
                }
                let mut flags = elf_page_flags(&elf, (n * PAGE_SIZE - base) as u64, flags)?;
                if let Ok(i) = space.index(vpn) {
                    flags |= space.pages.get_mut()[i].flags;
                }
                let staged = space.relocation_pages.contains(&vpn);
                if staged || flags.contains(Flags::W | Flags::X) {
                    flags = Flags::R | Flags::W;
                    if !staged {
                        space.relocation_pages.try_reserve(1).map_err(|_| ENOMEM)?;
                        space.relocation_pages.push(vpn);
                    }
                }
                if let Ok(i) = space.index(vpn) {
                    let p = &mut space.pages.get_mut()[i];
                    p.flags = flags;
                    if !space
                        .table
                        .get_mut()
                        .map(vpn, p.frame.ppn(), p.flags | Flags::U)
                    {
                        return Err(ENOEXEC);
                    }
                } else {
                    space.insert(vpn, flags)?;
                }
                let at = space.index(vpn).map_err(|_| ENOEXEC)?;
                let page = &mut space.pages.get_mut()[at];
                page.text_reloc |= text_relocations && segment.p_flags & abi::PF_X != 0;
                let addr = n * PAGE_SIZE;
                let lo = begin.max(addr);
                let hi = end.min(addr + PAGE_SIZE);
                let data_end = (begin + file_size).clamp(lo, hi);
                // SAFETY: 当前正在构造未发布的独占页，填充文件数据及段尾 BSS。
                let dest = unsafe { page.frame.ppn().as_bytes_mut() };
                if lo < data_end {
                    file.read_exact_at(
                        segment.p_offset + (lo - begin) as u64,
                        &mut dest[lo - addr..data_end - addr],
                    )?;
                }
                dest[data_end - addr..hi - addr].fill(0);
            }
            image_end = image_end.max(end.next_multiple_of(PAGE_SIZE));
        }
        if !has_entry
            || !space.index(VirtAddr(entry).floor()).is_ok_and(|i| {
                let pages = space.pages.borrow();
                pages[i].flags.contains(Flags::X) || space.relocation_pages.contains(&pages[i].vpn)
            })
        {
            return Err(ENOEXEC);
        }
        Ok(LoadedElf {
            entry,
            base,
            end: image_end,
            phdr,
            phent: elf.ehdr.e_phentsize as usize,
            phnum: headers.len(),
            interpreter,
        })
    }

    pub fn load(
        fs: &super::BootVolume,
        name: &str,
        file: &Executable,
        argv: &[Vec<u8>],
        env: &[Vec<u8>],
        stack_limit: usize,
    ) -> Result<(Self, UserContext)> {
        if stack_limit == 0 || stack_limit > STACK_CAPACITY {
            return Err(E2BIG);
        }
        let max_stack = stack_limit.min(STACK_CAPACITY).next_multiple_of(PAGE_SIZE);
        let strings_bytes = 16usize
            .checked_add(name.len() + 1)
            .and_then(|n| {
                argv.iter()
                    .chain(env.iter())
                    .try_fold(n, |acc, s| acc.checked_add(s.len() + 1))
            })
            .ok_or(E2BIG)?;
        let words_count = 1usize
            .checked_add(argv.len())
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_add(env.len()))
            .and_then(|n| n.checked_add(1 + 32))
            .ok_or(E2BIG)?;
        let required = strings_bytes
            .checked_add(words_count.checked_mul(8).ok_or(E2BIG)?)
            .and_then(|n| n.checked_add(32))
            .and_then(|n| n.checked_next_multiple_of(PAGE_SIZE))
            .ok_or(E2BIG)?;
        if required > max_stack {
            return Err(E2BIG);
        }
        let init_stack = required.max(INITIAL_STACK).min(max_stack);
        let stack_base = STACK_TOP - init_stack;
        let mut space = Self::empty()?;
        let image = space.map_elf(file, false)?;
        space.heap_base = image.end;
        space.brk = image.end;
        let (entry, loader_base) = if let Some(path) = image.interpreter {
            let loader = fs.executable(&path)?;
            let ld = space.map_elf(&loader, true)?;
            if ld.interpreter.is_some() {
                return Err(ENOEXEC);
            }
            (ld.entry, ld.base)
        } else {
            (image.entry, 0)
        };
        let trampoline = VirtAddr(SIGNAL_RETURN).floor();
        space.insert(trampoline, Flags::R | Flags::X)?;
        let code = crate::hal::SIGNAL_RETURN_CODE.map(u32::to_le_bytes);
        let tramp_idx = space.index(trampoline).unwrap();
        // SAFETY: 装载阶段的私有页，尚未进入用户态。
        unsafe {
            space.pages.get_mut()[tramp_idx].frame.ppn().as_bytes_mut()[..8]
                .copy_from_slice(code.as_flattened());
        }
        space.allocate(stack_base..STACK_TOP, Flags::R | Flags::W)?;
        let mut cursor = STACK_TOP;
        let mut words = Vec::new();
        let random = super::runtime::startup_bytes();
        cursor -= random.len();
        space.write(cursor, &random)?;
        let random_addr = cursor;
        cursor = cursor
            .checked_sub(name.len() + 1)
            .filter(|p| *p >= stack_base)
            .ok_or(E2BIG)?;
        space.write(cursor, name.as_bytes())?;
        let execfn = cursor;
        words.push(argv.len());
        for group in [argv, env] {
            for arg in group {
                cursor = cursor
                    .checked_sub(arg.len() + 1)
                    .filter(|p| *p >= stack_base)
                    .ok_or(E2BIG)?;
                space.write(cursor, arg).map_err(|_| E2BIG)?;
                words.push(cursor);
            }
            words.push(0);
        }
        if image.phdr != 0 {
            words.extend([3, image.phdr, 4, image.phent, 5, image.phnum]);
        }
        words.extend([25, random_addr]);
        words.extend([
            6,
            PAGE_SIZE,
            7,
            loader_base,
            9,
            image.entry,
            11,
            0,
            12,
            0,
            13,
            0,
            14,
            0,
            16,
            crate::hal::USER_HWCAP,
            17,
            100,
            23,
            0,
            31,
            execfn,
            0,
            0,
        ]);
        let sp = cursor.checked_sub(words.len() * 8).ok_or(E2BIG)? & !15;
        if sp < stack_base {
            return Err(E2BIG);
        }
        for (i, word) in words.iter().enumerate() {
            space.write(sp + i * 8, &word.to_le_bytes())?;
        }
        // 新写入的可执行物理页将在同一 hart 取指。
        crate::hal::sync_instruction_cache();
        Ok((space, UserContext::new(entry, sp)))
    }

    fn is_growable_stack_page(&self, vpn: VirtPageNum, limit: usize) -> bool {
        let address = vpn.start_addr().0;
        let max_bytes = limit.min(STACK_CAPACITY).next_multiple_of(PAGE_SIZE);
        let floor = STACK_TOP.saturating_sub(max_bytes);
        address >= floor && address < STACK_TOP && self.index(vpn).is_err()
    }

    fn ensure_stack_page_with_limit(&self, vpn: VirtPageNum, limit: usize) -> bool {
        if !self.is_growable_stack_page(vpn, limit) {
            return false;
        }
        let Err(at) = self.index(vpn) else {
            return false;
        };
        let Ok(frame) = PageFrame::zeroed() else {
            return false;
        };
        let flags = Flags::R | Flags::W;
        let mut pages = self.pages.borrow_mut();
        if pages.try_reserve(1).is_err() {
            return false;
        }
        if !self
            .table
            .borrow_mut()
            .map(vpn, frame.ppn(), frame.pte_flags(flags) | Flags::U)
        {
            return false;
        }
        pages.insert(
            at,
            Page {
                vpn,
                frame,
                flags,
                text_reloc: false,
            },
        );
        true
    }

    pub fn check(&self, addr: usize, len: usize, writable: bool) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= USER_END)
            .ok_or(EFAULT)?;
        let flags = if writable { Flags::W } else { Flags::R };
        let limit = self.stack_limit.get()[0];
        let pages = addr / PAGE_SIZE..end.div_ceil(PAGE_SIZE);
        // 第一阶段：只读预检整段区间，确认非栈页均合法后才按需补栈页，避免跨界非法区间产生副作用。
        let mut need_stack_growth = false;
        for n in pages.clone() {
            let vpn = VirtPageNum(n);
            match self.index(vpn) {
                Ok(i) => {
                    let list = self.pages.borrow();
                    if !list[i].flags.contains(flags) || !list[i].frame.present() {
                        return Err(EFAULT);
                    }
                }
                Err(_) if self.is_growable_stack_page(vpn, limit) => {
                    need_stack_growth = true;
                }
                Err(_) => return Err(EFAULT),
            }
        }
        if need_stack_growth {
            for n in pages.clone() {
                let vpn = VirtPageNum(n);
                if self.index(vpn).is_err() && !self.ensure_stack_page_with_limit(vpn, limit) {
                    return Err(EFAULT);
                }
            }
        }
        // 文件偏移、管道数据和新描述符在用户缓冲区可写后才能交付。
        if writable {
            for n in pages {
                self.resolve_write(VirtPageNum(n))?;
            }
        }
        Ok(())
    }

    /// 校验 `[addr, addr + len)` 内所有页均已映射（含 `PROT_NONE`），不触发扩栈，用于 `mlock`/`munlock`。
    pub fn check_mapped(&self, addr: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= USER_END)
            .ok_or(ENOMEM)?;
        let start = addr & !(PAGE_SIZE - 1);
        for n in start / PAGE_SIZE..end.div_ceil(PAGE_SIZE) {
            if self.index(VirtPageNum(n)).is_err() {
                return Err(ENOMEM);
            }
        }
        Ok(())
    }

    pub fn finish_relocation(&mut self, address: usize) -> bool {
        let vpn = VirtAddr(address).floor();
        let Some(at) = self.relocation_pages.iter().position(|v| *v == vpn) else {
            return false;
        };
        self.relocation_pages.swap_remove(at);
        let i = self.index(vpn).expect("staged ELF page missing");
        let page = &mut self.pages.get_mut()[i];
        page.flags = Flags::R | Flags::X;
        assert!(
            self.table
                .get_mut()
                .map(vpn, page.frame.ppn(), page.flags | Flags::U)
        );
        // 解释器刚写过数据/重定位，重新取指前保证本 hart I/D 可见。
        crate::hal::sync_instruction_cache();
        true
    }

    pub fn read(&self, addr: usize, dst: &mut [u8]) -> Result<()> {
        self.check(addr, dst.len(), false)?;
        self.table
            .borrow()
            .copy_from_user(addr, dst)
            .map_err(|_| EFAULT)
    }

    pub fn write(&self, addr: usize, src: &[u8]) -> Result<()> {
        self.check(addr, src.len(), true)?;
        self.table
            .borrow()
            .copy_to_user(addr, src)
            .map_err(|_| EFAULT)
    }

    fn resolve_write(&self, vpn: VirtPageNum) -> Result<bool> {
        let Some((_, flags)) = self.table.borrow().translate_va(vpn.start_addr()) else {
            return Ok(false);
        };
        if flags.contains(Flags::W) {
            return Ok(false);
        }
        let idx = self.index(vpn).map_err(|_| EFAULT)?;
        let pages = self.pages.borrow();
        let p = &pages[idx];
        if !p.flags.contains(Flags::W) || !p.frame.present() {
            return Ok(false);
        }
        p.frame.make_private()?;
        assert!(
            self.table
                .borrow_mut()
                .map(vpn, p.frame.ppn(), p.flags | Flags::U)
        );
        Ok(true)
    }

    pub fn futex_key(&self, addr: usize, private: bool) -> Result<super::futex::Key> {
        use super::futex::Key;
        if !addr.is_multiple_of(4) {
            return Err(EINVAL);
        }
        self.check(addr, 4, false)?;
        let va = VirtAddr(addr);
        let idx = self.index(va.floor()).map_err(|_| EFAULT)?;
        let pages = self.pages.borrow();
        let page = &pages[idx];
        if !private {
            match &page.frame {
                PageFrame::Shared { page, .. } => {
                    return Ok(Key::File(page.clone(), va.page_offset()));
                }
                PageFrame::SharedAnon(frame) => {
                    return Ok(Key::Anonymous(frame.clone(), va.page_offset()));
                }
                _ => {}
            }
        }
        Ok(Key::Local(self as *const Self as usize, addr))
    }

    pub fn write_fault(&self, address: usize) -> bool {
        address < USER_END
            && self
                .resolve_write(VirtAddr(address).floor())
                .unwrap_or(false)
    }

    pub fn grow_stack(&mut self, address: usize, limit: usize) -> bool {
        self.ensure_stack_page_with_limit(VirtAddr(address).floor(), limit)
    }

    pub fn map_shared_frames(
        &mut self,
        hint: usize,
        fixed: bool,
        writable: bool,
        frames: &[Rc<FrameTracker>],
    ) -> Result<usize> {
        let len = frames.len().checked_mul(PAGE_SIZE).ok_or(ENOMEM)?;
        let prot = if writable { 3 } else { 1 };
        let options = if fixed {
            super::abi::MAP_SHARED | super::abi::MAP_FIXED_NOREPLACE
        } else {
            super::abi::MAP_SHARED
        };
        let (range, flags) = self.mapping_range(hint, len, prot, options)?;
        let start = range.start;
        self.pages
            .get_mut()
            .try_reserve(frames.len())
            .map_err(|_| ENOMEM)?;
        for (i, frame) in frames.iter().enumerate() {
            let vpn = VirtAddr(start + i * PAGE_SIZE).floor();
            if let Err(e) = self.insert_frame(vpn, flags, PageFrame::SharedAnon(frame.clone())) {
                self.release(start..start + i * PAGE_SIZE);
                self.prune_range(start..start + (i + 1) * PAGE_SIZE);
                return Err(e);
            }
        }
        Ok(start)
    }

    pub fn take_detached_shm(&mut self) -> Vec<i32> {
        core::mem::take(&mut self.detached_shm)
    }

    pub fn record_shm_attach(&mut self, start: usize, len: usize, shmid: i32) {
        self.shm_attachments.push(ShmAttachment {
            base: start,
            ranges: alloc::vec![start..start + len],
            shmid,
        });
    }

    pub fn take_shm_attach(&mut self, start: usize) -> Option<(Vec<Range<usize>>, i32)> {
        let pos = self
            .shm_attachments
            .iter()
            .position(|att| att.base == start)?;
        let att = self.shm_attachments.swap_remove(pos);
        Some((att.ranges, att.shmid))
    }

    pub fn unmap_shm_ranges(&mut self, ranges: &[Range<usize>]) {
        for r in ranges {
            self.release(r.clone());
            self.prune_range(r.clone());
        }
    }

    pub fn shm_attached_ids(&self) -> Vec<i32> {
        self.shm_attachments.iter().map(|att| att.shmid).collect()
    }

    pub fn drain_shm_attachments(&mut self) -> Vec<i32> {
        core::mem::take(&mut self.shm_attachments)
            .into_iter()
            .map(|att| att.shmid)
            .collect()
    }

    pub fn string(&self, addr: usize, limit: usize) -> Result<String> {
        String::from_utf8(self.c_bytes(addr, limit)?).map_err(|_| EINVAL)
    }

    fn c_bytes(&self, addr: usize, limit: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut buf = [0u8; 128];
        while bytes.len() < limit {
            let at = addr.checked_add(bytes.len()).ok_or(EFAULT)?;
            let count = (limit - bytes.len())
                .min(PAGE_SIZE - VirtAddr(at).page_offset())
                .min(buf.len());
            self.read(at, &mut buf[..count])?;
            if let Some(n) = buf[..count].iter().position(|b| *b == 0) {
                bytes.extend_from_slice(&buf[..n]);
                return Ok(bytes);
            }
            bytes.extend_from_slice(&buf[..count]);
        }
        Err(ENAMETOOLONG)
    }

    pub fn strings(&self, base: usize, budget: &mut usize) -> Result<Vec<Vec<u8>>> {
        let mut values = Vec::new();
        if base == 0 {
            return Ok(values);
        }
        let mut at = base;
        loop {
            let mut ptr = [0; 8];
            self.read(at, &mut ptr)?;
            let addr = usize::from_le_bytes(ptr);
            if addr == 0 {
                return Ok(values);
            }
            let text = self
                .c_bytes(addr, ARG_MAX.saturating_sub(*budget))
                .map_err(|e| if e == ENAMETOOLONG { E2BIG } else { e })?;
            *budget += text.len() + 9;
            if *budget > ARG_MAX {
                return Err(E2BIG);
            }
            values.push(text);
            at = at.checked_add(8).ok_or(EFAULT)?;
        }
    }

    fn allocate(&mut self, range: Range<usize>, flags: Flags) -> Result<()> {
        let first = range.start / PAGE_SIZE;
        let end = range.end.div_ceil(PAGE_SIZE);
        if end - first > mm::available_frames() {
            return Err(ENOMEM);
        }
        self.pages
            .get_mut()
            .try_reserve(end - first)
            .map_err(|_| ENOMEM)?;
        for n in first..end {
            if let Err(e) = self.insert(VirtPageNum(n), flags) {
                self.release(first * PAGE_SIZE..n * PAGE_SIZE);
                self.prune_range(first * PAGE_SIZE..(n + 1) * PAGE_SIZE);
                return Err(e);
            }
        }
        Ok(())
    }

    fn prune_range(&mut self, range: Range<usize>) {
        // 每个叶表覆盖 512 页。无效 PTE 也可能是保留给 PROT_NONE / EOF 的逻辑映射。
        if range.is_empty() {
            return;
        }
        for block in
            (range.start / PAGE_SIZE / 512)..=(range.end.saturating_sub(1) / PAGE_SIZE / 512)
        {
            let first = block * 512;
            let pages = self.pages.get_mut();
            let at = pages.partition_point(|p| p.vpn.0 < first);
            if pages.get(at).is_none_or(|p| p.vpn.0 >= first + 512) {
                self.table.get_mut().prune_user_path(VirtPageNum(first));
            }
        }
    }

    fn trim_shm_attachments(&mut self, range: Range<usize>) {
        let mut idx = 0;
        while idx < self.shm_attachments.len() {
            let att = &mut self.shm_attachments[idx];
            let mut next = Vec::new();
            for r in att.ranges.drain(..) {
                if r.end <= range.start || r.start >= range.end {
                    next.push(r);
                } else {
                    if r.start < range.start {
                        next.push(r.start..range.start);
                    }
                    if range.end < r.end {
                        next.push(range.end..r.end);
                    }
                }
            }
            if next.is_empty() {
                let removed = self.shm_attachments.swap_remove(idx);
                self.detached_shm.push(removed.shmid);
            } else {
                att.ranges = next;
                idx += 1;
            }
        }
    }

    fn release(&mut self, range: Range<usize>) {
        self.relocation_pages
            .retain(|vpn| !range.contains(&vpn.start_addr().0));
        self.trim_shm_attachments(range.clone());
        let pages = self.pages.get_mut();
        let lo = pages.partition_point(|p| p.vpn.0 < range.start / PAGE_SIZE);
        let hi = pages.partition_point(|p| p.vpn.0 < range.end.div_ceil(PAGE_SIZE));
        for p in pages.drain(lo..hi) {
            if self
                .table
                .get_mut()
                .translate_va(p.vpn.start_addr())
                .is_some()
            {
                assert!(self.table.get_mut().unmap(p.vpn));
            }
        }
    }

    pub fn brk(&mut self, requested: usize) -> usize {
        if (self.heap_base..MMAP_END).contains(&requested) {
            let old = self.brk.next_multiple_of(PAGE_SIZE);
            let new = requested.next_multiple_of(PAGE_SIZE);
            if new < old {
                self.release(new..old);
                self.prune_range(new..old);
            }
            if new <= old || self.allocate(old..new, Flags::R | Flags::W).is_ok() {
                self.brk = requested;
            }
        }
        self.brk
    }

    fn mapping_range(
        &self,
        hint: usize,
        len: usize,
        prot: usize,
        options: usize,
    ) -> Result<(Range<usize>, Flags)> {
        if prot & 6 == 6 {
            return Err(EACCES);
        }
        if len == 0 || prot & !7 != 0 {
            return Err(EINVAL);
        }
        let len = len.checked_next_multiple_of(PAGE_SIZE).ok_or(ENOMEM)?;
        let floor = self.brk.next_multiple_of(PAGE_SIZE);
        let free = |lo: usize, hi: usize| {
            !self
                .pages
                .borrow()
                .iter()
                .any(|p| (lo..hi).contains(&p.vpn.start_addr().0))
        };
        let fixed = options & (super::abi::MAP_FIXED | super::abi::MAP_FIXED_NOREPLACE) != 0;
        if fixed
            && (!hint.is_multiple_of(PAGE_SIZE)
                || hint < USER_MIN
                || hint.checked_add(len).is_none_or(|end| end > SIGNAL_RETURN))
        {
            return Err(EINVAL);
        }
        if options & super::abi::MAP_FIXED_NOREPLACE != 0 && !free(hint, hint + len) {
            return Err(EEXIST);
        }
        let hint = hint & !(PAGE_SIZE - 1);
        let mut top = MMAP_END;
        let addr = if fixed
            || hint >= floor
                && hint
                    .checked_add(len)
                    .is_some_and(|end| end <= top && free(hint, end))
        {
            hint
        } else {
            for p in self.pages.borrow().iter().rev() {
                let at = p.vpn.start_addr().0;
                if at >= top {
                    continue;
                }
                if at < floor || top - (at + PAGE_SIZE) >= len {
                    break;
                }
                top = at;
            }
            top.checked_sub(len)
                .filter(|lo| *lo >= floor)
                .ok_or(ENOMEM)?
        };
        let mut flags = Flags::empty();
        if prot & 3 != 0 {
            flags |= Flags::R;
        }
        if prot & 2 != 0 {
            flags |= Flags::W;
        }
        if prot & 4 != 0 {
            flags |= Flags::X;
        }
        Ok((addr..addr + len, flags))
    }

    pub fn mmap(
        &mut self,
        maps: &FileMappings,
        file: Option<&Arc<OpenFileDescription>>,
        args: [usize; 6],
    ) -> Result<usize> {
        use super::abi::*;
        let [hint, len, prot, options, _, offset] = args;
        let shared = options & MAP_TYPE == MAP_SHARED;
        if (!shared && options & MAP_TYPE != MAP_PRIVATE)
            || options
                & !(MAP_TYPE
                    | MAP_FIXED
                    | MAP_FIXED_NOREPLACE
                    | MAP_DENYWRITE
                    | MAP_ANONYMOUS
                    | MAP_STACK
                    | MAP_NORESERVE)
                != 0
        {
            return Err(EOPNOTSUPP);
        }
        let (range, flags) = self.mapping_range(hint, len, prot, options)?;
        let (size, may_write) = if let Some(f) = file {
            if !offset.is_multiple_of(PAGE_SIZE)
                || offset
                    .checked_add(range.len())
                    .is_none_or(|n| n > i64::MAX as usize)
            {
                return Err(EINVAL);
            }
            if f.kind() != NodeKind::RegularFile {
                return Err(ENODEV);
            }
            let may_write = f.flags().contains(OpenFlags::RDWR);
            if f.flags().contains(OpenFlags::WRONLY) || (shared && prot & 2 != 0 && !may_write) {
                return Err(EACCES);
            }
            (f.stat().map_err(FsError::to_errno)?.size, may_write)
        } else {
            (0, false)
        };
        let start = range.start;
        let count = range.len() / PAGE_SIZE;
        if count > mm::available_frames() && file.is_none() {
            return Err(ENOMEM);
        }
        let mut staged = Vec::new();
        staged.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        self.pages
            .get_mut()
            .try_reserve(count)
            .map_err(|_| ENOMEM)?;
        for addr in range.clone().step_by(PAGE_SIZE) {
            let vpn = VirtAddr(addr).floor();
            let frame = if let Some(f) = file {
                let page = maps.acquire(f, (offset + (addr - start)) as u64, size)?;
                if shared {
                    PageFrame::Shared { page, may_write }
                } else {
                    PageFrame::FilePrivate {
                        page,
                        copy: RefCell::default(),
                    }
                }
            } else if shared {
                PageFrame::SharedAnon(Rc::new(mm::alloc_frame().ok_or(ENOMEM)?))
            } else {
                PageFrame::zeroed()?
            };
            staged.push(Page {
                vpn,
                flags,
                frame,
                text_reloc: false,
            });
        }
        // 页帧、Vec 容量和中间页表已经就绪。即使前面的分配或写回失败，旧映射仍在。
        self.sync_range(start, range.len(), true)?;
        for page in &staged {
            if !self.table.get_mut().prepare_user_leaf(page.vpn) {
                self.prune_range(start..page.vpn.start_addr().0 + PAGE_SIZE);
                return Err(ENOMEM);
            }
        }
        self.release(range);
        let at = self
            .pages
            .get_mut()
            .partition_point(|p| p.vpn.start_addr().0 < start);
        for p in &staged {
            if !flags.is_empty() && p.frame.present() {
                assert!(self.table.get_mut().map(
                    p.vpn,
                    p.frame.ppn(),
                    p.frame.pte_flags(flags) | Flags::U
                ));
            }
        }
        self.pages.get_mut().splice(at..at, staged);
        if flags.contains(Flags::X) {
            crate::hal::sync_instruction_cache();
        }
        Ok(start)
    }

    /// 截断/增长会改变 EOF 后整页的可访问性。在本地址空间重新进入用户态前更新 PTE。
    pub fn refresh_files(&mut self, revision: u64) {
        if revision == self.file_revision {
            return;
        }
        for p in self.pages.get_mut().iter() {
            if let PageFrame::Shared { page, .. } | PageFrame::FilePrivate { page, .. } = &p.frame {
                let want = page.present() && !p.flags.is_empty();
                let mapped = self
                    .table
                    .get_mut()
                    .translate_va(p.vpn.start_addr())
                    .is_some();
                if want && !mapped {
                    assert!(self.table.get_mut().map(
                        p.vpn,
                        p.frame.ppn(),
                        p.frame.pte_flags(p.flags) | Flags::U
                    ));
                }
                if !want && mapped {
                    assert!(self.table.get_mut().unmap(p.vpn));
                }
            }
        }
        self.file_revision = revision;
    }

    pub fn past_file_end(&self, address: usize) -> bool {
        self.index(VirtAddr(address).floor())
            .is_ok_and(|i| !self.pages.borrow()[i].frame.present())
    }

    pub fn sync_range(&self, addr: usize, len: usize, holes_ok: bool) -> Result<()> {
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= USER_END)
            .ok_or(EINVAL)?;
        if !addr.is_multiple_of(PAGE_SIZE) {
            return Err(EINVAL);
        }
        let first = addr / PAGE_SIZE;
        let last = end.div_ceil(PAGE_SIZE);
        let pages = self.pages.borrow();
        let lo = pages.partition_point(|p| p.vpn.0 < first);
        let hi = pages.partition_point(|p| p.vpn.0 < last);
        if !holes_ok && hi - lo != last - first {
            return Err(ENOMEM);
        }
        for p in &pages[lo..hi] {
            if let PageFrame::Shared { page, .. } = &p.frame {
                page.flush()?;
            }
        }
        Ok(())
    }

    pub fn munmap(&mut self, addr: usize, len: usize) -> Result<()> {
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= USER_END)
            .ok_or(EINVAL)?;
        if !addr.is_multiple_of(PAGE_SIZE) || len == 0 {
            return Err(EINVAL);
        }
        self.sync_range(addr, len, true)?;
        self.release(addr..end);
        self.prune_range(addr..end);
        Ok(())
    }

    pub fn madvise_dontneed(&mut self, addr: usize, len: usize) -> Result<()> {
        self.check_mapped(addr, len)?;
        if len == 0 {
            return Ok(());
        }
        let end = addr + len;
        let first = addr / PAGE_SIZE;
        let last = end.div_ceil(PAGE_SIZE);
        for n in first..last {
            let vpn = VirtPageNum(n);
            let i = self.index(vpn).map_err(|_| ENOMEM)?;
            let is_private = matches!(self.pages.get_mut()[i].frame, PageFrame::Private(_));
            if is_private {
                let fresh = PageFrame::zeroed()?;
                let page = &mut self.pages.get_mut()[i];
                page.frame = fresh;
                if !page.flags.is_empty() {
                    assert!(self.table.get_mut().map(
                        vpn,
                        page.frame.ppn(),
                        page.frame.pte_flags(page.flags) | Flags::U
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn mremap(
        &mut self,
        old_addr: usize,
        old_size: usize,
        new_size: usize,
        flags: usize,
        new_addr: usize,
    ) -> Result<usize> {
        const MREMAP_MAYMOVE: usize = 1;
        const MREMAP_FIXED: usize = 2;
        if !old_addr.is_multiple_of(PAGE_SIZE)
            || old_size == 0
            || new_size == 0
            || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0
            || (flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0)
        {
            return Err(EINVAL);
        }
        let old_len = old_size.checked_next_multiple_of(PAGE_SIZE).ok_or(ENOMEM)?;
        let new_len = new_size.checked_next_multiple_of(PAGE_SIZE).ok_or(ENOMEM)?;
        let old_end = old_addr
            .checked_add(old_len)
            .filter(|v| *v <= USER_END)
            .ok_or(EFAULT)?;
        let old_first = old_addr / PAGE_SIZE;
        let old_last = old_end / PAGE_SIZE;
        let old_count = old_last - old_first;
        let new_count = new_len / PAGE_SIZE;
        // 校验旧区间完整映射并读取末尾页权限作为扩展页权限。
        let mut tail_flags = Flags::R | Flags::W;
        for n in old_first..old_last {
            let i = self.index(VirtPageNum(n)).map_err(|_| EFAULT)?;
            tail_flags = self.pages.borrow()[i].flags;
        }
        let fixed = flags & MREMAP_FIXED != 0;
        if !fixed && new_len <= old_len {
            if new_len < old_len {
                self.sync_range(old_addr + new_len, old_len - new_len, true)?;
                self.release(old_addr + new_len..old_end);
                self.prune_range(old_addr + new_len..old_end);
            }
            return Ok(old_addr);
        }
        if !fixed && new_len > old_len {
            let grow_end = old_addr.checked_add(new_len);
            let can_grow_in_place = grow_end.is_some_and(|ge| {
                ge <= MMAP_END
                    && !self
                        .pages
                        .borrow()
                        .iter()
                        .any(|p| (old_end..ge).contains(&p.vpn.start_addr().0))
            });
            if can_grow_in_place {
                self.allocate(old_end..old_addr + new_len, tail_flags)?;
                return Ok(old_addr);
            }
            if flags & MREMAP_MAYMOVE == 0 {
                return Err(ENOMEM);
            }
        }
        let dst_start = if fixed {
            if !new_addr.is_multiple_of(PAGE_SIZE)
                || new_addr < USER_MIN
                || new_addr
                    .checked_add(new_len)
                    .is_none_or(|e| e > SIGNAL_RETURN)
            {
                return Err(EINVAL);
            }
            let dst_end = new_addr + new_len;
            if old_addr < dst_end && new_addr < old_end {
                return Err(EINVAL);
            }
            new_addr
        } else {
            let (range, _) = self.mapping_range(
                0,
                new_len,
                1,
                super::abi::MAP_PRIVATE | super::abi::MAP_ANONYMOUS,
            )?;
            range.start
        };
        let keep = old_count.min(new_count);
        let extra = new_count.saturating_sub(old_count);
        if extra > mm::available_frames() {
            return Err(ENOMEM);
        }
        let mut extra_frames = Vec::new();
        extra_frames.try_reserve_exact(extra).map_err(|_| ENOMEM)?;
        for _ in 0..extra {
            extra_frames.push(PageFrame::zeroed()?);
        }
        let mut moved = Vec::new();
        moved.try_reserve_exact(new_count).map_err(|_| ENOMEM)?;
        self.pages
            .get_mut()
            .try_reserve(new_count)
            .map_err(|_| ENOMEM)?;
        // 参照 mmap 顺序：先完成旧尾部与固定目标区间的共享页写回，再分配目标叶表。
        let keep_end = old_addr + keep * PAGE_SIZE;
        if keep_end < old_end {
            self.sync_range(keep_end, old_end - keep_end, true)?;
        }
        if fixed {
            self.sync_range(dst_start, new_len, true)?;
        }
        for i in 0..new_count {
            let vpn = VirtAddr(dst_start + i * PAGE_SIZE).floor();
            if !self.table.get_mut().prepare_user_leaf(vpn) {
                self.prune_range(dst_start..dst_start + (i + 1) * PAGE_SIZE);
                return Err(ENOMEM);
            }
        }
        if fixed {
            self.release(dst_start..dst_start + new_len);
        }
        // 仅裁剪被截断的旧尾部，将保留区间内的 SHM 附着记录与待重定位页平移至 dst_start。
        if keep_end < old_end {
            self.relocation_pages
                .retain(|vpn| !(keep_end..old_end).contains(&vpn.start_addr().0));
            self.trim_shm_attachments(keep_end..old_end);
        }
        for vpn in &mut self.relocation_pages {
            let va = vpn.start_addr().0;
            if (old_addr..keep_end).contains(&va) {
                *vpn = VirtAddr(dst_start + (va - old_addr)).floor();
            }
        }
        for att in &mut self.shm_attachments {
            if (old_addr..keep_end).contains(&att.base) {
                att.base = dst_start + (att.base - old_addr);
            }
            let mut next = Vec::new();
            for r in att.ranges.drain(..) {
                if r.end <= old_addr || r.start >= keep_end {
                    next.push(r);
                } else {
                    if r.start < old_addr {
                        next.push(r.start..old_addr);
                    }
                    let lo = r.start.max(old_addr);
                    let hi = r.end.min(keep_end);
                    next.push(dst_start + (lo - old_addr)..dst_start + (hi - old_addr));
                    if r.end > keep_end {
                        next.push(keep_end..r.end);
                    }
                }
            }
            att.ranges = next;
        }
        // 从旧区间无拷贝迁出页对象并解除旧 PTE 映射。
        let lo = self
            .pages
            .get_mut()
            .partition_point(|p| p.vpn.0 < old_first);
        let hi = self.pages.get_mut().partition_point(|p| p.vpn.0 < old_last);
        let drained: Vec<Page> = self.pages.get_mut().drain(lo..hi).collect();
        let mut any_exec = false;
        for (i, mut p) in drained.into_iter().enumerate() {
            if self
                .table
                .get_mut()
                .translate_va(p.vpn.start_addr())
                .is_some()
            {
                assert!(self.table.get_mut().unmap(p.vpn));
            }
            if i < keep {
                let new_vpn = VirtAddr(dst_start + i * PAGE_SIZE).floor();
                p.vpn = new_vpn;
                any_exec |= p.flags.contains(Flags::X);
                moved.push(p);
            }
        }
        for (j, frame) in extra_frames.into_iter().enumerate() {
            let new_vpn = VirtAddr(dst_start + (keep + j) * PAGE_SIZE).floor();
            any_exec |= tail_flags.contains(Flags::X);
            moved.push(Page {
                vpn: new_vpn,
                frame,
                flags: tail_flags,
                text_reloc: false,
            });
        }
        for p in &moved {
            if !p.flags.is_empty() && p.frame.present() {
                assert!(self.table.get_mut().map(
                    p.vpn,
                    p.frame.ppn(),
                    p.frame.pte_flags(p.flags) | Flags::U
                ));
            }
        }
        let at = self
            .pages
            .get_mut()
            .partition_point(|p| p.vpn.start_addr().0 < dst_start);
        self.pages.get_mut().splice(at..at, moved);
        self.prune_range(old_addr..old_end);
        if any_exec {
            crate::hal::sync_instruction_cache();
        }
        Ok(dst_start)
    }

    pub fn protect(&mut self, addr: usize, len: usize, prot: usize) -> Result<()> {
        let text_reloc = prot & 6 == 6;
        if !addr.is_multiple_of(PAGE_SIZE) || prot & !7 != 0 {
            return Err(EINVAL);
        }
        let end = addr
            .checked_add(len)
            .filter(|v| *v <= USER_END)
            .ok_or(ENOMEM)?;
        let range = addr / PAGE_SIZE..end.div_ceil(PAGE_SIZE);
        for n in range.clone() {
            let i = self.index(VirtPageNum(n)).map_err(|_| ENOMEM)?;
            let pages = self.pages.borrow();
            if text_reloc && !pages[i].text_reloc {
                return Err(EACCES);
            }
            if prot & 2 != 0
                && matches!(
                    pages[i].frame,
                    PageFrame::Shared {
                        may_write: false,
                        ..
                    }
                )
            {
                return Err(EACCES);
            }
        }
        if text_reloc {
            self.relocation_pages
                .try_reserve(range.len())
                .map_err(|_| ENOMEM)?;
        }
        self.relocation_pages.retain(|vpn| !range.contains(&vpn.0));
        let mut flags = Flags::empty();
        if prot & 3 != 0 {
            flags |= Flags::R;
        }
        if prot & 2 != 0 {
            flags |= Flags::W;
        }
        if prot & 4 != 0 && !text_reloc {
            flags |= Flags::X;
        }
        for n in range {
            if text_reloc {
                self.relocation_pages.push(VirtPageNum(n));
            }
            let i = self.index(VirtPageNum(n)).map_err(|_| ENOMEM)?;
            let page = &mut self.pages.get_mut()[i];
            if flags.is_empty() || !page.frame.present() {
                if self
                    .table
                    .get_mut()
                    .translate_va(page.vpn.start_addr())
                    .is_some()
                {
                    assert!(self.table.get_mut().unmap(page.vpn));
                }
            } else {
                assert!(self.table.get_mut().map(
                    page.vpn,
                    page.frame.ppn(),
                    page.frame.pte_flags(flags) | Flags::U
                ));
            }
            page.flags = flags;
        }
        if flags.contains(Flags::X) {
            crate::hal::sync_instruction_cache();
        }
        Ok(())
    }
}

/// 在 QEMU 的实际页帧分配器和 Sv39 页表上核对私有槽位、写时复制及回收。
pub(super) fn check_user_memory() -> Result<()> {
    let before = mm::available_frames();
    {
        let mut parent = Memory::empty()?;
        let flags = Flags::R | Flags::W;
        let empty = mm::available_frames();
        assert_eq!(parent.insert(VirtPageNum(1), flags), Err(EINVAL));
        assert_eq!(empty, mm::available_frames());
        let start = USER_MIN;
        let end = start + 32 * PAGE_SIZE;
        parent.allocate(start..end, flags)?;
        let leaf = |m: &Memory, addr| {
            m.table
                .borrow()
                .translate_va(VirtAddr(addr))
                .expect("mapped page")
        };
        assert!(leaf(&parent, start).1.contains(Flags::U | Flags::W));
        assert!(
            !leaf(&parent, mm::kernel_root_ppn().start_addr().0)
                .1
                .contains(Flags::U)
        );
        let source = leaf(&parent, start).0;
        let before_fork = mm::available_frames();
        let mut child = parent.fork()?;
        // 一个根、一个中间表、一个叶表。32 个数据页此时都没有拷贝。
        assert_eq!(before_fork - mm::available_frames(), 3);
        for m in [&parent, &child] {
            let (pa, f) = leaf(m, start);
            assert_eq!(pa, source);
            assert!(f.contains(Flags::U) && !f.contains(Flags::W));
        }
        let before_write = mm::available_frames();
        child.check(start, 1, true)?;
        assert_eq!(before_write - mm::available_frames(), 1);
        let prepared = mm::available_frames();
        child.write(start, &[42])?;
        assert_eq!(mm::available_frames(), prepared);
        assert_ne!(leaf(&child, start).0, source);
        assert_eq!(
            leaf(&child, start + PAGE_SIZE).0,
            leaf(&parent, start + PAGE_SIZE).0
        );
        let mut byte = [1];
        parent.read(start, &mut byte)?;
        assert_eq!(byte, [0]);
        child.munmap(start, end - start)?;
        drop(child);
        assert_eq!(mm::available_frames(), before_fork);
        parent.write(start, &[17])?;
        assert_eq!(leaf(&parent, start).0, source);
        parent.munmap(start, end - start)?;
        assert_eq!(mm::available_frames(), empty);
    }
    assert_eq!(mm::available_frames(), before);
    crate::hal::console_write(
        "mm: user/kernel U bits, 32 shared COW pages, one private copy and reclamation PASS\n",
    );
    Ok(())
}
