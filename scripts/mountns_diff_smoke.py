#!/usr/bin/env python3
"""在 FocOS 和可选的参考 RISC-V Linux 上运行同一 MountNamespace/MS_BIND 差分契约与静态 runner 可移植性验证。"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile

from official_test import IMAGE_SHA
from process_smoke import build_user
from sched_diff_smoke import linux_release
from smoke import ELF, EVIDENCE_DIR, ROOT, validate_result
from syslog_diff_smoke import differences, qemu

EXPECTED = {
    "fork_shares_mount_ns": 1,
    "clone_newns_isolates_mount": 1,
    "clone_newns_isolates_umount": 1,
    "unshare_before_shared_after_isolated": 1,
    "unshare_zero_noop": 0,
    "unshare_repeated_twice": 0,
    "unshare_bad_flag_atomic": -22,
    "root_clone_newns_with_fs_einval": -22,
    "unpriv_clone_newns_with_fs_einval_before_eperm": -22,
    "unpriv_clone_newns_eperm": -1,
    "unpriv_unshare_bad_flag_einval_before_eperm": -22,
    "unpriv_unshare_newns_eperm": -1,
    "unpriv_unshare_fs_ok": 0,
    "unpriv_mount_bind_eperm": -1,
    "unpriv_umount_eperm": -1,
    "bind_null_source_einval": -22,
    "bind_empty_source_einval": -22,
    "bind_missing_source_enoent": -2,
    "bind_dir_onto_file_enotdir": -20,
    "bind_file_onto_dir_enotdir": -20,
    "dir_bind_shared_inode_and_mmap": 1,
    "remount_bind_ro_preserves_source_rw": 1,
    "file_bind_shared_inode_and_umount": 1,
    "bind_dotdot_returns_to_mountpoint_parent": 1,
    "bind_relative_and_abs_symlinks": 1,
    "umount_busy_on_open_fd": -16,
    "umount_busy_on_cwd": -16,
    "historical_fd_survives_ns_exit": 1,
    "execve_preserves_mount_ns": 1,
    "ns_exit_reclaims_unmounted_tmpfs_pages": 1,
    "stat_bin_bash_enoent": -2,
    "direct_exec_bash_shebang_enoent": -2,
    "direct_exec_mode_0644_eacces": -13,
    "explicit_sh_bash_shebang_ok": 0,
    "explicit_sh_mode_0644_ok": 0,
    "cross_ns_dirfd_isolates_root_and_survives_umount": 1,
    "orphan_ns_dirfd_detaches_dotdot_and_getcwd": 1,
    "overmounted_dirfd_keeps_underlying_mount_view": 1,
    "ro_bind_chardev_open_write_ok_metadata_erofs": 1,
}

DONE = "MOUNTNS_DIFF_DONE"
CASE = re.compile(r"CASE ([a-z0-9_]+) = (-?(?:0|[1-9][0-9]*))")
ROOTFS_CPIO = ROOT / "target/rootfs.cpio"
RUNNER_ELF = ROOT / "target/user/runner"
INIT_ELF = ROOT / "target/user/init"


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def capture(command, log, timeout=120):
    env = {**os.environ, "TMPDIR": os.environ.get("TMPDIR", "/tmp")}
    try:
        result = subprocess.run(
            command,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=timeout,
            env=env,
        )
    except subprocess.TimeoutExpired as error:
        log.write_bytes(error.stdout or b"")
        raise ValueError(f"QEMU timed out; see {log}") from error
    log.write_bytes(result.stdout)
    return result.stdout.decode(errors="replace"), result.returncode


def parse_cases(output):
    cases = {}
    done = False
    for line in output.splitlines():
        if line == "MOUNTNS_DIFF_FAILED":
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


def pack_cpio_tree(root, archive, append=False):
    paths = sorted(p.relative_to(root).as_posix() for p in root.rglob("*"))
    mode = "ab" if append else "wb"
    with archive.open(mode) as out:
        subprocess.run(
            ["cpio", "--quiet", "-o", "-H", "newc", "-R", "0:0"],
            cwd=root,
            input=("\n".join(["."] + paths) + "\n").encode("utf-8"),
            stdout=out,
            check=True,
        )


def compile_inline_rust(work, name, code, *options):
    src = work / f"{name}.rs"
    out = work / name
    src.write_text(code, encoding="utf-8")
    subprocess.run(
        [
            "rustc",
            "--edition=2024",
            "--target=riscv64gc-unknown-none-elf",
            "-Dwarnings",
            "-Cpanic=abort",
            "-Copt-level=s",
            "-Cstrip=debuginfo",
            *options,
            "-o",
            str(out),
            str(src),
        ],
        check=True,
    )
    return out


def inject_pt_interp(elf_path, interp_path_bytes, dest_path):
    phdr = struct.Struct("<IIQQQQQQ")
    image = bytearray(elf_path.read_bytes())
    phoff, = struct.unpack_from("<Q", image, 32)
    phentsize, phnum = struct.unpack_from("<HH", image, 54)
    assert phentsize == phdr.size
    slot = None
    for idx in range(phnum):
        at = phoff + idx * phentsize
        p_type = phdr.unpack_from(image, at)[0]
        if p_type == 0x6474E551:  # PT_GNU_STACK
            slot = at
            break
    if slot is None:
        raise ValueError("ELF missing PT_GNU_STACK slot for PT_INTERP")
    raw = interp_path_bytes + b"\0"
    phdr.pack_into(image, slot, 3, 4, len(image), 0, 0, len(raw), len(raw), 1)
    dest_path.write_bytes(image + raw)
    dest_path.chmod(0o755)


INTERP_RS = r"""#![no_std]
#![no_main]
use core::arch::{asm, global_asm};

global_asm!(
    ".globl _start",
    ".hidden enter_interp",
    "_start:",
    "mv s0, sp",
    "mv a0, sp",
    "call enter_interp",
    "mv sp, s0",
    "jr a0",
);

#[unsafe(no_mangle)]
unsafe extern "C" fn enter_interp(stack: *const usize) -> usize {
    unsafe {
        let argc = *stack;
        let mut p = stack.add(argc + 2);
        while *p != 0 {
            p = p.add(1);
        }
        p = p.add(1);
        while *p != 0 {
            if *p == 9 {
                let msg = b"PT_INTERP_ACTIVE\n";
                let _: isize;
                asm!(
                    "ecall",
                    in("a7") 64usize,
                    inlateout("a0") 1usize => _,
                    in("a1") msg.as_ptr() as usize,
                    in("a2") msg.len(),
                    options(nostack),
                );
                return *p.add(1);
            }
            p = p.add(2);
        }
    }
    unsafe { asm!("ecall", in("a7") 94usize, in("a0") 119usize, options(noreturn)) }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe { asm!("ecall", in("a7") 94usize, in("a0") 118usize, options(noreturn)) }
}
"""

DYN_PAYLOAD_RS = r"""#![no_std]
#![no_main]
use core::arch::asm;
use core::ffi::{CStr, c_char};

core::arch::global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    "mv a0, sp",
    "tail dyn_main",
);

fn write_all(bytes: &[u8]) {
    let mut rest = bytes;
    while !rest.is_empty() {
        let n: isize;
        unsafe {
            asm!(
                "ecall",
                in("a7") 64usize,
                inlateout("a0") 1usize => n,
                in("a1") rest.as_ptr() as usize,
                in("a2") rest.len(),
                options(nostack),
            );
        }
        if n <= 0 {
            break;
        }
        rest = &rest[n as usize..];
    }
}

#[unsafe(no_mangle)]
extern "C" fn dyn_main(sp: *const usize) -> ! {
    let argc = unsafe { *sp };
    if argc >= 2 {
        let tag = unsafe { CStr::from_ptr(*sp.add(2) as *const c_char) }.to_bytes();
        write_all(b"DYN_PAYLOAD_OK:");
        write_all(tag);
        write_all(b"\n");
    }
    unsafe { asm!("ecall", in("a7") 94usize, in("a0") 0usize, options(noreturn)) }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe { asm!("ecall", in("a7") 94usize, in("a0") 1usize, options(noreturn)) }
}
"""

MINI_BUSYBOX_RS = r"""#![no_std]
#![no_main]
use core::arch::asm;
use core::ffi::{CStr, c_char};
use core::ptr;

const AT_FDCWD: usize = (-100isize) as usize;

core::arch::global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    "mv a0, sp",
    "tail bb_main",
);

fn sc(n: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let out: isize;
    unsafe {
        asm!(
            "ecall",
            in("a7") n,
            inlateout("a0") a0 => out,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") 0usize,
            in("a5") 0usize,
            options(nostack),
        );
    }
    out
}

fn out(bytes: &[u8]) {
    let mut rest = bytes;
    while !rest.is_empty() {
        let n = sc(64, 1, rest.as_ptr() as usize, rest.len(), 0);
        if n <= 0 {
            break;
        }
        rest = &rest[n as usize..];
    }
}

fn exit(code: usize) -> ! {
    let _ = sc(94, code, 0, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn run_prog(path: &CStr, tag: &CStr) {
    let pid = sc(220, 17, 0, 0, 0);
    assert!(pid >= 0);
    if pid == 0 {
        let argv = [path.as_ptr(), tag.as_ptr(), ptr::null()];
        let envp = [c"PATH=/bin:/sbin".as_ptr(), ptr::null()];
        let rc = sc(221, path.as_ptr() as usize, argv.as_ptr() as usize, envp.as_ptr() as usize, 0);
        panic!("exec failed: {rc}");
    }
    let mut st = 0i32;
    assert_eq!(sc(260, pid as usize, (&raw mut st) as usize, 0, 0), pid);
    assert_eq!(st, 0);
}

#[unsafe(no_mangle)]
extern "C" fn bb_main(sp: *const usize) -> ! {
    let argc = unsafe { *sp };
    if argc < 2 {
        exit(2);
    }
    let script = unsafe { CStr::from_ptr(*sp.add(2) as *const c_char) }.to_bytes();
    let is_musl = sc(56, AT_FDCWD, c"/lib/ld-musl-riscv64.so.1".as_ptr() as usize, 0, 0) >= 0;

    // 公共合规不变量：真实 /etc/passwd 可读、/proc/passwd 与 /bin/bash 不存在、/var/tmp 每组独立。
    let pw = sc(56, AT_FDCWD, c"/etc/passwd".as_ptr() as usize, 0, 0);
    assert!(pw >= 0);
    assert_eq!(sc(57, pw as usize, 0, 0, 0), 0);
    assert_eq!(sc(56, AT_FDCWD, c"/proc/passwd".as_ptr() as usize, 0, 0), -2);
    assert_eq!(sc(56, AT_FDCWD, c"/bin/bash".as_ptr() as usize, 0, 0), -2);
    assert_eq!(sc(56, AT_FDCWD, c"/var/tmp/group_isolated".as_ptr() as usize, 0, 0), -2);
    let vt = sc(56, AT_FDCWD, c"/var/tmp/group_isolated".as_ptr() as usize, 0o101, 0o600);
    assert!(vt >= 0);
    assert_eq!(sc(57, vt as usize, 0, 0, 0), 0);

    if script.ends_with(b"libcbench_testcode.sh") {
        if is_musl {
            for dso in [
                c"/lib/dlopen_dso.so",
                c"/lib/tls_align_dso.so",
                c"/lib/tls_init_dso.so",
                c"/lib/tls_get_new-dtv_dso.so",
            ] {
                let fd = sc(56, AT_FDCWD, dso.as_ptr() as usize, 0, 0);
                assert!(fd >= 0);
                assert_eq!(sc(57, fd as usize, 0, 0, 0), 0);
            }
            out(b"#### OS COMP TEST GROUP START libcbench-musl ####\n");
            run_prog(c"./dyn_lp64d", c"musl-lp64d");
            run_prog(c"./dyn_sf", c"musl-sf");
            out(b"#### OS COMP TEST GROUP END libcbench-musl ####\n");
        } else {
            assert_eq!(sc(56, AT_FDCWD, c"/lib/ld-musl-riscv64.so.1".as_ptr() as usize, 0, 0), -2);
            out(b"#### OS COMP TEST GROUP START libcbench-glibc ####\n");
            run_prog(c"./dyn_glibc", c"glibc-lp64d");
            out(b"#### OS COMP TEST GROUP END libcbench-glibc ####\n");
        }
        exit(0);
    }

    if script.ends_with(b"lua_testcode.sh") {
        let fd = sc(56, AT_FDCWD, c"./cwd_write_check".as_ptr() as usize, 0o1101, 0o644);
        if fd < 0 {
            exit(1);
        }
        assert_eq!(sc(64, fd as usize, b"ok".as_ptr() as usize, 2, 0), 2);
        assert_eq!(sc(57, fd as usize, 0, 0, 0), 0);
        if is_musl {
            out(b"#### OS COMP TEST GROUP START lua-musl ####\ntestcase lua write.lua success\n#### OS COMP TEST GROUP END lua-musl ####\n");
        } else {
            out(b"#### OS COMP TEST GROUP START lua-glibc ####\ntestcase lua write.lua success\n#### OS COMP TEST GROUP END lua-glibc ####\n");
        }
        exit(0);
    }

    exit(3);
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    exit(99)
}
"""

LINUX_RUNNER_BOOT_RS = r"""#![no_std]
#![no_main]
use core::arch::asm;
use core::ffi::CStr;
use core::ptr;

core::arch::global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    "tail boot_main",
);

fn sc(n: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let out: isize;
    unsafe {
        asm!(
            "ecall",
            in("a7") n,
            inlateout("a0") a0 => out,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") 0usize,
            in("a5") 0usize,
            options(nostack),
        );
    }
    out
}

fn mount(src: Option<&CStr>, dst: &CStr, fstype: Option<&CStr>, flags: usize) -> isize {
    let s = src.map_or(0, |p| p.as_ptr() as usize);
    let f = fstype.map_or(0, |p| p.as_ptr() as usize);
    sc(40, s, dst.as_ptr() as usize, f, flags)
}

#[unsafe(no_mangle)]
extern "C" fn boot_main() -> ! {
    assert_eq!(mount(Some(c"devtmpfs"), c"/dev", Some(c"devtmpfs"), 0), 0);
    let cfd = sc(56, (-100isize) as usize, c"/dev/console".as_ptr() as usize, 2, 0);
    if cfd >= 0 {
        let cfd = cfd as usize;
        for fd in 0..=2 {
            if cfd != fd {
                let _ = sc(24, cfd, fd, 0, 0);
            }
        }
        if cfd > 2 {
            let _ = sc(57, cfd, 0, 0, 0);
        }
    }
    assert_eq!(mount(Some(c"proc"), c"/proc", Some(c"proc"), 0), 0);
    let _ = sc(34, (-100isize) as usize, c"/dev/shm".as_ptr() as usize, 0o1777, 0);
    assert_eq!(mount(Some(c"/contest_seed"), c"/mnt/contest", None, 0x1000), 0);

    let pid = sc(220, 17, 0, 0, 0);
    assert!(pid >= 0);
    if pid == 0 {
        let argv = [c"/sbin/runner".as_ptr(), ptr::null()];
        let envp = [c"PATH=/bin:/sbin".as_ptr(), c"HOME=/root".as_ptr(), ptr::null()];
        let rc = sc(221, c"/sbin/runner".as_ptr() as usize, argv.as_ptr() as usize, envp.as_ptr() as usize, 0);
        panic!("exec /sbin/runner failed: {rc}");
    }
    loop {
        let mut status = 0i32;
        let w = sc(260, usize::MAX, (&raw mut status) as usize, 0, 0);
        if w == pid {
            let code = if status & 0x7f == 0 { (status >> 8) & 0xff } else { 1 };
            let _ = sc(129, usize::MAX, 9, 0, 0);
            while sc(260, usize::MAX, (&raw mut status) as usize, 0, 0) > 0 {}
            let _ = sc(94, code as usize, 0, 0, 0);
            loop { core::hint::spin_loop(); }
        }
        assert!(w > 0);
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    let _ = sc(94, 97, 0, 0, 0);
    loop { core::hint::spin_loop(); }
}
"""

FHS_INIT_RS = r"""#![no_std]
#![no_main]
use core::arch::asm;

core::arch::global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    "tail fhs_main",
);

fn sc(n: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let out: isize;
    unsafe {
        asm!(
            "ecall",
            in("a7") n,
            inlateout("a0") a0 => out,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") 0usize,
            in("a5") 0usize,
            options(nostack),
        );
    }
    out
}

#[unsafe(no_mangle)]
extern "C" fn fhs_main() -> ! {
    const CWD: usize = (-100isize) as usize;
    let pw = sc(56, CWD, c"/etc/passwd".as_ptr() as usize, 0, 0);
    assert!(pw >= 0);
    assert_eq!(sc(57, pw as usize, 0, 0, 0), 0);
    assert_eq!(sc(56, CWD, c"/proc/passwd".as_ptr() as usize, 0, 0), -2);
    assert_eq!(sc(56, CWD, c"/musl".as_ptr() as usize, 0, 0), -2);
    assert_eq!(sc(56, CWD, c"/glibc".as_ptr() as usize, 0, 0), -2);
    // FocOS 显式拒绝尚未实现的挂载传播与命名空间标志（NEWPID / NEWUSER / NEWCGROUP）。
    for bad_mount_flag in [1usize << 20, 1usize << 19, 1usize << 17] {
        assert_eq!(sc(40, 0, c"/".as_ptr() as usize, 0, bad_mount_flag), -22);
    }
    for bad_ns_flag in [0x2000_0000usize, 0x1000_0000, 0x0200_0000] {
        assert_eq!(sc(97, bad_ns_flag, 0, 0, 0), -22);
    }
    let msg = b"FHS_PLAIN_ROOTFS_AND_BOUNDARIES_OK\n";
    assert_eq!(sc(64, 1, msg.as_ptr() as usize, msg.len(), 0), msg.len() as isize);
    let _ = sc(94, 0, 0, 0, 0);
    loop { core::hint::spin_loop(); }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    let _ = sc(94, 1, 0, 0, 0);
    loop { core::hint::spin_loop(); }
}
"""


def build_synthetic_contest_tree(work, contest_dir):
    interp = compile_inline_rust(
        work,
        "ld_interp",
        INTERP_RS,
        "-Crelocation-model=pic",
        "-Clink-arg=-pie",
        "-Clink-arg=--no-dynamic-linker",
    )
    payload_base = compile_inline_rust(
        work,
        "dyn_payload_base",
        DYN_PAYLOAD_RS,
        "-Crelocation-model=static",
        "-Clink-arg=-Ttext=0x40000",
    )
    busybox = compile_inline_rust(
        work,
        "mini_busybox",
        MINI_BUSYBOX_RS,
        "-Crelocation-model=static",
        "-Clink-arg=-Ttext=0x20000",
    )

    musl = contest_dir / "musl"
    musl_lib = musl / "lib"
    musl_lib.mkdir(parents=True)
    (musl_lib / "libc.so").write_bytes(interp.read_bytes())
    (musl_lib / "libc.so").chmod(0o755)
    for dso in (
        "dlopen_dso.so",
        "tls_align_dso.so",
        "tls_init_dso.so",
        "tls_get_new-dtv_dso.so",
    ):
        (musl_lib / dso).write_bytes(b"DSO")
        (musl_lib / dso).chmod(0o644)
    (musl / "busybox").write_bytes(busybox.read_bytes())
    (musl / "busybox").chmod(0o755)
    inject_pt_interp(payload_base, b"/lib/ld-musl-riscv64.so.1", musl / "dyn_lp64d")
    inject_pt_interp(payload_base, b"/lib/ld-musl-riscv64-sf.so.1", musl / "dyn_sf")

    glibc = contest_dir / "glibc"
    glibc_lib = glibc / "lib"
    glibc_lib.mkdir(parents=True)
    (glibc_lib / "ld-linux-riscv64-lp64d.so.1").write_bytes(interp.read_bytes())
    (glibc_lib / "ld-linux-riscv64-lp64d.so.1").chmod(0o755)
    (glibc / "busybox").write_bytes(busybox.read_bytes())
    (glibc / "busybox").chmod(0o755)
    inject_pt_interp(
        payload_base, b"/lib/ld-linux-riscv64-lp64d.so.1", glibc / "dyn_glibc"
    )

    for suite_dir in (musl, glibc):
        for script_name in ("libcbench_testcode.sh", "lua_testcode.sh"):
            s = suite_dir / script_name
            s.write_text("#!/bin/bash\n", encoding="ascii")
            s.chmod(0o755)


def verify_runner_dual_order_output(output, order):
    lines = output.splitlines()
    if lines.count("FocOS groups summary: ran=4 ok=4 failed=0") != 1:
        raise ValueError(f"unexpected runner summary for {order}")
    if lines.count("PT_INTERP_ACTIVE") != 3:
        raise ValueError(f"expected 3 PT_INTERP activations for {order}")
    for tag in ("musl-lp64d", "musl-sf", "glibc-lp64d"):
        if lines.count(f"DYN_PAYLOAD_OK:{tag}") != 1:
            raise ValueError(f"missing dynamic payload {tag} in {order}")
    first, second = order.split(",")
    pos_first = lines.index(f"#### OS COMP TEST GROUP START libcbench-{first} ####")
    pos_second = lines.index(f"#### OS COMP TEST GROUP START libcbench-{second} ####")
    if pos_first >= pos_second:
        raise ValueError(f"suite execution order mismatch for {order}")


def run_runner_and_fhs_checks(work, args, report):
    if not ROOTFS_CPIO.is_file() or not RUNNER_ELF.is_file() or not INIT_ELF.is_file():
        raise ValueError("rootfs.cpio or static user ELFs missing; run make build")
    report["user_artifacts"] = {
        "rootfs_cpio_sha256": sha256(ROOTFS_CPIO),
        "sbin_init_sha256": sha256(INIT_ELF),
        "sbin_runner_sha256": sha256(RUNNER_ELF),
    }

    # 1. 非比赛标准 FHS Ext4 rootfs（root=/dev/vda）+ FocOS 显式不支持标志边界验证。
    fhs_root = work / "fhs_root"
    for sub in ("sbin", "bin", "etc", "tmp", "var"):
        (fhs_root / sub).mkdir(parents=True)
    fhs_init = compile_inline_rust(
        work,
        "fhs_init",
        FHS_INIT_RS,
        "-Crelocation-model=static",
        "-Clink-arg=-Ttext=0x20000",
    )
    (fhs_root / "sbin/init").write_bytes(fhs_init.read_bytes())
    (fhs_root / "sbin/init").chmod(0o755)
    (fhs_root / "etc/passwd").write_text("root:x:0:0:root:/root:/bin/sh\n", encoding="ascii")
    (fhs_root / "etc/group").write_text("root:x:0:\n", encoding="ascii")
    fhs_disk = work / "fhs.ext4"
    subprocess.run(
        ["mke2fs", "-q", "-F", "-t", "ext4", "-d", str(fhs_root), str(fhs_disk), "8M"],
        check=True,
    )
    fhs_log = args.out / "focos-fhs-rootfs.log"
    fhs_out, fhs_rc = capture(
        qemu(
            ELF,
            "-append",
            "root=/dev/vda",
            "-drive",
            f"file={fhs_disk},format=raw,if=none,id=root,readonly=on",
            "-device",
            "virtio-blk-device,drive=root",
        ),
        fhs_log,
    )
    validate_result(fhs_out, fhs_rc)
    if (
        "FHS_PLAIN_ROOTFS_AND_BOUNDARIES_OK" not in fhs_out.splitlines()
        or "FocOS exec /sbin/init cwd=/" not in fhs_out.splitlines()
    ):
        raise ValueError("ordinary FHS rootfs or boundary check failed")
    report["fhs_plain_rootfs"] = "PASS"

    # 2. 合成双套件镜像：验证 musl,glibc 与 glibc,musl 双顺序、三种 PT_INTERP、/var/tmp 隔离与只读诚实失败。
    contest_seed = work / "contest_seed"
    build_synthetic_contest_tree(work, contest_seed)
    contest_disk = work / "contest.ext4"
    subprocess.run(
        [
            "mke2fs",
            "-q",
            "-F",
            "-t",
            "ext4",
            "-d",
            str(contest_seed),
            str(contest_disk),
            "16M",
        ],
        check=True,
    )

    runner_checks = {}
    for order in ("musl,glibc", "glibc,musl"):
        tag = order.replace(",", "-")
        run_disk = work / f"contest-{tag}.ext4"
        shutil.copyfile(contest_disk, run_disk)
        log = args.out / f"focos-runner-{tag}.log"
        out, rc = capture(
            qemu(
                ELF,
                "-append",
                f"focos.suites={order} focos.groups=libcbench,lua",
                "-drive",
                f"file={run_disk},format=raw,if=none,id=x0,readonly=off",
                "-device",
                "virtio-blk-device,drive=x0",
            ),
            log,
        )
        validate_result(out, rc)
        verify_runner_dual_order_output(out, order)
        runner_checks[f"focos_{tag}"] = "PASS"

    # 只读镜像回退与写需求测试组拒绝误判通过。
    ro_log = args.out / "focos-runner-readonly.log"
    ro_out, ro_rc = capture(
        qemu(
            ELF,
            "-append",
            "focos.suites=musl focos.groups=libcbench,lua",
            "-drive",
            f"file={contest_disk},format=raw,if=none,id=x0,readonly=on",
            "-device",
            "virtio-blk-device,drive=x0",
        ),
        ro_log,
    )
    validate_result(ro_out, ro_rc)
    ro_lines = ro_out.splitlines()
    if (
        "init: mounted /dev/vda on /mnt/contest (ext4, ro fallback from errno=30)"
        not in ro_lines
        or "runner: /mnt/contest is read-only; write-requiring group musl/lua cannot be marked passed"
        not in ro_lines
        or "FocOS groups summary: ran=1 ok=1 failed=1" not in ro_lines
    ):
        raise ValueError(f"read-only fallback honesty check failed; see {ro_log}")
    runner_checks["focos_readonly_honesty"] = "PASS"

    # 3. 同一静态 /sbin/runner 二进制在参考 RISC-V Linux 上双顺序运行。
    if args.linux_kernel:
        linux_overlay = work / "linux_runner_overlay"
        linux_overlay.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            ["cp", "-a", str(contest_seed), str(linux_overlay / "contest_seed")],
            check=True,
        )
        boot_bin = compile_inline_rust(
            work,
            "linux_runner_boot",
            LINUX_RUNNER_BOOT_RS,
            "-Crelocation-model=static",
            "-Clink-arg=-Ttext=0x20000",
        )
        (linux_overlay / "linux-boot").write_bytes(boot_bin.read_bytes())
        (linux_overlay / "linux-boot").chmod(0o755)
        combined_cpio = work / "linux_runner.cpio"
        combined_cpio.write_bytes(ROOTFS_CPIO.read_bytes())
        pack_cpio_tree(linux_overlay, combined_cpio, append=True)

        for order in ("musl,glibc", "glibc,musl"):
            tag = order.replace(",", "-")
            log = args.out / f"linux-runner-{tag}.log"
            out, rc = capture(
                qemu(
                    args.linux_kernel,
                    "-initrd",
                    str(combined_cpio),
                    "-append",
                    f"console=ttyS0 rdinit=/linux-boot quiet panic=-1 focos.suites={order} focos.groups=libcbench,lua",
                ),
                log,
            )
            if rc != 0:
                raise ValueError(f"Linux runner {order} exited with {rc}")
            linux_release(out)
            verify_runner_dual_order_output(out, order)
            runner_checks[f"linux_{tag}"] = "PASS"

    # 4. 可选：在真实 2025 比赛镜像上实测两种 musl PT_INTERP + glibc PT_INTERP 动态 ELF 与脚本负例。
    if args.image:
        image = args.image.resolve(strict=True)
        if sha256(image) != IMAGE_SHA:
            raise ValueError("contest image SHA-256 mismatch before probe")
        musl_cmd = (
            "set -e; "
            "./ltp/testcases/bin/getpid01; "
            "for c in argv dlopen tls_init tls_get_new_dtv; do "
            "./runtest.exe -w entry-dynamic.exe $c || true; done; "
            "test ! -e /bin/bash; "
            "echo REAL_MUSL_ABI_DONE"
        )
        glibc_cmd = (
            "set -e; "
            "./ltp/testcases/bin/getpid01; "
            "for c in argv dlopen tls_init pthread_cond; do "
            "./runtest.exe -w entry-dynamic.exe $c || true; done; "
            "test ! -e /bin/bash; "
            "echo REAL_GLIBC_ABI_DONE"
        )
        for suite, cmd_str, expected_passes in (
            ("musl", musl_cmd, 4),
            ("glibc", glibc_cmd, 4),
        ):
            overlay = work / f"contest-{suite}.qcow2"
            subprocess.run(
                [
                    "qemu-img",
                    "create",
                    "-q",
                    "-f",
                    "qcow2",
                    "-b",
                    str(image),
                    "-F",
                    "raw",
                    str(overlay),
                ],
                check=True,
            )
            log = args.out / f"contest-abi-{suite}.log"
            out, rc = capture(
                [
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
                    "-kernel",
                    str(ELF),
                    "-append",
                    f'focos.exec-suite={suite} focos.exec-cwd=/{suite} -- /bin/sh -c "{cmd_str}"',
                    "-drive",
                    f"file={str(overlay).replace(',', ',,')},format=qcow2,if=none,id=x0",
                    "-device",
                    "virtio-blk-device,drive=x0",
                ],
                log,
            )
            validate_result(out, rc)
            lines = out.splitlines()
            if (
                f"REAL_{suite.upper()}_ABI_DONE" not in lines
                or lines.count("Pass!") != expected_passes
                or not any("getpid01" in ln and "TPASS" in ln for ln in lines)
            ):
                raise ValueError(f"real contest dynamic ABI probe failed for {suite}; see {log}")
            runner_checks[f"contest_real_dynamic_abi_{suite}"] = "PASS"
        if sha256(image) != IMAGE_SHA:
            raise ValueError("contest image SHA-256 mutated after probe")
        runner_checks["contest_image_sha256_unchanged"] = IMAGE_SHA

    report["runner_portability_and_isolation"] = runner_checks


def run(args):
    args.out.mkdir(parents=True, exist_ok=True)
    evidence = args.out / "result.json"
    report = {
        "result": "FAIL",
        "contract_scope": (
            f"{len(EXPECTED)} defined MountNamespace, MS_BIND (directory and single-file), "
            "historical-fd lifetime, anchored dirfd lookup, read-only device I/O, "
            "unshare/clone errno precedence, and script-invocation "
            "contract cases on a single RISC-V hart (-smp 1); FocOS PR 1 intentionally "
            "restricts propagation to private mounts (MS_SHARED/MS_SLAVE/MS_UNBINDABLE -> -EINVAL) "
            "and uses euid==0 privilege checks without user/PID/net namespaces or CAP_SYS_ADMIN/LSM"
        ),
        "credential_environment": (
            "PID 1 starts with UID/EUID/GID/EGID=0; unprivileged child drops all three "
            "GIDs and UIDs to 65534 via setresgid/setresuid before probing clone/unshare/mount/umount2."
        ),
        "normalization_rules": [
            "Decode UTF-8 with replacement and splitlines() (CRLF to LF).",
            "Ignore boot/shutdown banners and Linux PID-1 exit panic trace.",
            "Require exact single MOUNTNS_DIFF_DONE and zero MOUNTNS_DIFF_FAILED lines.",
            "Compare canonical CASE names and integers in exact emitted order.",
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
            ["qemu-system-riscv64", "--version"], text=True
        ).splitlines()[0]

        with tempfile.TemporaryDirectory(prefix="focos-mountns-") as temp:
            work = Path(temp)
            root = work / "root"
            for sub in ("work", "proc", "dev", "bin", "suite_probe/basic"):
                (root / sub).mkdir(parents=True)
            init = root / "init"
            build_user("mountns_diff.rs", init, "-Crelocation-model=static", "-Clink-arg=-Ttext=0x20000")
            init.chmod(0o755)
            (root / "bin/sh").symlink_to("../init")
            ltp_sh = root / "suite_probe/ltp_testcode.sh"
            ltp_sh.write_text("#!/bin/bash\necho SUITE_LTP_SH_OK\n", encoding="ascii")
            ltp_sh.chmod(0o755)
            basic_sh = root / "suite_probe/basic/run-all.sh"
            basic_sh.write_text("#!/bin/sh\necho SUITE_BASIC_SH_OK\n", encoding="ascii")
            basic_sh.chmod(0o644)
            report["init_sha256"] = sha256(init)

            disk = work / "root.ext4"
            subprocess.run(
                ["mke2fs", "-q", "-F", "-t", "ext4", "-d", str(root), str(disk), "16M"],
                check=True,
            )
            kernels = {
                "focos": (
                    ELF,
                    qemu(
                        ELF,
                        "-append",
                        "root=/dev/vda init=/init",
                        "-drive",
                        f"file={disk},format=raw,if=none,id=root,readonly=on",
                        "-device",
                        "virtio-blk-device,drive=root",
                    ),
                ),
            }
            if args.linux_kernel:
                initrd = work / "initramfs.cpio"
                pack_cpio_tree(root, initrd)
                kernels["linux"] = (
                    args.linux_kernel,
                    qemu(
                        args.linux_kernel,
                        "-initrd",
                        str(initrd),
                        "-append",
                        "console=ttyS0 rdinit=/init quiet panic=-1",
                    ),
                )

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
                    for marker in ("SUITE_LTP_SH_OK", "SUITE_BASIC_SH_OK"):
                        if output.splitlines().count(marker) != 1:
                            raise ValueError(f"missing {marker} in {name}")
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
                raise ValueError("mountns contract or differential check failed")

            run_runner_and_fhs_checks(work, args, report)
            report["result"] = "PASS"
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        report["error"] = str(error)
        print(f"FAIL: {error}; see {evidence}", file=sys.stderr)
        return 1
    finally:
        evidence.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    scope = (
        "FocOS vs reference Linux, 0 differences + runner portability"
        if args.linux_kernel
        else "FocOS defined contract + runner isolation"
    )
    print(
        f"PASS: mountns {len(EXPECTED)}/{len(EXPECTED)} defined contract cases ({scope}); evidence: {evidence}"
    )
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux-kernel", type=Path, metavar="Image")
    parser.add_argument("--image", type=Path, metavar="sdcard-rv.img")
    parser.add_argument("--out", type=Path, default=EVIDENCE_DIR / "mountns-diff")
    return run(parser.parse_args())


if __name__ == "__main__":
    sys.exit(main())
