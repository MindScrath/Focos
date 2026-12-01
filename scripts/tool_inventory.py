"""清点 ext4 镜像里的工具链：路径、大小、权限、ELF 类型与解释器。

用法（仓库根目录）：
    python scripts/tool_inventory.py --image <img> [--json out.json]

只读镜像，不挂载、不写盘。镜像需是裸 ext4（无分区表），与官方发布物一致。

路径不存在记为「未找到」，是正常结果；路径存在但打不开、读不出或解析失败记为
读取失败，写进报告的 errors 并让脚本返回 1，避免坏镜像产出一份空清单还报成功。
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

MISSING = "missing"
READ_ERROR = "read_error"


def load_volume(image):
    from ext4 import Volume
    return Volume(open(image, "rb"))


def stat_path(volume, path):
    """返回 (状态, 描述)。状态为 ok 时描述是 (类型, 大小, 权限, 前 4 KiB)。"""
    try:
        inode = volume.inode_at(path)
    except FileNotFoundError:
        return MISSING, path.lstrip("/")
    except Exception as error:
        return READ_ERROR, f"{type(error).__name__}: {error}"
    mode = inode.i_mode
    kind = "file" if (mode & 0o170000) == 0o100000 else (
        "link" if (mode & 0o170000) == 0o120000 else (
            "dir" if (mode & 0o170000) == 0o040000 else "other"))
    head = b""
    if kind == "file":
        try:
            handle = inode.open()
            head = handle.read(4096)
            handle.close()
        except Exception as error:
            return READ_ERROR, f"{type(error).__name__}: {error}"
    elif kind == "link":
        # 符号链接的内容要用 readlink 取，open() 对 SymbolicLink 没有实现。
        try:
            head = inode.readlink()
        except Exception as error:
            return READ_ERROR, f"{type(error).__name__}: {error}"
    return "ok", (kind, inode.i_size, mode & 0o7777, head)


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
    """返回 (状态, 名称列表或错误信息)。"""
    try:
        node = volume.inode_at(path)
    except FileNotFoundError:
        return MISSING, path.lstrip("/")
    except Exception as error:
        return READ_ERROR, f"{type(error).__name__}: {error}"
    try:
        names = sorted(e.name_bytes.decode("utf-8", "replace")
                       for e, _ in node.opendir() if e.name_bytes not in (b".", b".."))
    except Exception as error:
        return READ_ERROR, f"{type(error).__name__}: {error}"
    return "ok", names


def search_dirs(volume):
    """固定目录，加上可能存在的 gcc 内部程序目录（cc1、collect2 在这里）。"""
    dirs = list(SEARCH_DIRS)
    state, tops = list_dir(volume, "/usr/libexec/gcc")
    if state == "ok":
        for top in tops:
            state2, versions = list_dir(volume, f"/usr/libexec/gcc/{top}")
            if state2 == "ok":
                dirs.extend(f"/usr/libexec/gcc/{top}/{v}" for v in versions)
    return dirs


def inventory(image, names):
    volume = load_volume(image)
    report = {"image": str(image), "tools": [], "dirs": {}, "gcc": {}, "errors": []}

    def note(path, detail):
        report["errors"].append({"path": path, "detail": detail})

    # 先确认根目录能列出来。分区表包裹的镜像、损坏的镜像在这里就会失败，
    # 否则后面每个路径都「未找到」，看起来像一份正常的空清单。
    state, payload = list_dir(volume, "/")
    if state != "ok":
        note("/", payload if state == READ_ERROR else "根目录无法列出")
        return report

    dirs = search_dirs(volume)

    for name in names:
        found = False
        for directory in dirs:
            path = f"{directory}/{name}"
            state, payload = stat_path(volume, path)
            if state == MISSING:
                continue
            if state == READ_ERROR:
                note(path, payload)
                continue
            found = True
            kind, size, mode, head = payload
            target = None
            elf = None
            if kind == "link":
                target = head.decode("utf-8", "replace").rstrip("\0")
                # 相对链接按所在目录解析一次
                if target and not target.startswith("/"):
                    target = f"{directory}/{target}"
                state2, payload2 = stat_path(volume, target) if target else (MISSING, "")
                if state2 == "ok":
                    elf = elf_info(payload2[3])
                elif state2 == READ_ERROR:
                    note(target, payload2)
            else:
                elf = elf_info(head)
            report["tools"].append({
                "name": name, "path": path, "type": kind, "size": size,
                "mode": oct(mode), "target": target,
                "elf": elf[:2] if elf else None,
                "interp": elf[2] if elf else None,
            })
        if not found:
            report["tools"].append({"name": name, "path": None})

    for path in INTERESTING_DIRS:
        state, payload = list_dir(volume, path)
        if state == "ok":
            report["dirs"][path] = payload[:40]
        elif state == READ_ERROR:
            note(path, payload)

    state, payload = list_dir(volume, "/usr/lib/gcc")
    if state == "ok":
        for entry in payload:
            path = f"/usr/lib/gcc/{entry}"
            state2, listing = list_dir(volume, path)
            if state2 == "ok":
                report["gcc"][path] = listing
            elif state2 == READ_ERROR:
                note(path, listing)
    elif state == READ_ERROR:
        note("/usr/lib/gcc", payload)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path, required=True)
    parser.add_argument("--json", type=Path)
    parser.add_argument("--names", nargs="*", default=DEFAULT_NAMES)
    args = parser.parse_args()
    try:
        report = inventory(args.image, args.names)
    except Exception as error:
        print(f"无法读取镜像 {args.image}：{type(error).__name__}: {error}", file=sys.stderr)
        return 1

    print(f"镜像：{args.image}")
    print(f"{'工具':<10} {'路径':<52} {'类型':<6} {'大小':>9}  {'权限':<7} {'ELF':<16} 解释器/目标")
    for row in report["tools"]:
        if not row.get("path"):
            print(f"{row['name']:<10} {'(未找到)':<18}")
            continue
        elf = f"{row['elf'][0]} {row['elf'][1]}" if row.get("elf") else "-"
        if row["type"] == "link":
            extra = f"-> {row['target']}"
        else:
            extra = row.get("interp") or ""
        print(f"{row['name']:<10} {row['path']:<52} {row['type']:<6} {row['size']:>9}  "
              f"{row['mode']:<7} {elf:<16} {extra}")

    for path, entries in report["gcc"].items():
        print(f"\n{path}: {', '.join(entries or [])}")
    for path in ("/lib", "/usr/lib"):
        entries = report["dirs"].get(path)
        if entries:
            print(f"{path}: {', '.join(entries)}")

    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        print(f"\nJSON: {args.json}")

    if report["errors"]:
        print("\n读取失败：", file=sys.stderr)
        for row in report["errors"]:
            print(f"  {row['path']}: {row['detail']}", file=sys.stderr)
        print(f"共 {len(report['errors'])} 处，结果不完整。", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
