# XBR2 的可选 QUIC 传输

默认仍使用 TCP 和 TLS 1.3。给 `xb-server serve`、`node` 或 `ingress` 的现有启动命令追加 `--quic`，即可在 `--listen` 指定的同一地址和端口额外监听 UDP。指定端口 0 时，以就绪行公布的实际端口为准。UDP 绑定失败会使启动失败。跨主机使用时需要让该 UDP 端口可达。

已配好双向证书的站点可以用下列命令连接。客户端默认端口为 14500。

```sh
xb-client --quic host.example:14500 --ca ca.pem --cert client.pem --key client.key list
xb-client --tls quic://host.example:14500 --ca ca.pem --cert client.pem --key client.key whoami
```

Windows 启动器在原生直连的地址栏填写 `quic://host.example:14500`。IPv6 地址带端口时写成 `quic://[::1]:14500`。集群节点可用 `--peer-node name=quic://host.example:14500` 指定对端传输。直连 QUIC 失败不会自动改用 TCP。集群会话仍可按原有规则经网关路由。

QUIC 使用 TLS 1.3 和 ALPN `xbr2`。两种传输共用 CA、设备证书、首次指纹确认与已知指纹校验，也共用登录和配对流程。禁用 0-RTT。在 `v1.1.0-preview` 中，外部 QUIC 跳点支持逐跳协商可选的**多流布局**（扩展位 `1 << 31`，不占用协议能力位）：

- **双可靠双向流**：Stream 0（`High`）承载控制、输入、`Receipt`、`Applied`、光标与协助提示，每包前置 8 字节 LE `u64` 对端依赖序号；Stream 1（`Bulk`，魔数 `XBL2`）承载 `FRAME` 与文件传输，每包前置 16 字节（8 字节对端依赖序号 + 8 字节过期预览丢弃水位 `preview_floor`）。高优先级消息不被大帧或文件分片队头阻塞；跨流依赖栅栏保证 `Bound -> Frame -> Idle` 等顺序，沿用 XBR2 的 48 KiB 分片、双向协商上限及中断毒化语义。对端不支持多流时自动回退单双向流。
- **服务器→客户端临时单向预览流**：服务端通过 `open_uni()`（`max_concurrent_uni_streams`：客户端 4，服务端 0；优先级 `-1`）非阻塞发送可丢弃的 `PREVIEW_FRAME`（`tag = 4`），流首携带 8 字节 LE `u64` 序号。纯预览帧在多流 QUIC 上拆分为单向流 `tag = 4` 加可靠的零操作配对 `FRAME` 标记（`preview_floor` 淘汰更早预览并保留当前预览）。新预览、排空或退出流水窗口时立即以 `RESET_STREAM(1)`（`OBSOLETE`）取消在途单向流；接收端在 `Tx::commit` 记录非续发 `Receipt`（`renew = false`）的 `retired_preview` 戳（`APPLIED` 时清空），在 `Resize`、`Detach`、`SetShadowAccess` 等控制应答前过滤已送达 Quinn 缓冲区的同代次过期预览，避免控制面误收旧预览。

## 本机验证

```sh
CARGO_BUILD_JOBS=2 cargo test --locked -p xb-transport quic::
CARGO_BUILD_JOBS=2 cargo build --locked -p xb-client -p xb-server
python3 crates/transport/tests/quic_cli.py
```

最后一项需要已有的 `build/traces/suite` 夹具。可以用 `XB_QUIC_BIN` 指定另一个包含客户端和服务端二进制的目录。测试仅使用环回端口和临时目录。

已有 Windows 发布构建、Wine 和测试用 Xvfb 时，设置 `XB_QUIC_WINE=1` 可加测 Windows 客户端。部分 Windows 套接字提供程序不支持增强 UDP 选项。若本地初始化返回不支持，客户端会用基础 UDP 套接字承载同一 QUIC 连接流程。证书校验失败不会触发此重试。
