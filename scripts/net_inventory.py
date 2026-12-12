"""只读清点比赛镜像里的 iperf / netperf 组：脚本哈希与二进制身份。

依赖 `ext4` 包（本次验证 ext4 1.4.1、Python 3.13.14）：`python -m pip install ext4==1.4.1`。
版本与用途登记在 `docs/references.md`。

用法（仓库根目录）：
    python scripts/net_inventory.py --image ../inputs/sdcard-rv.img [--json out.json]

不挂载、不写盘。镜像需是裸 ext4（无分区表），与官方 pre-2025 发布物一致。
"""
import argparse
import hashlib
import json
import struct
import sys
from pathlib import Path

GROUPS = {"musl": ("iperf_testcode.sh", "netperf_testcode.sh"), "glibc": ("iperf_testcode.sh", "netperf_testcode.sh")}
PROGRAMS = {"musl": ("iperf3", "netperf", "netserver"), "glibc": ("iperf3", "netperf", "netserver")}


def read_file(volume, path):
    inode = volume.inode_at(path)
    handle = inode.open()
    try:
        return handle.read()
    finally:
        handle.close()


def elf_identity(data):
    """返回 {bits, machine, interp, needed}；非 ELF 返回 None。

    ELF32 与 ELF64 的 program header 布局不同，先按 `EI_CLASS` 选一套解析，
    所有偏移都先核对不越过文件末尾，避免坏文件把切片静默截到 -1。
    """
    if len(data) < 6 or data[:4] != b"\x7fELF" or data[4] not in (1, 2) or data[5] != 1:
        return None
    is64 = data[4] == 2
    header_size = 64 if is64 else 52
    if len(data) < header_size:
        return None
    bits = "ELF64" if is64 else "ELF32"
    machine_id = struct.unpack_from("<H", data, 18)[0]
    machine = {243: "riscv", 62: "x86_64", 183: "aarch64"}.get(machine_id, f"machine={machine_id}")
    if is64:
        phoff = struct.unpack_from("<Q", data, 32)[0]
        phentsize = struct.unpack_from("<H", data, 54)[0]
        phnum = struct.unpack_from("<H", data, 56)[0]
        ph_min = 56
        off_offset, off_vaddr, off_filesz = 8, 16, 32
        fmt_off, fmt_size = "<Q", "<Q"
    else:
        phoff = struct.unpack_from("<I", data, 28)[0]
        phentsize = struct.unpack_from("<H", data, 42)[0]
        phnum = struct.unpack_from("<H", data, 44)[0]
        ph_min = 32
        off_offset, off_vaddr, off_filesz = 4, 8, 16
        fmt_off, fmt_size = "<I", "<I"
    if phnum and (phoff < header_size or phentsize < ph_min or phoff + phnum * phentsize > len(data)):
        return None
    interp = None
    dynamic = None
    loads = []
    for i in range(phnum):
        off = phoff + i * phentsize
        p_type = struct.unpack_from("<I", data, off)[0]
        p_offset = struct.unpack_from(fmt_off, data, off + off_offset)[0]
        p_vaddr = struct.unpack_from(fmt_off, data, off + off_vaddr)[0]
        p_filesz = struct.unpack_from(fmt_size, data, off + off_filesz)[0]
        # 段必须整段落在文件里，否则后半段解析都是垃圾。
        if p_offset + p_filesz > len(data):
            continue
        if p_type == 3:  # PT_INTERP
            end = data.find(b"\0", p_offset, p_offset + p_filesz)
            if end != -1:
                interp = data[p_offset:end].decode("utf-8", "replace")
        elif p_type == 2:  # PT_DYNAMIC
            dynamic = data[p_offset:p_offset + p_filesz]
        elif p_type == 1:  # PT_LOAD
            loads.append((p_vaddr, p_offset, p_filesz))
    needed = []
    if dynamic is not None:
        entries = []
        # ELF64 的 Elf64_Dyn 是 16 字节，ELF32 的 Elf32_Dyn 只有 8 字节，
        # 若按 16 字节读取 ELF32，将跳过所有奇数下标的条目。
        step = 16 if is64 else 8
        for i in range(0, len(dynamic) - step + 1, step):
            tag, value = struct.unpack_from("<qQ" if is64 else "<iI", dynamic, i)
            if tag == 0:
                break
            entries.append((tag, value))
        strtab = next((value for tag, value in entries if tag == 5), 0)
        strsize = next((value for tag, value in entries if tag == 10), 0)
        base = next(
            (offset + (strtab - vaddr) for vaddr, offset, size in loads if vaddr <= strtab < vaddr + size),
            None,
        )
        if base is not None and 0 <= base < len(data):
            limit = min(len(data), base + strsize) if strsize else len(data)
            for tag, value in entries:
                if tag != 1:
                    continue
                start = base + value
                if start >= limit:
                    continue
                end = data.find(b"\0", start, limit)
                if end == -1:
                    continue
                needed.append(data[start:end].decode("utf-8", "replace"))
    return {"bits": bits, "machine": machine, "interp": interp, "needed": needed}


def inventory(image):
    """按固定清单读镜像。缺失和读取失败分开记，和 tool_inventory.py 一致。"""
    from ext4 import Volume

    handle = open(image, "rb")
    try:
        volume = Volume(handle)
        report = {"image": str(image), "scripts": [], "programs": [], "errors": []}
        for section, groups in (("scripts", GROUPS), ("programs", PROGRAMS)):
            for libc, names in groups.items():
                for name in names:
                    path = f"/{libc}/{name}"
                    try:
                        data = read_file(volume, path)
                    except FileNotFoundError:
                        report["errors"].append({"path": path, "detail": "missing"})
                        continue
                    except Exception as error:
                        report["errors"].append(
                            {"path": path, "detail": f"{type(error).__name__}: {error}"}
                        )
                        continue
                    row = {
                        "path": path,
                        "size": len(data),
                        "sha256": hashlib.sha256(data).hexdigest(),
                    }
                    if section == "programs":
                        row["elf"] = elf_identity(data)
                    report[section].append(row)
        return report
    finally:
        handle.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path, required=True)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    try:
        report = inventory(args.image)
    except Exception as error:
        print(f"无法读取镜像 {args.image}：{type(error).__name__}: {error}", file=sys.stderr)
        return 1

    print(f"镜像：{args.image}")
    print("\n脚本")
    for row in report["scripts"]:
        print(f"  {row['path']:<28} {row['size']:>7}  {row['sha256']}")

    print("\n程序")
    for row in report["programs"]:
        elf = row["elf"]
        if elf is None:
            print(f"  {row['path']:<28} {row['size']:>9}  非 ELF")
            continue
        link = "静态" if elf["interp"] is None else elf["interp"]
        needed = ", ".join(elf["needed"]) or "-"
        print(f"  {row['path']:<28} {row['size']:>9}  {elf['bits']} {elf['machine']}  "
              f"{link}  依赖 {needed}")

    if report["errors"]:
        print("\n读取失败：", file=sys.stderr)
        for row in report["errors"]:
            detail = "文件不存在" if row["detail"] == "missing" else row["detail"]
            print(f"  {row['path']:<28} {detail}", file=sys.stderr)
        print(f"共 {len(report['errors'])} 处，结果不完整。", file=sys.stderr)

    if args.json:
        # 目录可能不存在，按文档示例的路径直接写会 FileNotFoundError。
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        print(f"\nJSON: {args.json}")

    return 1 if report["errors"] else 0


if __name__ == "__main__":
    sys.exit(main())
