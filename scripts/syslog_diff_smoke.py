#!/usr/bin/env python3
"""在 FocOS 和可选的 RISC-V Linux 上运行同一个 syslog 测试 ELF。"""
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

EXPECTED = {
    "root_invalid_neg": -22,
    "root_invalid_11": -22,
    "root_close_0": 0,
    "root_open_1": 0,
    "root_size_buf_pow2": 1,
    "root_unread_initial_gt0": 1,
    "root_read_all_null_zero": -22,
    "root_read_all_null_16": -22,
    "root_read_all_neg_len": -22,
    "root_read_all_valid_zero": 0,
    "root_read_all_bad_ptr": -14,
    "root_read_all_initial_gt0": 1,
    "root_read_16": 16,
    "root_unread_delta_16": 16,
    "root_read_all_unchanged_by_read": 1,
    "root_clear_5": 0,
    "root_read_all_after_clear": 0,
    "root_unread_preserved_by_clear": 1,
    "root_lvl_0": -22,
    "root_lvl_9": -22,
    "root_lvl_1": 0,
    "root_lvl_7": 0,
    "root_off_6": 0,
    "root_on_7": 0,
    "unpriv_invalid_11": -1,
    "unpriv_close_0": -1,
    "unpriv_open_1": -1,
    "unpriv_read_2": -1,
    "unpriv_read_all_3_ok": 1,
    "unpriv_read_clear_4": -1,
    "unpriv_clear_5": -1,
    "unpriv_off_6": -1,
    "unpriv_on_7": -1,
    "unpriv_lvl_8_ok": -1,
    "unpriv_lvl_8_bad": -1,
    "unpriv_size_unread_9": -1,
    "unpriv_size_buf_10_ok": 1,
}
DONE = "SYSLOG_DIFF_DONE"
CASE = re.compile(r"CASE ([a-z0-9_]+) = (-?[0-9]+)")


def parse_cases(output):
    cases = {}
    done = False
    for line in output.splitlines():
        if line == "SYSLOG_DIFF_FAILED":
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
            cases[name] = int(value)
    if not done:
        raise ValueError(f"missing {DONE}")
    return cases


def differences(expected, actual):
    return {
        name: {"expected": expected.get(name), "actual": actual.get(name)}
        for name in sorted(expected.keys() | actual.keys())
        if expected.get(name) != actual.get(name)
    }


def qemu(kernel, *options):
    return [
        "qemu-system-riscv64", "-machine", "virt", "-bios", "default",
        "-m", "128M", "-smp", "1", "-nographic", "-no-reboot",
        "-kernel", str(kernel), *options,
    ]


def capture(command, log):
    try:
        result = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, timeout=120)
    except subprocess.TimeoutExpired as error:
        log.write_bytes(error.stdout or b"")
        raise ValueError(f"QEMU timed out; see {log}") from error
    log.write_bytes(result.stdout)
    return result.stdout.decode(errors="replace"), result.returncode


def make_initramfs(root, archive):
    with archive.open("wb") as output:
        subprocess.run(["cpio", "--quiet", "-o", "-H", "newc", "-R", "0:0"],
                       cwd=root, input=b"init\n", stdout=output, check=True)


def run(args):
    args.out.mkdir(parents=True, exist_ok=True)
    evidence_path = args.out / "result.json"
    report = {
        "result": "FAIL",
        "contract_scope": (
            "Defined 37-case syslog differential contract under euid-based "
            "dmesg_restrict=0 baseline (does not claim full CAP_SYSLOG/LSM, "
            "/dev/kmsg structured record, or printk formatting equivalence)"
        ),
        "credential_environment": (
            "PID 1 runs as UID/EUID/GID/EGID=0; unprivileged child runs after "
            "setresgid(65534, 65534, 65534) and setresuid(65534, 65534, 65534) "
            "with Linux default dmesg_restrict=0"
        ),
        "normalization_rules": [
            "Decode serial bytes with UTF-8 replacement and splitlines() (normalizing CRLF to LF)",
            "Ignore firmware/kernel boot banners and Linux init-exit panic stack trace",
            "Require exact single SYSLOG_DIFF_DONE marker and no SYSLOG_DIFF_FAILED marker",
            "Guest normalizes implementation-dependent positive sizes (LOG_BUF_LEN power-of-two, initial boot log > 0) to 0/1 predicates while comparing exact errno/byte-delta integers",
        ],
        "runs": {},
    }
    try:
        if not ELF.is_file():
            raise ValueError("FocOS ELF missing; run make build")
        if args.linux_kernel and not args.linux_kernel.is_file():
            raise ValueError(f"Linux Image missing: {args.linux_kernel}")
        report["qemu"] = subprocess.check_output(
            ["qemu-system-riscv64", "--version"], text=True).splitlines()[0]
        with tempfile.TemporaryDirectory(prefix="focos-syslog-") as temp:
            work = Path(temp)
            root = work / "root"
            root.mkdir()
            init = root / "init"
            build_user("syslog_diff.rs", init)
            init.chmod(0o755)
            report["init_sha256"] = hashlib.sha256(init.read_bytes()).hexdigest()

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
                    "kernel_sha256": hashlib.sha256(kernel.read_bytes()).hexdigest(),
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
                    cases = parse_cases(output)
                    run_report["cases"] = cases
                    # Linux 在 PID 1 退出时打印 panic 并重启，-no-reboot 使 QEMU 结束。
                    if name == "linux":
                        if not re.search(
                            r"Attempted to kill init! exitcode=0x0+\b", output
                        ):
                            raise ValueError("missing successful Linux init exit")
                        banner = re.search(r"Not tainted ([^\r\n]+)", output)
                        if banner:
                            run_report["linux_kernel_release"] = banner.group(1).strip()
                    run_report["differences_from_expected"] = differences(EXPECTED, cases)
                    failed |= bool(run_report["differences_from_expected"])
                except ValueError as error:
                    run_report["error"] = str(error)
                    failed = True

            focos = report["runs"]["focos"].get("cases")
            linux = report["runs"].get("linux", {}).get("cases")
            if focos is not None and linux is not None:
                report["differences_linux_vs_focos"] = differences(linux, focos)
                failed |= bool(report["differences_linux_vs_focos"])
            if failed:
                raise ValueError("syslog contract or differential check failed")
            report["result"] = "PASS"
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        report["error"] = str(error)
        print(f"FAIL: {error}; see {evidence_path}", file=sys.stderr)
        return 1
    finally:
        evidence_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    scope = (
        "FocOS vs reference Linux, 0 differences on defined contract"
        if args.linux_kernel
        else "FocOS defined contract"
    )
    print(f"PASS: syslog {len(EXPECTED)}/37 defined contract cases ({scope}); evidence: {evidence_path}")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux-kernel", type=Path, metavar="Image")
    parser.add_argument("--out", type=Path, default=EVIDENCE_DIR / "syslog-diff")
    return run(parser.parse_args())


if __name__ == "__main__":
    sys.exit(main())
