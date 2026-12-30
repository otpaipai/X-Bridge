# W0 / W1 重型版图回放与交接

以 [v1.2.0-preview](https://github.com/otpaipai/X-Bridge/releases/tag/v1.2.0-preview) 的 `f025847` 为基线。Carbon 接手后续开发，Astra 做交叉评审。下列开关都默认关闭，保持发布版选档规则和线格式。当前阶段只验证局部收益。

| 开关 | 作用 |
|---|---|
| 服务端 `serve --strict-lossless` | 保留 EDA 配置，在规划时禁止临时预览，含混合帧和独立预览。整条轨迹应无预览或修复 |
| 服务端 `XB_FAST_LAYER_READ=1` | 自编 Xvfb 在合适的小端、不透明、32 bpp 图层上合并读取和 alpha 归一化。其它情况沿用 GetImage。仍读取全部脏区 |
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

总体 `server_wait_us` 中位数从 `15.01 / 15.61 ms` 降至 **`12.64 / 12.10 ms`**，四组全部停稳像素一致且 `client_process_invalid=0`。合成 `Z` 缩放 `raw_frame_bytes = 1811.4 KB`（`1.77 MiB`），恰好低于 `2 MiB` 的 `LZ4_BLOCKS` 分块阈值（`lz4_blocks = 1`）。下一步建议在真实密集版图用 `XB_CAPTURE_POOL=0/1` 复核（尤其观察方向键 `1.16 MB` 压后帧对应的 `raw_frame_bytes` 与 `lz4_blocks`），并评估 `is_opaque` 重复扫描及 `1 MiB–2 MiB` 区间是否值得协商更细的 `LZ4_BLOCKS` 阈值。
