"""单核 QEMU 快照扫描冻结盘 LTP 目录。包含 helper，退出码不能当官方得分。"""

import argparse
import concurrent.futures
from fnmatch import fnmatchcase
import hashlib
import json
import os
import re
import select
import subprocess
import time
from collections import Counter
from pathlib import Path


def run_range(start_idx, end_idx, case=None):
    sh = (
        "i=0; for f in ltp/testcases/bin/*; do i=$((i+1)); "
        f"[ $i -lt {start_idx} ] && continue; [ $i -gt {end_idx} ] && break; "
        f"[ -f $f ] || continue; c=${{f##*/}}; echo ===CASE:$i:$c===; "
        "$f; echo ===RC:$?===; [ $((i % 15)) -eq 0 ] && "
        "rm -rf /tmp/LTP_* /tmp/tst* /tmp/mmap* 2>/dev/null; done; echo ===RANGE_DONE==="
    )
    if case is not None:
        # 单项独立快照，编号只用于区分本次输出文件。
        sh = (f"echo ===CASE:{start_idx}:{case}===; ltp/testcases/bin/{case}; "
              "echo ===RC:$?===; echo ===RANGE_DONE===")
    cmd = [
        "qemu-system-riscv64",
        "-machine",
        "virt",
        "-bios",
        "default",
        "-m",
        "1G",
        "-smp",
        "1",
        "-nographic",
        "-no-reboot",
        "-rtc",
        "base=utc",
        "-drive",
        f"file={IMG},format=raw,if=none,id=root,snapshot=on",
        "-device",
        "virtio-blk-device,drive=root",
        "-kernel",
        KERNEL,
        "-append",
        f'focos.exec-suite={SUITE} -- /bin/sh -c "{sh}"',
    ]
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    fd = proc.stdout.fileno()
    os.set_blocking(fd, False)
    buf, t_case, t_last_io, in_case, timed_out = (
        bytearray(),
        time.monotonic(),
        time.monotonic(),
        False,
        False,
    )
    # 定向模式每个用例独占快照，允许静默运行到单项期限。全量扫描保留原基线条件。
    idle_limit = 20.0 if case is not None else 10.0
    while True:
        now = time.monotonic()
        if (in_case and (now - t_case > 20.0 or now - t_last_io > idle_limit)) or (
            not in_case and now - t_case > 25.0
        ):
            timed_out = True
            proc.kill()
            break
        r, _, _ = select.select([fd], [], [], 0.2)
        if r:
            try:
                chunk = os.read(fd, 65536)
            except BlockingIOError:
                continue
            if not chunk:
                break
            buf.extend(chunk)
            t_last_io = time.monotonic()
            tail = buf[-len(chunk) - 12:]
            if b"===CASE:" in tail or b"===RC:" in tail:
                t_case = t_last_io
                if b"===CASE:" in tail:
                    in_case = True
            if b"===RANGE_DONE===" in buf[-len(chunk) - 20:]:
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                break
        elif proc.poll() is not None:
            try:
                while c := os.read(fd, 65536):
                    buf.extend(c)
            except BlockingIOError:
                pass
            break
    try:
        proc.wait(timeout=2)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
    proc.stdout.close()
    (OUT_DIR / f"{start_idx}-{end_idx}.log").write_bytes(buf)
    return (
        buf.decode("utf-8", "replace").replace("\x00", "").replace("\r", ""),
        timed_out,
    )


def process_range(start_idx, end_idx, case=None):
    out_path = os.path.join(OUT_DIR, f"{start_idx:04d}_{end_idx:04d}.json")
    results, cur = {}, start_idx
    while cur <= end_idx:
        out, q_timeout = run_range(cur, end_idx, case)
        last_idx = None
        for blk in out.split("===CASE:")[1:]:
            lines = blk.splitlines()
            if not lines or ":" not in lines[0]:
                continue
            idx_s, name = lines[0].replace("===", "").strip().split(":", 1)
            try:
                idx = int(idx_s)
            except ValueError:
                continue
            if not cur <= idx <= end_idx or (last_idx is not None and idx <= last_idx):
                raise RuntimeError(f"invalid case index {idx}")
            last_idx = idx
            body = "\n".join(lines[1:])
            st, rc = classify(body, q_timeout)
            if rc is not None:
                sigs = [
                    l.strip()
                    for l in body.splitlines()
                    if any(
                        k in l
                        for k in (
                            "TFAIL",
                            "TBROK",
                            "TCONF",
                            "ENOSYS",
                            "not supported",
                            "Function not implemented",
                            "not found",
                            "Permission denied",
                            "Summary:",
                            "failed",
                            "Failed",
                        )
                    )
                ]
                results[name] = {
                    "idx": idx,
                    "status": st,
                    "rc": rc,
                    "detail": " | ".join(sigs[:4])[:400],
                }
            else:
                tail = " | ".join(
                    l.strip() for l in body.splitlines()[-8:] if l.strip()
                )[:500]
                results[name] = {"idx": idx, "status": st, "rc": -1, "detail": tail}
                break
        if "===RANGE_DONE===" in out:
            break
        if last_idx is None:
            results[f"__BOOT_FAIL_{cur}__"] = {
                "idx": cur,
                "status": "BOOT_FAIL",
                "rc": -1,
                "detail": out[-300:],
            }
            cur += 1
        else:
            cur = last_idx + 1
    tmp = out_path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(results, f, indent=1)
    os.replace(tmp, out_path)
    return results


def classify(body, timeout):
    # 启动入口也通过 panic_handler 报告 init 失败，保留原始串口供复核。
    if "FOCOS_PANIC" in body or "panicked at" in body:
        if "FocOS deadlock:" in body and "cannot run /sbin/init: errno 35" in body:
            return "DEADLOCK", None
        if re.search(r"FocOS init exit=[1-9]\d*", body) and "failed: init failed" in body:
            return "INIT_EXIT", None
        return "PANIC", None
    # helper 可能没有输出行尾换行。
    markers = re.findall(r"===RC:(\d+)===", body)
    if not markers:
        return ("TIMEOUT" if timeout else "NO_RC"), None
    rc = int(markers[-1])
    return {0: "PASS", 32: "TCONF", 126: "EXEC_ERR", 127: "EXEC_ERR"}.get(rc, "FAIL"), rc


def sha(path):
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for data in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(data)
    return digest.hexdigest()


def inventory(image, suite):
    raw_ls = subprocess.check_output(
        ["debugfs", "-R", f"ls -p /{suite}/ltp/testcases/bin", image],
        stderr=subprocess.DEVNULL,
    ).decode("utf-8", "replace")
    # shell glob 编号包含子目录，-f 会跳过它们。按名字核对覆盖，不能简单减小上界。
    entries = [line.split("/") for line in raw_ls.splitlines()
               if re.match(r"^/[0-9]+/[0-9]+/", line) and not line.split("/")[5].startswith(".")
               and line.split("/")[5]]
    total_entries = len(entries)
    expected = {entry[5] for entry in entries if not entry[2].startswith("04")}
    return total_entries, expected


def select_cases(expected, patterns):
    selected = set()
    for pattern in patterns:
        matched = {name for name in expected if fnmatchcase(name, pattern)}
        if not matched:
            raise SystemExit(f"no matching LTP cases: {pattern}")
        selected.update(matched)
    # 只有镜像中安全的文件名会拼入 guest shell；不展开用户输入的表达式。
    if not all(re.fullmatch(r"[a-zA-Z0-9_.+-]+", name) for name in selected):
        raise SystemExit("unsafe LTP filename")
    return sorted(selected)


def verify(all_results, expected):
    if not expected or set(all_results) != expected:
        raise SystemExit(f"incomplete scan: {sorted(expected ^ set(all_results))}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=["musl", "glibc"])
    parser.add_argument("output", type=Path)
    parser.add_argument("--jobs", type=int, default=8)
    parser.add_argument("--image", default="target/official-images/sdcard-rv.img")
    parser.add_argument("--kernel", default="target/riscv64gc-unknown-none-elf/release/focos-kernel")
    parser.add_argument("--match", nargs="+", help="按文件名通配符定向复测，每项使用独立快照")
    parser.add_argument("--verify-only", action="store_true",
                        help="只核对已保存的内核、镜像摘要与用例覆盖")
    args = parser.parse_args()
    SUITE, WORKERS, BASE_DIR = args.suite, args.jobs, args.output
    IMG, KERNEL = args.image, args.kernel
    OUT_DIR = BASE_DIR / f"{SUITE}_chunks"
    metadata = dict(image=sha(IMG), kernel=sha(KERNEL), jobs=WORKERS, suite=SUITE)
    total_entries, expected = inventory(IMG, SUITE)
    suffix = "full"
    if args.match:
        selected = select_cases(expected, args.match)
        expected = set(selected)
        total_entries = len(selected)
        metadata["selected"] = selected
        metadata["idle_seconds"] = 20
        suffix = "selected"
    report = BASE_DIR / f"ltp_{SUITE}_{suffix}.json"
    if args.verify_only:
        saved = json.loads((OUT_DIR / "meta.json").read_text())
        if saved["image"] != metadata["image"] or saved["kernel"] != metadata["kernel"]:
            raise SystemExit("image or kernel changed")
        if saved.get("selected") != metadata.get("selected"):
            raise SystemExit("case selection changed")
        loaded = json.loads(report.read_text())
        verify(loaded, expected)
        print(SUITE, len(loaded), Counter(v["status"] for v in loaded.values()))
        raise SystemExit(0)
    OUT_DIR.mkdir(parents=True)
    (OUT_DIR / "meta.json").write_text(json.dumps(metadata, indent=2))
    print(
        f"Suite={SUITE} total={total_entries} workers={WORKERS} out={OUT_DIR}",
        flush=True,
    )

    t0, STEP = time.monotonic(), 50
    ranges = [
        (i, min(i + STEP - 1, total_entries)) for i in range(1, total_entries + 1, STEP)
    ]
    if args.match:
        ranges = [(i, i, name) for i, name in enumerate(selected, 1)]
    all_results, done = {}, 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=WORKERS) as ex:
        for f in concurrent.futures.as_completed(
            [ex.submit(process_range, *item) for item in ranges]
        ):
            all_results.update(f.result())
            done += 1
            if done % 5 == 0 or done == len(ranges):
                print(
                    f"[{time.monotonic()-t0:5.1f}s] {done}/{len(ranges)} ({len(all_results)}): {dict(Counter(v['status'] for v in all_results.values()))}",
                    flush=True,
                )

    with report.open("w") as f:
        json.dump(all_results, f, indent=1, sort_keys=True)
    print(
        f"ALL DONE {SUITE}: {len(all_results)} cases in {time.monotonic()-t0:.1f}s -> {report}",
        flush=True,
    )
    verify(all_results, expected)
