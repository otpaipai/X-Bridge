# TCP 抖动、丢包和画面更新

## 测量边界

这组测试检查完整 TCP 字节流在延迟波动和丢包下的表现。应用提交、等待授信、键鼠、传输、客户端解码、GDI 和外层像素均保留真实程序。显示端使用 Ubuntu 26.04 x86_64 上的 Wine 和独立虚拟 X11 显示，网络用 Linux 内核的 netem。仍需在原生 Windows、真实交换机和实体显示器上复核。

[与 ETX 的设计对照](../../PLAN.md#22-etx-交叉对照)提示我们分别在采样和刷新时检查缓冲区压力，并单独记录刷新耗时。旧 Xpra 的 `xpra/server/window/compress.py` 以目标延迟和可容忍的抖动为基础，计算迟到的确认并安排后续区域发送。这些观察提示我们同时看发送积压、回执和画面。这里的 X-Bridge 用[有序回执调节在途上限](p7-adaptive.md)，未在网络层丢弃应用的增量帧。

### 链路

[隔离中继](../../tests/netem.py)每次试验只为一对相连的 TCP 套接字创建新的用户和网络命名空间。仅在全新、仅含未启动回环接口的环境中设置 MTU 1500，关闭 TSO、GSO、GRO，设置 netem 和其下的先进先出队列。检查隔离条件失败就停止。不要用 root 启动。XFCE、显示服务、SSH 服务和查看器都留在各自普通的隔离测试环境。对原生 TLS 和 SSH 直连，在查看器到测试服务的中继上施加扰动。经 SSH 跳板时只对第一跳施加同样的扰动。整个过程不修改主机接口、路由或流量控制。

- 基线为单向 30 ms，双向共 60 ms。抖动组每个方向设 6 ms 的变化量，丢包组设 5,000 ppm 即 0.5% 的随机丢包，组合组两项都开。没有单独设置带宽上限。每轮改变随机种子，轮内固定和自适应使用相同的种子。两次运行的包数量和时机不同，不假设它们丢失了相同的包。
- `tcp_rtt_p50_us`、`tcp_rtt_p90_us` 取自受控 TCP 连接发送端的 `TCP_INFO` 平滑 RTT。在有下行数据时相隔至少 50 ms 采样。`net_packets`、`net_bytes` 和 `net_drops` 为该连接所在私有队列的双向统计，含连接建立和关闭。`net_retrans` 记录该命名空间的 TCP 重传段增量。ACK 也可能丢失，无丢包配置下也可能有重传。这些量不能相互替代。另核对队列排空、FIFO 无溢出。
- `relay_*` 表示用户态中继送入受控套接字之前的等待。`receipt90_us` 汇总采样槽中最近一次有效应用回执耗时，按槽而非按回执抽样。`pending_bytes_max` 为采集前已发未确认的协议字节峰值。`credit`、`feedback` 和 `byte_limit` 分别统计曾受接收授信、自适应上限和在途字节限制的采样槽，可重叠。各字段见[复核器](../../tests/netem_report.py)。

### 可见变化

[编号图案](../../tests/ticker.c)每 16 ms 向 1280×800 桌面提交一次 640×420 的更新。[外层探针](../../tests/marker_probe.c)从显示画面读取编号，用同一内核的单调时钟计算画面年龄，即源端提交至首次观察到该编号的时间。只统计不同编号。P90 只包含实际看见的变化，必须与每秒可见变化和变化间隔同时看。查看器开启局部重绘，协商深度 8，服务端开启空闲唤醒。旧版两组仅在自适应窗口策略上不同。XBR3 固定使用自适应窗口，以下为历史对照。

[试验顺序](../../tests/netem_matrix.py)轮换三种入口和四种链路配置，成对交替开关自适应，每条连接预热 5 秒、采样 30 秒。对每条连接核对最终编号、整屏像素、已记录的全部采样槽、授信、在途字节和回执时序。这是独立的停稳像素检查，计时过程中关闭逐帧审核。

## 复测

当前版本每轮测量四种链路配置和三种入口，共 12 条连接。旧版每轮的 24 条成对记录仍可用 `--verify` 核对。

除[常规测试依赖](../../README.md#从源码验证)外，需要 `unshare`、支持 netem 和种子的 `tc`、`ip`、`ethtool`、内核 netem 功能，以及普通用户创建所需命名空间的权限。若机器禁止创建命名空间，跳过这组可选试验。不要在现有接口直接执行流量控制命令。使用配套预览时先设置 `XBRIDGE_TEST_LINUX` 和 `XBRIDGE_TEST_WINDOWS` 指向解压目录。

~~~bash
make netem-check
make all windows build/ticker build/marker_probe build/wine_input build/inspect_x11
python3 -B tests/netem_matrix.py --repeats 5 --warm 5 --seconds 30 --out build/netem.csv
python3 -B tests/netem_matrix.py --verify "$GRID_DIR" --out build/netem-rechecked.csv
cmp build/netem.csv build/netem-rechecked.csv
~~~

`GRID_DIR` 取首次命令打印的输出目录。单独执行 `make netem-visible` 会做一轮较短的桌面检查。离线测试 `python3 -B tests/netem_checks.py` 覆盖缺少隔离条件、出现额外设备、计数异常和成对试验配置。
