"""QEMU 用户进程验收，可选用固定比赛盘运行 basic、BusyBox、Lua 和 libctest。"""
import argparse
import asyncio
from contextlib import nullcontext
from functools import partial
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile

from official_test import IMAGE_SHA, digest
from smoke import ELF, EVIDENCE_DIR, ROOT, validate_result, write_log

# oscomp/autotest-for-oskernel 的 d1bb3a3c，每组的两套 libc 使用相同的官方脚本。
# libctest 的 musl 版使用 CRLF，glibc 版使用 LF。
LIBCTEST_MUSL_SHA = "9cf17369e587eef877c154ed3f70ee6d45c5d445c407af00d72d1d2b18dbb024"
JUDGE_SHA = {
    "libctest": "f6d499c035ac30f688249d60a662d45e48dd233aff22b3329ba36cd531a8aaf2",
    "basic": "2fb7f8ccb5ed40f3698fbe030a37ae745b0f72b96de8832fad4c901f904bed57",
    "busybox": "307c6d0325abe22e35c3c3cc27566b41f26598e1e690d7e2a504aadab678d03d",
    "lua": "b07d38ab9bb12c67d1ef5c9adfcd9012671cdcb1c44f21498c9449f8e1b1634f",
}


async def console_session(cmd, exchange, timeout=120):
    process = await asyncio.create_subprocess_exec(
        *cmd, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=subprocess.STDOUT)
    output = bytearray()
    prompts = iter(exchange)
    prompt = next(prompts, None)
    try:
        async with asyncio.timeout(timeout):
            while line := await process.stdout.readline():
                output.extend(line)
                if prompt and line.rstrip(b"\r\n") == prompt[0]:
                    # 留出时间让来宾进入阻塞调用，再通过真实串口输入唤醒。
                    await asyncio.sleep(0.15)
                    try:
                        process.stdin.write(prompt[1])
                        await process.stdin.drain()
                    except (BrokenPipeError, ConnectionResetError):
                        # 来宾可能已因断言失败关机；继续读串口，保留故障现场。
                        prompt = None
                        continue
                    prompt = next(prompts, None)
            await process.wait()
    except TimeoutError as error:
        raise subprocess.TimeoutExpired(cmd, timeout, output=bytes(output)) from error
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
    return subprocess.CompletedProcess(cmd, process.returncode, output.decode(errors="replace"))


def run_qemu(disk, bootargs, memory, log_name, verify, result_text, *, dtb=None, deadlock=False,
             drive_mode="readonly=on", exchange=(), timeout=120, expected_exits=1):
    log = EVIDENCE_DIR / log_name
    # QEMU 的隐式快照可能固定写入 /var/tmp。显式写快照使用宿主的临时目录。
    scratch = tempfile.TemporaryDirectory(prefix="focos-qemu-") if drive_mode == "snapshot=on" else nullcontext()
    with scratch as directory:
        disk_format = "raw"
        if directory is not None:
            overlay = Path(directory) / "snapshot.qcow2"
            subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-F", "raw",
                            "-b", str(disk.resolve()), str(overlay)], check=True)
            disk, disk_format, drive_mode = overlay, "qcow2", "readonly=off"
        cmd = [
            "qemu-system-riscv64", "-machine", "virt", "-bios", "default",
            "-m", memory, "-smp", "1", "-nographic", "-no-reboot", "-append", bootargs,
            "-drive", f"file={str(disk).replace(',', ',,')},format={disk_format},if=none,id=root,{drive_mode}",
            "-device", "virtio-blk-device,drive=root", "-kernel", str(ELF),
        ]
        if dtb is not None:
            cmd.extend(["-dtb", str(dtb)])
        version = subprocess.check_output([cmd[0], "--version"], text=True).splitlines()[0]
        try:
            if exchange:
                result = asyncio.run(console_session(cmd, exchange))
            else:
                result = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                        stderr=subprocess.STDOUT, timeout=timeout, text=True, errors="replace")
        except subprocess.TimeoutExpired as error:
            write_log(log, version, cmd, (error.stdout or b"").decode(errors="replace"), "TIMEOUT")
            raise SystemExit(f"FAIL: QEMU timed out; see {log}") from error
    try:
        lines = result.stdout.splitlines()
        if deadlock:
            # QEMU 的 SBI shutdown 可返回 0。此用例要求准确的诊断、errno 和失败关机。
            if result.returncode < 0 or lines.count("FOCOS_PANIC") != 1 or "FOCOS_BOOT_OK" in lines:
                raise ValueError("deadlock did not take the expected failure exit")
        else:
            validate_result(result.stdout, result.returncode)
            if lines.count("FocOS init exit=0") != expected_exits:
                raise ValueError(f"expected {expected_exits} successful PID 1 exits")
        verify(lines)
    except ValueError as error:
        write_log(log, version, cmd, result.stdout, f"FAIL: {error}")
        raise SystemExit(f"FAIL: {error}; see {log}") from error
    write_log(log, version, cmd, result.stdout, result_text)
    print(f"{result_text}; log: {log}", flush=True)
    return result.stdout


def verify_processes(lines):
    for line in ("mm: user/kernel U bits, 32 shared COW pages, one private copy and reclamation PASS",
                 "timer: initial SIE=0 restored, pending delivered once",
                 "timer: initial SIE=1 restored, pending delivered once", "user: preempted",
                 "user: registers, TLS and FCSR restored", "user: atomic pipe writev",
                 "user: child groups and automatic reaping",
                 "user: signal frame and timer PASS", "user: child stop and continue PASS", "user: file private fixed and fork COW PASS",
                 "user: clone TLS and futex PASS", "user: mmap pid and mkdir ABI PASS", "user: clone exit signal PASS",
                 "user: stripped ELF PASS", "user: sparse ELF PASS", "user: shared ELF page and loader placement PASS",
                 "user: cross-suite exec PASS", "irq: masked unhandled user interrupt 1",
                 "user: large write PASS", "user: large writev PASS",
                 "user: poll and select PASS", "user: pipe edges PASS", "user: byte argv/envp PASS",
                 "user: supplementary groups and exec credentials PASS",
                 "user: fork/exec/pipe/wait", "user: fault isolated", "user: process checks passed"):
        if lines.count(line) != 1:
            raise ValueError(f"expected one line {line!r}")
    counts = [int(m[1]) for line in lines if (m := re.fullmatch(r"FocOS tasks: preemptions=(\d+)", line))]
    if len(counts) != 1 or counts[0] < 1:
        raise ValueError("no timer-driven switch to a second runnable task")


def build_user(source, target, *options):
    subprocess.run(["rustc", "--edition=2024", "--target=riscv64gc-unknown-none-elf",
                    "-Cpanic=abort", "-Copt-level=s", "-Cstrip=debuginfo", *options, "-o", str(target),
                    str(ROOT / "tests/process" / source)], check=True)


def elf_fixtures(root):
    header = struct.Struct("<IIQQQQQQ")  # Elf64_Phdr

    def offsets(data):
        start, = struct.unpack_from("<Q", data, 32)
        size, count = struct.unpack_from("<HH", data, 54)
        assert size == header.size
        return range(start, start + size * count, size)

    stripped = bytearray((root / "init").read_bytes())
    struct.pack_into("<Q", stripped, 40, 0)  # e_shoff
    struct.pack_into("<HHH", stripped, 58, 0, 0, 0)
    for at in offsets(stripped):
        if header.unpack_from(stripped, at)[0] == 1:
            struct.pack_into("<I", stripped, at + 4, 7)
    (root / "stripped").write_bytes(stripped)
    (root / "stripped").chmod(0o755)

    # 将入口所在段移到 24 MiB 之后。稀疏 ELF 仍可放入 16 MiB 的测试盘。
    image = bytearray((root / "init").read_bytes())
    entry, = struct.unpack_from("<Q", image, 24)
    for pos in offsets(image):
        kind, _, offset, vaddr, _, filesz, memsz, _ = header.unpack_from(image, pos)
        if kind == 1 and vaddr <= entry < vaddr + memsz:
            data = image[offset:offset + filesz]
            far = 24 * 1024 * 1024 + offset
            struct.pack_into("<Q", image, pos + 8, far)
            with (root / "sparse-app").open("wb") as stream:
                stream.write(image)
                stream.seek(far)
                stream.write(data)
            (root / "sparse-app").chmod(0o755)
            break
    else:
        raise ValueError("fixture has no loadable entry segment")

    build_user("loader.rs", root / "test-ld", "-Crelocation-model=pic", "-Clink-arg=-pie",
               "-Clink-arg=--no-dynamic-linker")
    build_user("init.rs", root / "high-app", "-Crelocation-model=static", "-Clink-arg=-Ttext=0x40000000")
    for source, target in (("init", "overlap"), ("high-app", "high-app")):
        image = bytearray((root / source).read_bytes())
        entries = {header.unpack_from(image, pos)[0]: pos for pos in offsets(image)}
        entry, = struct.unpack_from("<Q", image, 24)
        text = next(h for pos in offsets(image) if (h := header.unpack_from(image, pos))[0] == 1
                    and h[3] <= entry < h[3] + h[5])
        path = b"/test-ld\0"
        # GNU_STACK 与 RISC-V attributes 两个槽改作 PT_INTERP 和一字节 RW 段。
        header.pack_into(image, entries[0x6474e551], 3, 4, len(image), 0, 0, len(path), len(path), 1)
        shared = entry + 16
        header.pack_into(image, entries[0x70000003], 1, 6, text[2] + shared - text[3],
                         shared, shared, 1, 1, 1)
        (root / target).write_bytes(image + path)
        (root / target).chmod(0o755)


def verify_deadlock(lines):
    for expected in ("user: waiting on own empty pipe", "FocOS deadlock: 1 blocked tasks, no wake source",
                     "FocOS cleanup: reaped 1 background tasks",
                     "cannot run /init: errno 35"):
        if lines.count(expected) != 1:
            raise ValueError(f"missing deadlock evidence: {expected}")


def verify_seedless(lines):
    if lines.count("user: seedless auxv and getrandom PASS") != 1:
        raise ValueError("seedless libc startup data or getrandom result is incorrect")

def verify_cleanup(lines):
    markers = ("user: cleanup round 1 spawned background task",
               "FocOS cleanup: reaped 1 background tasks",
               "user: inter-group cleanup verified PASS")
    for marker in markers:
        verify_marker(lines, marker)
    positions = [lines.index(marker) for marker in markers]
    if positions != sorted(positions):
        raise ValueError("unexpected inter-group cleanup event order")


def local_fixture():
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        root = work / "root"
        root.mkdir()
        build_user("init.rs", root / "init", "-Crelocation-model=static", "-Clink-arg=-Ttext=0x20000")
        elf_fixtures(root)
        (root / "lib").mkdir()
        etc = root / "etc"
        etc.mkdir()
        for name, content in (
            ("passwd", "root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\n"),
            ("group", "root:x:0:\nnogroup:x:65534:\n"),
        ):
            path = etc / name
            path.write_text(content, encoding="ascii")
            path.chmod(0o644)
        for suite, marker in (("musl", b"M"), ("glibc", b"G")):
            lib = root / suite / "lib"
            lib.mkdir(parents=True)
            (lib / "suite-id").write_bytes(marker)
            (lib / "suite-link").symlink_to("suite-id" if suite == "musl" else "./suite-id")
            os.link(root / "init", root / suite / "app")
        (root / "no-newline").write_bytes(b"#!/init")
        (root / "no-newline").chmod(0o755)
        (root / "long-shebang").write_bytes(b"#!/init " + b"x" * 256)
        (root / "long-shebang").chmod(0o755)
        (root / "broken").write_bytes(b"invalid ELF")
        (root / "broken").chmod(0o755)
        (root / "byte-script").write_bytes(b"#!/init\n")
        (root / "byte-script").chmod(0o755)
        wrong_machine = bytearray((root / "init").read_bytes())
        wrong_machine[18:20] = (62).to_bytes(2, "little")  # ELF e_machine = EM_X86_64
        (root / "wrong-machine").write_bytes(wrong_machine)
        (root / "wrong-machine").chmod(0o755)
        (root / "letters").write_bytes(b"AB")
        disk = work / "process.img"
        with disk.open("wb") as stream:
            stream.truncate(16 * 1024 * 1024)
        subprocess.run(["mke2fs", "-q", "-F", "-t", "ext4", "-d", str(root), str(disk)],
                       env={**os.environ, "LC_ALL": "C"}, check=True)
        run_qemu(disk, "root=/dev/vda focos.check-irq focos.check-mm", "128M", "process-qemu-rv.log",
                 verify_processes, "PASS: CORE-001 user processes")
        run_qemu(disk, "root=/dev/vda init=/init -- console", "128M", "process-console.log",
                 partial(verify_marker, marker="user: shared console input PASS"),
                 "PASS: reopened console read, ppoll and pselect6",
                 exchange=((b"user: tty canon waiting", b"ab\x7fc\r"),
                           (b"user: tty ppoll waiting", b"P"), (b"user: tty pselect waiting", b"S"),
                           (b"user: tty read waiting", b"\r")))
        run_qemu(disk, "root=/dev/vda init=/init -- deadlock", "128M", "process-deadlock.log", verify_deadlock,
                 "PASS: scheduler reported deadlock and shut down", deadlock=True)
        cleanup_disk = work / "cleanup.img"
        shutil.copyfile(disk, cleanup_disk)
        run_qemu(cleanup_disk, "root=/dev/vda init=/init focos.repeat-init=2 -- cleanup", "128M",
                 "process-cleanup.log", verify_cleanup, "PASS: inter-group cleanup",
                 drive_mode="readonly=off", expected_exits=2)
        subprocess.run(["e2fsck", "-fn", str(cleanup_disk)], check=True, stdout=subprocess.DEVNULL)
        dtb = work / "seedless.dtb"
        subprocess.run(["qemu-system-riscv64", "-machine", f"virt,dumpdtb={dtb}", "-m", "128M",
                        "-smp", "1", "-nographic"], stdin=subprocess.DEVNULL, check=True)
        # 等长替换 FDT 字符串表中的属性名，保留其余设备、偏移与硬件配置。
        tree = dtb.read_bytes()
        names_at, = struct.unpack_from(">I", tree, 12)   # off_dt_strings
        names_len, = struct.unpack_from(">I", tree, 32)  # size_dt_strings
        end = names_at + names_len
        names = tree[names_at:end].replace(b"rng-seed\0", b"no--seed\0")
        dtb.write_bytes(tree[:names_at] + names + tree[end:])
        run_qemu(disk, "root=/dev/vda init=/init -- seedless", "128M", "process-seedless.log", verify_seedless,
                 "PASS: startup without a DTB RNG seed", dtb=dtb)

        # 仅此临时创建的盘原地写入，退出并卸载后从宿主机独立核对。
        run_qemu(disk, "root=/dev/vda init=/init -- vfs", "128M", "process-vfs.log",
                 partial(verify_marker, marker="user: VFS and shared file mappings PASS"),
                 "PASS: user VFS and shared file mappings", drive_mode="readonly=off")
        subprocess.run(["e2fsck", "-fn", str(disk)], check=True, stdout=subprocess.DEVNULL)
        saved = subprocess.check_output(["debugfs", "-R", "cat /mapped/result", str(disk)],
                                       stderr=subprocess.DEVNULL)
        if saved != b"Foc!":
            raise ValueError(f"unexpected mapped file after unmount: {saved!r}")
        inode = subprocess.check_output(["debugfs", "-R", "stat /mapped/times", str(disk)],
                                        stderr=subprocess.DEVNULL, text=True)
        for field, value in (("atime", 1_600_000_001), ("mtime", 1_700_000_001)):
            if not any(line.lstrip().startswith(f"{field}: 0x{value:08x}") for line in inode.splitlines()):
                raise ValueError(f"unexpected {field} after unmount: {inode}")
        print("PASS: e2fsck clean; debugfs verified mapped bytes and inode timestamps", flush=True)


def verify_marker(lines, marker):
    if lines.count(marker) != 1:
        raise ValueError(f"expected one line {marker!r}")


def verify_pipeline(lines):
    if lines.count("shell-pipeline=beta") != 1:
        raise ValueError("BusyBox shell pipeline did not produce beta")
    if ([line for line in lines if line in ("one", "two")] != ["one", "two"]
            or lines.index("two") != lines.index("one") + 1):
        raise ValueError("BusyBox while read did not output exactly two consecutive lines")


def verify_script_ran(lines):
    for case in ("clone", "exit", "fork", "pipe", "wait", "waitpid", "yield"):
        for marker in ("START", "END"):
            if lines.count(f"========== {marker} test_{case} ==========") != 1:
                raise ValueError(f"missing or repeated {marker} for test_{case}")
    # execve 成功后由替换进来的 echo 输出结果，原进程无法再打印 END。
    if ("========== START test_execve ==========" not in lines or
            "execve success." not in (line.strip() for line in lines)):
        raise ValueError("the execve replacement did not report its result")


def verify_group(lines, group, suite):
    verify_marker(lines, f"FocOS group done {suite}/{group} status=0")
    begin = f"#### OS COMP TEST GROUP START {group}-{suite} ####"
    end = f"#### OS COMP TEST GROUP END {group}-{suite} ####"
    if lines.count(begin) != 1 or lines.count(end) != 1:
        raise ValueError(f"incomplete {group}-{suite} group")
    begin_index, end_index = lines.index(begin), lines.index(end)
    if begin_index >= end_index:
        raise ValueError(f"out-of-order markers for {group}-{suite}")
    cases = lines[begin_index + 1:end_index]
    if group == "basic":
        verify_script_ran(cases)
    elif group == "libctest":
        verify_libctest(cases)
    elif not any(line.startswith(f"testcase {group} ") for line in cases):
        raise ValueError(f"no cases ran in {group}-{suite}")


def verify_libctest(lines):
    # 固定镜像有 217 个实际入口，判分器另有三个未收录进镜像的键。
    marker = re.compile(r"========== (START|END) entry-(static|dynamic)\.exe (\S+) ==========")
    pending = None
    seen = set()
    for line in lines:
        match = marker.fullmatch(line)
        if not match:
            continue
        action, kind, name = match.groups()
        key = (kind, name)
        if action == "START":
            if pending or key in seen:
                raise ValueError(f"overlapping or duplicate libctest case: {key}")
            pending = key
        else:
            if key != pending:
                raise ValueError(f"unmatched libctest end: {key}")
            seen.add(key)
            pending = None
    if pending or len(seen) != 217 or sum(k == "static" for k, _ in seen) != 107:
        raise ValueError("expected 107 static and 110 dynamic libctest cases")


def grade_group(output, judge_dir, group, suite):
    judge = judge_dir / f"judge_{group}-{suite}.py"
    allowed = {JUDGE_SHA[group]}
    if group == "libctest":
        allowed.add(LIBCTEST_MUSL_SHA)
        # 官方脚本按整行匹配 Pass!，只统一串口换行，保留其他字节和失败输出。
        output = output.replace("\r\n", "\n")
    if digest(judge) not in allowed:
        raise SystemExit(f"FAIL: unexpected official judge SHA-256: {judge}")
    result = subprocess.run([sys.executable, "-I", str(judge)], input=output, text=True,
                            capture_output=True, check=True)
    report = EVIDENCE_DIR / f"{group}-{suite}-judge.json"
    report.write_text(result.stdout, encoding="utf-8")
    cases = json.loads(result.stdout)
    field = "total" if group == "libctest" else "all"
    full = sum(c["pass"] == c[field] for c in cases)
    passed = sum(c["pass"] for c in cases)
    total = sum(c[field] for c in cases)
    print(f"Official judge {group}-{suite}: {full}/{len(cases)} full cases, "
          f"{passed}/{total} assertions; report: {report}", flush=True)
    return cases


def run_image(image, judge_dir=None, groups=("basic",)):
    image = image.resolve(strict=True)
    if digest(image) != IMAGE_SHA:
        raise SystemExit("FAIL: expected the pinned RISC-V image SHA-256")
    # 让真实 shell 建立管道、等待两个外部命令并检查命令替换返回的字节。
    pipeline = (r"set -e; value=$(/bin/busybox printf 'alpha\nbeta\n' | /bin/busybox grep '^beta$'); "
                "test x$value = xbeta; echo shell-pipeline=$value; "
                r"""printf 'one\ntwo\n' | while read line; do echo \"$line\"; done""")
    for suite in ("musl", "glibc"):
        args = f"focos.exec-suite={suite} focos.exec-cwd=/{suite}/basic -- /bin/sh"
        run_qemu(image, f'{args} -c "{pipeline}"', "1G", f"shell-{suite}.log",
                 verify_pipeline, f"PASS: BusyBox {suite} shell pipeline, image SHA256 {IMAGE_SHA}", drive_mode="snapshot=on")
        for group in groups:
            entry = f"focos.suites={suite} focos.groups={group}"
            check = partial(verify_group, group=group, suite=suite)
            output = run_qemu(image, entry, "1G", f"{group}-process-{suite}.log", check,
                              f"Captured {suite} {group} cases, image SHA256 {IMAGE_SHA}",
                              drive_mode="snapshot=on", timeout=600 if group == "libctest" else 120)
            if judge_dir:
                grade_group(output, judge_dir, group, suite)
            if group == "lua":
                # 原版 Lua 主程序即使脚本返回 -1 也可能正常退出，单独断言打开结果与读回字节。
                probe = ("assert(dofile('file_io.lua') == 0); local w = assert(io.open('test.txt','w')); "
                         "assert(w:write('FocOS-io')); assert(w:close()); local r = assert(io.open('test.txt','r')); "
                         "assert(r:read('*a') == 'FocOS-io'); assert(r:close()); print('lua: file bytes verified')")
                run_qemu(image, f'focos.exec-suite={suite} focos.exec-cwd=/{suite} -- ./lua -e "{probe}"', "1G", f"lua-io-{suite}.log",
                         partial(verify_marker, marker="lua: file bytes verified"),
                         f"PASS: {suite} Lua file create, write and read", drive_mode="snapshot=on")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path, help="固定的 2025 RISC-V 原版裸磁盘")
    parser.add_argument("--judge-dir", type=Path, help="官方 kernel/judge 目录，配合 --image 输出逐项成绩")
    parser.add_argument("--groups", nargs="+", choices=JUDGE_SHA, help="镜像中运行的组，默认 basic")
    selected = parser.parse_args()
    if (selected.judge_dir or selected.groups) and not selected.image:
        parser.error("--judge-dir and --groups require --image")
    if selected.image:
        run_image(selected.image, selected.judge_dir, selected.groups or ("basic",))
    else:
        local_fixture()
