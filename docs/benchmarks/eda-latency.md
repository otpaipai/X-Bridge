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
