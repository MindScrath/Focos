# 2025 现场工具镜像与 FOCOS 内工具基线（2026-12-01）

对应 [Issue #25](https://github.com/MindScrath/Focos/issues/25)。QEMU 上已实测 Vim 串口逐键保存与重开、GCC 成功和失败路径，以及两文件工程全量、增量、清理与重建。仍有同秒漏编风险，终端接口和 VisionFive2 待验。

## 两个镜像不是同一个

| 用途 | 发布 | 发布物 | 本地文件名 | 压缩后 | 解压后 SHA-256 |
|---|---|---|---|---|---|
| 初赛测试用例 | [`pre-20250615`](https://github.com/oscomp/testsuits-for-oskernel/releases/tag/pre-20250615) | `sdcard-rv.img.xz` | `inputs/sdcard-rv.img` | 284,247,048 | `95973543db6b84a9a5e70f30da466ce292867aff5b689fb14c88dc9406e378b8` |
| **2025 现场工具文件系统** | [`on-site-final-2025-rv64-fs`](https://github.com/oscomp/testsuits-for-oskernel/releases/tag/on-site-final-2025-rv64-fs) | `alpine-linux-riscv64-ext4fs.img.xz` | `inputs/alpine-tools-rv64.img` | 165,029,276 | `d547220caf7b3ce4c1d67560bbed66f4ee491d10718d1ea3e55741019aef5eb4` |

两个镜像都放在仓库外的 `Focos/inputs/`，所以从仓库根目录引用时相对路径是 `../inputs/…`。

```bash
# 下载后先校验压缩包，再解压；-k 保留 .xz
sha256sum sdcard-rv.img.xz
# 2b59aee4d26681b2d78a8faa615ac216f723a8ea157544e7867bbc8c77aac087，与 release 元数据一致
xz -dk sdcard-rv.img.xz

sha256sum alpine-linux-riscv64-ext4fs.img.xz
# 0def50e343fa287b86c89346b53a835405c300fe45744a664833a4fbdb378a1c，本次下载后计算
xz -dk alpine-linux-riscv64-ext4fs.img.xz
```

解压后两个镜像分别重命名成本地表里的名字。压缩包哈希只证明下载完整，解压后哈希才是下面对照的依据。

初赛镜像根目录只有 `musl/`、`glibc/`，**没有 vim、gcc、make**。工具镜像是 Alpine rootfs，标准 Linux 布局。

## 清点脚本怎么跑

需要 Python 3.11 以上和 `ext4` 包。本次验证的环境是 **Python 3.13.14**（MSC v.1944 64 bit）加 **ext4 1.4.1**（MIT，上游 [Eeems/python-ext4](https://github.com/Eeems/python-ext4)，登记在 [`docs/references.md`](../references.md)）。版本不锁死会读到不一样的目录项解析结果，复跑请用同一版：

```bash
python -m pip install ext4==1.4.1
```

从**仓库根目录**运行，输出 JSON 便于复核：

```bash
python scripts/tool_inventory.py --image ../inputs/alpine-tools-rv64.img --json ../work/tools-inventory-tools.json
python scripts/tool_inventory.py --image ../inputs/sdcard-rv.img       --json ../work/tools-inventory-comp.json
```

脚本只读镜像，不挂载、不写盘。路径不存在记「未找到」，是正常结果；路径存在但打不开、读不出、解析失败记「读取失败」，写进 JSON 的 `errors` 并返回 1。镜像本身打不开（分区表包裹、magic 不对、文件不存在）直接在 stderr 报错并返回 1，不会产出一份空清单还报成功。

自检过的三种情况：

| 输入 | 结果 |
|---|---|
| 工具镜像 | 13 个名字里 12 个找到，`python3` 不存在，退出 0 |
| 初赛镜像 | 13 个名字全部「未找到」，退出 0（该盘确实没有这些工具） |
| 1 MiB 全零文件 / 不存在的路径 | `MagicError` / `FileNotFoundError` 打到 stderr，退出 1 |

## 工具清单（工具镜像）

| 工具 | 路径 | 大小 | 备注 |
|---|---|---|---|
| vim | `/usr/bin/vim` | 2,805,552 | 依赖 `libncursesw.so.6`（符号链接，真实文件 `libncursesw.so.6.5`，355,176 字节） |
| gcc | `/usr/bin/gcc` | 2,443,080 | Alpine 14.2.0；`/usr/bin/cc` 是指向它的符号链接 |
| cc1 | `/usr/libexec/gcc/riscv64-alpine-linux-musl/14.2.0/cc1` | 50,594,144 | 不在 `PATH` 上，靠 gcc 用绝对路径调用 |
| as | `/usr/bin/as` | 371,512 | binutils 2.44 |
| ld | `/usr/bin/ld` | 3,053,544 | |
| make | `/usr/bin/make` | 220,568 | GNU Make 4.4.1；`/usr/bin/gmake` 是指向它的符号链接 |
| git | `/usr/bin/git` | 2,801,304 | 依赖 `libpcre2-8.so.0`、`libz.so.1` |
| busybox | `/bin/busybox` | 829,168 | `/bin/sh`、`/usr/bin/vi` 都指向它 |

全部是 RISC-V 64 位 musl ELF，解释器 `/lib/ld-musl-riscv64.so.1`。

编译器内部程序在 `/usr/libexec/gcc/riscv64-alpine-linux-musl/14.2.0/`：`cc1`、`collect2`、`lto1`、`lto-wrapper`。启动文件和静态库在 `/usr/lib` 与 `/usr/lib/gcc/riscv64-alpine-linux-musl/14.2.0/`：`crt1.o`、`Scrt1.o`、`crti.o`、`crtn.o`、`crtbegin.o`、`crtend.o`、`libgcc.a`、`libgcc_eh.a`、`libc.a`。

## FOCOS 里的实测

12 月 1 日基线 `6a08c04`，内核 ELF SHA-256 `63ab6e61c53c1187d6e27410a99e0a305378edc7a809e8464758388d20f23c17`。QEMU 9.2.4（xPack），`-m 1G -smp 1`，`snapshot=on` 丢弃写入。

```bash
MSYS_NO_PATHCONV=1 qemu-system-riscv64 -machine virt -bios default -m 1G -smp 1 \
  -nographic -no-reboot -snapshot \
  -append 'init=/bin/sh cwd=/root -- -c "printf \"alpha\n\" > /root/in.txt; vim -Nu NONE -c \"wq /root/out.txt\" /root/in.txt; echo VIM_RC=$?; printf \"int main(void){return 7;}\n\" > /root/t.c; gcc -o /root/t /root/t.c; echo GCC_RC=$?; /root/t; echo RUN_RC=$?; make --version | head -1; echo MAKE_RC=$?"' \
  -drive file=../inputs/alpine-tools-rv64.img,format=raw,if=none,id=root,snapshot=on \
  -device virtio-blk-device,drive=root \
  -kernel target/riscv64gc-unknown-none-elf/release/focos-kernel
```

串口原文存在本地 `work/m1check/tools-probe-2.log`（不入库）。

| 检查 | 实际输出 | 退出码 |
|---|---|---|
| `vim -Nu NONE -c "wq /root/out.txt" /root/in.txt` | `Error loading shared library libncursesw.so.6: Not supported (needed by /usr/bin/vim)` | 127 |
| `gcc -o /root/t /root/t.c` | cc1 报 `libisl.so.23`、`libmpc.so.3`、`libmpfr.so.6`、`libgmp.so.10`、`libz.so.1` 全部 `Not supported` | 1 |
| `/root/t` | 没生成可执行文件，shell 报 127 | 127 |
| `make --version` | `GNU Make 4.4.1` | 0 |
| `gcc --version`、`ls -l` 符号链接、`head -c 4` 读链接目标 | 正常 | 0 |

vim 的 127 是 shell 对「解释器或依赖库加载失败」的返回，不是 vim 自己的退出码；这点容易和编译失败混淆，所以分开记。

### 首个失败点

`kernel/src/process/syscall.rs` 的文件型 `mmap` 只接受 `MAP_SHARED`：

```rust
if d & !abi::MAP_NORESERVE != abi::MAP_SHARED {
    return Err(EOPNOTSUPP);
}
```

musl 的 `ld-musl` 用 `MAP_PRIVATE` 映射共享库，于是 `open` 成功、`mmap` 返回 95，加载器打印 "Not supported"。凡是只依赖 libc 的程序（gcc 本身、make）能启动，凡是有额外 `NEEDED` 库的（vim、cc1）都在这里失败。这和终端、ioctl 无关——vim 还没走到读键盘那一步。

PR #80 放开了文件型 `MAP_PRIVATE` 并支持 `MAP_DENYWRITE`。上面的失败输出和启动命令仅用于追溯 12 月 1 日的旧内核。

## #80 合入后的复测（2026-12-12）

本轮从干净的 [主线提交 5792dd6](https://github.com/MindScrath/Focos/commit/5792dd636877991eaca30c3e4c1740e6f3372276) 构建，以下结果都来自这次启动的同一份内核。环境为 Windows、Rust 1.99.0、Python 3.12.10、xPack QEMU 9.2.4、单核 1 GiB。工具盘解压哈希见首表。

| 文件 | SHA-256 |
|---|---|
| `target/riscv64gc-unknown-none-elf/release/focos-kernel` | `a0758048db2df32ddcd58454dd6b7db41f7e0909bc035428ca0731e2a90f7322` |
| `../work/pr-1212/proj.tar` | `b3a48ce13e48ffd967a28f442352d30828564aaf51aa67326c72bba45d8bdb65` |

### 双盘复测

在上述提交的仓库根目录运行。用 Python 标准库把源文件、含制表符的 Makefile 和检查脚本打成第二块盘，不需要预先准备工程目录。

```bash
git rev-parse HEAD
cargo build --locked --release --target riscv64gc-unknown-none-elf
python3 - <<'PY'
import io, pathlib, tarfile

dst = pathlib.Path("../work/pr-1212/proj.tar")
dst.parent.mkdir(parents=True, exist_ok=True)
files = {
    "a.c": "int b(void);\nint main(void){return b();}\n",
    "b.c": "int b(void){return 9;}\n",
    "Makefile": "app: a.o b.o\n\tcc -o app a.o b.o\na.o: a.c\n\tcc -c a.c\nb.o: b.c\n\tcc -c b.c\nclean:\n\trm -f app a.o b.o\n",
    "probe.sh": """echo alpha > in.txt
vim -Nu NONE -c 'wq out.txt' in.txt
echo VIM=$?
cmp in.txt out.txt
echo CMP=$?
od -An -tx1 out.txt
echo 'int main(void){return 7;}' > good.c
gcc -o good good.c
echo GCC=$?
./good
echo RUN_GCC=$?
echo 'int main(void){return ; + ;}' > bad.c
gcc -o bad bad.c 2>err
echo BAD=$?
cat err
test -s err && test ! -e bad && echo NO_BAD_BINARY
mkdir proj && mv a.c b.c Makefile proj/ && cd proj || exit 1
make
echo FULL=$?
./app
echo RUN=$?
sleep 1
echo 'int b(void){return 11;}' > b.c
make
echo INC=$?
./app
echo RUN_INC=$?
make clean
echo CLEAN=$?
ls
test ! -e app && test ! -e a.o && test ! -e b.o && echo NO_ARTIFACTS
make
echo REBUILD=$?
./app
echo RUN_REBUILD=$?
stat -c '%n %Y %y' b.o b.c
touch b.c
stat -c '%n %Y %y' b.o b.c
make -n
echo DRY=$?
""",
}
with tarfile.open(dst, "w", format=tarfile.USTAR_FORMAT) as archive:
    for name, data in files.items():
        entry = tarfile.TarInfo(name)
        entry.size = len(data.encode())
        archive.addfile(entry, io.BytesIO(data.encode()))
with dst.open("ab") as f:
    f.write(b"\0" * (-f.tell() % 4096))
PY
sha256sum target/riscv64gc-unknown-none-elf/release/focos-kernel ../work/pr-1212/proj.tar

MSYS_NO_PATHCONV=1 qemu-system-riscv64 -machine virt -bios default -m 1G -smp 1 \
  -nographic -no-reboot -snapshot \
  -append 'root=/dev/vda init=/bin/sh -- -c "mkdir -p /work && tar xf /dev/vdb -C /work && cd /work && sh probe.sh"' \
  -drive file=../work/pr-1212/proj.tar,format=raw,if=none,id=extra,snapshot=on \
  -device virtio-blk-device,drive=extra \
  -drive file=../inputs/alpine-tools-rv64.img,format=raw,if=none,id=root,snapshot=on \
  -device virtio-blk-device,drive=root \
  -kernel target/riscv64gc-unknown-none-elf/release/focos-kernel
```

这组 virtio-mmio 设备按地址探测，后挂的工具盘为 `/dev/vda`，先挂的 tar 盘为 `/dev/vdb`。当前内核识别 `root=/dev/vda`，从 Ext4 根盘运行 `init=` 指定的程序。省略 `init=` 时优先运行盘上的 `/sbin/init`。`rdinit=` 用于内置 CPIO，写成 `root=/dev/vdb` 会走错启动路径。

| 检查 | 串口结果 |
|---|---|
| Vim 批处理另存 | `VIM=0`、`CMP=0`，字节为 `61 6c 70 68 61 0a` |
| GCC 编译、链接和运行 | `GCC=0`、`RUN_GCC=7` |
| GCC 语法错误 | `BAD=1`，stderr 文件含 `expected expression`，`NO_BAD_BINARY` |
| 全量 | 编译 a.c、b.c 并链接，`FULL=0`、`RUN=9` |
| 改 b.c 后增量 | 仅 `cc -c b.c` 和 `cc -o app a.o b.o`，`INC=0`、`RUN_INC=11` |
| 清理 | `CLEAN=0`、`NO_ARTIFACTS`，只剩 Makefile、a.c、b.c |
| 清理后重建 | 两个源文件都重新编译，`REBUILD=0`、`RUN_REBUILD=11` |

### 时间戳与串口输入

再用同一工具盘分别启动两次。下列 Bash 函数只挂根盘，每次均丢弃写入。

```bash
probe() {
  MSYS_NO_PATHCONV=1 qemu-system-riscv64 -machine virt -bios default -m 1G -smp 1 \
    -display none -serial stdio -monitor none -no-reboot -snapshot \
    -drive file=../inputs/alpine-tools-rv64.img,format=raw,if=none,id=root,snapshot=on \
    -device virtio-blk-device,drive=root \
    -kernel target/riscv64gc-unknown-none-elf/release/focos-kernel \
    -append "root=/dev/vda init=/bin/sh cwd=/root -- -c \"$1\""
}
probe "echo 'b.o: b.c' > Makefile; echo 'b.o: ; echo WOULD_REBUILD' >> Makefile; touch b.o; echo changed > b.c; stat -c '%n %Y %y' b.o b.c; make -n; echo SAME=\$?; sleep 1; touch b.c; stat -c '%n %Y %y' b.o b.c; make -n; echo LATER=\$?; stty -a; echo STTY=\$?"
probe "export TERM=vt100; vim -Nu NONE -i NONE -n edit.txt; echo VIM_SERIAL=\$?; vim -Nu NONE -i NONE -n -c 'wq copy.txt' edit.txt; echo REOPEN=\$?; cmp edit.txt copy.txt; echo MATCH=\$?; od -An -tx1 copy.txt; echo DONE"
```

首次启动测得 `b.o` 与稍后写入的 `b.c` 都是 `1797045009.000000000`，`make -n` 判定目标已是最新。间隔一秒后 `touch b.c` 得到 `1797045010.000000000`，这次输出 `echo WOULD_REBUILD`。复测时先比较时间戳，若两次写入恰好跨秒则重跑。**同秒修改有漏编风险**，双盘用例刻意间隔一秒。

第二次启动等 Vim 显示 `edit.txt`，从 QEMU 串口逐键输入 `iFOCOS-VIM`，按 Esc，等约 1.5 秒，再按两次大写 Z。本次用宿主按约 380 ms 间隔发送各字节。保存退出后第二个 Vim 重新打开文件并另存，`VIM_SERIAL=0`、`REOPEN=0`、`MATCH=0`，读回 `46 4f 43 4f 53 2d 56 49 4d 0a`。三次启动均有 `FocOS init exit=0` 和 `FOCOS_BOOT_OK`。本地原始串口在 `../work/pr-1212/{tools,stamp,vim-reopen}-5792dd6.log`。

## 终端 `termios`/`ioctl` 补齐后的复测（2026-12-14）

`kernel/src/fs/vfs/tty.rs` 补齐架构无关的 `TtyConsole` 行规程、`4 KiB` 主动排空输入缓冲与完整 RV64 `termios`/`termios2`/`winsize`/前台进程组 `ioctl` 后：

- 终端接口与行为规格已同步至 [CORE-001](../specs/CORE-001.md)（含 `TCGETS`/`TCSETS*`/`TCGETS2`/`TCSETS*2`/`TIOCGWINSZ`/`TIOCSWINSZ`/`TIOCGPGRP`/`TIOCSPGRP`/`TIOCGSID`/`TCFLSH`/`FIONREAD`/`TIOCOUTQ`、`ICANON`/`ECHO`/`ICRNL`/`OPOST|ONLCR`/`ISIG` 与非规范 `VMIN`/`VTIME`）。
- QEMU `process_smoke.py` `check_console` 验证默认规范行编辑（`ab\x7fc\r` → `ac\n`）、原始模式保留 `\r`、`VMIN=0, VTIME=1` 超时返回 `0`、`FIONREAD`/`TCFLSH`/`TIOCGWINSZ`/`TIOCSWINSZ`/`TIOCGPGRP`/`TIOCSPGRP` 及非终端 `-ENOTTY`。
- 2025 冻结比赛盘（`sdcard-rv.img`）`BusyBox` 实测：`./busybox tty` 输出 `/dev/console`（`RC=0`），`./busybox stty -a` 正常打印速度 `115200 baud`、`rows 24; columns 80` 与全部行规程标志（`RC=0`），`./busybox stty raw -echo` / `sane` 生效，串口成批输入 `./busybox vi`（界面就绪后成批送入 `iFOCOS-VI-FINAL`、单键 `Esc` 后成批 `:wq\r`，无需逐键慢发）保存退出后重读内容与十六进制 `46 4f 43 4f 53 2d 56 49 2d 46 49 4e 41 4c 0a` 精确一致。

## TCP 串口驱动完整 Vim 与 make 增量闭环（2026-12-15）

**Windows 宿主**上用管道接 `-serial stdio` 时，`Alpine` 工具盘上的完整 `vim` 不稳定：宿主按批送入 `iFOCOS-VIM`、`0x1b`、`:wq\r` 三批，raw 读取在观察窗口内收不齐，Vim 卡在插入模式。改成宿主只监听 `127.0.0.1` 的临时端口、QEMU 用 `-serial tcp:` 连过来之后就稳定复现。**TCP 只承载串口，客体仍走 UART 与 TTY**；`stdio` 那条限定为本次 Windows 管道环境所见，**根因未确定**，作为独立问题保留，Linux 宿主未复现。

仓库里自带驱动和断言，不依赖本机临时文件：

```bash
# 在仓库根目录，先按上文双盘命令构建内核
python -B scripts/vim_tcp_probe.py --mode p0    # 成批输入、保存、重开、独立预期比对
python -B scripts/vim_tcp_probe.py --mode p1    # 用同一个 Vim 改 b.c，核对增量构建
python -B -m unittest scripts.test_vim_tcp_probe  # 断言自身的反向回归（不跑 QEMU）
```

脚本自己生成工程盘（`a.c`、`b.c`、含真实制表符的 `Makefile`，`tarfile` USTAR 打包并补齐到 4096 字节），自己起 QEMU（双盘、`-snapshot`、`root=/dev/vda init=/bin/sh cwd=/root`）。每次运行新建 `../work/tools-25/tcp-<mode>-<时间戳>/`，里面放生成的 `proj.tar`（并打印 SHA-256）、`console.log`（原始串口）和 `qemu.err`；QEMU 提前退出或 30 秒没连回串口时直接报错并保留 `qemu.err`，不再死等 `accept()`。

| 项 | 值 |
|---|---|
| 内核提交 | `8658a62290933dcec1b06ee43380e9a843be9f2e` |
| 内核 ELF SHA-256 | `0a8612dc4293583f734eddc7212208a60742c9c9f173aa46d7a8f0b71eec8396` |
| 工具盘 `alpine-tools-rv64.img` | `d547220caf7b3ce4c1d67560bbed66f4ee491d10718d1ea3e55741019aef5eb4` |
| 脚本生成的 `proj.tar` | `9ac524f02686e6e396e8247fc381a46a3498eb4e86dafe540b0f0a41d473e0d9` |

**断言口径**：按整行匹配，不做子串匹配——`RUN11=110` 不会满足 `RUN11=11`；状态行还要按先后顺序出现（交换 `RUN9=9` 与 `AFTER=0` 会被拒）。全量、增量、清理、重建四段分别要求命令**恰好**是 `cc -c a.c`/`cc -c b.c`/`cc -o app a.o b.o`、`cc -c b.c`/`cc -o app a.o b.o`（`a.c` 不得重编）、`rm -f app a.o b.o`、清理后到重建前的 `ls` 只剩 `Makefile a.c b.c`、以及清理后的三行重建；少一条链接、多编一次 `a.c`、`ls` 多留产物都会失败（`scripts/test_vim_tcp_probe.py` 18 项回归测试覆盖，含正例和反例：整行匹配、顺序、`/dev/console` 实际输出、clean 残留、`ls` 下标、整行正则边界）。

**就绪与断连**：就绪标记按整行正则定位（兼容 `\r\n`、仅 `\n` 与缓冲首行，`VIM_START` / `RUN9=9`），`p1` 还要求整行 `RUN9=9` 之后再出现 Vim 的 `b.c` 画面与 `~`；读线程与主线程共享缓冲区时加锁。读线程在串口 EOF / 断连时置 `eof`，就绪等待与 `DONE` 等待看到 `eof` 即做最后一次缓冲匹配并收尾，不白等超时；`sendall` 遇断连会捕获并记入失败项，运行与清理包在 `try/finally` 里，已收日志照常落盘、进程与连接照常回收，缺输入时约 1 秒内退出 1 并保留 `qemu.err`。

`p0` 参数保持 `TERM=vt100`、`vim -Nu NONE -i NONE -n edit.txt`，不代答 DSR、不补发 Esc 或 CR：

| 检查 | 结果 |
|---|---|
| `tty` | 整行 `/dev/console` 在 `TTY=0` 之前 |
| `stty -a` 首行 | `speed 115200 baud; rows 24; columns 80`；`BEFORE=0` 表示快照写入成功 |
| 成批输入后保存 | `VIM=0` |
| 第二个 Vim 另存副本 | `REOPEN=0` |
| 原件/副本各自与独立预期比对 | `ORIGINAL=0`、`COPY=0` |
| 副本十六进制 | 整行 `46 4f 43 4f 53 2d 56 49 4d 0a`（10 字节） |
| 退出后终端状态 | 再取一份 `stty -a` 与退出前快照 `cmp`，`AFTER=0` 表示内容一致 |

`p1` 在同一工程上闭环：

| 步骤 | 串口输出 | 退出码/返回值 |
|---|---|---|
| 全量构建 | `cc -c a.c`、`cc -c b.c`、`cc -o app a.o b.o` | `FULL=0`，程序 `RUN9=9` |
| 完整 Vim 改 `b.c` | `:s/9/11/` 后 `:wq`，提示 `"b.c" 1L, 24B written` | `VIMB=0` |
| 增量构建 | 只有 `cc -c b.c` 与 `cc -o app a.o b.o` | `INC=0`，程序 `RUN11=11` |
| 清理 | `rm -f app a.o b.o`，`ls` 只剩 `Makefile`、`a.c`、`b.c` | `CLEAN=0` |
| 清理后重建 | 两个源文件都重编并链接 | `REBUILD=0`，程序 `RUN11B=11` |
| 退出后终端状态 | `stty -a` 快照 `cmp` 相等 | `AFTER=0` |

`BEFORE`/`AFTER` 不是 `head` 的退出码：`BEFORE` 只是写快照的动作成功，`AFTER` 是两次 `stty -a` 的 `cmp` 退出码。`make` 的成功退出码与程序预期的 `9`/`11` 分开记录。多次运行均出现 `FocOS init exit=0`、`FOCOS_BOOT_OK`，无 panic。

复跑注意：工程盘的 `Makefile` 必须含真实制表符（经命令行转义会变成 `/n/trm`，`make clean` 直接报 `No rule to make target`），脚本用 `tarfile` 打包规避；`b.c` 修改前要跨过一秒时间戳粒度，`p1` 里在启动 Vim 前 `sleep 1`。

## 未完成

- VisionFive2 物理存储上的编辑、编译、运行及增量重建仍待 #2、#3、#6 联调；Alpine 工具盘上已用 TCP 串口跑通（见上节）；Windows 宿主 `-serial stdio` 管道下的读取问题仍未定位，属宿主侧独立问题。
