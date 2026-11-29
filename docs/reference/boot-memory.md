# MM-006 参考：启动内存与设备树

本页补充 [MM-006](../../specs/MM-006.md)。只讲 QEMU `virt` 的两档配置：`-m 128M` 与 `-m 1G`。

## 启动顺序

```
entry.S          a1 = DTB 物理地址，satp = Bare，sie = 0
  │
  ├─ boot_memory_layout(a1)
  │    1. 只校验地址非零、8 字节对齐
  │    2. 读 40 字节头部：魔数、totalsize、各块偏移与长度
  │    3. 遍历结构块：根节点的 #address-cells / #size-cells
  │    4. 取 memory 节点的 reg，归并成区间
  │    5. 检查内存保留表与 /reserved-memory
  │    6. 取 /cpus 的 timebase-frequency
  │    7. 校验内核末尾 → DTB 起址之间是否有完整页
  │
  ├─ 返回 BootLayout { ram, dtb, reserved, allocatable, timebase }
  ├─ 打印 "FocOS ram: [0x80000000, 0x…)"        DTB 报告的
  ├─ 打印 "FocOS memory: [0x8021e000, 0x87e00000)"   实际可分配的
  ├─ init_page_allocator(可分配区间)
  ├─ 开分页（MM-003）
  └─ init_boot_timer（ARCH-002，用同一份 DTB 读到的频率）
```

两段打印必须都在分配器初始化之前或紧邻，出错时不打印后一段。

## 需要读的 DTB 字段

| 位置 | 字段 | 用途 |
| --- | --- | --- |
| 头部 `0x00` | `magic = 0xd00dfeed` | 格式校验 |
| 头部 `0x04` | `totalsize` | 界定整棵树，含对齐填充 |
| 头部 `0x08/0x0c` | `off_dt_struct` / `off_dt_strings` | 结构与字符串块起点 |
| 头部 `0x10` | `off_mem_rsvmap` | 内存保留表起点，8 字节对齐 |
| 头部 `0x14/0x18` | `version` / `last_comp_version` | 只接受 17（兼容 16） |
| 头部 `0x20/0x24` | `size_dt_strings` / `size_dt_struct` | 块长度 |
| 根节点 | `#address-cells`、`#size-cells` | 解释 `reg` 的单元数 |
| `memory@…` | `reg` | RAM 区间，`[base, base + size)` |
| `/reserved-memory` | 子节点的 `reg`、`status` | 静态保留区；`status` 为 `disabled` 时跳过 |

QEMU 的根节点显式给出 `#address-cells = <2>`、`#size-cells = <2>`，`memory@80000000` 的 `reg` 是两个 64 位单元。128M 与 1G 只改 `size`：

```text
128M:  memory@80000000 { device_type = "memory"; reg = <0x00 0x80000000 0x00 0x08000000>; }
1G:    memory@80000000 { device_type = "memory"; reg = <0x00 0x80000000 0x00 0x40000000>; }
```

DTB 本身的位置由 QEMU 决定，都在 RAM 末端以下 2 MiB：

| 配置 | RAM 末端 | DTB 起址 | 可分配终点 |
| --- | --- | --- | --- |
| `-m 128M` | `0x88000000` | `0x87e00000` | `0x87e00000` |
| `-m 1G` | `0xc0000000` | `0xbfe00000` | `0xbfe00000` |

## 区间处理

```text
entries = []
for node in 根节点的子节点:
    if node 是 memory 类节点 且 status 启用:
        for (base, size) in node.reg:
            if size == 0: continue
            entries.push(base .. base + size)      # 加法溢出即报错
entries.sort_by(base)
merged = []
for r in entries:
    if merged 非空 且 r.start <= merged.last.end:
        merged.last.end = max(merged.last.end, r.end)
    else:
        merged.push(r)

if merged.len() != 1                     -> UnsupportedLayout
if merged[0].start != 0x80000000         -> UnsupportedLayout
if merged[0].end - merged[0].start > 1GiB-> UnsupportedLayout
```

保留区单独记一份，不合进 RAM 区间。候选可分配范围与任一静态保留区相交时整次拒绝，不做"跳过保留页继续启动"。

## 错误对照

| 错误 | 触发条件 | 启动日志 |
| --- | --- | --- |
| `MalformedDtb` | 魔数、版本、块偏移或长度不合法；名称未终止；节点未闭合；头部合法但 `dtb_start + totalsize` 越出 RAM | `memory initialization failed: MalformedDtb` |
| `UnsupportedLayout` | 归并后多段、不从 `0x80000000` 起、超过 1 GiB、地址单元不是 1/2 | `… UnsupportedLayout` |
| `ReservedOverlap` | 静态保留区与候选可分配范围相交 | `… ReservedOverlap` |
| `DynamicReservation` | 保留项只有大小、没有地址 | `… DynamicReservation` |
| `MetadataTooSmall` | 页标记容量小于可管理页数 | `… MetadataTooSmall` |
| 页表资源不足 | 表页句柄不够建立 1 GiB 映射 | `VM CPU initialization failed: …` |

前五类都在分配器初始化之前判定，标记与页内容不变。

## 容量计算

页标记：

```text
1 GiB / 4 KiB = 262144 页  -> [bool; 262144] = 256 KiB
128 MiB       =   32768 页  ->            32 KiB（现状）
差值 224 KiB，落在 .bss，__kernel_end 相应上移
```

表页（4 KiB 页、恒等映射 `[0x80000000, 0xc0000000)`）：

```text
根表    1 张   0x80000000 的 VPN[2] = 2，一个顶层项覆盖 1 GiB
中间表  1 张   512 个 2 MiB 项
叶表  512 张   每个 2 MiB 区间一张
自检窗口 2 张  0xffff_ffc0_0000_0000 起的 16 KiB，另占一个顶层项
合计   516 张  -> TABLE_CAPACITY 取 576，留 60 张给用户视图与回滚
```

`Tables<P>` 是 `[Option<P>; N]`。N 从 128 提到 576 后，若 `Option<P>` 是 16 字节，单份约 9 KiB，而启动栈只有 64 KiB。实现时要量实际占用；超过预算就把存储移到静态区，入口签名不变。

## 改前状态（2026-11-29）

同一 ELF（SHA-256 `8b1572c4…`），QEMU 9.2.4 / OpenSBI 随包固件：

| 配置 | 结果 | 日志尾部 |
| --- | --- | --- |
| `-m 128M` | 正常 | `FocOS memory: [0x8021e000, 0x87e00000)`、`FOCOS_MM_OK`、`FOCOS_BOOT_OK`，退出码 0 |
| `-m 1G` | 失败 | `FOCOS_PANIC`、`memory initialization failed: InvalidLayout`，**退出码仍是 0** |

1G 这一行同时说明两件事：DTB 落在 `0x88000000` 之外被旧的固定上界拒掉；QEMU 退出码不能当作启动成功的证据，检查器必须看标记。
