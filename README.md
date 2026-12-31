# X-Bridge

[English](README.en.md) · **中文**

> **v1.3.0-preview** · 面向 Linux EDA / CAD / HPC 工作负载的无损 X11 远程桌面（`XBR2` 协议）

## 核心价值

X-Bridge 以 **ThinX X11 语义** 与 **XEDA 瓦片** 编码为 Linux 上的 EDA、CAD 与 HPC 图形应用提供无损远程桌面：

- 渲染端是定制 `Xvfb`（捕获 X11 绘制语义，不依赖 GPU），服务端为 Rust。
- 客户端有 Win32 图形查看器 `xb-viewer.exe` 和命令行 `xb-client`。
- 原生直连默认在同一端口监听 **TCP/TLS 1.3** 和 **[QUIC/UDP](crates/transport/QUIC.md)**。Windows 启动器自动优先 QUIC，UDP 无响应时回退 TCP。两者与 **SSH** 子系统共用同一套会话。`1.1.x` 服务端需手动追加 `--quic` 才监听 UDP，新客户端会自动回退 TCP；跨主机使用 QUIC 请按站点策略放行 `14500/udp`。
- **不兼容 RFB（VNC）、Xpra、历史 `XBR1`（`0.9.x` 及更早）、`v1.0.0`（`0x7fffff`）或 `v1.1.0`（`0xffffff`）能力基线**：`v1.3.0-preview` 在 **`XBR2`**（`VERSION = 2`）上保持 **`MIN_COMPAT_FEATURES = 0x1ffffff`**（与 `v1.1.1`/`v1.1.2`/`v1.2.0` 互通），完整 `NEGOTIATE = 0xfffffff`；新增可选位（`25`/`26`/`27`）仅在双方支持时启用。升级自 `1.1.0` 及更早版本时请配套更新两端与网关（升级说明见[部署说明第 5 节](docs/deployment.md#5-预览包的安装升级和移除)）。

## 一条命令安装

所有通用 Linux 程序统一按 **glibc 2.28+** 构建，另提供面向 **RHEL / CentOS 7.9（`glibc 2.17`、`systemd 219`）** 的专用包：

| 目标 | 包 | 安装 |
|---|---|---|
| RHEL / Rocky / AlmaLinux 8 与 9 | `xbridge-1.3.0.preview-1.el8.x86_64.rpm` | `sudo dnf install ./xbridge-1.3.0.preview-1.el8.x86_64.rpm` |
| RHEL / CentOS 7.9（专用） | `xbridge-1.3.0.preview-1.el7_9.x86_64.rpm` | `sudo yum install ./xbridge-1.3.0.preview-1.el7_9.x86_64.rpm` |
| Debian 11+ / Ubuntu 20.04–26.04 | `xbridge_1.3.0.preview-1_amd64.deb` | `sudo apt install ./xbridge_1.3.0.preview-1_amd64.deb` |
| 通用 Linux（便携，glibc 2.28+） | `X-Bridge-1.3.0-preview-linux-glibc2.28-x64.tar.gz` | 解压后 `./check-runtime.sh`，无需安装服务 |
| RHEL / CentOS 7.9（便携，glibc 2.17） | `X-Bridge-1.3.0-preview-linux-rhel7.9-x64.tar.gz` | 解压后 `./check-runtime.sh`，无需安装服务 |
| Windows x64 | `X-Bridge-1.3.0-preview-windows-x64.zip` | 解压后运行 `xb-viewer.exe` |

Ubuntu / Debian 默认安装包含 XFCE、中文字体和输入法等推荐组件。已有站点桌面可用 `sudo apt install --no-install-recommends ./xbridge_1.3.0.preview-1_amd64.deb`，按需补装终端或桌面。共享节点建议由管理员配置系统网关，多人分别运行个人服务需要使用不同监听端口或仅用 SSH。

SLES 15 可用 `zypper install` 安装 `.rpm`。发布文件名统一使用 `.preview`（与 GitHub Release 下载名完全一致，可直接 `sha256sum -c SHA256SUMS` 校验），包内 Debian/RPM 元数据保留 `~preview` 以保证正确排序。按需激活脚本兼容 Python 3.6+（含 EL8 `platform-python`）。安装、升级、移除与各发行版实测范围见[部署说明](docs/deployment.md#5-预览包的安装升级和移除)。预览包未签名，请先核对从可信渠道获得的 `SHA256SUMS`。

安装后用目标账号执行 `/opt/xbridge/check-runtime.sh --desktop auto --real-home`。远程直连推荐系统网关，管理员执行 `sudo systemctl enable --now xbridge-node` 后连接 `HOST:14500`。个人服务需要 Linger，默认只监听服务器回环地址 `127.0.0.1:14501`。同一账号请选择[一种服务](docs/deployment.md#安装-deb-或-rpm-后先选一个入口)。按 F8 查看连接状态、桌面尺寸上限和文件路径。

系统包的网关和个人服务默认以独立的 `xbridge` PAM 服务校验 Linux 账号。已配对的设备每次新建连接都要通过账户权限检查，无需重输密码。便携包默认使用 `xb-server passwd` 设置的独立密码。

AD 域账号首次原生直连前，管理员可运行 `sudo /opt/xbridge/check-runtime.sh --auth 用户名 客户端IP` 核对网关和桌面权限。安装或升级时默认只读检查 SSSD 的 PAM 服务映射。经站点批准，管理员可在 RPM 安装命令中设置 `XBRIDGE_SSSD_AD=域名`，一次补齐缺失映射并重启运行中的 SSSD。详见[域账号登录指引](docs/deployment.md#ad-与-sssd-的远程登录授权)。

## `v1.3.0-preview` 亮点

- **`512 KiB` 流式窗口校准与第二阶段在线自动选档**：`--compression auto` 默认启用在线算力-带宽代价模型（`XB_AUTO_TIER_COST=1`），通过每秒至多 1 次的空闲隔离 `512 KiB` `StreamEncoder` 微探针与客户端 `Receipt` 耗时反馈实时评估 `LZ4 / Zstd-1 / Zstd-4`（`1000 / 100 / 10 Mbit/s` 留出集 `6/6` 零损失命中；`>= 50 MB/s` 局域网硬锁 `LZ4`，低→高→低无缝重选档并自动发送 `ZSTD_STREAM_RESET`）；新增 `serve --strict-lossless` 纯无损零预览开关。
- **密集版图全链路无损提速（较 `1.2.0` 帧率翻倍）**：默认开启定制 Xvfb 32-bpp 图层合并读回（`XB_FAST_LAYER_READ`）、`XBL1` `pread64` 直读与 `32 MiB` 高水位 `ImagePool`（`XB_CAPTURE_POOL`）、常驻 `Lz4WorkerPool` 与可选细粒度分块 `FEAT_LZ4_FINE_BLOCKS`（`1 << 27`，`256 KiB` 最小块 `0x61`）、`XEDA v3` `encode_append` 直写追加 + `21 KiB` `TileScratch` + 均衡 6 带批解包及 `O(1)` 整层缓冲交换。[密集版图实测](docs/benchmarks/eda-latency.md)：Xvfb 读回 `10.78 → 3.81–4.13 ms`（`-58%`），双缓冲/自拷贝平移间隔 `42.26 / 34.00 → 17.45 / 16.56 ms`（绘制 `72–78 / 84` 帧），全视口连续缩放间隔 `113.18 → 47.33 ms`（绘制 `16 → 31–33 / 40` 帧），方向键可见 `107.95 → 83.95–85.78 ms`（`>200 ms` 尖峰清零）。
- **采集槽超时与 `BUSY` 失步自愈**：`Slot::settle()` 在捕获或 RandR 调尺寸套接字超时、迟到应答及非零 `BUSY` 锁死后自动排空恢复几何尺寸并升级强制基线（20 次故障注入重连全绿）。
- **继承 `v1.2.0` / `v1.1.x` 全部特性**：同端口 **TCP/TLS 1.3 + QUIC/UDP** 默认双监听与客户端 500 ms 自动探测、跨网关可取消预览、`FEAT_LAYER_COPY` / `FEAT_LZ4_BLOCKS` 与内网大帧 2 帧重叠、RHEL / CentOS 7.9 专用版（`glibc 2.17`、`systemd 219`）、`xb-restart-self --force`：`XBL1` `32` 层 / `256 MiB` 预算 / `192 MiB` `MAX_BODY`（`FEAT_V111_LAYER_CAPACITY = 1 << 24`）、`/usr/bin/xb-restart-self` 与 `man1` 手册页、`RedirectDrawAutomatic` GPU 图层、多流 QUIC 与临时 `PREVIEW_FRAME`（`tag = 4`）、512 KiB 流式 Zstd、安全向量化微内核、`MIT-SHM` `64×64` 脏瓦片预过滤、LCD 亚像素字形、DXGI `Waitable SwapChain(latency=1)` 及启动器/GDI 黑块修复（`05a1676` / `f3a6caf`）。

## 企业与集群功能

- **多用户网关** `xbridge-node`：一个入口服务整台机器的多个账户。口令校验由独立的、权限分离的 `xbridge-pam.service` 代理完成，`xbridge-node` 不持有 `shadow` 组权限。
- **免配置 TLS**：`--auto-tls` 自动生成证书；NIS / LDAP / PAM 口令登录，支持交互式多轮 **2FA / OTP / Duo MFA**。
- **一键 mTLS 设备配对**：登录时勾选“记住并配对此电脑”即可免密直连；可用 `xb-client devices` 与 `xb-client revoke-device <指纹>` 远程查看和吊销设备。
- **按会话桌面规格**：`/etc/xbridge/profiles.d/*.conf` 发布多种桌面环境（如轻量 `light-eda`），`/etc/xbridge/pre-session.d/*.sh` 提供全局环境钩子。
- **集群与协同**：多节点会话路由；模式 1 管理员协助 / Shadow 同屏（自动隔离其他管理员桌面）。
- **无缝 X11 投屏**：用户会话共享 `/tmp/.X11-unix`，SSH、LSF、Slurm 交互作业设置 `DISPLAY=:<N>` 即可把图形程序显示到既有桌面。
- **洁净室 DLP 与审计**：`--clipboard-policy bidirectional|c2s-only|s2c-only|off`、`--file-policy bidirectional|upload-only|download-only|off`；`--audit-log stderr|off|PATH` 输出含 SHA-256 摘要的 JSON SIEM 审计日志。配置见[部署说明第 6 节](docs/deployment.md#6-数据出口策略审计日志与-pam-双因素)。
- **零停机升级**：`.deb` / `.rpm` 升级只平滑重启无状态的网关与 PAM 服务，不中断运行中的 `xbridge-session@<UID>` 用户桌面；跨版本能力协商允许新旧组件共存（升级前请核对[部署说明](docs/deployment.md#5-预览包的安装升级和移除)中的方向兼容矩阵）。

## 查看器体验

- **批量与目录传输**　“传输”可一次发送多个文件或整个文件夹。“浏览、批量保存与管理文件”支持搜索、进入子目录、Ctrl / Shift 多选和整目录保存。双向文件策略下可在 Inbox 或 Outbox 内重命名、移动和确认删除。已有同名目标保持原样。传输中断后重新选择原文件和目标位置，可自动校验并续传。
- **指定显示器组合**　按 F8 可逐个勾选所需显示器。取消最后一块会恢复窗口。所选屏幕不相邻时会裁掉空隙中的画面，建议选择相邻屏幕。

- **缩放**：HiDPI 视口裁剪的 `Lanczos-2` / `Catmull-Rom` 缩放；最大支持 `7680×2160` 超宽屏或双 4K。
- **单一快捷键 `F8`**：呼出查看器菜单（全屏 / 跨屏、发送按键、显示与缩放、传输与剪贴板、连接状态、断开）。没有任何 `Ctrl+Alt+*` 组合，不与 Linux 桌面、EDA 工具、Emacs 或嵌套 VNC 冲突。
- **全屏系统键直通**：`Alt+Tab`、`Win`、`Alt+F4` 在全屏时直接送到远端 Linux；窗口模式保持 Windows 习惯。
- **顶部 `Capsule`**：可水平拖动，出现提示后自动收窄为细条。
- **无缝重连**：网络瞬断自动重连，同一用户可接管主控；桌面注销则干净退出。
- **剪贴板**：默认开启双向 UTF-8 剪贴板与 X11 `PRIMARY` 选区（高亮即复制、鼠标中键粘贴），受服务端 DLP 策略约束，被禁止的方向置灰。

操作细节见[查看器操作](docs/deployment.md#查看器操作)和 [`packaging/windows.txt`](packaging/windows.txt)。

## 构建与测试快速入门

已在 Ubuntu 26.04 x86_64 上验证，以普通用户运行，不安装 X Server，不使用当前 `DISPLAY`。完整依赖与逐项测试说明见[部署说明](docs/deployment.md)。

~~~bash
tests/preflight.sh --all   # 检查构建工具与源码摘要
make test                  # fmt、workspace 测试、Linux + Windows clippy --all-targets -D warnings、打包脚本语法
make check                 # 在 test 基础上构建 Xvfb 并运行逐帧与故障回归
make windows               # 交叉构建 Windows x64（xb-viewer.exe 等）
~~~

构建通用 glibc 2.28 包还需 Zig 0.13.0、`cargo-zigbuild`、`cpio` 和下列 Ubuntu amd64 开发包。将 `LIBMD_DEB` 指向本机文件，构建脚本会校验 SHA-256。

~~~bash
# SHA-256 78fdcf9b240ad5d6f52d6ed780885e494f7381a26e13975c394de5f58239433e
export LIBMD_DEB=/path/to/libmd-dev_1.1.0-2build4_amd64.deb
make release-packages                       # 全新编译六件套（含 RHEL 7.9）、暂存目录校验并写入统一 6 行 SHA256SUMS
make release-packages-full                  # 同上，并执行完整 tests/packaged.py --full 验收
~~~

`release-packages`（`packaging/release.sh`）绝不复用旧包，且仅精准替换当前版本的七个文件（保留 `dist/` 中的其他历史版本）。

复现发布包时，使用同一提交和工具链，并把包内 `BUILD.txt` 记录的 `SOURCE_DATE_EPOCH` 传给构建命令。0.9.1 的历史构建参数见[部署说明第 5 节](docs/deployment.md#5-预览包的安装升级和移除)。

发布验收测试：

~~~bash
python3 tests/v09_commercial_readiness.py   # glibc 2.28 / .deb / .rpm、DLP + 审计、多轮 2FA
python3 tests/v08_architecture_security.py
python3 tests/v07_vnc_standards.py
python3 tests/packaged.py
~~~

## 文档

- [计划与进度](PLAN.md#12-首轮开发任务) · [阶段复盘与下一步](PLAN.md#13-阶段复盘与下一步)
- [部署与操作](docs/deployment.md) · [架构](docs/architecture.md) · [协议](docs/protocol.md)

**基准与实测报告**

- 捕获与传输：[捕获基准](docs/benchmarks/p0.md) · [传输](docs/benchmarks/p1.md) · [实时桌面](docs/benchmarks/p2.md)
- 拖窗与画布：[拖窗和背景恢复](docs/benchmarks/p3.md) · [可见画布](docs/benchmarks/p4.md) · [1440p 和 4K 拖窗](docs/benchmarks/p3-screens.md) · [Composite 终端拖动与应用启动](docs/benchmarks/drag-composite.md) · [缩放查看器终端拖动](docs/benchmarks/drag-repaint.md)
- EDA 场景：[Virtuoso 版图测试](docs/benchmarks/virtuoso.md) · [真实版图平移与缩放](docs/benchmarks/virtuoso-motion.md) · [选区与高亮](docs/benchmarks/virtuoso-selection.md) · [应用退出](docs/benchmarks/virtuoso-exit.md)
- 编码：[线段和光栅](docs/benchmarks/p5.md) · [文字和图案](docs/benchmarks/p6.md) · [无损编码对照](docs/benchmarks/p7.md)
- 交互与恢复：[交互与恢复](docs/benchmarks/p8.md) · [画面阻塞时松键](docs/benchmarks/p8-input.md) · [预览包与稳定性测试](docs/benchmarks/p9.md)
- 传输优化：[流水发送与局部重绘](docs/benchmarks/p7-window.md) · [实测拖窗位置与延迟](docs/benchmarks/p7-drag.md) · [4K 窗口复制合并](docs/benchmarks/p7-merge.md) · [唤醒、光标与点击](docs/benchmarks/p7-wake.md) · [带宽变化与画面延迟](docs/benchmarks/p7-adaptive.md) · [rise4 对照](docs/benchmarks/p7-rise4.md) · [TCP 抖动和丢包](docs/benchmarks/p7-netem.md) · [Chromium 滚动与同机对照](docs/benchmarks/p7-translation.md)

## 许可证

X-Bridge 自有部分采用 **[AGPLv3（仅第 3 版）](LICENSE) 与 [商业许可](COMMERCIAL.md) 双授权**。遵守 AGPLv3 即可商用。需要其他授权条件时，请联系 [@otpaipai](https://github.com/otpaipai) 另签书面协议。

分发二进制时请按第 6 条提供对应源码。若修改后通过网络向用户提供交互服务，请按第 13 条向所有远程交互用户显著提供免费获取该版本对应源码的途径。

第三方代码及 X.Org 补丁中的上游内容保留原许可。详见[权属与依赖审计](docs/license-audit.md)和[补丁声明](xserver/NOTICE)。双授权适用于包含上述声明的版本，既往发布物的随附条款不变。

## 安全声明

本预览版二进制尚未附加 Authenticode 数字签名；生产环境部署请配合服务端 TLS 指纹校验、DLP 策略与组织安全规范验收。
