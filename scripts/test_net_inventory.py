"""net_inventory 的 ELF 解析回归。

重点是 ELF32：`Elf32_Dyn` 只有 8 字节，步长如果沿用 ELF64 的 16 字节，
就会跳过奇数下标的 DT_NEEDED。
"""
import pathlib
import struct
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import net_inventory


def build_elf(is64: bool, needed: str = "libc.so.6") -> bytes:
    """拼一个最小 ELF：一个 PT_LOAD 覆盖字符串表，一个 PT_DYNAMIC 指向 DT_STRTAB/DT_NEEDED。"""
    string_table = b"\0" + needed.encode() + b"\0"
    needs_offset = 1

    if is64:
        phoff = 64
        phsize = 56
        payload_offset = phoff + 2 * phsize
        strtab_vaddr = 0x400000 + payload_offset
        # DT_NEEDED 故意放在奇数下标：步长若按 16 字节跳，会整块跳过往后读，
        # 这正是评审指出的 ELF32 问题。
        dyn = [
            (5, strtab_vaddr),      # DT_STRTAB
            (10, len(string_table)),  # DT_STRSZ
            (4, 0),                 # DT_HASH
            (1, needs_offset),      # DT_NEEDED
            (0, 0),
        ]
        dynamic = b"".join(struct.pack("<qQ", tag, value) for tag, value in dyn)
        dyn_offset = payload_offset + len(string_table)
        load = struct.pack("<IIQQQQQQ", 1, 5, payload_offset, strtab_vaddr,
                           strtab_vaddr, len(string_table) + len(dynamic), len(string_table) + len(dynamic), 0x1000)
        dyn_ph = struct.pack("<IIQQQQQQ", 2, 6, dyn_offset, 0, 0,
                             len(dynamic), len(dynamic), 8)
        header = struct.pack(
            "<4sBBBBB7sHHIQQQIHHHHHH",
            b"\x7fELF", 2, 1, 1, 0, 0, b"\0" * 7,
            3, 243, 1,
            0x400000 + payload_offset, phoff, 0,
            0, phoff, phsize, 2, 64, 0, 0,
        )
    else:
        phoff = 52
        phsize = 32
        payload_offset = phoff + 2 * phsize
        strtab_vaddr = 0x400000 + payload_offset
        dyn = [
            (5, strtab_vaddr),
            (10, len(string_table)),
            (4, 0),
            (1, needs_offset),
            (0, 0),
        ]
        # Elf32_Dyn：d_tag 4 字节 + d_un 4 字节。
        dynamic = b"".join(struct.pack("<iI", tag, value) for tag, value in dyn)
        dyn_offset = payload_offset + len(string_table)
        load = struct.pack("<IIIIIIII", 1, payload_offset, strtab_vaddr, strtab_vaddr,
                           len(string_table) + len(dynamic),
                           len(string_table) + len(dynamic), 5, 0x1000)
        dyn_ph = struct.pack("<IIIIIIII", 2, dyn_offset, 0, 0, len(dynamic),
                             len(dynamic), 6, 4)
        header = struct.pack(
            "<4sBBBBB7sHHIIIIIHHHHHH",
            b"\x7fELF", 1, 1, 1, 0, 0, b"\0" * 7,
            3, 243, 1,
            0x400000 + payload_offset, phoff, 0, 0,
            phoff, phsize, 2, 40, 0, 0,
        )

    body = header.ljust(phoff, b"\0") + load + dyn_ph
    body = body.ljust(payload_offset, b"\0") + string_table + dynamic
    return body


class ElfIdentityTests(unittest.TestCase):
    def test_header_and_program_table_bounds(self):
        for is64, size in ((False, 52), (True, 64)):
            with self.subTest(is64=is64):
                data = bytearray(build_elf(is64))
                self.assertIsNone(net_inventory.elf_identity(data[:size]))
                struct.pack_into("<H", data, size - 10, 2)  # e_phentsize
                self.assertIsNone(net_inventory.elf_identity(data))
                struct.pack_into("<H", data, size - 8, 0)  # e_phnum
                self.assertIsNotNone(net_inventory.elf_identity(data[:size]))
                self.assertIsNone(net_inventory.elf_identity(data[:size - 1]))

    def test_elf32_dynamic_entries_are_eight_bytes(self):
        elf = net_inventory.elf_identity(build_elf(is64=False))
        self.assertIsNotNone(elf)
        self.assertEqual(elf["bits"], "ELF32")
        self.assertEqual(elf["needed"], ["libc.so.6"])

    def test_elf64_dynamic_entries_are_sixteen_bytes(self):
        elf = net_inventory.elf_identity(build_elf(is64=True))
        self.assertIsNotNone(elf)
        self.assertEqual(elf["bits"], "ELF64")
        self.assertEqual(elf["needed"], ["libc.so.6"])

    def test_needed_beyond_string_table_is_dropped(self):
        # 把 DT_NEEDED 的偏移指到字符串表之外，不能把文件尾部当名字切出来。
        data = bytearray(build_elf(is64=False))
        dyn_offset = 52 + 2 * 32 + len(b"\0libc.so.6\0")
        struct.pack_into("<iI", data, dyn_offset + 3 * 8, 1, 0xFF)
        elf = net_inventory.elf_identity(bytes(data))
        self.assertEqual(elf["needed"], [])


if __name__ == "__main__":
    unittest.main()
