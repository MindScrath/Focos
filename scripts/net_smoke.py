#!/usr/bin/env python3
"""双进程 TCP 回环冒烟：把用户态测试程序送进比赛盘，跑通 127.0.0.1 上的请求应答。

比赛盘是 ext4，宿主没有写入口，所以用一个临时的原始块设备当搬运工：
把 ELF 做成 virtio-blk 的第二个盘，客体里用 `dd` 覆盖一个已有的 0755 文件
（覆盖保留原 inode 的权限位），再 exec 它。整个 QEMU 用 `-snapshot`，原镜像不变。

用法（仓库根目录）：
    python scripts/net_smoke.py --image ../inputs/sdcard-rv.img
"""
import argparse
import hashlib
import pathlib
import shutil
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]

KERNEL = ROOT / "target/riscv64gc-unknown-none-elf/release/focos-kernel"
EVIDENCE_DIR = ROOT / "target/evidence"
TEST_SOURCE = ROOT / "tests/process/net.rs"
# 被覆盖的文件必须在镜像里是 0755，否则 execve 的权限检查会拒绝。
VICTIM = "/musl/lat_rpc"
MARKERS = [
    "net: server listening",
    "net: client connected",
    "net: server accepted",
    "net: server got ping",
    "net: server done",
    "net: client got pong through dup",
    "net: PASS",
]


def build_test(target):
    subprocess.run(
        ["rustc", "--edition=2024", "--target=riscv64gc-unknown-none-elf", "-Cpanic=abort",
         "-Copt-level=s", "-Cstrip=debuginfo", "-Crelocation-model=static",
         "-Clink-arg=-Ttext=0x20000", "-o", str(target), str(TEST_SOURCE)],
        check=True,
    )
    data = target.read_bytes()
    # 块设备按 4 KiB 读数，补零到整块；尾部填充不影响 ELF 加载。
    padded = data + b"\0" * ((-len(data)) % 4096)
    payload = target.with_suffix(".raw")
    payload.write_bytes(padded)
    return payload


def bootargs():
    return (
        f"init=/musl/busybox cwd=/musl -- sh -c "
        f"\"./busybox dd if=/dev/vdb of={VICTIM} 2>/dev/null; exec {VICTIM}; echo NET_RC=$?\""
    )


def run(image, payload, timeout):
    command = [
        "qemu-system-riscv64", "-machine", "virt", "-bios", "default",
        "-m", "1G", "-smp", "1", "-nographic", "-no-reboot", "-snapshot",
        "-append", bootargs(),
        # 第二块盘会拿到更低的 virtio-mmio 地址，所以先放它、后放根盘。
        "-drive", f"file={payload.as_posix()},format=raw,if=none,id=extra,snapshot=on",
        "-device", "virtio-blk-device,drive=extra",
        "-drive", f"file={image.as_posix()},format=raw,if=none,id=root,snapshot=on",
        "-device", "virtio-blk-device,drive=root",
        "-kernel", str(KERNEL),
    ]
    try:
        result = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired as error:
        output = (error.stdout or b"").decode(errors="replace") if isinstance(error.stdout, bytes) \
            else (error.stdout or "")
        raise ValueError(f"QEMU 超时，串口输出末尾：\n{output[-2000:]}") from error
    return command, result


def verify(output):
    lines = output.splitlines()
    if "FOCOS_PANIC" in output:
        raise ValueError("内核 panic")
    for marker in MARKERS:
        if lines.count(marker) != 1:
            raise ValueError(f"缺少或不唯一的标记：{marker}")
    exits = [line for line in lines if "FocOS init exit" in line]
    boots = [line for line in lines if "FOCOS_BOOT_OK" in line]
    if exits != ["FocOS init exit=0"] or len(boots) != 1:
        raise ValueError(f"init 没有正常退出：exit={exits} boot={len(boots)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=pathlib.Path, required=True)
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--keep", action="store_true", help="保留中间产物")
    args = parser.parse_args()

    image = args.image.resolve()
    if not image.is_file():
        print(f"找不到镜像：{image}", file=sys.stderr)
        return 2
    if not KERNEL.is_file():
        print(f"找不到内核，请先 make build：{KERNEL}", file=sys.stderr)
        return 2

    work = pathlib.Path(tempfile.mkdtemp(prefix="focos-net-"))
    try:
        payload = build_test(work / "net-test")
        command, result = run(image, payload, args.timeout)
        verify(result.stdout)

        EVIDENCE_DIR.mkdir(parents=True, exist_ok=True)
        log = EVIDENCE_DIR / "net-tcp-loopback.log"
        log.write_text(
            f"Source: {subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip()}\n"
            f"Kernel SHA256: {hashlib.sha256(KERNEL.read_bytes()).hexdigest()}\n"
            f"Image SHA256: {hashlib.sha256(image.read_bytes()).hexdigest()}\n"
            f"Payload SHA256: {hashlib.sha256(payload.read_bytes()).hexdigest()}\n"
            f"Command: {shlex_join(command)}\n\n{result.stdout}",
            encoding="utf-8",
        )
        print(f"PASS: TCP 回环（127.0.0.1）请求应答，日志 {log}")
        return 0
    except (ValueError, subprocess.CalledProcessError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


def shlex_join(command):
    return " ".join(part if " " not in part else f'"{part}"' for part in command)


if __name__ == "__main__":
    sys.exit(main())
