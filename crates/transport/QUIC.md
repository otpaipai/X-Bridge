# XBR2 的可选 QUIC 传输

默认仍使用 TCP 和 TLS 1.3。给 `xb-server serve`、`node` 或 `ingress` 的现有启动命令追加 `--quic`，即可在 `--listen` 指定的同一地址和端口额外监听 UDP。指定端口 0 时，以就绪行公布的实际端口为准。UDP 绑定失败会使启动失败。跨主机使用时需要让该 UDP 端口可达。

已配好双向证书的站点可以用下列命令连接。客户端默认端口为 14500。

```sh
xb-client --quic host.example:14500 --ca ca.pem --cert client.pem --key client.key list
xb-client --tls quic://host.example:14500 --ca ca.pem --cert client.pem --key client.key whoami
```

Windows 启动器在原生直连的地址栏填写 `quic://host.example:14500`。IPv6 地址带端口时写成 `quic://[::1]:14500`。集群节点可用 `--peer-node name=quic://host.example:14500` 指定对端传输。直连 QUIC 失败不会自动改用 TCP。集群会话仍可按原有规则经网关路由。

QUIC 使用 TLS 1.3 和 ALPN `xbr2`。两种传输共用 CA、设备证书、首次指纹确认与已知指纹校验，也共用登录和配对流程。禁用 0-RTT。每条连接只使用一条客户端发起的双向流，沿用 XBR2 的 48 KiB 分片、优先级调度、双向协商上限及中断处理。高优先级消息可以在分片间插队，已写入流的字节仍按序交付。

## 本机验证

```sh
CARGO_BUILD_JOBS=2 cargo test --locked -p xb-transport quic::
CARGO_BUILD_JOBS=2 cargo build --locked -p xb-client -p xb-server
python3 crates/transport/tests/quic_cli.py
```

最后一项需要已有的 `build/traces/suite` 夹具。可以用 `XB_QUIC_BIN` 指定另一个包含客户端和服务端二进制的目录。测试仅使用环回端口和临时目录。

已有 Windows 发布构建、Wine 和测试用 Xvfb 时，设置 `XB_QUIC_WINE=1` 可加测 Windows 客户端。部分 Windows 套接字提供程序不支持增强 UDP 选项。若本地初始化返回不支持，客户端会用基础 UDP 套接字承载同一 QUIC 连接流程。证书校验失败不会触发此重试。
