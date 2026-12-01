"""用固定 2025 比赛盘复跑 UnixBench、lmbench 进程及 libc 线程用例。"""
import argparse
import base64
import gzip
from functools import partial
from pathlib import Path
import re

from official_test import IMAGE_SHA, digest
from process_smoke import run_qemu

UNIXBENCH = """DHRY2 WHETSTONE SYSCALL CONTEXT PIPE SPAWN EXECL
FS_WRITE_SMALL FS_READ_SMALL FS_COPY_SMALL FS_WRITE_MIDDLE FS_READ_MIDDLE FS_COPY_MIDDLE
FS_WRITE_BIG FS_READ_BIG FS_COPY_BIG SHELL1 SHELL8 SHELL16 ARITHOH SHORT INT LONG FLOAT
DOUBLE HANOI EXEC""".split()


def unixbench(lines, suite, require_all, prepared=False):
    begin, end = (f"#### OS COMP TEST GROUP {tag} unixbench-{suite} ####" for tag in ("START", "END"))
    if lines.count(begin) != 1 or lines.count(end) != 1:
        raise ValueError("incomplete UnixBench script")
    if prepared and lines.count("sort.src: OK") != 1:
        raise ValueError("missing verification of the supplied original sort input")
    for line in lines:
        if re.search(r"not found|Permission denied|No such file|can.t open|exec /bin/true failed|Bad wait status|Fork failed", line, re.I):
            raise ValueError(f"workload error: {line}")
    results = {}
    for line in lines[lines.index(begin) + 1:lines.index(end)]:
        match = re.fullmatch(r"Unixbench (\w+) test\([^)]+\): ([\d.]+)", line)
        if match:
            if match[1] in results or match[1] not in UNIXBENCH:
                raise ValueError(f"unexpected or duplicate metric: {match[1]}")
            results[match[1]] = float(match[2])
    missing = sorted(set(UNIXBENCH) - results.keys())
    zero = sorted(name for name, value in results.items() if value == 0)
    print(f"UnixBench {suite}: {len(results)}/{len(UNIXBENCH)} metrics emitted, "
          f"{len(results) - len(zero)} positive; zero {zero}; missing {missing}", flush=True)
    if zero:
        raise ValueError(f"workloads reported zero completed iterations: {zero}")
    if missing and (require_all or set(missing) != {"SHELL1", "SHELL8", "SHELL16"}):
        raise ValueError(f"missing measurements: {missing}")
    if missing and sum("./multi.sh" in line and "didn't exec" in line for line in lines) != 3:
        raise ValueError("missing shell metrics without the pinned image's three exec failures")


SORT_SHA = "1feb22f7597b95f7e37f41c36bfe0b713f68cd37666b3125df01e01a875cdf81"


def unixbench_inputs(source):
    if digest(source) != SORT_SHA:
        raise ValueError("unexpected scripts/unixbench/sort.src")
    data = base64.b64encode(gzip.compress(source.read_bytes(), mtime=0)).decode("ascii")
    # 命令只作用于 QEMU 临时写快照。cp 从镜像中可执行的 test.sh 取得创建模式。
    return (
        f"set -e; printf %s {data} | ./busybox base64 -d | ./busybox gzip -dc > sort.src; "
        f"echo '{SORT_SHA}  sort.src' | ./busybox sha256sum -c -; "
        "for f in multi.sh tst.sh; do ./busybox mv $f $f.original; ./busybox cp test.sh $f; "
        "./busybox cat $f.original > $f; ./busybox cmp $f.original $f; test -x $f; done; "
    )


def shell_workers(lines, jobs):
    if (lines.count("sort.src: OK") != 1 or lines.count("worker-done") != jobs
            or lines.count("runtime-status=0") != 1):
        raise ValueError(f"expected {jobs} completed UnixBench workers")
    if any(re.search(r"not found|Permission denied|No such file|can.t open", line, re.I) for line in lines):
        raise ValueError("a UnixBench worker reported an error")


def measure(lines, pattern):
    if any(re.search(r"(^execve?:|not found|Permission denied|cannot execute)", line, re.I)
           for line in lines):
        raise ValueError("benchmark helper failed")
    metrics = [m for line in lines if (m := re.fullmatch(pattern, line))]
    if lines.count("runtime-status=0") != 1 or len(metrics) != 1 or float(metrics[0][1]) <= 0:
        raise ValueError(f"no successful measurement matching {pattern!r}")


def pthread(lines, kind, case):
    # 冻结版 runtest.c 成功也返回 1。逐项核对指定包装程序的结果。
    label = f"entry-{kind}.exe {case}"
    start = f"========== START {label} =========="
    end = f"========== END {label} =========="
    if lines.count(start) == 1 and lines.count(end) == 1:
        between = lines[lines.index(start) + 1:lines.index(end)]
        if between == ["Pass!"] and lines.count("runtime-status=1") == 1:
            return
    raise ValueError(f"no clean libctest pass for {label}")


def run(image, suite, groups, require_all=False, sort_source=None):
    args = f"init=/{suite}/busybox cwd=/{suite} -- sh"

    def shell(label, command, verify, seconds=180):
        # shell 保持为 PID 1。lmbench 的工作进程会主动退出以 PID 1 为父进程的情形。
        boot = f'{args} -c "{command}; echo runtime-status=$?"'
        run_qemu(image, boot, "1G", f"runtime-{suite}-{label}.log", verify,
                 f"PASS {suite} {label}", drive_mode="snapshot=on", timeout=seconds)

    if "unixbench" in groups:
        label = "unixbench-prepared" if sort_source else "unixbench"
        init = f"{args} ./unixbench_testcode.sh"
        if sort_source:
            init = f'{args} -c "{unixbench_inputs(sort_source)}./busybox sh ./unixbench_testcode.sh"'
        run_qemu(image, init, "1G", f"runtime-{suite}-{label}.log",
                 partial(unixbench, suite=suite, require_all=require_all or bool(sort_source), prepared=bool(sort_source)),
                 f"Captured {suite} {label} measurements", drive_mode="snapshot=on", timeout=1500)
    if "shell-workers" in groups:
        # 原 multi.sh 启动全部并发任务。仅在独立快照内包一层，给实际完成的任务计数。
        wrapper = (f"#!/{suite}/busybox sh\n./busybox sh -e ./tst.sh.original \"$@\" "
                   "&& echo worker-done\n").encode()
        encoded = base64.b64encode(wrapper).decode("ascii")
        for jobs in (8, 16):
            cmd = (unixbench_inputs(sort_source)
                   + f"printf %s {encoded} | ./busybox base64 -d > tst.sh; ./multi.sh {jobs}")
            shell(f"shell-workers-{jobs}", cmd, partial(shell_workers, jobs=jobs), seconds=900)
    if "lmbench" in groups:
        for op, label in (("fork", r"fork\+exit"), ("exec", r"fork\+execve"), ("shell", r"fork\+/bin/sh -c")):
            # 冻结盘的 hello 是指向制盘机绝对路径的无 shebang 脚本。仅在快照里给原版
            # lmbench_all hello 子命令加可执行入口，先观察它真的输出 Hello world。
            prepare = "" if op == "fork" else (
                "./busybox mkdir -p /tmp && ./busybox cp hello /tmp/hello && "
                f"printf '#!/{suite}/lmbench_all hello\\n' >/tmp/hello && "
                "/tmp/hello | ./busybox grep -x 'Hello world' && "
            )
            shell(f"lat-proc-{op}", f"{prepare}./lmbench_all lat_proc -P 1 {op}",
                  partial(measure, pattern=rf"Process {label}: ([0-9]+(?:\.[0-9]+)?) microseconds"))
        for op, label in (("install", "Signal handler installation"), ("catch", "Signal handler overhead")):
            shell(f"lat-sig-{op}", f"./lmbench_all lat_sig -P 1 {op}",
                  partial(measure, pattern=rf"{label}: ([0-9]+(?:\.[0-9]+)?) microseconds"))
    if "pthread" in groups:
        for kind in ("static", "dynamic"):
            cases = ["pthread_cond", "pthread_condattr_setclock", "pthread_tsd",
                     "pthread_robust_detach", "pthread_rwlock_ebusy"]
            if kind == "dynamic":
                cases += ["sem_init", "tls_init", "tls_local_exec"]
            for case in cases:
                shell(f"{kind}-{case}", f"./runtest.exe -w entry-{kind}.exe {case}", partial(pthread, kind=kind, case=case))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", required=True, type=Path)
    parser.add_argument("--suite", choices=("musl", "glibc"), required=True)
    parser.add_argument("--groups", nargs="+", choices=("unixbench", "lmbench", "pthread", "shell-workers"), required=True)
    parser.add_argument("--require-all", action="store_true", help="缺少任一原版 UnixBench 指标即失败")
    parser.add_argument("--unixbench-sort-source", type=Path, help="在单独快照内补入同版输入及执行位")
    args = parser.parse_args()
    if args.unixbench_sort_source and not {"unixbench", "shell-workers"}.intersection(args.groups):
        parser.error("--unixbench-sort-source requires unixbench or shell-workers")
    if "shell-workers" in args.groups and not args.unixbench_sort_source:
        parser.error("--groups shell-workers requires --unixbench-sort-source")
    if digest(args.image) != IMAGE_SHA:
        raise SystemExit("expected the pinned RISC-V image")
    run(args.image.resolve(strict=True), args.suite, args.groups, args.require_all, args.unixbench_sort_source)
