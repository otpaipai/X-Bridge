# TCP 与 QUIC 弱网桌面对照

2026-12-30 · [16 轮原始数据](quic-wan.csv) · [传输开关与回退条件](../../crates/transport/QUIC.md)

在这次移动网格测试中，8 Mbps 链路上的两组画面用 QUIC 都更新得更及时。4 Mbps 链路上，QUIC 在大块补图组优势明显，EDA 组的画面年龄 P95 却比 TCP 高 36 ms。自动模式按 UDP 能否建立连接选路，不会测量两者的实时帧率。在带宽吃紧且图层复用充分的站点，建议保留固定 TCP 对照。

## 实测

各列都按 **TCP → QUIC** 排列。画面年龄和到达延迟越低越好，帧率越高越好。

| 场景 | 带宽 / RTT / 单向抖动 / 丢包 | 有效帧率（帧/秒） | 画面年龄 P95（ms） | 到达延迟 P95（ms） | 每轮双向流量（MB） |
| --- | --- | ---: | ---: | ---: | ---: |
| EDA | 8 Mbps / 60 ms / 4 ms / 0.5% | 54.7 → 60.2 | 116 → 82 | 100 → 63 | 2.35 → 2.47 |
| EDA | 4 Mbps / 100 ms / 6 ms / 1% | 30.3 → 31.3 | 242 → 278 | 221 → 253 | 1.32 → 1.31 |
| 大块补图 | 8 Mbps / 60 ms / 4 ms / 0.5% | 51.0 → 57.7 | 137 → 84 | 120 → 63 | 2.45 → 2.74 |
| 大块补图 | 4 Mbps / 100 ms / 6 ms / 1% | 28.8 → 34.8 | 287 → 164 | 233 → 109 | 1.34 → 1.77 |

16 轮最终画面逐字节一致，运动中没有倒退的帧号或无效标记。EDA 组没有单独的预览事件。QUIC 大块补图组在两档网络分别收到 674 和 349 次独立预览，两轮合计。4 Mbps 下大块补图的画面年龄 P95 下降约 43%，双向流量增加约 32%。这组对比同时改变传输协议和预览交付策略，无法把全部收益归因于取消预览。

每个组合只有两轮，结果会受丢包位置和调度影响。例如 4 Mbps 大块补图组，QUIC 两轮的有效帧率分别为 28.17 和 41.33。这里测试的是合成负载下的受控链路，实际站点、Virtuoso 操作和 Windows 显示延迟需要另行测量。

## 怎么测

本次在 Linux 上运行提交 `1f7c5a7` 的 release 构建，Xvfb 来自 1.1.2 预览包。客户端经双向证书认证的 `xb-server node` 接入独立的 Unix 会话服务。每次运行新建用户和网络命名空间，只在其中的回环接口上运行 `tc netem`。MTU 为 1500，关闭 TSO、GSO 和 GRO。两个方向共用一个限速队列。表中抖动是单向延迟的变化量，丢包率按经过队列的包计算。相同随机种子下，两种协议的分包方式不同，实际丢掉的包也不同。

桌面为 1280 × 800。[X11 负载](../../tests/ticker.c) 每 16 ms 平移一次 640 × 420 的带色块网格，在对角写入互补帧号。每轮运行 6 秒，用种子 1581 先测 TCP 再测 QUIC，用 1582 先测 QUIC 再测 TCP。两种设置只在各自组内对比。

- `eda` 使用服务端 `--profile eda`，允许图层与图像复用。
- `patches` 关闭图层和滚动复制，启用 `--delta --xeda --compression auto --idle-wake`，特意让大块补图触发临时预览。

[观察程序](../../client/examples/quic_wan.rs) 使用查看器的 `advance_or_preview` 接收路径，窗口深度为 6，间隔为 16 ms。它在每次合成后读取两个标记，用同机单调时钟对齐源端的 X11 提交时间。运动结束后保持末帧 1.5 秒，排空接收窗口，再与 X11 独立读回的整屏 4,096,000 字节比较。

- 有效帧率只计运动期间画面上新出现的有效帧号。预览和可靠帧显示相同帧号只计一次。
- 画面年龄每毫秒采样一次，取采样时刻减去当时画面对应的源端提交时间。首帧前从运动开始计时。画面停住时年龄继续增长。
- 到达延迟只统计运动期间实际显示的不同帧，从源端提交到客户端合成完成。它不计跳过的帧，也不包含物理显示器刷新、输入往返或 Windows 呈现开销。
- 表中的 P95 先按每轮计算，再取两轮算术平均。CSV 中的 `bytes` 是基线之后至排空完成的双向队列字节数，`previews` 是单独送达的预览事件数，不能用它推断取消次数。

## 复现

需要支持非特权用户命名空间的 Linux、`iproute2`、`ethtool`、`netem`、`openssl` 和本项目编译的 Xvfb。在仓库根目录用普通账号运行。默认 Xvfb 路径为 `build/xserver/probe/Xvfb`，也可传入 `--xvfb` 指定同版本二进制。

```sh
make build/ticker build/inspect_x11
CARGO_BUILD_JOBS=2 cargo build --release --locked -p xb-client -p xb-server --bins --example quic_wan
for profile in eda patches; do
  for model in loss slow; do
    python3 -B tests/quic_wan.py --profile "$profile" --case "$model" --seconds 6 --repeat 2
  done
done
```

也可用 `--gateway ingress` 验证证书路由网关。脚本要求末帧完全一致、有效标记不倒退，且 QUIC 补图组确实送达单独的预览。传输层单测 `gateway_preserves_paired_preview_until_replacement_or_drain` 另行扣留 768 KiB 预览，检查更新帧和排空回执都能让接收端观察到 `RESET_STREAM(1)`。
