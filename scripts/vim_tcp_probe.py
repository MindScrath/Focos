"""用本机 TCP 串口驱动客体里的完整 Vim，验证保存与 make 增量闭环。

两台机器上的差异：Windows 管道接 `-serial stdio` 时，宿主侧的 raw 读取收不齐
`iFOCOS-VIM` / `0x1b` / `:wq\\r` 三批字节，Vim 会卡住；改成宿主只监听
127.0.0.1 的临时端口、QEMU 用 `-serial tcp:` 连过来之后就稳定了。TCP 只承载
串口，客体仍然走 UART 与 TTY。

用法（在仓库根目录、已构建内核的前提下）：

    python -B scripts/vim_tcp_probe.py --mode p0
    python -B scripts/vim_tcp_probe.py --mode p1

`p0` 验证完整 Vim 的成批输入、保存、重开与独立预期比对；`p1` 在 `p0` 的基础上
用同一个 Vim 改 `b.c`（9 → 11），核对只重编 `b.c`、`make clean` 与重建。
原始串口写到 `../work/tools-25/tcp-<mode>-<时间戳>/console.log`。
"""
import argparse
import pathlib
import re
import socket
import subprocess
import sys
import threading
import time

KERNEL = "target/riscv64gc-unknown-none-elf/release/focos-kernel"
PROJ = "../work/tools-25/proj.tar"
TOOLS = "../inputs/alpine-tools-rv64.img"

P0_CMD = (
    "export TERM=vt100; "
    "tty; echo TTY=$?; command -v vim; vim --version > ver.txt; head -2 ver.txt; "
    "stty -a > stty.txt; head -3 stty.txt; "
    "echo BEFORE=$?; "
    "vim -Nu NONE -i NONE -n edit.txt; echo VIM=$?; "
    "vim -Nu NONE -i NONE -n -c 'wq copy.txt' edit.txt; echo REOPEN=$?; "
    "echo FOCOS-VIM > expect; cmp expect edit.txt; echo ORIGINAL=$?; "
    "cmp expect copy.txt; echo COPY=$?; "
    "od -An -tx1 copy.txt; "
    "head -1 stty.txt; echo AFTER=$?; "
    "echo DONE"
)

P1_CMD = (
    "mkdir -p /work && tar xf /dev/vdb -C /work && cd /work && "
    "make; echo FULL=$?; ./app; echo RUN9=$?; "
    "sleep 1; export TERM=vt100; "
    "vim -Nu NONE -i NONE -n b.c; echo VIMB=$?; "
    "make; echo INC=$?; ./app; echo RUN11=$?; "
    "make clean; echo CLEAN=$?; ls; "
    "make; echo REBUILD=$?; ./app; echo RUN11B=$?; "
    "echo DONE"
)


def run(mode: str, out: pathlib.Path) -> tuple[bytes, int]:
    """起 QEMU、按批输入、收齐串口。返回 (原始字节, qemu 返回码)。"""
    server = socket.socket()
    server.bind(("127.0.0.1", 0))
    server.listen()
    port = server.getsockname()[1]
    cmd = P0_CMD if mode == "p0" else P1_CMD

    proc = subprocess.Popen(
        [
            "qemu-system-riscv64", "-machine", "virt", "-bios", "default",
            "-m", "1G", "-smp", "1", "-display", "none", "-monitor", "none",
            "-no-reboot", "-snapshot", "-serial", f"tcp:127.0.0.1:{port}",
            "-drive", f"file={PROJ},format=raw,if=none,id=extra,snapshot=on",
            "-device", "virtio-blk-device,drive=extra",
            "-drive", f"file={TOOLS},format=raw,if=none,id=root,snapshot=on",
            "-device", "virtio-blk-device,drive=root",
            "-kernel", KERNEL,
            "-append", f'root=/dev/vda init=/bin/sh cwd=/root -- -c "{cmd}"',
        ],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )

    console, _ = server.accept()
    console.settimeout(0.2)
    buf = bytearray()
    done = threading.Event()

    def pump() -> None:
        """串口字节收进缓冲；DONE 只置位，继续收 init exit 与 BOOT_OK。"""
        while True:
            try:
                data = console.recv(4096)
            except socket.timeout:
                continue
            except (ConnectionResetError, OSError):
                return
            if not data:
                return
            buf.extend(data)
            if b"DONE" in buf:
                done.set()

    threading.Thread(target=pump, daemon=True).start()

    def wait_for(pattern: bytes, timeout: float) -> bool:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if pattern in buf:
                return True
            time.sleep(0.05)
        return False

    if mode == "p0":
        # 等 Vim 把 edit.txt 画出来（文件名 + 成屏 ~）再发三批
        ready = wait_for(b"edit.txt", 60) and wait_for(b"~", 60)
        time.sleep(1.0)
        batches = [(b"iFOCOS-VIM", 2.0), (b"\x1b", 1.5), (b":wq\r", 2.0)]
    else:
        ready = wait_for(b"RUN9=9", 90) and wait_for(b"b.c", 60) and wait_for(b"~", 60)
        time.sleep(1.0)
        # 完整 Vim 里把 b.c 的 9 改成 11，然后保存退出
        batches = [(b":s/9/11/\r:wq\r", 2.0)]

    if ready:
        for payload, pause in batches:
            console.sendall(payload)
            print(f"send {payload!r}", flush=True)
            time.sleep(pause)
    else:
        print("warning: 界面未在超时内就绪", flush=True)

    done.wait(180)
    try:
        proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
    time.sleep(0.3)
    console.close()
    server.close()
    (out / "console.log").write_bytes(bytes(buf))
    return bytes(buf), proc.returncode


def plain(raw: bytes) -> str:
    """去掉 ANSI 序列和回车，便于按行断言。"""
    return re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]|\x1b[()][A-Z0-9]|\r", b"", raw).decode(
        "utf-8", "replace")


def check_p0(text: str, raw: bytes) -> list[str]:
    bad = [f"{k} 不为 0" for k in
           ("TTY=0", "BEFORE=0", "VIM=0", "REOPEN=0", "ORIGINAL=0", "COPY=0", "AFTER=0")
           if k not in text]
    if "46 4f 43 4f 53 2d 56 49 4d 0a" not in text:
        bad.append("副本十六进制不是 FOCOS-VIM + LF")
    return bad


def check_p1(text: str, raw: bytes) -> list[str]:
    bad = [f"{k} 不符" for k in
           ("FULL=0", "RUN9=9", "VIMB=0", "INC=0", "RUN11=11",
            "CLEAN=0", "REBUILD=0", "RUN11B=11")
           if k not in text]
    # 增量构建只应重编 b.c：最后一次链接前不能出现 a.c 的编译
    inc = text.split("VIMB=0", 1)[-1].split("CLEAN=0", 1)[0]
    if "cc -c b.c" not in inc:
        bad.append("增量没有重编 b.c")
    if "cc -c a.c" in inc:
        bad.append("增量把 a.c 也重编了")
    return bad


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("p0", "p1"), default="p0")
    args = parser.parse_args()

    root = pathlib.Path(f"../work/tools-25/tcp-{args.mode}-{time.strftime('%m%d-%H%M%S')}")
    root.mkdir(parents=True, exist_ok=True)
    print("evidence:", root, flush=True)

    raw, rc = run(args.mode, root)
    text = plain(raw)
    for line in text.splitlines():
        if any(k in line for k in ("TTY=", "BEFORE=", "VIM=", "REOPEN=", "ORIGINAL=",
                                   "COPY=", "AFTER=", "FULL=", "RUN9=", "VIMB=",
                                   "INC=", "RUN11=", "CLEAN=", "REBUILD=", "RUN11B=",
                                   "DONE", "init exit", "BOOT_OK", "PANIC")):
            print(line[:120])

    problems = (check_p0 if args.mode == "p0" else check_p1)(text, raw)
    if rc != 0:
        problems.append(f"qemu 返回码 {rc}")
    for key in ("FocOS init exit=0", "FOCOS_BOOT_OK"):
        if key not in text:
            problems.append(f"缺少 {key}")
    if "FOCOS_PANIC" in text:
        problems.append("出现 panic")

    if problems:
        print("\n未通过：", "; ".join(problems), file=sys.stderr)
        return 1
    print(f"\n{args.mode.upper()} 通过，原始串口见 {root / 'console.log'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
