"""用本机 TCP 串口驱动客体里的完整 Vim，验证保存与 make 增量闭环。

两台机器上的差异：**Windows 上**用管道接 `-serial stdio` 时，宿主侧的 raw 读取
收不齐 `iFOCOS-VIM` / `0x1b` / `:wq\\r` 三批字节，Vim 会卡住（根因未确定，限本次
环境所见）；改成宿主只监听 127.0.0.1 的临时端口、QEMU 用 `-serial tcp:` 连过来
之后就稳定了。TCP 只承载串口，客体仍然走 UART 与 TTY。

用法（在仓库根目录、按 `docs/reference/tools-baseline.md` 构建好内核的前提下）：

    python -B scripts/vim_tcp_probe.py --mode p0
    python -B scripts/vim_tcp_probe.py --mode p1

脚本自己生成工程盘（`a.c`/`b.c`/`Makefile`，含真实制表符，tar 补齐到 4096
字节），不用本机现成文件；自己起 QEMU（双盘、`-snapshot`、`root=/dev/vda
init=/bin/sh cwd=/root`）；原始串口、QEMU stderr 和工程盘都落在
`../work/tools-25/tcp-<mode>-<时间戳>/`。

判定按**整行**且按**先后顺序**：

- 状态码必须整行出现（`RUN11=110` 不满足 `RUN11=11`），且顺序符合流程
  （全量 → 运行 9 → Vim → 增量 → 运行 11 → clean → 重建 → 运行 11 → 终端状态）；
- 全量 / 增量 / clean / 重建四段分别要求命令**恰好**是预期的那几条；
- clean 之后、重建之前，`ls` 只能有 `Makefile`、`a.c`、`b.c`；
- `BEFORE=0` 是 `stty -a` 快照写入成功，`AFTER=0` 是退出 Vim 后再取 `stty -a`
  与快照 `cmp` 相等（证明终端状态恢复），不是 `head` 的退出码。

读线程在串口 EOF / 断连时置 `eof`；`wait_after` 与等待 `DONE` 的循环看到 `eof`
后做最后一次缓冲匹配就提前结束，不会白等满超时；已收日志照常落盘。
"""
import argparse
import hashlib
import io
import pathlib
import re
import socket
import subprocess
import sys
import tarfile
import threading
import time

KERNEL = "target/riscv64gc-unknown-none-elf/release/focos-kernel"
TOOLS = "../inputs/alpine-tools-rv64.img"
OUT_ROOT = "../work/tools-25"

NL, TAB = chr(10), chr(9)

MAKEFILE = NL.join([
    "app: a.o b.o",
    TAB + "cc -o app a.o b.o",
    "a.o: a.c",
    TAB + "cc -c a.c",
    "b.o: b.c",
    TAB + "cc -c b.c",
    "clean:",
    TAB + "rm -f app a.o b.o",
]) + NL
A_C = "int b(void);" + NL + "int main(void){return b();}" + NL
B_C = "int b(void){return 9;}" + NL

P0_CMD = (
    "export TERM=vt100; "
    "tty; echo TTY=$?; "
    "command -v vim; vim --version > ver.txt; head -2 ver.txt; "
    "stty -a > before.txt; echo BEFORE=$?; "
    "head -1 before.txt; "
    "echo VIM_START; "
    "vim -Nu NONE -i NONE -n edit.txt; echo VIM=$?; "
    "vim -Nu NONE -i NONE -n -c 'wq copy.txt' edit.txt; echo REOPEN=$?; "
    "echo FOCOS-VIM > expect; "
    "cmp expect edit.txt; echo ORIGINAL=$?; "
    "cmp expect copy.txt; echo COPY=$?; "
    "od -An -tx1 copy.txt; "
    "stty -a > after.txt; cmp before.txt after.txt; echo AFTER=$?; "
    "echo DONE"
)

P1_CMD = (
    "mkdir -p /work && tar xf /dev/vdb -C /work && cd /work && "
    # 快照放 /root，别落进工程目录，否则 clean 后的 ls 会多出文件
    "stty -a > /root/before.txt; echo BEFORE=$?; "
    "make; echo FULL=$?; ./app; echo RUN9=$?; "
    "sleep 1; export TERM=vt100; "
    "vim -Nu NONE -i NONE -n b.c; echo VIMB=$?; "
    "make; echo INC=$?; ./app; echo RUN11=$?; "
    "make clean; echo CLEAN=$?; ls; "
    "make; echo REBUILD=$?; ./app; echo RUN11B=$?; "
    "stty -a > /root/after.txt; cmp /root/before.txt /root/after.txt; echo AFTER=$?; "
    "echo DONE"
)

# 各构建步骤在串口上必须恰好出现的命令行
FULL_CMDS = ["cc -c a.c", "cc -c b.c", "cc -o app a.o b.o"]
INC_CMDS = ["cc -c b.c", "cc -o app a.o b.o"]
REBUILD_CMDS = ["cc -c a.c", "cc -c b.c", "cc -o app a.o b.o"]

# 状态必须按这个先后出现（整行）
P0_ORDER = ["/dev/console", "TTY=0", "BEFORE=0", "VIM=0", "REOPEN=0", "ORIGINAL=0",
            "COPY=0", "AFTER=0", "DONE"]
P1_ORDER = ["BEFORE=0", "FULL=0", "RUN9=9", "VIMB=0", "INC=0", "RUN11=11",
            "CLEAN=0", "REBUILD=0", "RUN11B=11", "AFTER=0", "DONE"]


def _line_re(marker: bytes) -> "re.Pattern[bytes]":
    """整行匹配：行首（或缓冲开头）+ marker + 行尾（\r\n / \n / 缓冲结尾）。

    不能写死 `\n<marker>\r\n`：marker 可能在串口缓冲的第一行，或输出只带 \n。
    """
    return re.compile(rb"(?:^|\n)" + re.escape(marker) + rb"(?:\r\n|\n|$)")


def build_project(path: pathlib.Path) -> str:
    """写出工程盘 proj.tar（USTAR，补齐到 4 KiB），返回 SHA-256。"""
    files = {"a.c": A_C, "b.c": B_C, "Makefile": MAKEFILE}
    with tarfile.open(path, "w", format=tarfile.USTAR_FORMAT) as archive:
        for name, text in files.items():
            data = text.encode("utf-8")
            entry = tarfile.TarInfo(name)
            entry.size = len(data)
            archive.addfile(entry, io.BytesIO(data))
    with path.open("ab") as handle:
        handle.write(b"\0" * (-handle.tell() % 4096))
    return hashlib.sha256(path.read_bytes()).hexdigest()


def plain(raw: bytes) -> str:
    """去掉 ANSI 序列和回车，便于按行断言。"""
    return re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]|\x1b[()][A-Z0-9]|\r", b"", raw).decode(
        "utf-8", "replace")


def _lines(text: str) -> list[str]:
    return [line.strip() for line in text.splitlines()]


def _first(lines: list[str], target: str) -> int | None:
    return lines.index(target) if target in lines else None


def _between(lines: list[str], start: int, end: int) -> list[str]:
    return [line for line in lines[start + 1:end] if line]


def _expect_lines(bad: list[str], label: str, got: list[str], want: list[str]) -> None:
    if sorted(got) != sorted(want):
        bad.append(f"{label}: 命令应为 {sorted(want)}，实际 {sorted(got)}")


def _check_order(bad: list[str], lines: list[str], order: list[str]) -> dict[str, int]:
    """整行定位并核对先后顺序；缺行或乱序都记进 bad。"""
    idx: dict[str, int] = {}
    for need in order:
        pos = _first(lines, need)
        if pos is None:
            bad.append(f"缺少整行 {need}")
        else:
            idx[need] = pos
    if bad:
        return idx
    for earlier, later in zip(order, order[1:]):
        if idx[earlier] >= idx[later]:
            bad.append(f"顺序不对：{earlier} 应在 {later} 之前")
    return idx


def check_p0(text: str) -> list[str]:
    """P0：成批输入、保存、重开、独立预期比对、终端状态恢复。"""
    lines = _lines(text)
    bad: list[str] = []
    _check_order(bad, lines, P0_ORDER)
    if "46 4f 43 4f 53 2d 56 49 4d 0a" not in lines:
        bad.append("副本十六进制不是整行 46 4f 43 4f 53 2d 56 49 4d 0a")
    elif "COPY=0" in lines and \
            lines.index("46 4f 43 4f 53 2d 56 49 4d 0a") < lines.index("COPY=0"):
        bad.append("十六进制行出现在 COPY 之前")
    if "speed 115200 baud; rows 24; columns 80" not in text:
        bad.append("stty -a 首行未见 115200 / 24x80")
    if "VIM - Vi IMproved 9.1" not in text:
        bad.append("未见 Vim 9.1 版本行")
    return bad


def check_p1(text: str) -> list[str]:
    """P1：全量 → Vim 改 b.c → 增量只重编 b.c → clean → 重建。"""
    lines = _lines(text)
    bad: list[str] = []
    idx = _check_order(bad, lines, P1_ORDER)
    if bad:
        return bad

    _expect_lines(bad, "全量构建", _between(lines, idx["BEFORE=0"], idx["FULL=0"]),
                  FULL_CMDS)
    _expect_lines(bad, "增量构建", _between(lines, idx["VIMB=0"], idx["INC=0"]),
                  INC_CMDS)
    _expect_lines(bad, "clean", _between(lines, idx["RUN11=11"], idx["CLEAN=0"]),
                  ["rm -f app a.o b.o"])

    # clean 之后的 ls 行：只能有 Makefile、a.c、b.c。
    # 从 CLEAN=0 之后开始找下标，不能用 lines.index() 从整份日志开头搜。
    ls_pos = None
    for pos, line in enumerate(lines[idx["CLEAN=0"] + 1: idx["REBUILD=0"]],
                               start=idx["CLEAN=0"] + 1):
        if set(line.split()) == {"Makefile", "a.c", "b.c"}:
            ls_pos = pos
            break
    if ls_pos is None:
        bad.append("clean 后 ls 未显示只剩 Makefile / a.c / b.c")
        return bad
    _expect_lines(bad, "重建", _between(lines, ls_pos, idx["REBUILD=0"]),
                  REBUILD_CMDS)
    return bad


def run(mode: str, out: pathlib.Path) -> tuple[bytes, int, list[str]]:
    """起 QEMU、按批输入、收齐串口。返回 (原始字节, qemu 返回码, 问题列表)。"""
    problems: list[str] = []
    proj = out / "proj.tar"
    proj_sha = build_project(proj)
    print(f"proj.tar {proj} sha256={proj_sha}", flush=True)

    server = socket.socket()
    server.bind(("127.0.0.1", 0))
    server.listen()
    server.settimeout(1.0)
    port = server.getsockname()[1]

    err_path = out / "qemu.err"
    err_file = err_path.open("wb")
    cmd = P0_CMD if mode == "p0" else P1_CMD
    proc = subprocess.Popen(
        [
            "qemu-system-riscv64", "-machine", "virt", "-bios", "default",
            "-m", "1G", "-smp", "1", "-display", "none", "-monitor", "none",
            "-no-reboot", "-snapshot", "-serial", f"tcp:127.0.0.1:{port}",
            "-drive", f"file={proj},format=raw,if=none,id=extra,snapshot=on",
            "-device", "virtio-blk-device,drive=extra",
            "-drive", f"file={TOOLS},format=raw,if=none,id=root,snapshot=on",
            "-device", "virtio-blk-device,drive=root",
            "-kernel", KERNEL,
            "-append", f'root=/dev/vda init=/bin/sh cwd=/root -- -c "{cmd}"',
        ],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=err_file,
    )

    buf = bytearray()
    lock = threading.Lock()
    done = threading.Event()
    eof = threading.Event()
    console = None
    reader = None

    def has_done(data: bytes) -> bool:
        return _line_re(b"DONE").search(data) is not None

    try:
        # 等 QEMU 连回来；QEMU 自己先退出（路径错、参数错）要立刻报，不能死等 accept
        deadline = time.time() + 30
        while time.time() < deadline:
            if proc.poll() is not None:
                problems.append(f"QEMU 提前退出，返回码 {proc.returncode}，见 {err_path}")
                break
            try:
                console, _ = server.accept()
                break
            except socket.timeout:
                continue
        if console is None:
            if not problems:
                problems.append(f"30 秒内 QEMU 未连回串口，见 {err_path}")
            return b"", proc.returncode or -1, problems

        console.settimeout(0.2)

        def pump() -> None:
            """串口字节收进缓冲；DONE 只置位，继续收 init exit 与 BOOT_OK。

            EOF / 断连时置 eof，等在外面的循环据此提前收尾，不再白等超时。
            缓冲区跨线程读写，统一用 lock 保护。
            """
            try:
                while True:
                    try:
                        data = console.recv(4096)
                    except socket.timeout:
                        continue
                    except (ConnectionResetError, OSError):
                        return
                    if not data:
                        return
                    with lock:
                        buf.extend(data)
                        if has_done(bytes(buf)):
                            done.set()
            finally:
                eof.set()

        reader = threading.Thread(target=pump, daemon=True)
        reader.start()

        def snapshot() -> bytes:
            with lock:
                return bytes(buf)

        def wait_after(marker: bytes, patterns: tuple[bytes, ...], timeout: float) -> bool:
            """只在整行 marker 之后找 patterns，避免被启动日志/构建输出提前满足。"""
            pat = _line_re(marker)
            end = time.time() + timeout
            pos = None
            while True:
                snap = snapshot()
                if pos is None:
                    match = pat.search(snap)
                    if match:
                        pos = match.end()
                if pos is not None:
                    tail = snap[pos:]
                    if all(p in tail for p in patterns):
                        return True
                if eof.is_set():
                    return False
                if time.time() >= end:
                    return False
                time.sleep(0.05)

        if mode == "p0":
            ready = wait_after(b"VIM_START", (b"~",), 60)
            batches = [(b"iFOCOS-VIM", 2.0), (b"\x1b", 1.5), (b":wq\r", 2.0)]
        else:
            # 全量后先等整行 RUN9=9，再等 Vim 画出 b.c 与成屏 ~
            ready = wait_after(b"RUN9=9", (b"b.c", b"~"), 90)
            batches = [(b":s/9/11/\r:wq\r", 2.0)]

        if ready:
            time.sleep(1.0)
            for payload, pause in batches:
                try:
                    console.sendall(payload)
                except (ConnectionResetError, BrokenPipeError, OSError) as exc:
                    # QEMU 中途 panic/退出时发送会断；记下来走统一清理，日志照样落盘
                    problems.append(f"发送 {payload!r} 时串口断开：{type(exc).__name__}")
                    break
                print(f"send {payload!r}", flush=True)
                time.sleep(pause)
        else:
            problems.append("界面未在超时内就绪")

        # 等 DONE 或串口 EOF；断连时保留已收日志并等读线程结束
        end = time.time() + 180
        while time.time() < end and not done.is_set() and not eof.is_set():
            time.sleep(0.1)
        if not done.is_set():
            if has_done(snapshot()):
                done.set()
            else:
                problems.append("未看到 DONE（连接中断）" if eof.is_set()
                                else "180 秒内未看到 DONE")
    finally:
        # 正常结束、断连、异常都走这里：先等读线程收尾，再落盘已收日志并回收资源
        if reader is not None:
            reader.join(timeout=2.0)
        if console is not None:
            try:
                console.close()
            except OSError:
                pass
        try:
            server.close()
        except OSError:
            pass
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        err_file.close()
        raw = bytes(buf)
        (out / "console.log").write_bytes(raw)

    return raw, proc.returncode, problems


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("p0", "p1"), default="p0")
    args = parser.parse_args()

    root = pathlib.Path(OUT_ROOT) / f"tcp-{args.mode}-{time.strftime('%m%d-%H%M%S')}"
    root.mkdir(parents=True, exist_ok=True)
    print("evidence:", root, flush=True)

    raw, rc, problems = run(args.mode, root)
    text = plain(raw)
    for line in text.splitlines():
        if any(k in line for k in ("TTY=", "BEFORE=", "VIM=", "VIMB=", "REOPEN=",
                                   "ORIGINAL=", "COPY=", "AFTER=", "FULL=", "RUN9=",
                                   "INC=", "RUN11=", "CLEAN=", "REBUILD=",
                                   "RUN11B=", "DONE", "init exit", "BOOT_OK", "PANIC")):
            print(line[:120])

    checker = check_p0 if args.mode == "p0" else check_p1
    problems += checker(text)
    if rc != 0:
        problems.append(f"qemu 返回码 {rc}")
    for key in ("FocOS init exit=0", "FOCOS_BOOT_OK"):
        if key not in text:
            problems.append(f"缺少 {key}")
    if "FOCOS_PANIC" in text:
        problems.append("出现 panic")

    if problems:
        print("\n未通过：", file=sys.stderr)
        for item in problems:
            print(" -", item, file=sys.stderr)
        return 1
    print(f"\n{args.mode.upper()} 通过，原始串口见 {root / 'console.log'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
