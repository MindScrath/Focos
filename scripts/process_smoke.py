"""QEMU 用户进程验收，可选用固定比赛盘运行 basic、BusyBox 和 Lua。"""
import argparse
from functools import partial
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from official_test import IMAGE_SHA, digest
from smoke import ELF, EVIDENCE_DIR, ROOT, validate_result, write_log

# oscomp/autotest-for-oskernel 的 d1bb3a3c，每组的两套 libc 使用相同的官方脚本。
JUDGE_SHA = {
    "basic": "2fb7f8ccb5ed40f3698fbe030a37ae745b0f72b96de8832fad4c901f904bed57",
    "busybox": "307c6d0325abe22e35c3c3cc27566b41f26598e1e690d7e2a504aadab678d03d",
    "lua": "b07d38ab9bb12c67d1ef5c9adfcd9012671cdcb1c44f21498c9449f8e1b1634f",
}


def run_qemu(disk, bootargs, memory, log_name, verify, result_text):
    cmd = [
        "qemu-system-riscv64", "-machine", "virt", "-bios", "default",
        "-m", memory, "-smp", "1", "-nographic", "-no-reboot", "-append", bootargs,
        "-drive", f"file={str(disk).replace(',', ',,')},format=raw,if=none,id=root,readonly=on",
        "-device", "virtio-blk-device,drive=root", "-kernel", str(ELF),
    ]
    version = subprocess.check_output([cmd[0], "--version"], text=True).splitlines()[0]
    log = EVIDENCE_DIR / log_name
    try:
        result = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, timeout=120, text=True, errors="replace")
    except subprocess.TimeoutExpired as error:
        write_log(log, version, cmd, (error.stdout or b"").decode(errors="replace"), "TIMEOUT")
        raise SystemExit(f"FAIL: QEMU timed out; see {log}") from error
    try:
        validate_result(result.stdout, result.returncode)
        lines = result.stdout.splitlines()
        if lines.count("FocOS init exit=0") != 1:
            raise ValueError("PID 1 did not exit successfully")
        verify(lines)
    except ValueError as error:
        write_log(log, version, cmd, result.stdout, f"FAIL: {error}")
        raise SystemExit(f"FAIL: {error}; see {log}") from error
    write_log(log, version, cmd, result.stdout, result_text)
    print(f"{result_text}; log: {log}", flush=True)
    return result.stdout


def verify_processes(lines):
    for line in ("timer: initial SIE=0 restored, pending delivered once",
                 "timer: initial SIE=1 restored, pending delivered once", "user: preempted",
                 "user: registers, TLS and FCSR restored", "user: atomic pipe writev",
                 "user: child groups and automatic reaping",
                 "user: large write PASS", "user: large writev PASS",
                 "user: poll and select PASS", "user: pipe edges PASS", "user: byte argv/envp PASS",
                 "user: fork/exec/pipe/wait", "user: fault isolated", "user: process checks passed"):
        if lines.count(line) != 1:
            raise ValueError(f"expected one line {line!r}")
    counts = [int(m[1]) for line in lines if (m := re.fullmatch(r"FocOS tasks: preemptions=(\d+)", line))]
    if len(counts) != 1 or counts[0] < 1:
        raise ValueError("no timer-driven switch to a second runnable task")


def local_fixture():
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        root = work / "root"
        root.mkdir()
        subprocess.run([
            "rustc", "--edition=2024", "--target=riscv64gc-unknown-none-elf",
            "-Cpanic=abort", "-Copt-level=s", "-Crelocation-model=static",
            "-Clink-arg=-Ttext=0x20000", "-o", str(root / "init"),
            str(ROOT / "tests/process/init.rs"),
        ], check=True)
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
            stream.truncate(8 * 1024 * 1024)
        subprocess.run(["mke2fs", "-q", "-F", "-t", "ext4", "-d", str(root), str(disk)],
                       env={**os.environ, "LC_ALL": "C"}, check=True)
        run_qemu(disk, "focos.check-irq", "128M", "process-qemu-rv.log",
                 verify_processes, "PASS: CORE-001 user processes")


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
    begin = f"#### OS COMP TEST GROUP START {group}-{suite} ####"
    end = f"#### OS COMP TEST GROUP END {group}-{suite} ####"
    if lines.count(begin) != 1 or lines.count(end) != 1:
        raise ValueError(f"incomplete {group}-{suite} group")
    cases = lines[lines.index(begin) + 1:lines.index(end)]
    if not any(line.startswith(f"testcase {group} ") for line in cases):
        raise ValueError(f"no cases ran in {group}-{suite}")


def grade_group(output, judge_dir, group, suite):
    judge = judge_dir / f"judge_{group}-{suite}.py"
    if digest(judge) != JUDGE_SHA[group]:
        raise SystemExit(f"FAIL: unexpected official judge SHA-256: {judge}")
    result = subprocess.run([sys.executable, "-I", str(judge)], input=output, text=True,
                            capture_output=True, check=True)
    report = EVIDENCE_DIR / f"{group}-{suite}-judge.json"
    report.write_text(result.stdout, encoding="utf-8")
    cases = json.loads(result.stdout)
    full = sum(c["pass"] == c["all"] for c in cases)
    passed = sum(c["pass"] for c in cases)
    total = sum(c["all"] for c in cases)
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
        args = f"init=/{suite}/busybox cwd=/{suite}/basic -- sh"
        run_qemu(image, f'{args} -c "{pipeline}"', "1G", f"shell-{suite}.log",
                 verify_pipeline, f"PASS: BusyBox {suite} shell pipeline, image SHA256 {IMAGE_SHA}")
        for group in groups:
            if group == "basic":
                entry, check = f"{args} ./run-all.sh", verify_script_ran
            else:
                entry = f"init=/{suite}/busybox cwd=/{suite} -- sh ./{group}_testcode.sh"
                check = partial(verify_group, group=group, suite=suite)
            output = run_qemu(image, entry, "1G", f"{group}-process-{suite}.log", check,
                              f"Captured {suite} {group} cases, image SHA256 {IMAGE_SHA}")
            if judge_dir:
                grade_group(output, judge_dir, group, suite)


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
