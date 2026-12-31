# W0 / W1 重型版图回放与交接

以 [v1.2.0-preview](https://github.com/otpaipai/X-Bridge/releases/tag/v1.2.0-preview) 的 `f025847` 为基线。Carbon 接手后续开发，Astra 做交叉评审。经 W0–W1 多轮合成图与真实密集版图交叉验证，服务端已验证的局部无损加速开关已收口为默认开启（保留 `=0` 回退对照），客户端并行 LZ4 解压保持默认关闭，在线影子代价预测器仅在 `--capture-stats` 下作旁路记录，不改变线上实际选档。

| 开关 | 默认状态 | 作用 |
|---|---|---|
| 服务端 `serve --strict-lossless` | 默认关闭 | 保留 EDA 配置，在规划时禁止临时预览，含混合帧和独立预览。整条轨迹应无预览或修复 |
| 服务端 `XB_FAST_LAYER_READ=0` | **默认开启** | 自编 Xvfb 在合适的小端、不透明、32 bpp 图层上合并读取和 alpha 归一化；设为 `0` 回退到 `GetImage` |
| 服务端 `XB_CAPTURE_POOL=0` | **默认开启** | XBL1 `pread64` 直读与高水位缓冲池（每会话上限 `32 MiB`）；设为 `0` 回退到常规缓冲分配 |
| 服务端 `XB_LZ4_FINE_BLOCKS=0` | **默认开启**（需协商位 27） | 双方协商 `FEAT_LZ4_FINE_BLOCKS`（位 27）后，对 `512 KiB..6 MiB` 可靠帧改用 `256 KiB` 最小块（标志 `0x61`，最多 6 块）；旧对端缺位 27 自动保持 `1 MiB` 粗分块；设为 `0` 强制回退粗分块 |
| 服务端 / 客户端 `XB_LZ4_POOL=0` | **默认开启** | 常驻有界 LZ4 工作线程池（最多 5 个守护线程 + 调用线程参与，`32 MiB` 实际容量上限）；设为 `0` 回退按帧 `std::thread::scope` |
| 客户端 `XB_LZ4_PARALLEL_DECODE=1` | 默认关闭 | 已协商的分块 LZ4 可用至多 6 个执行线程（含调用线程）；每进程最多一路并行解压，因 Wine GDI 下缩放收益混合（`#260`）暂保默认关闭 |
| 服务端 `XB_SHADOW_PREDICTOR=0` | `--capture-stats` 下**默认开启** | 在线影子代价预测器（仅影子记录，零探针包、不改动实际线上选档或流式 Zstd 上下文）；未开 `--capture-stats` 或设为 `0` 时完全关闭 |

## 复现

使用项目桌面测试环境，准备 Xfce、Wine、libpng 和 X11、Xext、Xtst 开发包。每次指定全新输出目录。默认用合成图。也可用 `--image` 指定本机 3250 像素宽、1125 至 8192 像素高的 PNG，横向与缩放试验取上方 1125 行。素材只在本机测试桌面使用，勿纳入仓库。

```bash
CARGO_BUILD_JOBS=2 make all windows build/view_control.exe build/inspect_x11
python3 -B tests/eda_replay.py build/eda-smoke
XB_FAST_LAYER_READ=0 XB_CAPTURE_POOL=0 XB_LZ4_FINE_BLOCKS=0 XB_LZ4_POOL=0 XB_SHADOW_PREDICTOR=0 \
  python3 -B tests/eda_replay.py build/eda-fallback --case motion --compression lz4
python3 -B tests/eda_replay.py build/eda-default --case motion --compression lz4
python3 -B tests/eda_latency.py --strict build/eda-fallback build/eda-default
mkdir -p build/eda-tiers
for tier in lz4 zstd1 zstd4 auto
do
  python3 -B tests/eda_replay.py "build/eda-tiers/$tier" --case tiers --compression "$tier"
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
   - 解码并发度收敛为 `PARALLEL_PIXELS = 512×512`、`MAX_DECODE_THREADS = 4`、`DECODE_TILES_PER_THREAD = 56`：`1125` 像素高共 `18` 行瓦片，旧上限 `8` 实际按 `ceil(18 / ceil(18/8)) = 6` 条行带（含调用线程）切分；新上限 `4` 使 `Z`（`918` 瓦片）由 `6` 带变为 `4` 带（`[5, 5, 5, 3]` 行），`k` 主补丁（合成图 `640×1125` `180` 瓦片；真实密集版图整帧 `195/213` 瓦片，其中主补丁 `640×1109` `180` 瓦片为 `[6, 6, 6]` 行、`640×1037` `170` 瓦片为 `[6, 6, 5]` 行）均由 `6` 带变为 `3` 带（余下标记小块串行）。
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

### W1 第五轮：XEDA 编码端工作集减容 + `8bpp` / `PLANAR_RCT` 批解包 + 均衡行带

1. **密集 `Z` 瓦片构成与性能假设（结合 Astra `#270` 21 级原图逐类计数校准）**：
   - **真实瓦片构成**：合成图仅 9 色（全 `FOUR` `4bpp`，`Z` `raw ≈ 1.85 MB`）；真实密集版图 21 个缩放级别等权共 `19,278` 块（`Z` `raw ≈ 7.21..8.97 MB`，中位 `7.95 MB`），实测分布为 **`RAW` `63.21%`**（每级 `449/567/712` 块）、**`FOUR` `27.71%`**（`171/260/324` 块）、**`PLANAR_RCT` `5.25%`**（`1/52/101` 块）、**`BYTE` `3.80%`**（`4/36/75` 块，共 `732` 块，仅 `4` 块恰为 `256` 色；首批 250 帧按实际级别加权 `BYTE` 占 `3.84%`）、`TWO` `0.04%`；方向键两类整帧 `BYTE` 分别为 `9/195` 与 `31/213` 块。
   - **`serialize_image` 开销分析**：`2dfde92..8eea601` 服务端唯一改动为双寄存器 `prev2_u32` 分支与 `Palette` 双表写入（`table` + `table_u32`）。实测旧版进入第二寄存器比较的条件命中率在 `FOUR` 为 `60.49%`、`BYTE` 为 `54.95%`，而在占 `68.5%` 的 `RAW` 与 `PLANAR_RCT` 上仅 **`9.64%`** 与 **`6.51%`**（未采集硬件分支失预测或 L1D 计数器，低条件命中率及双表写入增加开销属于机理假设）；此外既有 `TileScratch` 含整块 `raw_bgr: [u8; 12288]` 与 `filtered: [u8; 4096]`，单核 `TileScratch` 达 `38 KiB`（超出 `32 KiB` L1D）。
   - **`Z` `xeda_us` P50 分析**：`18.div_ceil(4) = 5` 将 `18` 行瓦片切为不均的 `[5, 5, 5, 3]` 行（最后启动的调用线程 `bi = 0` 分到 `5` 整行 `255` 瓦片，较 `6` 带 `3` 行 `153` 瓦片增加 `67%` 单带工作量）；同时旧版 `unpack_8bpp` 虽已按 8 字节分组，但组内仍逐项串行计算 `largest.max(ix)` 并逐像素写回，且无 `n == 256` 免检快路径，`PLANAR_RCT` 解码也存在逐行 `prev_*` 拷贝。
2. **修复与优化（零 `unsafe`、无新增常驻线程或整帧缓冲、XEDA 输出逐字节不变）**：
   - **编码端（`crates/image-codec/src/encode.rs`）**：`Palette` 合并为单一 `table: [u32; 256]` 并移除 `prev2_u32` 分支，仅在 `pu != prev_u32` 时更新 `alpha_diff`、溢出后直跳 `cursor + 1` 所在行；调色板头按 8 色块批量写出；移除 `TileScratch::raw_bgr`（`12 KiB`）与 `filtered`（`4 KiB`），改为 `192 B` / `64 B` 栈上单行缓冲追加到预留 `out`（`RAW` 临时存储由整块 `12 KiB` 缩至单行 `192 B`），`TileScratch` 由 `38 KiB` 缩减 **`17 KiB`（`-45%`）** 至 `21 KiB`（非 RCT 活跃工作集仅 `9 KiB`）。
   - **解码端（`crates/image-codec/src/{lib,decode}.rs`）**：`unpack_8bpp` 增加 `n == 256` 免越界快路径及 `n < 256` 的 `u8` 树形归约 `.max()` + 8 像素（32 字节整组写回）；`decode_planar_rct` 改为原地 `unfilter_row_in_place` + 8 像素批重建；`decode_prescanned` 改为均衡行带切分（`base = tiles_y / threads`、`extra = tiles_y % threads`，把 `base + 1` 行分给最早启动的 `1..=extra` 工作线程，调用线程 `bi = 0` 恒取 `base` 行；当 `extra < threads - 1` 时尾带取 `base` 行，当 `extra == threads - 1` 时尾带取 `base + 1` 行），并将 `MAX_DECODE_THREADS` 调为 `6`（`Z` 临时解码工作线程由 `3` 增至 `5`，恢复均衡 `6` 带 `[3, 3, 3, 3, 3, 3]`；保留 `DECODE_TILES_PER_THREAD = 56`，使 `k` 主补丁 `640×1109` 保持 `[6, 6, 6]`、`640×1037` 由 `[6, 6, 5]` 调为 `[5, 6, 6]`）。
3. **微基准（CPU `8–15`，`release`；其中 `k-dense-mix` / `z-dense-mix` 为 `BYTE` 偏重的合成压力负载：`z-dense-mix` 含 `459 BYTE + 413 RAW + 46 RCT + 0 FOUR`，专测高比例 `BYTE` 与 `RAW`/`RCT` 组合）**：
   - Linux 原生：`k-like-9c` `enc=1.62 / dec=0.99 ms`、`k-like-48c` `1.47 / 0.75 ms`、`k-dense-mix`（`54 BYTE + 116 RAW + 10 RCT`）`2.40 / 1.27 ms`（`90 ms` 节拍 `dec P50=1.67 ms`）；`z-like-9c` **`3.17 / 1.24 ms`**（较 `8eea601` `7.07 / 3.17 ms` 提速逾 `2×`）、`z-like-48c` **`2.48 / 0.80 ms`**、`z-dense-mix` **`7.11 / 1.41 ms`**（`42 ms` 节拍 `dec P50=3.42 ms`）。
   - Wine 独立显示环境 `ABCCBA` 六轮解码对照（`MAX_DECODE_THREADS = 4 / 5 / 6`）：`z-dense-mix`（`7.56 MB`）解码中位数由 `4` 线程的 `5.57 / 5.05 ms`（P95 `6.50 / 6.33`）、`5` 线程的 `4.74 / 4.09 ms`（P95 `6.12 / 5.34`）降至 `6` 线程的 **`3.73 / 4.10 ms`**（P95 **`4.93 / 5.26`**）；`42 ms` 缩放节拍下 `6` 线程 P50 **`6.94 / 6.96 ms`**、P95 **`7.48 / 7.74 ms`**（优于 `4` 线程的 `7.57 / 7.62`、P95 `8.25 / 9.37` 与 `5` 线程的 `7.10 / 6.86`、P95 `9.01 / 7.23`）；`90 ms` 节拍 `k-dense-mix` 三组均为 `3` 线程（P50 `4.00–4.18 ms`）。

锁定 `--compression lz4`、`XB_FAST_LAYER_READ=1`、`XB_LZ4_FINE_BLOCKS=1`、`strict-lossless`、CPU `8–15`、纯合成图（`build/w1x4` `ABBA` 对照 `5` vs `6` 解码线程上限，含一组 `XB_LZ4_PARALLEL_DECODE=1`，单位 ms）：

| 组别 | `m` / `x` `xeda_us` P50 | `Z` `serialize_image` P50 / P95 | `Z` `xeda_us` P50 / P95 | `Z` `decompress` | `Z` `paint_interval` (`painted`) | `k` `serialize` / `xeda` | `k` 可见 P50 / max |
|---|---:|---:|---:|---:|---:|---:|---:|
| `t5-1` (`cap=5`) | 0.08 / 0.07 | **8.14** / 13.80 | 10.14 / 12.49 | 3.50 | 40.54 (39) | 2.00 / 4.60 | 65.09 / 68.41 |
| `t6-1` (`cap=6`) | 0.13 / 0.13 | **7.85** / 11.59 | **9.94** / 14.62 | 3.60 | 42.42 (39) | 2.59 / 4.80 | 67.31 / 68.13 |
| `t6-2` (`cap=6`) | 0.13 / 0.13 | **7.87 / 9.20** | **9.25 / 11.98** | 3.88 | 42.40 (**40**) | 2.01 / 4.93 | **63.76** / 68.70 |
| `t5-2` (`cap=5`) | 0.13 / 0.04 | **7.09 / 8.76** | 10.05 / 12.97 | 3.80 | 43.69 (39) | 1.98 / 4.81 | **61.02 / 67.83** |
| `t6-par-1` (`cap=6, par=1`) | 0.13 / 0.11 | **6.85 / 8.49** | **8.72 / 12.20** | **1.35** | 43.44 (39) | 1.99 / 4.76 | 64.83 / **65.55** |

全部五组停稳像素一致、`client_process_invalid = 0`、`spikes = 0`，`Z` 的 `raw_frame_bytes = 1,854,842 B`、`wire_bytes = 333,747 B` 与前两轮逐字节一致：服务端 `Z` `serialize_image_us` 从 `8eea601` 的 `8.69–9.18 ms`（及 `2dfde92` 的 `8.27–8.63 ms`）全面降至 **`6.85–8.14 ms`**；客户端 `Z` `xeda_us` 在 `MAX_DECODE_THREADS = 6` 下进一步降至 **`8.72–9.94 ms`**（较 `2dfde92` 下降 **`31%–39%`**、较 `8eea601` 再降 **`10%–18%`**，`t6-2` 绘制满 `40/40` 帧）。

### Astra `#270` 真实密集版图复核（`2617143` vs `8eea601`，CPU `0–7`，6 对正反序共 12 轮）

固定 `XB_FAST_LAYER_READ=1`、`XB_CAPTURE_POOL=1`、`XB_LZ4_POOL=1`、`XB_LZ4_FINE_BLOCKS=1`、`XB_LZ4_PARALLEL_DECODE=0`、`--compression lz4`、`strict-lossless`（首批 `AB BA BA AB` 四对，随后追加 `BA AB` 两对复核平移节奏）；`12/12` 停稳像素一致，严格配对 `2,242` 帧，`invalid = 0`，`spikes = 0`，每版 `72/72` 按键可见（按单轮分位数再取各 6 轮中位数，ms）：

- `Z`（`918` 瓦片，`0x21` 6 块）：`serialize_image_us` P50 **`13.69 → 12.82`**（`4/6` 降，不仅消除 `8eea601` 的 `+0.69 ms` 回退，且低于 `2dfde92` 的 `13.01 ms`），P95 **`19.20 → 18.12`**（`6/6` 全降）；`XEDA` 解码 P50 **`9.32 → 9.05`**（`4/6` 降）、P95 `13.96 → 14.00`；缩放绘制间隔 P50 **`51.50 → 47.79`**（`4/6` 降）、P95 **`84.89 → 77.77`**（`5/6` 降），绘制总数 `185/240 → 191/240`。同轮 `raw+wire` 对齐 `118` 组，组内中位差值：`serialize_image_us` **`-0.472 ms`**（`70/118` 更快）、`XEDA` **`-0.436 ms`**（`67/118` 更快）。
- `k`（`0x61` 6 块，维持 3 带）：`serialize_image_us` P50 `4.34 → 4.32`；`XEDA` 解码 P50 `4.93 → 4.94`、P95 **`5.55 → 5.30`**（`4/6` 降）；标记可见 P50 `84.63 → 84.94`（`3/6` 降；合并各 72 键 P50 **`84.85 → 84.65`**，P95 `89.42 → 90.38`）。
- 平移跟踪：`m` 双缓冲平移追加两对均反向，6 轮中位 `18.38 → 18.54`（绘制 `409/504 → 410/504`）；`x` 自拷贝平移绘制间隔 P50 `16.97 → 17.82`（`6/6` 升，但追加两对仅差 `+0.124 / +0.089 ms`，各轮平均间隔中位数 `18.27 → 18.22 ms`，绘制 `441/504 → 438/504`，合并帧序列化 / XEDA 仅 `+0.5 / +7 µs`，暂无法归因于编解码，后续继续跟踪绘制节奏）。
- 独立边界与差分复核：单核/八核各 `2,586` 组输入（含 21 级缩放、40 个 `k` 补丁、900 组溢出透明度边界）编码与回退逐字节一致；`8bpp` `36,312` 合法变体与 `34,908` 非法变体（含 `10,332` 行尾非法值）、`PLANAR_RCT` `3,456` 组标量参考流、分带 `1–8` 核各 60 哨兵样例与 `40,000` 组切分枚举全部通过。后续优化优先按实测占比最高的 `RAW`（`63.21%`）与 `FOUR`（`27.71%`）及捕获/规划链路推进。

### W1 第六轮：`RAW` 直写追加与 `is_opaque` / `plan_us` 热路径剪枝

1. **改动（零 `unsafe`、无新增依赖或常驻线程、线格式与 XEDA v3 输出逐字节不变）**：
   - **编码与序列化（`crates/image-codec/src/{lib,encode}.rs`、`crates/protocol/src/{codec,live}.rs`）**：
     - 新增 `EncodeAppend` 与 `encode_append(..., out, max_payload)` 直接向帧缓冲 `frame_buf` 追加 XEDA v3 负载（失败、`NotSmaller` 或 `OverLimit` 时原地回退 `out.truncate(base)`，且保持 `limit` 优先于 `max_payload`）；移除 `LiveCodecScratch::tile_buf` 与每帧整帧二次拷贝（密集 `Z` 省去约 `7.95 MB` `tile_buf → frame_buf` 拷贝与额外大缓冲留存）。
     - `is_opaque` 改为 16 像素（`64 B`）双独立 `u32` AND 累加器 + 块级早退；`Tile::encode` 的不透明 `RAW` 路径按 4 行（`768 B`）批写 `out`（`64×64` 瓦片 `extend_from_slice` 由 64 次降至 16 次）；`is_smooth_for_rct` 增加精确上下界早退；`alpha_differs` 改为 `u32` 掩码归约。
   - **规划段 `plan_us`（`crates/raster/src/{lib,delta}.rs`、`crates/raster/src/delta/motion.rs`）**：
     - `Layer::put` 与 `Surface::put` 增加全宽连续拷贝快路径；引入内部 `OpRef` 与 `apply_observing_mut`，当整层/整屏补丁被替换且长度与容量严格匹配时执行 `O(1)` `std::mem::swap` 接管缓冲（跳过 `14.6 MB` shadow 复制且不膨胀内部缓冲容量）。
     - `motion.rs` 将 `View::matches` 及 8 像素块比较切至 `.as_flattened()` 以触发字节级 `memcmp`；垂直 `vote` 改为行主序单次扫描（收集最多 24 个锚点后自上而下扫一遍 `old`，降低跨行 DTLB 失配）；水平 `vote` 与 `search_ring_2d` 预裁剪坐标边界并按 `position` 扫描连续行切片，保持搜索结果与步数扣减逐位一致。
2. **新增回归测试**：
   - `crates/image-codec/tests/tiles.rs`：`encode_append_preserves_prefix_and_handles_limits_and_smooth_early_exit`（覆盖串并行 `Written` / `NotSmaller` / `OverLimit` 前缀保护、错误恢复与混合梯度/噪声早退往返）。
   - `crates/protocol/tests/live.rs`：`direct_append_xeda_roundtrips_patch_fallback_scroll_layer_and_preview`（覆盖 `Patch` `tag=10 → tag=5` 回退、`Scroll`、`UpdateLayer`、`PreviewPatch`）。
   - `crates/raster/src/delta.rs`：`full_layer_swap_preserves_same_frame_followup_ops_and_layer_capacity`（同帧后续 `CopyLayer` / `GlyphRun` / 局部 `UpdateLayer` 像素等价与超大容量不膨胀校验）及 `vertical_pan_diagonal_and_noise_equivalence`。
3. **验证与合成图复测（CPU `8–15`，`--compression lz4`、`XB_FAST_LAYER_READ=1`、`XB_LZ4_FINE_BLOCKS=1`、`strict-lossless`）**：
   - `cargo fmt --all --check`、`git diff --check`、LF 行尾校验、单核 `taskset -c 8` release `xb-image-codec`（10 过 1 忽略）、Linux/Windows Clippy（`-D warnings`）、`make all windows`、`eda_latency_checks.py`（6/6）、`XB_LAYERS=0 capture_stats.py`（4/4）通过。全工作区 `cargo test --workspace --locked` 其余全部通过（`xb-server` 既有 `profile_cleanup_drops_after_group_exits` 并发偶发 1 次，单独复跑 0.06s 通过）。
   - Linux 微基准（`bench_xeda_eda_patches`）：`k-like-9c` `1.63 / 0.98 ms`、`k-like-48c` `1.57 / 0.80 ms`、`k-dense-mix` `2.38 / 1.27 ms`（`90 ms` 节拍 `dec P50=1.64 ms`）、`z-like-9c` `3.09 / 1.12 ms`、`z-like-48c` `3.30 / 0.97 ms`、`z-dense-mix` `7.34 / 1.48 ms`（`42 ms` 节拍 `dec P50=3.38 ms`）。
   - 合成图端到端两轮（`r6-1 / r6-2`，停稳像素一致、`invalid=0`、`spikes=0`、`Z raw=1,854,842 B` 逐字节一致）：

| 组别 | `m` `plan_us` P50/P95 (`pi` / 帧) | `x` `plan_us` P50/P95 (`pi` / 帧) | `Z` `plan_us` P50/P95 | `Z` `serialize` P50/P95 | `Z` `xeda_us` P50/P95 (`pi` / 帧) | `k` `plan_us` / 可见 P50 |
|---|---:|---:|---:|---:|---:|---:|
| `r6-1` | **6.76 / 9.89** (`16.76` / 76) | **5.94 / 9.32** (`16.75` / 78) | **8.38 / 10.86** | 8.02 / 12.05 | 9.24 / 10.72 (`45.86` / 39) | 10.81 / 65.38 |
| `r6-2` | **6.82 / 9.97** (`17.21` / 70) | **5.72 / 9.47** (`16.33` / 79) | **8.29 / 10.31** | 8.62 / 11.33 | 9.72 / 13.30 (`42.44` / 40) | 10.41 / 65.60 |

对比上一轮合成图（`Z plan_us` 约 `10.08 / 14.50 ms`、`x plan_us` 约 `6.36 / 10.68 ms`），`Z` 的 `plan_us` P50 下降约 **`17%`**、P95 下降约 **`25%–29%`**。

### Astra `#272` 真实密集版图复核（`07331bd` vs `2617143`，CPU `0–7`，6 对正反序 `AB BA BA AB BA AB`）

固定 `XB_FAST_LAYER_READ=1`、`XB_CAPTURE_POOL=1`、`XB_LZ4_POOL=1`、`XB_LZ4_FINE_BLOCKS=1`、`XB_LZ4_PARALLEL_DECODE=0`、`--compression lz4`、`strict-lossless`；`12/12` 停稳像素一致，`2,195` 帧严格配对，`invalid = 0`，`spikes = 0`（单轮分位数再取 6 轮中位数，ms）：

- `Z`（`918` 瓦片，`0x21` 6 块）：`plan_us` P50 **`8.89 → 6.86`**（**`-22.9%`**，`6/6` 降）、P95 **`13.16 → 8.98`**（`6/6` 降）；`serialize_image_us` P50 **`12.83 → 11.06`**（**`-13.8%`**，`6/6` 降）、P95 `16.60 → 17.00`；逐帧 `plan + ser` 合计 P50 **`22.10 → 18.08`**（**`-4.01 ms` / `-18.2%`**，`6/6` 降）、P95 **`29.43 → 24.00`**；`raw+wire` 同画面 `114` 组中位差值：`plan` **`-2.402 ms`**（`104/114` 更快）、`ser` **`-1.408 ms`**（`80/114` 更快）、合计 **`-4.037 ms`**（`96/114` 更快）；`XEDA` 解码 P50 **`9.51 → 8.73`**（**`-8.3%`**，`5/6` 降）、P95 **`15.01 → 14.46`**；绘制 `188/240 → 196/240`，间隔 P50 **`48.77 → 47.33`**、P95 `72.55 → 77.33`（合并帧 P95 `74.40 → 74.36`）。
- `k`（`0x61` 6 块）：`serialize_image_us` P50 **`3.84 → 3.38`**（`6/6` 降），标记可见 P50 `83.41 → 82.56`（`3/6` 降；合并各 72 键 P50 `82.89 → 83.29`，尚不能断言按键可见变快）。
- 平移跟踪：`m` `plan_us` `7.93 → 8.10`；`x` `plan_us` `6.63 → 6.50`，绘制间隔 `17.42 → 17.66`（`5/6` 升），绘制 `441/504 → 429/504`，仍需继续跟踪。
- 独立差分复核：单核/八核各 `46,939` 个 `encode_append` 限制与前缀样例、5 类输入错误、8 个 `MAX_BODY` 边界、`2,586` 组 XEDA 编码/回退、`440` 组帧选项、`330` 个含预览 LZ4/Zstd 包、`17` 个流式包、`1,260` 组视图、`5,040` 组完整票数组、`117,264` 次 `search_ring_2d` 候选顺序与步数扣减、`36` 组同帧双次全替换全部逐位一致。
- 后续修复：`#272` 指出的 `initial_shifts` 在 `validate` 前做未检查 `i32` 减法（P2，已推迟至 `self.validate(f)` 成功后提取并叠加 `checked_sub` 纵深防御）及等容量 `ROOT`/`UpdateLayer` 交换地址断言（P3）已在后续提交修复。

### W1 第七轮：在线影子代价预测器与 W1 开关默认化收口

1. **在线影子代价预测器（`ShadowTierPredictor`，`crates/protocol/src/live.rs`、`server/src/live/{render,stats}.rs`）**：
   - **严格影子模式**：仅在开启 `--capture-stats`（且未将 `XB_SHADOW_PREDICTOR` 设为 `0`/`false`/`off`/`no`）时运行；在 `Sample::mark_encoded()` 快照实际 `encode_us` 之后执行，不向线上发任何探针包、不改变 `active_compression()` 实际选档、不触碰 `LiveCodecScratch` 的流式 Zstd 上下文（`zstd_stream_enc_l1` / `zstd_stream_enc_l4`）。常规生产会话（未开 `--capture-stats`）不分配预测器与探针缓冲、不执行抽样与代价计算（仅保留 `Option` 判空）。
   - **有界空闲微抽样**：仅当帧原始序列化长度 `>= 32 KiB` 且窗口空闲无积压（`!flow.congested && flow.deferred == 0 && flow.pending == 0`）时允许抽样；首次冷启动完成一次最多 `64 KiB`（`> 64 KiB` 时取首尾均匀跨距的 `4 × 16 KiB` 切片）基线探针后，后续严格限频为**同时满足 `>= 64` 个更新帧且间隔 `>= 1 s`**。独立 `ShadowProbeScratch` 在初始化时一次性预热 `libzstd` 的 `CCtx`/`DCtx` 页表，避免首次调用的懒分配缺页耗时污染 `Zstd-4` 速率估计。
   - **因果代价模型与滞回**：对 `{Lz4, Zstd1, Zstd4}` 逐帧因果预测 `pred_us(tier) = serialize_us + pred_outer_enc_us(tier) + pred_client_us(tier) + pred_wire_bytes(tier) / B_eff`（按当前活跃档位实测整帧压缩率锚定各档相对压缩率并保持 `Zstd4 <= Zstd1 <= Lz4` 单调性，剥离光标/协助旁路字节并精确计入 `48 KiB` 分片首部；LZ4 按实际协商块数与并行核数折算单核↔多块吞吐；客户端耗时由 `Receipt` 有效 `client_process_us` EWMA 与相对外层解压耗时差联合校准；`B_eff` 冷启动未知时回退 `Lz4`）。滞回层采用 8 帧窗口累计、连续 3 窗胜出（须同时覆盖 `max(5%, 250 µs/帧)` 噪声余量与 `ZSTD_STREAM_RESET` 的 `24 KiB / B_eff` 窗口重置惩罚）及 1 窗冷却；若带宽恢复至高速链路且 `Lz4` 单窗领先 `> 25%` 且 `> 20 ms/帧`，支持非对称 1 窗快速退回。
   - **遥测与离线核对**：`capture.csv` 末尾追加 9 个十进制整数列 `shadow_tier,shadow_candidate_tier,shadow_pred_lz4_us,shadow_pred_zstd1_us,shadow_pred_zstd4_us,shadow_pred_lz4_bytes,shadow_pred_zstd1_bytes,shadow_pred_zstd4_bytes,shadow_probe_bytes`（非更新行或关闭影子预测器时恒为 `0`，兼容既有 `DictReader` 整数解析器）；`eda_latency.py` 汇总影子选档与抽样次数，`eda_tiers.py` 新增 `shadow_auto`（仅在影子列有效启用时输出，且严格按前半段 `prediction_us` 选档、后半段留出集评分，保留 `full_prediction_us` 为全段回顾指标；注意离线 `trace()` 的 `decoded_us - read_us` 不含 `apply_us`，而 `Receipt` 覆盖 `decode + apply`，本轮各组 `apply_us` 均值范围约 `2.57–5.34 ms`；非严格模式下若发生 `PREVIEW_FRAME` + 空标记帧拆分，两包压缩体合并计分片首部属近似值）。
2. **W1 开关默认化与回退校验**：
   - 将 `XB_FAST_LAYER_READ`（`xserver/xb_capture.c` 新增 `xb_env_enabled("XB_FAST_LAYER_READ", TRUE)` 与 `server/src/display/slot.rs` 双端同步，`=0` / `false` 可显式关闭）及协商 `FEAT_LZ4_FINE_BLOCKS` 后的 `XB_LZ4_FINE_BLOCKS`（`server/src/live/render.rs`，未协商旧端仍保持 `1 MiB` 粗分块，`=0` 可回退）提升为**默认开启**；保持 `XB_CAPTURE_POOL=1`、`XB_LZ4_POOL=1` 默认开启与 `XB_LZ4_PARALLEL_DECODE=0` 默认关闭。同时补齐 `tests/drag_visible_report.py` 对 `capture-transport.csv` 旁路文件清单的兼容校验。
   - 常规回归（`CPU 8–15`）：`make test`、单核 Release `xb-image-codec` + `xb-protocol`（65 项全过）、`make window-cases capture-stats scroll-check drag-merge desktop`、`XB_FAST_LAYER_READ=0` 图层回放、`XB_SHADOW_PREDICTOR=0` 统计回退及 `drag_composite.py` 全部通过。
3. **无开关默认配置 vs 全回退对照（`CPU 8–15`，纯合成图，`--compression lz4`，`strict-lossless`，单位 ms）**：

| 组别 | `whole` `readback` / `capture` P50 | `m` `painted` / 间隔 P50 | `x` `painted` / 间隔 P50 | `Z` `lz4_blocks` | `Z` `outer_compress` P50 / P95 | `k` 可见 P50 / max | `server_wait` P50 | 影子抽样次数 / 字节 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `fallback-0`（五项全 `=0`） | 8.79 / 19.96 | 51 / 26.70 | 49 / 26.79 | 1 | 4.21 / 11.55 | 71.30 / 80.29 | 19.80 | 0 / 0 B |
| `default-1`（零额外环境变量） | **4.21 / 12.61** | **61 / 20.08** | **61 / 21.76** | **6** | **2.30 / 3.91** | **67.39 / 74.57** | **17.56** | 2 / 128 KiB |
| `default-2`（零额外环境变量） | **4.33 / 11.64** | **61 / 20.39** | **67 / 19.70** | **6** | **2.34 / 3.23** | **65.94 / 70.22** | **16.68** | 2 / 128 KiB |

三组停稳像素全部精确一致，`client_process_invalid = 0`、`spikes = 0`；整段约 180 帧仅触发 2 次 `64 KiB` 空闲探针。

4. **四档压缩与单连接 `auto` 影子预测离线核对（`CPU 8–15`，纯合成图，`--case tiers`，零额外环境变量）**：
   - `test-Z-12-400000`（12 帧缩放，单连接 `auto` 全程仅首帧 `Poll` 抽样 `64 KiB`、`Z` 段内 `0` 次额外探针）：
     - `1000 Mbit/s`：在线影子选 `lz4`（预测 `27.70 ms` vs 留出实测 `27.10 ms`，相对留出最优 `excess_us = 131 µs`）；
     - `100 Mbit/s`：在线影子选 **`zstd1`**（命中留出最优，`excess_us = 0 µs`）；
     - `10 Mbit/s`：在线影子选 `zstd1`（预测 `214.23 ms` vs `zstd4` `217.26 ms`；由于 `64 KiB` 无状态探针保守低估了 9 色合成图上 `512 KiB` 流式窗口的跨区域字典增益，留出实测 `zstd1` `141.75 ms` vs `zstd4` `135.30 ms`，`shadow_excess_us = 6.45 ms`，较 `lz4` `293.80 ms` 仍节省 `152 ms`）。
   - `test-k-12-0`（12 次按键）：`1000 / 100 / 10 Mbit/s` 在线影子依次选 **`lz4` → `zstd1` → `zstd4`**（`shadow_excess_us` 分别为 `1.29 ms`、`25 µs`、**`0 µs`**）。

### Astra `#276` 真实密集版图复核（`7b0a6e6`，CPU `0–7`，13 次回放 + 21 级探针）

同机回环、CPU `0–7`、重建 `Xvfb` + Release 构建、真实密集版图、Wine GDI 1∶1、`strict-lossless` 共 13 次停稳像素全部一致（12 统计组 `740` 个更新、`728` 个窗口配对，`client_process_invalid = 0`、`spikes = 0`；无统计 `smoke` 不生成双端日志）：

- **无开关默认 `auto`（两轮）vs 五项全 `=0` 回退对照（实际均运行于 LZ4 串行解压，单位 ms）**：
  - `whole` 读回 P50 **`9.18 → 4.12 / 3.81`**（`-55%..58%`），`capture_us` P50 **`20.13 → 10.81 / 10.42`**（`-46%..48%`）；
  - 平移与缩放绘制帧数：`m` **`45 → 63 / 67`**，`x` **`50 → 73 / 71`**，`Z` **`28 → 31 / 33`**（默认全走 `0x21` 6 块）；
  - `k` 方向键：由单块自动切为全 **`0x61` 6 块**，外层压缩 P50 **`9.60 → 4.85 / 4.76`**（`-50%`），标记可见 P50 **`96.00 → 84.02 / 83.95`**（**`-12.0 ms`**）；
  - 两轮默认 `motion`（`182 / 186` 个更新）各仅触发 `2` 次 `64 KiB` 空闲探针；单帧即时候选在 `m`、`x` 小帧段分别有 `135/182` 与 `137/186` 帧落在 `Zstd-1`，经 `>= 4 KiB` 8 帧滞回过滤后，滞回推荐与实际发送全程稳定保持 `LZ4`。
- **四档正反序两组（每档 `Z` 12 + `k` 12 独立更新与绘制）及跨档字节校准边界**：
  - 每条 `auto` 仅首帧 `Poll` 抽样 1 次 `64 KiB`；按前半段预测、后半段留出评分，`1000 / 100 / 10 Mbit/s` 两组两段真实固定档最优均为 **`LZ4 / Zstd-1 / Zstd-4`**，在线影子均投射 **`LZ4 / Zstd-1 / Zstd-1`**（`1000` 与 `100 Mbit/s` 共 `8/12` 点精确命中；补算 `apply_us` `2.57–5.34 ms` 后留出最优档位不变）。
  - `10 Mbit/s` 下未命中 `Zstd-4`（`Z` 每帧多 `188.96 / 195.33 ms`、`k` 每帧多 `3.03 / 4.88 ms`）的根因已定位：首帧 `Poll` 的 `64 KiB` 无状态探针使 `Zstd-1` 与 `Zstd-4` 预测字节相等（`Z` 全段均预测 `44.54 MB` vs 实测 `42.95 / 40.02 MB`；`k` 均预测 `9.59 MB` vs 实测 `9.93 / 9.71 MB`），且对 21 级同图 `UpdateLayer` 单独跑 `64 KiB` 无状态探针时 `Zstd-4` 较 `Zstd-1` 仅省 `1.29%`，而完整 `512 KiB` 流式包体实测省 **`8.38%`**。因此当前阶段保持影子只记录不接管线上选档，下一阶段启用在线切档前须先校准流式窗口下的 `Zstd-1 / Zstd-4` 跨档字节差。

### W2 第一轮：512 KiB 流式窗口跨档字节校准与第二阶段在线自动选档

1. **`512 KiB` 流式窗口跨档字节校准（`crates/protocol/src/live.rs`）**：
   - **隔离流式窗口微探针**：将原 `4 × 16 KiB` 无状态切片探针升级为与线上 `ZSTD_STREAM`（`ZSTD_STREAM_WINDOW_LOG = 19`）同窗口尺度的隔离 `StreamEncoder` 探针：对 `> 64 KiB` 的序列化帧取中部连续 `<= 64 KiB` 目标块 `target`，先以紧邻其前的 `<= 512 KiB` 前缀 `prefix` 预热独立 `StreamEncoder(1)` / `StreamEncoder(4)` 的环形窗口、哈希链与跨块 `HufRepeat`/`FseRepeat` 熵表（不计入编码速率计时），再仅对 `target` 执行单次 `EndOp::Flush` 同步测量稳态流式边际压缩比与单核吞吐（`LZ4` 同步测量前序 `<= 64 KiB` 窗口下的边际压缩长度）；探针上下文与线上 `LiveCodecScratch` 完全隔离，且在初始化时用非零伪随机序列一次性预触发页表。
   - **工况切换重抽样与吞吐解耦**：保持空闲准入（`!congested && deferred == 0 && pending == 0 && raw_bytes >= 32 KiB`）与 **`<= 1 次/秒`硬上限**不变，在既有 `>= 64` 帧周期外，允许从 `base == 0` 基线切入首个增量帧、`raw_bytes` 发生 `>= 2×` 阶跃（如 `Z → k`）或累计原始字节 `>= 24 MiB`（如多步 `8.9 MB` 缩放）时触发每秒至多一次的空闲重校准；将双级单核流式 Zstd 的吞吐校准与多块并行 `LZ4_BLOCKS` 线程池路径解耦，并对 `> 256 KiB` 超出 L2 缓存的大帧按 `0.8×` 折算 L3/DRAM 流式吞吐（多块 `LZ4` 并行增益修正为 `(6 + 4 * eff_threads) / 10`）。
2. **第二阶段在线代价自动选档（`server/src/live/{render,window}.rs`）**：
   - `--compression auto` 默认启用在线代价选档（`XB_AUTO_TIER_COST=1` 默认开启；设 `XB_AUTO_TIER_COST=0` 即退回原 `RateEstimator::select()` 的 `20 MB/s` / `5 MB/s` 固定带宽阈值，设 `XB_SHADOW_PREDICTOR=0` 则同时关闭预测器与遥测）。
   - `ShadowTierPredictor::select_tier` 在冷启动无 `B_eff` 时保持 `Lz4`、高吞吐局域网（`B_eff >= 50 MB/s`）无论探针或历史种子状态均立即锁定并推荐 `Lz4` 档（是否分块取决于能力协商及帧大小，极小帧仍按既有规则裸发；同时在 `select_tier` 与 `update_hysteresis` 中统一清空低中速种子标志 `sub_lan_seeded`、窗口计数、连胜与冷却，确保高→低与低→高→低切换的首个低速帧均按校准代价立即重选档，且局域网 `< 4 KiB` 小帧与全尺寸帧的 `shadow_tier` 与实际 `Lz4` 档严格一致）、低于 `50 MB/s` 且尚未完成内容探针时回退 `RateEstimator::select()`；低中速链路在具备探针与 `B_eff` 后按校准代价模型初始化推荐档位，后续 `< 50 MB/s` 区间内切档严格服从 8 帧 × 3 窗滞回（含 `24 KiB / B_eff` 流式重置惩罚）与 1 窗快速退回 `Lz4`，切档时由 `encode_live_streaming_with_scratch` 自动发出 `ZSTD_STREAM_RESET`。探针侧 `StreamDecoder` 显式排空全部 `prefix.len()` 解压字节后再计时校验 `target` 解码字节相等（`drain_stream_prefix`）。
   - `Renderer::wants_flow()` 与 `RenderCore::finish_frame_telemetry()` 使 `--compression auto` 在**未开启 `--capture-stats`** 的常规生产会话中同样获取队列 `pending/deferred/congested` 与客户端 `Receipt` `client_process_us` 反馈；同时修复拆分 `PREVIEW_FRAME` + 空标记帧场景下两包共用单次 `(tier, rate)` 逻辑快照及独立分片首部的 `extra_wire_bytes` 核算。
3. **端到端校准与交互验证（`CPU 8–15` 与 Astra `#282/#283` `CPU 0–7` 复核，真实密集版图，`strict-lossless`）**：
   - 常规与抢占回归：`make test`、Linux/Windows Clippy（`-D warnings`）、单核 `taskset -c 8` Release 协议测试及 4 进程 × 6 批（`24/24`）同核竞争测试、`make capture-stats resize desktop`、`--no-stats` 无统计 `auto` 回放、`XB_AUTO_TIER_COST=0` 回退回放全部通过。
   - **四档压缩与 `auto` 离线带宽投射留出集核对（`tiers/{lz4,zstd1,zstd4,auto}`，`1000 / 100 / 10 Mbit/s` 共 `6/6` 点零损失命中；注：该表为基于本机回环 `auto` 前半段影子预测的离线带宽投射，真实限速在线切档还受初始 `B_eff` 估速、探针时机与窗口滞回门槛共同约束）**：
     - `test-Z-12-400000`（12 帧缩放，`4` 次 `64 KiB` 空闲探针）：12 帧累计预测字节 `LZ4 / Zstd-1 / Zstd-4` 为 `62.09 / 45.98 / 44.54 MB`（实测 `58.26 / 42.95 / 40.02 MB`，预测 `Zstd-1 − Zstd-4` 跨档差由 `0 B` 校准至 `1.45 MB`）；`1000 / 100 / 10 Mbit/s` 前半段选档依次为 **`lz4`（`92.43 vs 94.21 ms`）→ `zstd1`（`393.38 vs 417.90 ms`）→ `zstd4`（`3,339.36 vs 3,385.16 ms`）**，`6` 帧留出集 `shadow_excess_us` 全部为 **`0 µs`**。
     - `test-k-12-0`（12 次按键，`1` 次 `64 KiB` 空闲探针）：12 帧累计预测字节 `13.37 / 9.98 / 9.55 MB`（实测 `13.99 / 9.93 / 9.71 MB`，`Zstd-1` 与 `Zstd-4` 偏差分别为 **`+0.45%`** 与 **`-1.62%`**）；`1000 / 100 / 10 Mbit/s` 前半段选档依次为 **`lz4`（`22.57 vs 27.94 ms`）→ `zstd1`（`85.85 vs 95.04 ms`）→ `zstd4`（`649.29 vs 664.97 ms`）**，留出集 `shadow_excess_us` 全部为 **`0 µs`**。
   - **默认 `motion`（第二阶段 `--compression auto` 在线生效）**：停稳像素精确一致，`196` 个更新全程稳定运行于 `LZ4`（`spikes = 0`，`client_process_invalid = 0`，整段 `5` 次空闲探针共 `283.9 KiB`）；`whole` `readback_us` P50 **`4.13 ms`**、`capture_us` P50 **`10.24 ms`**，`m` 绘制 **`72/84`**（间隔 P50 `17.45 ms`）、`x` 绘制 **`78/84`**（间隔 P50 `16.56 ms`）、`Z` 绘制 **`31/40`**（`plan_us` P50 `6.65 ms`）、`k` `0x61` 6 块外压 P50 **`4.66 ms`**、按键可见 P50 **`85.78 ms`**。Astra `#282/#283` 在本机 `SharedLink` 真实限速（`20 ms` RTT、`64 KiB` 队列）下进一步实测：`100 Mbit/s` 会话 `57/57` 个窗口帧全部在线切入 `Zstd-1`（首包带 `ZSTD_STREAM_RESET`），`30 → 10 Mbit/s` 会话首帧 `Poll` `LZ4` 后 `35/35` 个窗口帧在线切入 `Zstd-4`（`10 Mbit/s` 直接冷启整屏 `12.1 MB` 基线仍受客户端既有整包 `6 s` 读取超时限制，单独追踪）。
