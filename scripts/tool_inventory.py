"""清点 ext4 镜像里的工具链：路径、大小、权限、ELF 类型与解释器。

用法：
    python scripts/tool_inventory.py --image <img> [--json out.json]

只读镜像，不挂载、不写盘。镜像需是裸 ext4（无分区表），与官方发布物一致。
"""
import argparse
import json
import struct
import sys
from pathlib import Path

DEFAULT_NAMES = [
    "vim", "vi", "gcc", "cc", "cc1", "as", "ld", "make", "gmake",
    "busybox", "sh", "python3", "git",
]
SEARCH_DIRS = ["/bin", "/usr/bin", "/sbin", "/usr/sbin", "/usr/local/bin"]
INTERESTING_DIRS = ["/usr/lib/gcc", "/lib", "/usr/lib"]


def load_volume(image):
    from ext4 import Volume
    return Volume(open(image, "rb"))


def stat_path(volume, path):
    """返回 (类型, 大小, 模式, 原始字节前 4 KiB)；不可解析返回 None。"""
    try:
        inode = volume.inode_at(path)
    except Exception:
        return None
    mode = inode.i_mode
    kind = "file" if (mode & 0o170000) == 0o100000 else (
        "link" if (mode & 0o170000) == 0o120000 else (
            "dir" if (mode & 0o170000) == 0o040000 else "other"))
    size = inode.i_size
    head = b""
    if kind == "file":
        try:
            handle = inode.open()
            head = handle.read(4096)
            handle.close()
        except Exception:
            head = b""
    elif kind == "link":
        try:
            handle = inode.open()
            head = handle.read(256)
            handle.close()
        except Exception:
            pass
    return kind, size, mode & 0o7777, head


def elf_info(head):
    """解析 ELF 头部与 PT_INTERP，返回 (类别, 机器, 解释器)。"""
    if len(head) < 64 or head[:4] != b"\x7fELF":
        return None
    bits = "ELF64" if head[4] == 2 else "ELF32"
    machine = struct.unpack_from("<H", head, 18)[0]
    names = {243: "riscv", 62: "x86_64", 183: "aarch64", 258: "loongarch"}
    interp = None
    if head[4] == 2:
        try:
            phoff = struct.unpack_from("<Q", head, 32)[0]
            phentsize = struct.unpack_from("<H", head, 54)[0]
            phnum = struct.unpack_from("<H", head, 56)[0]
            for i in range(phnum):
                off = phoff + i * phentsize
                if off + 32 > len(head):
                    break
                p_type = struct.unpack_from("<I", head, off)[0]
                if p_type == 3:  # PT_INTERP
                    p_offset = struct.unpack_from("<Q", head, off + 8)[0]
                    p_filesz = struct.unpack_from("<Q", head, off + 32)[0]
                    if p_offset + p_filesz <= len(head):
                        interp = head[p_offset:p_offset + p_filesz].rstrip(b"\0").decode(
                            "utf-8", "replace")
                    break
        except struct.error:
            pass
    return bits, names.get(machine, f"machine={machine}"), interp


def list_dir(volume, path):
    try:
        node = volume.inode_at(path)
        return sorted(e.name_bytes.decode("utf-8", "replace")
                      for e, _ in node.opendir() if e.name_bytes not in (b".", b".."))
    except Exception:
        return None


def inventory(image, names):
    volume = load_volume(image)
    rows = []
    for name in names:
        found = False
        for directory in SEARCH_DIRS:
            path = f"{directory}/{name}"
            info = stat_path(volume, path)
            if info is None:
                continue
            found = True
            kind, size, mode, head = info
            target = None
            elf = None
            if kind == "link":
                target = head.decode("utf-8", "replace").rstrip("\0")
                # 相对链接按所在目录解析一次
                if target and not target.startswith("/"):
                    target = f"{directory}/{target}"
                resolved = stat_path(volume, target) if target else None
                if resolved:
                    kind2, size2, mode2, head2 = resolved
                    elf = elf_info(head2)
            else:
                elf = elf_info(head)
            rows.append({
                "name": name, "path": path, "type": kind, "size": size,
                "mode": oct(mode), "target": target,
                "elf": elf[:2] if elf else None,
                "interp": elf[2] if elf else None,
            })
        if not found:
            rows.append({"name": name, "path": None})
    dirs = {}
    for path in INTERESTING_DIRS:
        entries = list_dir(volume, path)
        if entries is not None:
            dirs[path] = entries[:40]
    gcc_dirs = {}
    tree = list_dir(volume, "/usr/lib/gcc")
    if tree:
        for entry in tree:
            gcc_dirs[f"/usr/lib/gcc/{entry}"] = list_dir(volume, f"/usr/lib/gcc/{entry}")
    return {"image": str(image), "tools": rows, "dirs": dirs, "gcc": gcc_dirs}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path, required=True)
    parser.add_argument("--json", type=Path)
    parser.add_argument("--names", nargs="*", default=DEFAULT_NAMES)
    args = parser.parse_args()
    report = inventory(args.image, args.names)

    print(f"镜像：{args.image}")
    print(f"{'工具':<10} {'路径':<18} {'类型':<6} {'大小':>9}  {'权限':<7} {'ELF':<16} 解释器/目标")
    for row in report["tools"]:
        if not row.get("path"):
            print(f"{row['name']:<10} {'(未找到)':<18}")
            continue
        elf = f"{row['elf'][0]} {row['elf'][1]}" if row.get("elf") else "-"
        extra = row.get("interp") or row.get("target") or ""
        print(f"{row['name']:<10} {row['path']:<18} {row['type']:<6} {row['size']:>9}  "
              f"{row['mode']:<7} {elf:<16} {extra}")

    for path, entries in report["gcc"].items():
        print(f"\n{path}: {', '.join(entries or [])}")
    for path in ("/lib", "/usr/lib"):
        entries = report["dirs"].get(path)
        if entries:
            print(f"{path}: {', '.join(entries)}")

    if args.json:
        args.json.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        print(f"\nJSON: {args.json}")


if __name__ == "__main__":
    sys.exit(main())
