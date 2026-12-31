# XBR3 的原生双监听与 QUIC 传输

> 自 `1.2.0-preview` 起，服务端原生监听默认同时开启 TCP/TLS 与 QUIC/UDP，客户端默认自动探测并在 UDP 不通时回退 TCP。`1.1.x` 预览包仍需给服务端追加 `--quic`、客户端使用 `quic://` 或 `--quic`。更新网关后，已运行的旧版用户服务仍会使用可靠帧，直到该服务也完成升级。

`xb-server serve --listen`、`node` 和 `ingress` 默认在同一地址和端口监听 TCP/TLS 1.3 和 QUIC/UDP。没有指定 `--listen` 的单用户 Unix 服务不对外开端口。指定端口 0 时，UDP 复用 TCP 取得的实际端口。

| 服务端选项 | UDP 绑定失败时的行为 |
| --- | --- |
| 省略 | 记录警告，继续接受 TCP |
| `--quic` | 要求两种传输都可用，失败就退出 |
| `--no-quic` | 只开启 TCP，不尝试 UDP |

`ready tls=...` 仍是 TCP 就绪行。日志 `QUIC listening on udp://...` 表示 UDP 也已绑定。跨主机使用 QUIC 需单独允许对应的 UDP 流量，默认网关端口为 14500。安装程序不改变防火墙规则。使用 firewalld 时，可在网关对应的区域核对 `14500/tcp` 和 `14500/udp` 是否都已放行。
系统网关可将上述选项之一加入 `/etc/xbridge/node.env` 中的 `XBRIDGE_NODE_EXTRA_ARGS`。个人实例使用 `XBRIDGE_EXTRA_ARGS`，只在开启原生监听时设置。

已配好双向证书的站点可以用下列命令连接。客户端默认端口为 14500。

```sh
xb-client --auto host.example:14500 --ca ca.pem --cert client.pem --key client.key whoami
xb-client --tls host.example:14500 --ca ca.pem --cert client.pem --key client.key list
xb-client --quic host.example:14500 --ca ca.pem --cert client.pem --key client.key list
xb-client --tls quic://host.example:14500 --ca ca.pem --cert client.pem --key client.key whoami
```

Windows 启动器在「原生直连」页直接提供「传输协议」，可选择自动优先 QUIC、强制 QUIC 或仅 TCP。高级设置中的子菜单同步该选择。SSH 页不显示原生传输选择。命令行 `--auto` 或 `--tls auto://...` 启用同一策略。DNS 解析后，先在 500 ms 总预算内尝试每个地址族的第一个地址。UDP 无法创建或未取得握手响应时才用同一套 TLS 1.3 信任配置连接 TCP。收到 QUIC 握手参数后，正常完成 TLS 和 XBR3 握手。证书、指纹、协商或登录被拒绝时直接报错。只对选中的连接执行登录。已打开的会话不做在线协议迁移。命令行 `whoami` 的 `transport` 和查看器连接信息显示实际使用的通道。全屏胶囊显示 QUIC、TCP 或 SSH，重连后跟随实际连接更新。

`XBR3` 的两个可选能力分别是可靠条带（位 28）与本地拖动提示（位 29）。网关取各跳协商能力的交集。大帧分片每完成 48 KiB 刷新空闲期限，实时接收允许分片间隔最多 6 秒，每个包最多 120 秒。详情见[协议规范](../../docs/protocol.md)。

命令行 `--tls HOST` 与显式 `tcp://` 固定 TCP。Windows 启动器可在原生直连的地址栏强制指定 `quic://host.example:14500`。IPv6 地址带端口时写成 `quic://[::1]:14500`。集群节点可用 `--peer-node name=quic://host.example:14500` 指定对端传输。强制 QUIC 失败时不会自动改用 TCP。集群会话仍可按原有规则经网关路由。

QUIC 使用 TLS 1.3 和 ALPN `xbr3`。两种传输共用 CA、设备证书、首次指纹确认与已知指纹校验，也共用登录和配对流程。禁用 0-RTT。外部 QUIC 跳点支持逐跳协商可选的**多流布局**（扩展位 `1 << 31`，不占用协议能力位）：

- **双可靠双向流**：Stream 0（`High`）承载控制、输入、`Receipt`、`Applied`、光标与协助提示，每包前置 8 字节 LE `u64` 对端依赖序号；Stream 1（`Bulk`，魔数 `XBL3`）承载 `FRAME`、`FRAME_SLICE` 与文件传输，每包前置 16 字节（8 字节对端依赖序号 + 8 字节过期预览丢弃水位 `preview_floor`）。高优先级消息不被大帧或文件分片队头阻塞；跨流依赖栅栏保证 `Bound -> Frame -> Idle` 等顺序，沿用 XBR3 的 48 KiB 分片、双向协商上限及中断毒化语义。对端不支持多流时自动回退单双向流。
- **服务器→客户端临时单向预览流**：服务端通过 `open_uni()`（`max_concurrent_uni_streams`：客户端 8，服务端 0；优先级 `-1`）非阻塞发送可丢弃的 `PREVIEW_FRAME`（`tag = 4`），流首携带 8 字节 LE `u64` 序号。纯预览帧在多流 QUIC 上拆分为单向流 `tag = 4` 加可靠的零操作配对 `FRAME` 标记（`preview_floor` 淘汰更早预览并保留当前预览）。新预览、排空或退出流水窗口时立即以 `RESET_STREAM(1)`（`OBSOLETE`）取消在途单向流；接收端在 `Tx::commit` 记录非续发 `Receipt`（`renew = false`）的 `retired_preview` 戳（`APPLIED` 时清空），在 `Resize`、`Detach`、`SetShadowAccess` 等控制应答前过滤已送达 Quinn 缓冲区的同代次过期预览，避免控制面误收旧预览。

## 经过网关的临时预览

外部多流连接终止在 `node` 或 `ingress`，后端通常是独立的 Unix 会话服务。网关在已校验对端身份的内部连接上使用可选的逐跳位 30 传递下游预览能力与正文上限。对于 TCP、旧版后端或未协商多流的查看器，渲染端维持可靠帧。认证节点间的 TCP 中转也能传递这一能力。若最终查看器仅支持可靠帧，即使节点间使用 QUIC 也只协商单流。

会话服务把纯预览数据和相同帧戳的零操作标记分开发送。Unix 或 TCP 中转仍按字节流顺序转发，已经写入可靠跳点的字节无法撤回。网关在面向查看器的 QUIC 跳点上异步发送预览，保持配对标记的流，遇到下一帧、排空回执或断开时撤销过期流。可靠帧、输入、文件与最终无损补图不参与取消。预览可先于旧可靠帧到达，查看器会将可靠更新写入底图，只清除已被后续绘制覆盖的预览区域。迟于更新可靠帧到达的旧预览被丢弃。内部能力位不改变 XBR3 基线或旧客户端的公开握手。

## 本机验证

[弱网对照方法和实测结果](../../docs/benchmarks/quic-wan.md)包含通过节点网关的两档丢包测试和逐像素收敛检查。

```sh
CARGO_BUILD_JOBS=2 cargo test --locked -p xb-transport quic::
CARGO_BUILD_JOBS=2 cargo build --locked -p xb-client -p xb-server
python3 crates/transport/tests/quic_cli.py
```

最后一项需要已有的 `build/traces/suite` 夹具。可以用 `XB_QUIC_BIN` 指定另一个包含客户端和服务端二进制的目录。测试仅使用环回端口和临时目录。

已有 Windows 发布构建、Wine 和测试用 Xvfb 时，设置 `XB_QUIC_WINE=1` 可加测 Windows 客户端。部分 Windows 套接字提供程序不支持增强 UDP 选项。若本地初始化返回不支持，客户端会用基础 UDP 套接字承载同一 QUIC 连接流程。证书校验失败不会触发此重试。
