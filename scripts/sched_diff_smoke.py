#!/usr/bin/env python3
"""在 FocOS 和可选的 RISC-V Linux 上运行同一个实时调度测试 ELF。"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from process_smoke import build_user
from smoke import ELF, EVIDENCE_DIR, validate_result
from syslog_diff_smoke import capture, differences, make_initramfs, qemu

EXPECTED = {
    "priority_min_fifo": 1,
    "priority_max_fifo": 99,
    "priority_min_rr": 1,
    "priority_max_rr": 99,
    "priority_max_other": 0,
    "priority_max_batch": 0,
    "priority_max_idle": 0,
    "priority_bad_pol": -22,
    "rr_neg_pid": -22,
    "rr_missing_pid": -3,
    "rr_null_tp": -14,
    "rr_fifo_ns_eq0": 1,
    "rr_rr_ns_gt0": 1,
    "missing_pid_setsched": -3,
    "missing_pid_bad_prio": -3,
    "null_param_setsched": -22,
    "neg_pol_setsched": -22,
    "bad_pointer_setsched": -14,
    "getattr_null_uattr_einval": -22,
    "init_rtprio_soft": 0,
    "init_rtprio_hard": 0,
    "set_fifo_reset": 0,
    "getsched_with_reset": 1073741825,
    "getattr_flags_reset": 1,
    "child_policy_after_reset": 0,
    "child_prio_after_reset": 0,
    "child_getattr_flags": 0,
    "setattr_unknown_flag": -22,
    "setattr_reset_ok": 0,
    "getattr_flags_after_setattr": 1,
    "getattr_priority_after_setattr": 10,
    "seteuid_unpriv_other_eperm": -1,
    "unpriv_fifo_eperm": -1,
    "unpriv_fifo_badprio_einval": -22,
    "unpriv_badpol_einval": -22,
    "unpriv_raise_rlimit_eperm": -1,
    "unpriv_setrlimit_raise_eperm": -1,
    "unpriv_batch_ok": 0,
    "unpriv_idle_ok": 0,
    "unpriv_idle_to_other_eperm": -1,
    "rtprio20_fifo_20_ok": 0,
    "rtprio20_fifo_21_eperm": -1,
    "rtprio20_other_uid_eperm": -1,
    "rtprio20_other_uid_prlimit_eperm": -1,
    "rtprio20_other_uid_setaffinity_eperm": -1,
    "rtprio20_clear_reset_eperm": -1,
    "rtprio20_keep_reset_ok": 0,
    "rtprio20_setparam_ok": 0,
    "rtprio20_setparam_keeps_reset": 1,
    "rtprio20_setattr_over_limit": -1,
    "fifo_strict_prio_order": 2319,
    "fifo_no_timeslice_and_yield": 123,
    "rr_timeslice_and_starve_other": 1,
    "wakeup_preempts_lower_fifo": 1,
    "syscall_wakeup_preempts_and_keeps_head": 1234,
    "self_demote_to_equal_peer": 132,
    "self_demote_below_peer_keeps_head": 1243,
}
DONE = "SCHED_DIFF_DONE"
CASE = re.compile(r"CASE ([a-z0-9_]+) = (-?(?:0|[1-9][0-9]*))")


def parse_cases(output):
    cases = {}
    done = False
    for line in output.splitlines():
        if line == "SCHED_DIFF_FAILED":
            raise ValueError("guest assertion failed")
        if line == DONE:
            if done:
                raise ValueError(f"duplicate {DONE}")
            done = True
        elif line.startswith("CASE "):
            match = CASE.fullmatch(line)
            if not match:
                raise ValueError(f"malformed case: {line!r}")
            name, value = match.groups()
            if done or name in cases:
                raise ValueError(f"late or duplicate case: {name}")
            if str(int(value)) != value:
                raise ValueError(f"non-canonical integer in case: {name}")
            cases[name] = int(value)
    if not done:
        raise ValueError(f"missing {DONE}")
    return cases


def linux_release(output):
    # quiet 下仍保留 PID 1 成功退出时的 panic 信息和版本。
    if not re.search(r"Attempted to kill init! exitcode=0x0+\b", output):
        raise ValueError("missing successful Linux init exit")
    match = re.search(r"Linux version (\S+)", output)
    if match is None:
        match = re.search(r"(?:Not tainted|Tainted: [^\r\n]*?)\s+(\d+\.\d+\.\S+)", output)
    if match is None:
        raise ValueError("missing Linux kernel release")
    return match.group(1)


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def run(args):
    evidence = args.out / "result.json"
    args.out.mkdir(parents=True, exist_ok=True)
    report = {
        "result": "FAIL",
        "contract_scope": (
            f"{len(EXPECTED)} defined ABI, credential and execution-order cases on a single "
            "RISC-V hart (-smp 1); excludes SMP load balancing, CFS/EEVDF nice weights, "
            "and full CAP_SYS_NICE or LSM semantics"
        ),
        "credential_environment": (
            "PID 1 starts with UID/EUID/GID/EGID=0 and RLIMIT_RTPRIO=[0,0]. "
            "The seteuid case sets only EUID to 65534, retaining real and saved UID 0. "
            "The other unprivileged children set all three GIDs and UIDs to 65534. "
            "The rtprio20 child inherits a soft and hard RLIMIT_RTPRIO of 20."
        ),
        "normalization_rules": [
            "Decode UTF-8 with replacement and split lines (CRLF to LF).",
            "Ignore boot and shutdown logs. Require one SCHED_DIFF_DONE and no SCHED_DIFF_FAILED.",
            "Compare canonical CASE names and integers in emitted order.",
            "Check RR interval positivity and shared-memory event sequences in the guest.",
        ],
        "linux_kernel_release": None,
        "runs": {},
    }
    try:
        if not ELF.is_file():
            raise ValueError("FocOS ELF missing; run make build")
        if args.linux_kernel and not args.linux_kernel.is_file():
            raise ValueError(f"Linux Image missing: {args.linux_kernel}")
        report["qemu"] = subprocess.check_output(
            ["qemu-system-riscv64", "--version"], text=True).splitlines()[0]
        with tempfile.TemporaryDirectory(prefix="focos-sched-") as temp:
            work = Path(temp)
            root = work / "root"
            root.mkdir()
            init = root / "init"
            build_user("sched_diff.rs", init)
            init.chmod(0o755)
            report["init_sha256"] = sha256(init)

            disk = work / "root.ext4"
            subprocess.run(["mke2fs", "-q", "-F", "-t", "ext4", "-d", str(root),
                            str(disk), "16M"], check=True)
            kernels = {
                "focos": (ELF, qemu(ELF, "-append", "init=/init", "-drive",
                                    f"file={disk},format=raw,if=none,id=root,readonly=on",
                                    "-device", "virtio-blk-device,drive=root")),
            }
            if args.linux_kernel:
                initrd = work / "initramfs.cpio"
                make_initramfs(root, initrd)
                kernels["linux"] = (args.linux_kernel, qemu(
                    args.linux_kernel, "-initrd", str(initrd), "-append",
                    "console=ttyS0 rdinit=/init quiet panic=-1"))

            failed = False
            for name, (kernel, command) in kernels.items():
                log = args.out / f"{name}.log"
                run_report = report["runs"][name] = {
                    "kernel_sha256": sha256(kernel),
                    "command": command,
                    "serial_log": log.name,
                }
                try:
                    output, code = capture(command, log)
                    run_report["qemu_exit"] = code
                    if name == "focos":
                        validate_result(output, code)
                        if output.splitlines().count("FocOS init exit=0") != 1:
                            raise ValueError("expected exactly one successful FocOS init exit")
                    elif code != 0:
                        raise ValueError(f"Linux QEMU exited with status {code}")
                    else:
                        report["linux_kernel_release"] = linux_release(output)
                    cases = parse_cases(output)
                    run_report["cases"] = cases
                    run_report["differences_from_expected"] = differences(EXPECTED, cases)
                    run_report["expected_order"] = list(cases) == list(EXPECTED)
                    failed |= bool(run_report["differences_from_expected"])
                    failed |= not run_report["expected_order"]
                except ValueError as error:
                    run_report["error"] = str(error)
                    failed = True

            focos = report["runs"]["focos"].get("cases")
            linux = report["runs"].get("linux", {}).get("cases")
            if focos is not None and linux is not None:
                report["differences_linux_vs_focos"] = differences(linux, focos)
                failed |= bool(report["differences_linux_vs_focos"])
            if failed:
                raise ValueError("scheduler contract or differential check failed")
            report["result"] = "PASS"
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        report["error"] = str(error)
        print(f"FAIL: {error}; see {evidence}", file=sys.stderr)
        return 1
    finally:
        evidence.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    scope = "FocOS vs reference Linux, 0 differences" if args.linux_kernel else "FocOS only"
    print(f"PASS: sched {len(EXPECTED)}/{len(EXPECTED)} defined contract cases ({scope}); evidence: {evidence}")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux-kernel", type=Path, metavar="Image")
    parser.add_argument("--out", type=Path, default=EVIDENCE_DIR / "sched-diff")
    return run(parser.parse_args())


if __name__ == "__main__":
    sys.exit(main())
