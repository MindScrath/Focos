# 2025 现场工具镜像与 FOCOS 内工具基线（2026-12-01）

对应 [Issue #25](https://github.com/MindScrath/Focos/issues/25) 的第一小步。结论：镜像和工具链齐全，**动态库加载被文件型 `MAP_PRIVATE` 拦住**，等 PR #80 合入后复测。

## 两个镜像不是同一个

| 用途 | 发布 | 文件 | 压缩后 | 解压后 SHA-256 |
|---|---|---|---|---|
| 初赛测试用例 | `pre-20250615` | `sdcard-rv.img.xz` | 284,247,048 | `95973543db6b84a9a5e70f30da466ce292867aff5b689fb14c88dc9406e378b8` |
| **2025 现场工具文件系统** | `on-site-final-2025-rv64-fs` | `alpine-linux-riscv64-ext4fs.img.xz` | 165,029,276 | `d547220caf7b3ce4c1d67560bbed66f4ee491d10718d1ea3e55741019aef5eb4` |

压缩包的 SHA-256 分别是 `2b59aee4…`（初赛，与 release 元数据一致）和 `0def50e343fa287b86c89346b53a835405c300fe45744a664833a4fbdb378a1c`（工具镜像，本次下载后计算）。

初赛镜像根目录只有 `musl/`、`glibc/`，**没有 vim、gcc、make**。工具镜像才是 Alpine rootfs，根目录是标准 Linux 布局。

## 工具清单（工具镜像）

清点命令：

```bash
python scripts/tool_inventory.py --image inputs/alpine-tools-rv64.img --json work/tools-inventory.json
```

| 工具 | 路径 | 大小 | 备注 |
|---|---|---|---|
| vim | `/usr/bin/vim` | 2,805,552 | 依赖 `libncursesw.so.6`（符号链接，真实文件 `libncursesw.so.6.5`，355,176 字节） |
| gcc | `/usr/bin/gcc` | 2,443,080 | Alpine 14.2.0 |
| as | `/usr/bin/as` | 371,512 | binutils 2.44 |
| ld | `/usr/bin/ld` | 3,053,544 | |
| make | `/usr/bin/make` | 220,568 | GNU Make 4.4.1，`gmake` 是符号链接 |
| git | `/usr/bin/git` | 2,801,304 | 依赖 `libpcre2-8.so.0`、`libz.so.1` |
| busybox / sh | `/bin/busybox`、`/bin/sh` | 829,168 | sh 是符号链接 |

全部是 RISC-V 64 位 musl ELF，解释器 `/lib/ld-musl-riscv64.so.1`。

编译器内部程序在 `/usr/libexec/gcc/riscv64-alpine-linux-musl/14.2.0/`：`cc1`、`collect2`、`lto1`、`lto-wrapper`。启动文件和静态库在 `/usr/lib` 与 `/usr/lib/gcc/riscv64-alpine-linux-musl/14.2.0/`：`crt1.o`、`Scrt1.o`、`crti.o`、`crtn.o`、`crtbegin.o`、`crtend.o`、`libgcc.a`、`libgcc_eh.a`、`libc.a`。

## FOCOS 里的实测（main `e89c427`，QEMU 9.2.4，`-m 1G`，可写快照）

复跑命令：

```bash
MSYS_NO_PATHCONV=1 qemu-system-riscv64 -machine virt -bios default -m 1G -smp 1 \
  -nographic -no-reboot -snapshot \
  -append 'init=/bin/sh cwd=/root -- -c "gcc --version; make --version"' \
  -drive file=inputs/alpine-tools-rv64.img,format=raw,if=none,id=root,snapshot=on \
  -device virtio-blk-device,drive=root \
  -kernel target/riscv64gc-unknown-none-elf/release/focos-kernel
```

| 检查 | 结果 |
|---|---|
| `gcc --version` | `gcc (Alpine 14.2.0) 14.2.0` |
| `make --version` | `GNU Make 4.4.1` |
| `ls -l` 符号链接 | 正常显示指向 |
| `head -c 4` 读符号链接目标 | 正常，路径解析跟随符号链接 |
| `vim` | `Error loading shared library libncursesw.so.6: Not supported` |
| `git` | 同样错误，涉及 `libpcre2-8.so.0`、`libz.so.1` |
| `gcc hello.c` | `cc1` 报 `mpfr_*`、`isl_*` 未解析，`GCC=1`、运行 `127` |

### 首个失败点

`kernel/src/process/syscall.rs` 的文件型 `mmap` 只接受 `MAP_SHARED`：

```rust
if d & !abi::MAP_NORESERVE != abi::MAP_SHARED {
    return Err(EOPNOTSUPP);
}
```

musl 的 `ld-musl` 用 `MAP_PRIVATE` 映射共享库，于是 `open` 成功、`mmap` 返回 95，加载器打印 "Not supported"。凡是只依赖 libc 的程序（gcc、make）能启动，凡是有额外 `NEEDED` 库的（vim、git、cc1）都在这里失败。这和终端、ioctl 无关——vim 还没走到读键盘那一步。

PR #80 已经把校验改成同时接受 `MAP_PRIVATE`，并支持 `MAP_DENYWRITE`。**#80 合入后复跑本节命令**，再判断 vim 是卡在 termios 还是别处。

## 未完成

- vim 真实编辑（等 #80；之后要 `tcgetattr`/`tcsetattr`，也就是 termios，可能还有第二个失败点）。
- gcc 编译链接与运行（同上，cc1 依赖 libmpfr/libisl/libgmp）。
- make 两文件全量/增量/clean（等编译器可用）。
- VisionFive2 真板（依赖 #2/#3 与板上存储）。
