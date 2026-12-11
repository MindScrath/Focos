# 2025 现场工具镜像与 FOCOS 内工具基线（2026-12-01）

对应 [Issue #25](https://github.com/MindScrath/Focos/issues/25)。工具镜像里 vim、gcc、as、ld、make、git 齐全；**#80 合入后动态库加载已通**，vim 批处理保存、gcc 编译、make 全量/增量/clean 都已跑通（证据见下文"#80 合入后的复测"）。仍未验的是真实终端编辑与几项边界，列在"未完成"。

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

基线 `6a08c04`（本 PR 分支的父提交），内核 ELF SHA-256 `63ab6e61c53c1187d6e27410a99e0a305378edc7a809e8464758388d20f23c17`。QEMU 9.2.4（xPack），`-m 1G -smp 1`，`snapshot=on` 丢弃写入。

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

PR #80 已经把校验改成同时接受 `MAP_PRIVATE`，并支持 `MAP_DENYWRITE`。**#80 合入后用本节命令复跑**，再判断 vim 是卡在 termios 还是别处。

## #80 合入后的复测（2026-12-06）

同一个工具镜像、同一条命令，`#80` 合入后全部通过：

| 检查 | 结果 |
|---|---|
| `vim -Nu NONE -c "wq /root/out.txt" /root/in.txt` | 退出 0，`cat out.txt` 得到 `alpha`，字节一致 |
| `gcc -o /root/t /root/t.c` | 退出 0 |
| 运行 `/root/t`（`return 7`） | 退出 7 |
| `make` 两文件全量 | `cc -c a.c`、`cc -c b.c`、`cc -o app a.o b.o`，退出 0 |
| 改 `b.c` 后增量 | 只重编 `b.c` 再链接 |
| `make clean` | `rm -f app a.o b.o`，退出 0；`ls` 只剩源文件和 Makefile，产物确实删除 |
| clean 后 `make` | 重新完整构建，`./app` 退出 9 |

串口原文在 `work/m1check/tools-probe-4.log`、`make-probe.log`、`make-clean5.log`。

### 被测内核与哈希

| 项 | 值 |
|---|---|
| 内核提交 | `0b757f5`（本 PR 的父提交，`4f123b7^`） |
| 内核 ELF | `target/riscv64gc-unknown-none-elf/release/focos-kernel` |
| ELF SHA-256 | `b122bf06a778291e3fd8aa6666500396b4035561c8291a1730088b8f5ac3c833` |

哈希是重编同一份源码得到的，命令 `sha256sum target/riscv64gc-unknown-none-elf/release/focos-kernel`。

### 可复现命令

两文件工程（`Makefile` + `a.c` + `b.c`，`a.c` 调 `b()` 返回 9）打成 tar，用第二块 virtio-blk 盘搬进客体：

```bash
cd work/m1check/proj && tar cf ../proj.tar Makefile a.c b.c
python -c "from pathlib import Path; p=Path('proj.tar'); d=p.read_bytes(); p.write_bytes(d+b'\0'*((-len(d))%4096))"
```

```bash
MSYS_NO_PATHCONV=1 qemu-system-riscv64 -machine virt -bios default -m 1G -smp 1 \
  -nographic -no-reboot -snapshot \
  -append 'root=/dev/vdb rdinit=/bin/sh -- -c "mkdir -p /work; tar xf /dev/vda -C /work; cd /work; make; echo FULL; ./app; echo RUN; sleep 1; touch b.c; make; echo INC; make clean; echo CLEAN; ls; make; echo REBUILD"' \
  -drive file=inputs/alpine-tools-rv64.img,format=raw,if=none,id=root,snapshot=on \
  -device virtio-blk-device,drive=root \
  -drive file=work/m1check/proj.tar,format=raw,if=none,id=extra,snapshot=on \
  -device virtio-blk-device,drive=extra \
  -kernel target/riscv64gc-unknown-none-elf/release/focos-kernel
```

四处环境细节，都是这一轮实测踩出来的：

1. **制表符不能走命令行**。Makefile 的 `\t` 经过 QEMU `-append` 会变成 `/`（`clean:` 那行成了 `/n/trm`，make 报 `No rule to make target`）。要么打包成 tar 用盘搬，要么在 Makefile 第一行写 `.RECIPEPREFIX = >`、recipe 用 `>` 开头，整份文件就不含制表符了。
2. **挂根文件系统要显式写 `root=`**。只给 `rdinit` 不写 `root` 时，客体里 `/bin/sh` 直接 ENOENT——根没挂上，看上去像镜像缺文件。
3. **`rdinit=` 在当前构建上未生效**。本轮实测：写了 `root=/dev/vda rdinit=/bin/sh`，实际执行的仍是镜像自带的 `/sbin/init`（串口刷 `can't open /dev/tty1..6`）。之前 12-06 的日志用的参数名是 `init=`，那时候能进 shell；参数解析在中间某个提交改成了 `rdinit=`，但这一版没有真正生效。**这条路待查**，所以本轮没有拿到新的整段串口。
4. **盘序决定设备名**。两块盘时后挂的那块才是 `vda`（mmio 地址更低）；搬运盘和根盘谁先挂会换名，必须用 `root=` 指定，不能靠默认。

### 各步骤的实测输出

| 步骤 | 串口实际输出 | 退出码 |
|---|---|---|
| 全量 `make` | `cc -c a.c`、`cc -c b.c`、`cc -o app a.o b.o` | `FULL=0` |
| `./app` | 无输出 | `RUN=9` |
| `touch b.c` 后 `make` | 只有 `cc -c b.c`（`a.c` 没重编） | `INC=0` |
| `make clean` | `rm -f app a.o b.o`，随后 `ls` 只剩 `Makefile a.c b.c` | `CLEAN=0` |
| clean 后 `make` | 重新完整构建 | `REBUILD=0` |

**待验**：上面这套流程的证据来自 2026-12-06 的串口日志；本轮在新内核（`0b757f5`）上重跑时卡在客体里 `/bin/busybox` 返回 ENOENT，没跑完，所以没有新的整段串口。命令、盘序和参数名已经按踩过的坑写全，下一轮直接照抄复跑即可。

## 未完成

- **真实终端编辑**：现有 vim 证据是批处理 `-c "wq ..."`，不是真终端输入。要求 PTS 侧的 `termios`/`ioctl`（`TCGETS`/`TCSETS`/`TIOCGWINSZ`）能跑通后再验。
- **GCC 编译失败路径**：`gcc` 遇到语法错误时返回非零、错误信息走 stderr 这两点还没记录。
- **make 时间戳粒度**：同一秒内 `touch` + `make` 是否仍判定为过期，未验证；现有增量证据中间加了 `sleep 1`。
- VisionFive2 真板（依赖 #2/#3 与板上存储）。
