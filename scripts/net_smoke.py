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
import shlex
import shutil
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]

KERNEL = ROOT / "target/riscv64gc-unknown-none-elf/release/focos-kernel"
EVIDENCE_DIR = ROOT / "target/evidence"
CASES = (
    ("net.rs", "串行监听", {
        "net: server listening": 1,
        "net: empty accept EAGAIN ok": 1,
        "net: accepted first connection": 1,
        "net: accepted second connection": 1,
        "net: listener closed": 1,
        "net: client one got pong after listener closed": 1,
        "net: client two got pong after listener closed": 1,
        "net: pending connection reclaimed": 1,
        "net: PASS": 1,
    }),
    ("net_parallel.rs", "并行无重试", {
        "par: listening": 1,
        "par: connect rc=0": 3,
        "par: accept ok #0": 1,
        "par: accept ok #1": 1,
        "par: accept ok #2": 1,
        "par: client echoed #0": 1,
        "par: client echoed #1": 1,
        "par: client echoed #2": 1,
        "par: PASS": 1,
    }),
    ("net_edge.rs", "监听边界", {
        "edge: halfclose listener readable": 1,
        "edge: halfclose payload ok": 1,
        "edge: halfclose EOF ok": 1,
        "edge: backlog first identified A": 1,
        "edge: backlog later identified C": 1,
        "edge: backlog client ok #1": 1,
        "edge: backlog client ok #3": 1,
        "edge: blocking overflow refused": 1,
        "edge: nonblocking overflow failed": 1,
        "edge: bad address rejected -22": 1,
        "edge: same fd connected after bad parameter": 1,
        "edge: quick connect ok": 1,
        "edge: quick payload ok": 1,
        "edge: quick EOF ok": 1,
        "edge: PASS": 1,
    }),
    ("net_abi.rs", "socket ABI 与 epoll", {
        "abi: socket identity ok": 1,
        "abi: optlen ok": 1,
        "abi: recv timeout ok": 1,
        "abi: epoll edges ok": 1,
        "abi: IPv4 ok": 1,
        "abi: IPv6 ok": 1,
        "abi: PASS": 1,
    }),
    ("net_io.rs", "阻塞发送、跨族隔离与非阻塞连接", {
        "io: family errors ok": 1,
        "io: IPv4 TCP wildcard ok": 1,
        "io: UDP families ok": 1,
        "io: EINPROGRESS": 1,
        "io: EOF without SO_ERROR ok": 1,
        "io: blocking write resumed": 3,
        "io: PASS": 1,
    }),
    ("net_udp_parallel.rs", "同端口并行 UDP 接收分流", {
        "udp_par: reuse conflict ok": 1,
        "udp_par: handshake ok": 5,
        "udp_par: demux ok": 5,
        "udp_par: reclaim ok": 1,
        "udp_par: reuseport dist ok": 1,
        "udp_par: PASS": 1,
    }),
)
# 被覆盖的文件必须在镜像里是 0755，否则 execve 的权限检查会拒绝。
VICTIM = "/musl/lat_rpc"


def build_test(source, target):
    subprocess.run(
        ["rustc", "--edition=2024", "--target=riscv64gc-unknown-none-elf", "-Cpanic=abort",
         "-Copt-level=s", "-Cstrip=debuginfo", "-Crelocation-model=static",
         "-Clink-arg=-Ttext=0x20000", "-o", str(target), str(ROOT / "tests/process" / source)],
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
        # root=/dev/vda 走 ext4 直挂流程，才能用 init= 指定被测程序。
        f"root=/dev/vda init=/musl/busybox cwd=/musl -- sh -c "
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


def verify(output, markers):
    lines = output.splitlines()
    if "FOCOS_PANIC" in output:
        raise ValueError("内核 panic")
    for marker, expected in markers.items():
        if lines.count(marker) != expected:
            raise ValueError(f"标记次数不符：{marker} 期望 {expected} 实际 {lines.count(marker)}")
    exits = [line for line in lines if "FocOS init exit" in line]
    boots = [line for line in lines if "FOCOS_BOOT_OK" in line]
    if exits != ["FocOS init exit=0"] or len(boots) != 1:
        raise ValueError(f"init 没有正常退出：exit={exits} boot={len(boots)}")


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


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
        EVIDENCE_DIR.mkdir(parents=True, exist_ok=True)
        revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        if subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT):
            revision += " (dirty)"
        kernel_hash, image_hash = digest(KERNEL), digest(image)
        for source, label, markers in CASES:
            payload = build_test(source, work / source.replace(".rs", ""))
            command, result = run(image, payload, args.timeout)
            name = source.replace("_", "-").replace(".rs", "")
            log = EVIDENCE_DIR / f"{name}.log"
            log.write_text(
                f"Source: {revision}\nKernel SHA256: {kernel_hash}\nImage SHA256: {image_hash}\n"
                f"Payload SHA256: {digest(payload)}\nCommand: {shlex.join(command)}\n"
                f"QEMU exit: {result.returncode}\n\n{result.stdout}\n{result.stderr}",
                encoding="utf-8",
            )
            if result.returncode != 0:
                raise ValueError(f"QEMU 退出 {result.returncode}，日志 {log}")
            verify(result.stdout, markers)
            print(f"PASS: {label}，日志 {log}")
        return 0
    except (ValueError, subprocess.CalledProcessError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
