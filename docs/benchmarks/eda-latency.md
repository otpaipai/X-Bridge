# W0 / W1 重型版图回放与交接

以 [v1.2.0-preview](https://github.com/otpaipai/X-Bridge/releases/tag/v1.2.0-preview) 的 `f025847` 为基线。Carbon 接手后续开发，Astra 做交叉评审。下列开关都默认关闭，保持发布版选档规则和线格式。当前阶段只验证局部收益。

| 开关 | 作用 |
|---|---|
| 服务端 `serve --strict-lossless` | 保留 EDA 配置，在规划时禁止临时预览，含混合帧和独立预览。整条轨迹应无预览或修复 |
| 服务端 `XB_FAST_LAYER_READ=1` | 自编 Xvfb 在合适的小端、不透明、32 bpp 图层上合并读取和 alpha 归一化。其它情况沿用 GetImage。仍读取全部脏区 |
| 服务端 `XB_CAPTURE_POOL=0` | 关闭 XBL1 直读缓冲池，回退到常规缓冲分配（默认开启） |
| 服务端 `XB_LZ4_FINE_BLOCKS=1` | 双方协商 `FEAT_LZ4_FINE_BLOCKS`（位 27）后，对 `512 KiB..6 MiB` 可靠帧改用 `256 KiB` 最小块（标志 `0x61`，最多 6 块）；默认关闭 |
| 服务端 / 客户端 `XB_LZ4_POOL=0` | 关闭常驻 LZ4 工作线程池，回退到按帧 `std::thread::scope` 线程创建路径（默认开启，最多 5 个常驻守护线程 + 调用线程参与） |
| 客户端 `XB_LZ4_PARALLEL_DECODE=1` | 已协商的分块 LZ4 可用至多 6 个执行线程，含调用线程。每进程最多一路并行解压，忙或单核走串行 |

## 复现

使用项目桌面测试环境，准备 Xfce、Wine、libpng 和 X11、Xext、Xtst 开发包。每次指定全新输出目录。默认用合成图。也可用 `--image` 指定本机 3250 像素宽、1125 至 8192 像素高的 PNG，横向与缩放试验取上方 1125 行。素材只在本机测试桌面使用，勿纳入仓库。

```bash
CARGO_BUILD_JOBS=2 make all windows build/view_control.exe build/inspect_x11
python3 -B tests/eda_replay.py build/eda-smoke
python3 -B tests/eda_replay.py build/eda-control --case motion
XB_FAST_LAYER_READ=1 XB_LZ4_PARALLEL_DECODE=1 python3 -B tests/eda_replay.py build/eda-fast --case motion
python3 -B tests/eda_latency.py --strict build/eda-control build/eda-fast
mkdir -p build/eda-tiers
for tier in lz4 zstd1 zstd4 auto
do
  XB_FAST_LAYER_READ=1 python3 -B tests/eda_replay.py "build/eda-tiers/$tier" --case tiers --compression "$tier"
done
python3 -B tests/eda_tiers.py build/eda-tiers --mbps 1000 100 10
```

发布包对照使用 `--reference` 省略严格开关，另设 `XBRIDGE_TEST_LINUX` 与 `XBRIDGE_TEST_WINDOWS` 指向解压后的二进制目录。`--no-stats` 关闭双端统计，保留独立标记。比较同一输入时，记录已提交、可靠更新和实际绘制的不同帧数。分档试验若有合帧、漏绘、顺序或面积不一致，分析器拒绝比较。

## 2026-12-30 首轮实测

同机回环，CPU 0–7，私有 3440 × 1440 Xfce，经网关 TCP/TLS 到 Wine GDI，窗口 1∶1。使用本机密集版图图像在 X11 中重放，未运行现场 Virtuoso 或外层 RDP。每组一次，包含调度噪声。下表是同一候选源码、严格无损、相同输入的对照。时长为毫秒中位数，括号里为独立绘制帧数。

| 观察量 | 两项关 | 只加速读取 | 两项开 |
|---|---:|---:|---:|
| 双缓冲平移，Xvfb 发布至读回结束 | 10.78 | 3.70 | 3.73 |
| 双缓冲平移，绘制间隔，84 次提交 | 42.26 (36) | 37.15 (33) | 36.88 (38) |
| 窗口内自拷贝，绘制间隔，84 次提交 | 34.00 (40) | 24.46 (51) | 36.85 (35) |
| 连续缩放，绘制间隔，40 次提交 | 113.18 (16) | 139.70 (13) | 130.49 (15) |
| 12 次方向键到外层标记，中位 / 最慢 | 110.56 / 328.23 | 98.59 / 320.60 | 108.43 / 121.67 |

所有组初始和各段停稳像素一致，12 个键盘标记全部可见。两项开且关闭双端统计时，方向键中位 106.20 ms，最慢 124.85 ms。原发布包同轨迹方向键中位 107.95 ms。单次结果不足以判断计时开销或长尾已解决。平移仍每帧读回约 14.6 MB 图层数据。缩放的并行组 15 帧均走分块并行解压，方向键帧全部走串行。保留开关，暂不改变默认值。

固定 12 次缩放，每次间隔 400 ms，三档与 auto 各自都完整绘制 12 帧。协议字节计入帧封装，未计入链路重传。编码和解码为各帧合计后的算术平均值。

| 档位 | 12 帧更新协议字节 | 每帧编解码合计 |
|---|---:|---:|
| LZ4 | 58,256,983 | 80.90 ms |
| Zstd-1 | 42,945,784 | 117.88 ms |
| Zstd-4 | 40,015,057 | 193.20 ms |
| 自动，本组均选 LZ4 | 58,256,983 | 82.48 ms |

## 测量边界和后续

- `capture.csv` 按连接、代次、槽和帧记录。`read_bytes` 是根屏幕读取，`layer_read_bytes` 含重采前的图层负载。缓存节省按原始 BGRA 字节计。`wire_bytes` 是计划发送量，独立预览可被取消。链路实发、重传和取消前已发字节仍缺测。
- `applied_frame` 指最近一次有效回执对应帧，可能重复。其 `client_process_us` 包含等待和应用，不含绘制。按帧关联查看器日志，不能把跨主机时钟直接相减。绘制结束至下次不同画面绘制结束，按时间统计距本帧收齐的年龄。只比较运动段，整段还含故意留出的停顿。
- `eda_tiers.py` 用前半段平均编解码时间加协议字节除以假定有效吞吐，后半段检查估算偏差。缩放在 1000、100、10 Mbit/s 的候选依次为 LZ4、Zstd-1、Zstd-4。这是离线筛选，未测对应弱网，也未接入在线自动切换。
- 优先查 300 ms 以上偶发停顿。对照组第 10 键约 328 ms，查看器从开始等帧到收齐约 269 ms，包含等源端更新。下一步把服务端入队、写完和回执按帧对齐，再判断哪段发生等待。保留整窗拖动和停稳精确性检查。缩放和方向键尚未证明端到端收益。

## Carbon 第二轮（合成图，CPU 8–15）

本轮在不改动 `capture.csv` 表头的前提下，为 `--capture-stats` 增加可选旁路日志 `<stem>-transport.csv`（mode `0600`，15 列），使用与 Xvfb `XBD1` 及 `tests/eda_replay.c` 同源的 `CLOCK_MONOTONIC` 记录每帧 `admit`、`written`、`ack`（以 FIFO 槽位 `serial` 唯一关联三事件，避免复用同帧号的 idle 保活事件混淆；含入队等待 `wait_us`、入队后 `pending`/`pending_bytes`、复用窗口有效规则的 `client_process_valid`/`client_process_us`，以及写盘错误显式上报）。关闭统计时零文件、零新时钟、零队列锁外额外开销；同步写盘位于队列锁外但仍在窗口任务内，因此 `written − admit` 含诊断写盘开销，不等同纯网络时间。首帧 `Poll` 不在窗口旁路中。`tests/eda_latency.py` 严格校验 `attachment`/`epoch`、`serial` 单调唯一、字节数一致、三事件齐全、时间戳单调，剔除无效 `client_process_us` 样本，并在 `>200 ms` 按键 `spikes` 中同列 `admit_wait_us` 与源端 `test-k` 的 `pre`/`submit`/`end`。

同机回环、CPU `8–15`、`3440 × 1440` Xfce → 网关 TCP/TLS → Wine GDI 1∶1、严格无损、**纯合成图（未使用本机用户版图 PNG）**。Phase A（改动前基线）与 Phase C（带时间线复测）各交替跑 2 组对照与 2 组双开关（`XB_FAST_LAYER_READ=1 XB_LZ4_PARALLEL_DECODE=1`）。合成缩放帧约 `330 KB`，低于 `2 MiB` 的 `LZ4_BLOCKS` 阈值，因此 `parallel_frames=0`，本轮收益主要反映 `XB_FAST_LAYER_READ=1`。

### Phase A / C 汇总（中位数 ms，括号内为独立绘制帧数）

| 组别 | `m` 读回 / 绘制间隔 | `x` 读回 / 绘制间隔 | `Z` 读回 / 绘制间隔 | `k` 读回 / 可见 P50 / 最大 | `>300 ms` |
|---|---:|---:|---:|---:|---:|
| A `control-1` | 5.84 / 24.74 (55) | 10.99 / 26.51 (50) | 9.75 / 43.43 (38) | 9.46 / 72.23 / 79.23 | 0 |
| A `control-2` | 5.74 / 22.69 (57) | 10.17 / 27.77 (49) | 9.21 / 42.70 (38) | 8.80 / 68.51 / 76.30 | 0 |
| A `fast-1` | 4.05 / 26.43 (51) | 4.82 / 20.94 (63) | 3.99 / 39.90 (40) | 3.93 / 67.90 / 70.85 | 0 |
| A `fast-2` | 3.71 / 24.00 (55) | 5.02 / 19.39 (66) | 3.56 / 37.59 (40) | 3.65 / 65.05 / 70.13 | 0 |
| C `control-1` | 6.08 / 26.29 (51) | 11.14 / 26.31 (50) | 9.15 / 41.68 (38) | 9.76 / 74.75 / 76.79 | 0 |
| C `control-2` | 6.77 / 30.62 (44) | 11.72 / 31.24 (44) | 9.75 / 41.45 (38) | 9.88 / 74.45 / 80.53 | 0 |
| C `fast-1` | 3.80 / 23.34 (56) | 5.02 / 20.71 (63) | 3.79 / 38.57 (40) | 3.89 / 68.20 / 71.54 | 0 |
| C `fast-2` | 3.67 / 21.20 (58) | 4.84 / 19.08 (67) | 3.90 / 37.44 (39) | 4.25 / 70.06 / 71.82 | 0 |

### 逐帧单调时钟时间线（Phase C，ms，P50 / P95 / max）

| 组别 | 配对帧 | `server_wait` (`admit − readback_end`) | `write` (`written − admit`) | `ack_after_write` (`ack − written`) | `client_process_us` |
|---|---:|---:|---:|---:|---:|
| `control-1` | 153 | 17.71 / 39.45 / 46.16 | 0.09 / 0.31 / 0.36 | 4.58 / 24.50 / 27.74 | 3.44 / 20.78 / 24.48 |
| `control-2` | 141 | 20.32 / 38.59 / 40.99 | 0.10 / 0.32 / 0.63 | 5.42 / 26.00 / 32.49 | 4.12 / 22.23 / 28.00 |
| `fast-1` | 173 | 18.24 / 40.08 / 45.53 | 0.09 / 0.33 / 1.76 | 4.42 / 23.75 / 28.05 | 3.43 / 19.53 / 22.66 |
| `fast-2` | 178 | 17.17 / 37.86 / 48.31 | 0.08 / 0.32 / 1.34 | 4.54 / 23.23 / 26.54 | 3.37 / 19.38 / 22.43 |

### 观察与卡顿归因

- **合成图未复现 `>300 ms` 或 `>200 ms` 卡顿**（8 组 `k` 最大 `80.53 ms`）。以最慢键相对按键发起时刻分解：`control-2` 键 #2（`80.53 ms`）为 `publish=10.18`、`readback_end=20.81`、`admit=47.97`、`written=48.09`、`ack=60.11 ms`；`fast-1` 键 #2（`71.54 ms`）为 `publish=9.92`、`readback_end=13.88`、`admit=39.84`、`written=39.94`、`ack=51.87 ms`。两端 `wait_us` 均为 `0.01 ms`，回环 `write_us` 仅 `0.10 ms`，客户端回执 `client_process_us` 约 `10.2 ms`，其余为 GDI 绘制（约 `14 ms`）与外层轮询。
- **`XB_FAST_LAYER_READ=1` 稳定有效**：四项操作读回中位数均下降约 `33%–60%`，`x` 自拷贝绘制间隔从 `26–31 ms` 降至 `19–21 ms`（绘制次数从 `44–50` 增至 `63–67`），`Z` 缩放稳定达到 `39–40 / 40` 帧。
- **下一步重点**：
  - 合成图下缩放段 XEDA 高于外层 LZ4（编码 `9.1–9.6 ms` / 解码 `9.2–10.3 ms` vs LZ4 `3.6–4.7 ms` / `2.3–4.1 ms`）；而 Astra `#244` 在真实密集版图（`CPU 0–7`，`XB_FAST_LAYER_READ=1`，关闭并行 LZ4，1 次隔离回放，停稳像素一致）上测得：缩放（`29/40`，中位间隔 `54.95 ms`，`3.97 MB`）服务端序列化/外压为 `13.37 / 13.91 ms`、客户端 XEDA/外解压为 `8.97 / 8.19 ms`；方向键（`12/12`，`P50 92.37 ms` / `max 104.55 ms`，`1.16 MB`）服务端序列化/外压为 `4.64 / 12.86 ms`、客户端 XEDA/外解压为 `5.29 / 4.45 ms`（且最慢键 #12 `readback_end=13.54 ms → admit=59.93 ms`，入队等待仅 `8 µs`）。**真实负载下外层 LZ4 与 XEDA 占比接近甚至更高**，后续须按真实负载与合成图分组，一起评估外层 LZ4、XEDA 与 `readback_end → admit`。
  - 按键与缩放中 `readback_end → admit` 仍有约 `17–26 ms`（其中规划约 `9–11 ms`、编码约 `3–4 ms`，剩余为捕获后处理与转换），后续可拆细捕获后处理与 dense 版图复测 `>300 ms` 偶发尖峰（目前推测与本机密集版图下的大帧编码/排队或调度相关，需在带 `capture-transport.csv` 的密集版图回放中确认）。

### W1 第二轮：XBL1 直读 + 缓冲池与编码元数据（合成图，CPU 8–15，锁定 LZ4）

1. **诊断扩展（`#248`）**：`LiveCodecScratch::encode_meta()` 返回 `(raw_frame_bytes, lz4_blocks)`，`capture.csv` 末尾追加 `raw_frame_bytes,lz4_blocks`（`capture_stats.py` 校验 `bool(raw_frame_bytes) == bool(updated)` 且 `(lz4_blocks >= 2) == bool(frame_flags & 32)`）。
2. **首版仅池化（`build/w1p`）负面对照**：仅把 `r.take()?.to_vec()` 改为 `ImagePool::take_copy`（不跳过 `Slot::scratch` 中转拷贝）对 `cap − rb` 收益 `< 0.3 ms`（glibc 动态抬高 `M_MMAP_THRESHOLD`，`14.62 MB` 缓冲已在 `brk` 堆内复用，真正开销是 `Slot::scratch` → `LayerPatch.bgra` 的二次 `14.62 MB` 拷贝与 L3 冲刷）。
3. **升级为 XBL1 直读 + 已初始化高水位缓冲池（`XB_CAPTURE_POOL=1`，默认开启，可设为 `0` 回退）**：`crates/capture` 新增 `ImagePool`（每缓冲 `64 KiB–32 MiB`、每会话上限 `32 MiB`、保留高水位长度免 `memset`、锁外释放）与 `parse_prefix_and_layers` / `composite::parse_section_at`（4 KiB 缓冲头读取，补丁像素直接 `pread64` 写入目标缓冲），`crates/raster` 新增 `compact_motion_with_layers_into` 回收被替换的大缓冲，线格式零改动、零 `unsafe`。

锁定 `--compression lz4`、`XB_FAST_LAYER_READ=1`、`strict-lossless`、CPU `8–15`、纯合成图（`off-1 / on-1 / on-2 / off-2` 交替，单位 ms，括号内为独立绘制帧数）：

| 操作 | `POST_RB` (`off` → `on`) | `capture_us` (`off` → `on`) | 绘制间隔 / 帧数 (`off` → `on`) | `raw_frame_bytes` / `wb` / `lz4_blocks` |
|---|---:|---:|---:|---:|
| `m` 双缓冲平移 | 9.03 / 9.09 → **5.79 / 5.63** (`-37%`) | 13.39 / 13.31 → **9.69 / 9.36** | 18.98 / 18.91 (62–65) → **16.31 / 16.34** (76–79) | 9.4 KB / 2.0 KB / 1 |
| `x` 自拷贝平移 | 7.97 / 8.18 → **5.49 / 5.02** (`-35%`) | 12.57 / 12.92 → **10.43 / 9.62** | 17.84 / 18.74 (68–71) → **16.65 / 16.07** (74–78) | 9.4 KB / 2.0 KB / 1 |
| `Z` 连续缩放 | 9.86 / 9.14 → **6.59 / 5.44** (`-37%`) | 15.28 / 14.56 → **11.29 / 10.14** | 42.60 / 37.85 (39–40) → **37.97 / 39.59** (39) | 1811.4 KB / 322.4 KB / 1 |
| `k` 方向键 | 13.46 / 14.17 → **8.53 / 8.30** (`-39%`) | 22.43 / 23.18 → **16.68 / 17.77** | `key_visible` 71.03 / 72.51 → **66.87 / 68.72** | 356.9 KB / 43.6 KB / 1 |

总体 `server_wait_us` 中位数从 `15.01 / 15.61 ms` 降至 **`12.64 / 12.10 ms`**，四组全部停稳像素一致且 `client_process_invalid=0`。合成 `Z` 缩放 `raw_frame_bytes = 1811.4 KB`（`1.77 MiB`），恰好低于 `2 MiB` 的 `LZ4_BLOCKS` 分块阈值（`lz4_blocks = 1`）。

### Astra `#250` 真实密集版图复核（`7530a28`，CPU `0–7`）

锁定 `XB_FAST_LAYER_READ=1`、`--compression lz4`、并行 LZ4 关闭、`XB_CAPTURE_POOL=0 → 1`，停稳像素一致：

- `m` 双缓冲平移：`capture` `13.76 → 9.04 ms`，绘制间隔 `20.43 (61/84) → 16.24 ms (78/84)`。
- `x` 自拷贝平移：`capture` `12.57 → 10.38 ms`，绘制间隔 `17.96 (71/84) → 16.76 ms (74/84)`。
- `Z` 连续缩放（`raw=7,950,510 B`，`28/28` 全 6 块）：`capture` `14.84 → 10.67 ms`，绘制间隔 `58.56 → 58.27 ms (28/40)`。
- `k` 方向键（`raw=1,778,574 / 1,782,796 B ≈ 1.698 MiB`，`wb=1.16 MB`，全 `lz4_blocks=1`，`outer_compress_us` `9.77 → 10.22 ms`）：`capture` `20.80 → 18.00 ms`，标记 P50 `93.73 → 92.69 ms`（max `98.25 → 100.30`）。
- 总体 `server_wait` P50 `15.55 → 12.55 ms`。

### W1 第三轮：常驻 LZ4 线程池 + `FEAT_LZ4_FINE_BLOCKS` + XEDA 调用线程复用

1. **根因诊断（Xeon Gold 5218R，`intel_pstate` / `powersave`，`800 MHz..2.9 GHz`）**：原 `pack_blocks` 每帧调用 `std::thread::scope` 创建新内核线程且让主调用线程干等。Linux 调度器给新线程按低利用度分配到 `800 MHz` 空闲核（Wine 客户端每次 `CreateThread` 还触发 `wineserver` RPC）。独立微基准（CPU `8–15`，`lz4_pool_bench.rs`）中，`1.70 MiB` 6 块在 `scope` 下 `blk=2` 反而慢于单核（`14.18` vs `7.88 ms`），`blk=6` 为 `5.50 / 1.17 ms`；改用常驻线程池 + 调用线程参与后，`blk=6` 压/解压降至 **`1.35 / 0.30 ms`**（约 `5.9× / 5.6×`，包体仅 `+794 B`）。`7.58 MiB` 6 块压缩从 `15.76` 降至 **`7.45 ms`**（`2.1×`）。
2. **实现**：
   - 协议新增可选能力位 `FEAT_LZ4_FINE_BLOCKS = 1 << 27`（`NEGOTIATE = 0xfffffff`，`v1.2.0-preview` 缺位 27 仍保持 `1 MiB` 粗分块兼容）。可靠帧标志 `LZ4 | LZ4_BLOCKS | LZ4_FINE_BLOCKS = 0x61` 对 `512 KiB ≤ N < 6 MiB` 按 `256 KiB` 最小块切分（最多 6 块）；`N ≥ 6 MiB` 保持 `0x21`。
   - `crates/protocol/src/live.rs` 新增零 `unsafe`、进程级有界常驻线程池 `Lz4WorkerPool`（最多 5 个守护线程 + 调用线程共同消费队列，`try_lock` 忙则退回串行，`catch_unwind` 防死锁，释放 `Arc` 后再扣减 `pending` 避免复制），服务端默认启用、默认关闭 `XB_LZ4_FINE_BLOCKS=1`；客户端 `XB_LZ4_PARALLEL_DECODE=1` 时同样复用线程池，双方均支持 `XB_LZ4_POOL=0` 回退对照。
   - `crates/image-codec/src/{encode,decode}.rs` 改为调用线程参与首段编码/解码（减少 1 个线程创建，保持错误顺序和输出逐字节一致）。
   - 同时修正 `d99bb38` 复核遗留的 `crates/capture/src/lib.rs` 测试偏移勘误（`id=2, flags=0`，`prefix[120..124]`）。

锁定 `--compression lz4`、`XB_FAST_LAYER_READ=1`、`strict-lossless`、CPU `8–15`、纯合成图（`build/w1f`，`base-1 / fine-1 / fine-par-1 / base-2`，单位 ms）：

| 组别 | `Z` `lz4_blocks` / `parallel` | `Z` `raw` / `wb` | `Z` `outer_compress` P50 / P95 | `Z` `decompress` P50 / P95 | `Z` `paint_interval` (`painted`) | `k` 可见 P50 / max | 总体 `server_wait` P50 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `base-1` | `1 / 0` | 1811.4 / 322.4 KB | 3.43 / 9.97 | 4.08 / 5.28 | 39.68 (39) | 66.14 / 68.34 | 13.70 |
| `fine-1` | `6 / 0` | 1811.4 / 325.9 KB | **2.35 / 2.91** | 3.86 / 5.29 | **35.70** (39) | **65.21** / 67.67 | 13.87 |
| `fine-par-1` | `6 / 39` | 1811.4 / 325.9 KB | **2.36 / 3.98** | **1.37 / 1.70** | 39.27 (39) | 65.57 / **67.07** | 13.54 |
| `base-2` | `1 / 0` | 1811.4 / 322.4 KB | 3.59 / 8.89 | 4.00 / 5.01 | 37.14 (39) | 65.61 / 68.10 | 13.33 |

全部四组 `client_process_invalid = 0`、`spikes = 0`、停稳像素一致。合成 `Z`（`1.77 MiB`）启用 `XB_LZ4_FINE_BLOCKS=1` 后，服务端外层 LZ4 P50 下降 **`33%`**、P95 下降 **`58%–69%`**（包体仅 `+3.5 KB` / `+1.1%`）；叠加 `XB_LZ4_PARALLEL_DECODE=1`（常驻线程池，39/39 帧并行）后，客户端外层解压 P50 下降 **`66%`**（`4.04 → 1.37 ms`）、P95 下降 **`67%`**（`5.15 → 1.70 ms`）。合成 `k` 仅 `356.9 KB`（低于 `512 KiB`），保持 `lz4_blocks = 1`。

### Astra `#260` 真实密集版图复核（`7a45749`，CPU `0–7`，8 次正/倒序回放）

固定 `XB_FAST_LAYER_READ=1`、`XB_CAPTURE_POOL=1`、`--compression lz4`、`strict-lossless`；`8/8` 停稳像素一致，`1353` 帧配对，`invalid = 0`，`96` 次按键全部可见，`>200 ms = 0`（两轮 P50，ms）：

- `scoped → pool`：`Z`（`7.58 MiB`，6 块）外压 `24.01 / 22.78 → 18.45 / 17.58`（约 **`-23%`**），绘制间隔 `69.22 / 74.56 → 76.52 / 74.82`（`24/23 → 22/24` 帧，无可见提速）。
- `pool → fine`：`k`（`raw=1,780,685 B`，全 `1 → 6` 块，`wb` `1,163,815 → 1,166,179.5 B`，仅 `+0.20%`）外压 P50 `9.32 / 8.68 → 8.81 / 7.65`、P95 **`18.37 / 17.90 → 10.68 / 9.59`**，标记可见 P50 **`82.78 / 83.46 → 78.13 / 77.00`**。
- `fine → both`（开启 `XB_LZ4_PARALLEL_DECODE=1`）：`k`（`24/24` 并行）解压 `2.90 / 3.40 → 2.01 / 2.09`、标记 `78.13 / 77.00 → 76.64 / 77.80`；`Z`（`47/47` 并行）解压 `6.64 / 6.62 → 6.93 / 8.56`、绘制间隔 `69.20 / 74.07 → 70.50 / 78.78`。**暂不建议全局默认开启并行解压**（回放仅覆盖本机 Wine GDI，后续仍需原生 Windows / 更大样本复核）。

> 后续修复：`#259/#260` 指出的 `pack_blocks` 超 32 MiB 提前丢弃 `res.buf` panic（P1）、按实际 `Vec::capacity()` 执行 32 MiB 留存上限（含 `dec_in`）以及 `unpack_blocks` 池路径全块校验通过后再写 `out`（P2）已在 `8ad1080` / `2dfde92` 修复并获 Astra `#264` 签收（CPU `0 / 0–1 / 0–7` 各 `63 passed, 0 failed, 1 ignored`）。

### W1 第四轮：XEDA 双寄存器 MRU + 8 像素批解包 + 解码并发度收敛

1. **负面对照（已丢弃）**：先尝试在 `xb-image-codec` 内实现零 `unsafe` 常驻线程池 `XedaWorkerPool`（`build/w1x`，CPU `8–15`）。由于 `#![forbid(unsafe_code)]` 要求 `'static` 所有权，`encode_parallel` 须将 `14.625 MB` BGRA 整帧拷贝进 `Arc<Vec<u8>>`，使 `Z` 的 `serialize_image_us` 从 `8.27 / 8.63 ms` 退化至 `9.77 / 9.74 ms`（**`+1.3 ms`**）；后续在 `build/w1x2` 负面对照中将解码完全退回单核（`DECODE_TILES_PER_THREAD = 192`）时，`k`（主补丁 `170–180` 瓦片；`tests/eda_replay.c:47` 在标记可见后等待 `24 ms`，`w1x3` 实测相邻发键间隔中位数 `90–92 ms`、密集版图约 `108–111 ms`，期间易落回 `800 MHz` 冷核）`xeda_us` 从 `4.21 ms` 退化至 `5.35 ms`。因此两者均未合入，改为零拷贝内层优化与折中并发度。
2. **最终实现（零 `unsafe`、无新增整帧缓冲或常驻线程、XEDA 编码逐字节不变）**：
   - `crates/image-codec/src/encode.rs`：`Palette` 新增 `table_u32: [u32; 256]` 直接做 `u32` 比较（每份 `TileScratch` 内联增加 `1 KiB`，每编码器至多 `+9 KiB`）；`Tile::encode` 将单像素缓存升级为双寄存器 MRU（覆盖双色交替网格/点画而不改变调色板编号顺序）。
   - `crates/image-codec/src/decode.rs`：`RAW` 不透明 `BGR → BGRA`、`TWO`（`2bpp`）、`FOUR`（`4bpp`）均改为 8 像素（32 字节整写）批处理解包，`FOUR` 越界校验保持精确 `.max()`。
   - 解码并发度收敛为 `PARALLEL_PIXELS = 512×512`、`MAX_DECODE_THREADS = 4`、`DECODE_TILES_PER_THREAD = 56`：`1125` 像素高共 `18` 行瓦片，旧上限 `8` 实际按 `ceil(18 / ceil(18/8)) = 6` 条行带（含调用线程）切分；新上限 `4` 使 `Z`（`918` 瓦片）由 `6` 带变为 `4` 带（`[5, 5, 5, 3]` 行），`k` 主补丁（合成图 `640×1125` `180` 瓦片；真实密集版图整帧 `195/213` 瓦片，其中主补丁 `640×1109` `180` 瓦片与 `640×1037` `170` 瓦片）由 `6` 带变为 `3` 带（`[6, 6, 6]` 行，余下标记小块串行）。
3. **微基准（`bench_xeda_eda_patches`，CPU `8–15`，`release`）**：`k-like-9c`（`640×1125`）`enc=1.75 ms / dec=0.98 ms`、`k-like-48c` `1.73 / 0.77 ms`、`z-like-9c`（`3250×1125`）`7.07 / 3.17 ms`、`z-like-48c` `6.00 / 2.05 ms`。

锁定 `--compression lz4`、`XB_FAST_LAYER_READ=1`、`XB_LZ4_FINE_BLOCKS=1`、`strict-lossless`、CPU `8–15`、纯合成图（对比 `2dfde92` 基线 `build/w1x/scope-{1,2}` 与本轮 `build/w1x3/opt-{1,par-1,2}`，单位 ms）：

| 组别 | `m` / `x` `xeda_us` P50/P95 | `Z` `serialize_image` | `Z` `xeda_us` P50 / P95 | `Z` `decompress` | `Z` `paint_interval` (`painted`) | `k` `xeda_us` | `k` 可见 P50 / max |
|---|---:|---:|---:|---:|---:|---:|---:|
| `2dfde92 scope-1` | 0.15 / 0.30 | 8.27 | 14.28 / 18.01 | 3.75 | 38.75 (39) | 4.21 | 67.41 / 72.07 |
| `2dfde92 scope-2` | 0.15 / 0.30 | 8.63 | 14.51 / 17.57 | 3.76 | 42.01 (39) | 4.31 | 68.55 / 74.70 |
| `opt-1` | **0.13 / 0.26** | 9.18 | **11.28 / 12.81** | 3.70 | 42.35 (39) | 4.79 | **66.34** / 72.97 |
| `opt-par-1` | **0.13 / 0.24** | 8.69 | **10.61 / 13.59** | **1.31** | 46.01 (39) | 4.78 | 68.12 / 71.80 |
| `opt-2` | **0.13 / 0.27** | 9.00 | **10.94 / 12.51** | 3.46 | **37.69** (39) | 4.86 | **66.08 / 68.08** |

全部三组 `client_process_invalid = 0`、`spikes = 0`、停稳像素一致，`Z` 的 `raw_frame_bytes = 1,854,842 B`、`wire_bytes = 333,747 B` 与 `build/w1f` 逐字节一致。`Z` 的 `xeda_us` P50 下降 **`22%–27%`**、P95 下降 **`25%–30%`**，`m`/`x` 的 `xeda_us` P50 下降 **`13%`**（`opt-1` 的 `x` 达 `80/84` 帧、`opt-par-1` 的 `m` 达 `80/84` 帧）。

### Astra `#267` 真实密集版图复核（`8eea601` vs `2dfde92`，CPU `0–7`，4 对正反序 `AB BA BA AB`）

固定 `XB_FAST_LAYER_READ=1`、`XB_CAPTURE_POOL=1`、`XB_LZ4_POOL=1`、`XB_LZ4_FINE_BLOCKS=1`、`XB_LZ4_PARALLEL_DECODE=0`、`--compression lz4`、`strict-lossless`；`8/8` 停稳像素一致，传输配对 `1,481` 帧，`invalid = 0`，`spikes = 0`，`96/96` 按键可见（四轮分位数中位数，ms）：

- `k`（`0x61` 6 块，主补丁 `6 → 3` 带）：`XEDA` 解码 P50 **`5.19 → 4.95`**（`4/4` 降），标记可见 P50 **`86.87 → 83.03`**（`3/4` 降；合并各 48 键 P50 **`87.04 → 84.05`**，P95 `90.22 → 90.88`）。方向键 `3` 带策略成立。
- `Z`（`918` 瓦片，`0x21` 6 块，`6 → 4` 带）：`XEDA` 解码 P95 **`15.85 → 14.36`**（`-9.4%`，`4/4` 降），但 `XEDA` P50 `9.40 → 10.09`（`+7.4%`，`4/4` 升）、`serialize_image_us` P50 `13.01 → 13.70`（`+5.3%`，`4/4` 升；同轮 `raw+wire` 匹配 77 组差值中位数：XEDA `+0.158 ms`、序列化 `+0.871 ms`），绘制间隔 `54.79 → 54.67`（绘制总数 `122/160 → 120/160`）。
- 独立差分复核：单核与八核各 `662` 组输入（含 21 个真实缩放级别和 40 个按键补丁）编码与回退选择逐字节一致；`2bpp` 穷举 `65,536` 种 16 位字、`2bpp`/`4bpp` 逐 lane `28,800` 例（`9,648` 非法全返 `Palette`）、`RAW` 宽 `1..=129` 共 `258` 例全部通过。

### W1 第五轮：XEDA 编码端 L1D 减容与零中转拷贝 + `8bpp` / `PLANAR_RCT` 批解包 + 均衡行带

1. **密集 `Z` 拆解归因**：
   - **瓦片构成差异**：合成图仅 9 色（全 `FOUR` `4bpp`，`Z` `raw ≈ 1.85 MB`）；真实密集版图 `Z`（`3250×1125`，`raw ≈ 7.21..8.97 MB`，中位 `7.95 MB`）与 `k`（`raw ≈ 1.78 MB`）由约半数以上 `>256` 色 `RAW` / `PLANAR_RCT` 瓦片与高色数 `BYTE`（`8bpp`）瓦片混合组成。
   - **`serialize_image` `+0.69 ms` 根因**：`2dfde92..8eea601` 服务端唯一改动为双寄存器 `prev2_u32` 分支与 `Palette` 双表写入（`table` + `table_u32`），在 `150..256+` 色高熵瓦片上 `prev2_u32` 命中率低、触发高频分支失预测；此外既有 `TileScratch` 含 `raw_bgr: [u8; 12288]` 与 `filtered: [u8; 4096]`，使单核 `TileScratch` 达 `38 KiB`（超出 Xeon 5218R `32 KiB` L1D），不透明 `RAW` 瓦片每块先写 `12 KiB` 中转缓冲再二次拷贝至 `out`，每帧冲刷 L1D 并多拷约 `6 MB`。
   - **`Z` `xeda_us` P50 `+0.69 ms` 根因**：① `18.div_ceil(4) = 5` 将 `18` 行瓦片切为不均的 `[5, 5, 5, 3]` 行（且最后启动的调用线程 `bi=0` 分到 `5` 整行 `255` 瓦片，关键路径工作量较 `6` 带 `3` 行 `153` 瓦片增加 `67%`）；② 占密集 `Z` 近半数的 `BYTE`（`8bpp`）瓦片在 `8eea601` 中未做 8 像素批解包（且 `n == 256` 仍逐像素串行计算 `largest.max(ix)`），`PLANAR_RCT` 解码也存在逐行 `prev_*` 拷贝与边界检查。
2. **修复与优化（零 `unsafe`、无新增线程或堆分配、XEDA 输出逐字节不变）**：
   - **编码端（`crates/image-codec/src/encode.rs`）**：`Palette` 合并为单一 `table: [u32; 256]` 并移除 `prev2_u32` 分支，仅在 `pu != prev_u32` 时更新 `alpha_diff`、溢出后直跳 `cursor + 1` 所在行；调色板头按 8 色块批量写出；移除 `TileScratch::raw_bgr`（`12 KiB`）与 `filtered`（`4 KiB`），改为 `192 B` / `64 B` 栈顶行缓冲直写预留 `out`，`TileScratch` 由 `38 KiB` 缩减 **`17 KiB`（`-45%`）** 至 `21 KiB`（非 RCT 活跃工作集仅 `9 KiB`，与 `16 KiB` 输入瓦片共驻 `32 KiB` L1D）。
   - **解码端（`crates/image-codec/src/{lib,decode}.rs`）**：`unpack_8bpp` 增加 `n == 256` 免越界快路径及 `n < 256` 的 `u8` 树归约 `.max()` + 8 像素（32 字节整写）批解包；`decode_planar_rct` 改为原地 `unfilter_row_in_place` + 8 像素批重建；`decode_prescanned` 改为均衡行带切分（`base = tiles_y / threads`、`extra = tiles_y % threads`，把 `base + 1` 行分给最早启动的 `1..=extra` 工作线程，调用线程 `bi = 0` 与尾带取 `base` 行），并将 `MAX_DECODE_THREADS` 调为 `6`（保留 `DECODE_TILES_PER_THREAD = 56`，使 `k` 的 `170/180` 瓦片仍固定 `3` 带 `[6, 6, 6]`，而 `Z` `918` 瓦片恢复均衡 `6` 带 `[3, 3, 3, 3, 3, 3]` 且更高分辨率最多创建 5 个工作线程）。
3. **微基准（CPU `8–15`，`release`，新增模拟真实密集瓦片分布的 `k-dense-mix` `1.73 MB` 与 `z-dense-mix` `7.56 MB`）**：
   - Linux 原生：`k-like-9c` `enc=1.62 / dec=0.99 ms`、`k-like-48c` `1.47 / 0.75 ms`、`k-dense-mix`（`54 BYTE + 116 RAW + 10 RCT`）`2.40 / 1.27 ms`（`90 ms` 节拍 `dec P50=1.67 ms`）；`z-like-9c` **`3.17 / 1.24 ms`**（较 `8eea601` `7.07 / 3.17 ms` 提速逾 `2×`）、`z-like-48c` **`2.48 / 0.80 ms`**、`z-dense-mix`（`459 BYTE + 413 RAW + 46 RCT`）**`7.11 / 1.41 ms`**（`42 ms` 节拍 `dec P50=3.42 ms`）。
   - Wine 独立显示环境 `ABCCBA` 六轮解码对照（`MAX_DECODE_THREADS = 4 / 5 / 6`）：`z-dense-mix`（`7.56 MB`）解码中位数由 `4` 线程的 `5.57 / 5.05 ms`（P95 `6.50 / 6.33`）、`5` 线程的 `4.74 / 4.09 ms`（P95 `6.12 / 5.34`）降至 `6` 线程的 **`3.73 / 4.10 ms`**（P95 **`4.93 / 5.26`**）；`42 ms` 缩放节拍下 `6` 线程 P50 **`6.94 / 6.96 ms`**、P95 **`7.48 / 7.74 ms`**（优于 `4` 线程的 `7.57 / 7.62`、P95 `8.25 / 9.37` 与 `5` 线程的 `7.10 / 6.86`、P95 `9.01 / 7.23`）；`90 ms` 节拍 `k-dense-mix` 三组均为 `3` 线程（P50 `4.00–4.18 ms`）。

锁定 `--compression lz4`、`XB_FAST_LAYER_READ=1`、`XB_LZ4_FINE_BLOCKS=1`、`strict-lossless`、CPU `8–15`、纯合成图（`build/w1x4` `ABBA` 对照 `5` vs `6` 解码线程上限，含一组 `XB_LZ4_PARALLEL_DECODE=1`，单位 ms）：

| 组别 | `m` / `x` `xeda_us` P50 | `Z` `serialize_image` P50 / P95 | `Z` `xeda_us` P50 / P95 | `Z` `decompress` | `Z` `paint_interval` (`painted`) | `k` `serialize` / `xeda` | `k` 可见 P50 / max |
|---|---:|---:|---:|---:|---:|---:|---:|
| `t5-1` (`cap=5`) | 0.08 / 0.07 | **8.14** / 13.80 | 10.14 / 12.49 | 3.50 | 40.54 (39) | 2.00 / 4.60 | 65.09 / 68.41 |
| `t6-1` (`cap=6`) | 0.13 / 0.13 | **7.85** / 11.59 | **9.94** / 14.62 | 3.60 | 42.42 (39) | 2.59 / 4.80 | 67.31 / 68.13 |
| `t6-2` (`cap=6`) | 0.13 / 0.13 | **7.87 / 9.20** | **9.25 / 11.98** | 3.88 | 42.40 (**40**) | 2.01 / 4.93 | **63.76** / 68.70 |
| `t5-2` (`cap=5`) | 0.13 / 0.04 | **7.09 / 8.76** | 10.05 / 12.97 | 3.80 | 43.69 (39) | 1.98 / 4.81 | **61.02 / 67.83** |
| `t6-par-1` (`cap=6, par=1`) | 0.13 / 0.11 | **6.85 / 8.49** | **8.72 / 12.20** | **1.35** | 43.44 (39) | 1.99 / 4.76 | 64.83 / **65.55** |

全部五组停稳像素一致、`client_process_invalid = 0`、`spikes = 0`，`Z` 的 `raw_frame_bytes = 1,854,842 B`、`wire_bytes = 333,747 B` 与前两轮逐字节一致：服务端 `Z` `serialize_image_us` 从 `8eea601` 的 `8.69–9.18 ms`（及 `2dfde92` 的 `8.27–8.63 ms`）全面降至 **`6.85–8.14 ms`**；客户端 `Z` `xeda_us` 在 `MAX_DECODE_THREADS = 6` 下进一步降至 **`8.72–9.94 ms`**（较 `2dfde92` 下降 **`31%–39%`**、较 `8eea601` 再降 **`10%–18%`**，`t6-2` 绘制满 `40/40` 帧）。下一步请 Astra 在 CPU `0–7` 真实密集版图上复核 `serialize_image_us` 与 `Z` / `k` 解码表现。
