//! ELF64 文件头和段表由 elf crate 解析，段数据直接从 VFS 读入目标页。
use super::{error::*, files::Executable};
use alloc::vec::Vec;
use elf::{
    abi,
    endian::LittleEndian,
    file::{Class, FileHeader, parse_ident},
    parse::ParseAt,
    section::{SectionHeader, SectionHeaderTable},
    segment::{ProgramHeader, SegmentTable},
};

pub(super) struct Headers {
    pub ehdr: FileHeader<LittleEndian>,
    programs: Vec<u8>,
    sections: Option<Vec<u8>>,
}

impl Headers {
    pub fn read(file: &Executable) -> Result<Self> {
        let mut bytes = [0; 64];
        file.read_exact_at(0, &mut bytes)?;
        let ident = parse_ident::<LittleEndian>(&bytes[..16]).map_err(|_| ENOEXEC)?;
        if ident.1 != Class::ELF64 {
            return Err(ENOEXEC);
        }
        let ehdr = FileHeader::parse_tail(ident, &bytes[16..]).map_err(|_| ENOEXEC)?;
        if ehdr.e_machine != crate::hal::ELF_MACHINE || ehdr.e_phoff == 0 {
            return Err(ENOEXEC);
        }

        let mut phnum = usize::from(ehdr.e_phnum);
        let mut shnum = usize::from(ehdr.e_shnum);
        // ELF 扩展编号将真实段数或节数保存在第零个节头。
        if ehdr.e_phnum == abi::PN_XNUM || (ehdr.e_shoff != 0 && shnum == 0) {
            if ehdr.e_shoff == 0 {
                return Err(ENOEXEC);
            }
            file.read_exact_at(ehdr.e_shoff, &mut bytes)?;
            let zero = SectionHeader::parse_at(LittleEndian, Class::ELF64, &mut 0, &bytes)
                .map_err(|_| ENOEXEC)?;
            if ehdr.e_phnum == abi::PN_XNUM {
                phnum = zero.sh_info as usize;
            }
            if shnum == 0 {
                shnum = usize::try_from(zero.sh_size).map_err(|_| ENOEXEC)?;
            }
        }

        let table_size = |entry: usize, count: usize| entry.checked_mul(count).ok_or(ENOEXEC);
        let entry = ProgramHeader::validate_entsize(ehdr.class, ehdr.e_phentsize.into())
            .map_err(|_| ENOEXEC)?;
        let programs = file.read_bytes(ehdr.e_phoff, table_size(entry, phnum)?)?;
        let mut sections = None;
        if ehdr.e_shoff != 0 {
            let entry = SectionHeader::validate_entsize(ehdr.class, ehdr.e_shentsize.into())
                .map_err(|_| ENOEXEC)?;
            let size = table_size(entry, shnum)?;
            file.check_range(ehdr.e_shoff, size)?;
            // 仅旧版将代码、数据放在同一个可写可执行段时需要节权限。
            let wx = abi::PF_W | abi::PF_X;
            if SegmentTable::new(LittleEndian, ehdr.class, &programs)
                .iter()
                .any(|h| h.p_type == abi::PT_LOAD && h.p_flags & wx == wx)
            {
                sections = Some(file.read_bytes(ehdr.e_shoff, size)?);
            }
        }
        Ok(Self {
            ehdr,
            programs,
            sections,
        })
    }

    pub fn segments(&self) -> SegmentTable<'_, LittleEndian> {
        SegmentTable::new(LittleEndian, self.ehdr.class, &self.programs)
    }

    pub fn text_relocations(&self, file: &Executable) -> Result<bool> {
        let Some(segment) = self.segments().iter().find(|s| s.p_type == abi::PT_DYNAMIC) else {
            return Ok(false);
        };
        file.check_range(
            segment.p_offset,
            usize::try_from(segment.p_filesz).map_err(|_| ENOEXEC)?,
        )?;
        for pos in (0..segment.p_filesz / 16).map(|i| segment.p_offset + i * 16) {
            let mut entry = [0; 16];
            file.read_exact_at(pos, &mut entry)?;
            let tag = i64::from_le_bytes(entry[..8].try_into().unwrap());
            let value = u64::from_le_bytes(entry[8..].try_into().unwrap());
            if tag == abi::DT_NULL {
                break;
            }
            if tag == abi::DT_TEXTREL || tag == abi::DT_FLAGS && value & abi::DF_TEXTREL as u64 != 0
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn section_headers(&self) -> Option<SectionHeaderTable<'_, LittleEndian>> {
        self.sections
            .as_deref()
            .map(|data| SectionHeaderTable::new(LittleEndian, self.ehdr.class, data))
    }
}
