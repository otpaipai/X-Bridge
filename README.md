<div align="center">

# X-Bridge

**面向 Linux EDA / CAD / HPC 集群的高性能逐像素无损 X11 远程桌面**

[![Release](https://img.shields.io/badge/Release-v1.3.0-0284c7?style=flat-square)](https://github.com/otpaipai/X-Bridge/releases/latest)
[![License](https://img.shields.io/badge/License-GPL--3.0--only-059669?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89_%C2%B7_forbid(unsafe__code)-d97706?style=flat-square)](Cargo.toml)
[![Transport](https://img.shields.io/badge/Transport-QUIC_%C2%B7_TLS_1.3_%C2%B7_SSH-6366f1?style=flat-square)](crates/transport/QUIC.md)
[![Linux](https://img.shields.io/badge/Linux-glibc_2.28%2B_%26_RHEL_7.9-334155?style=flat-square)](#30-秒快速安装)
[![Viewer](https://img.shields.io/badge/Viewer-Windows_x64_(D3D11_%2F_GDI)-0f766e?style=flat-square)](#原生-windows-查看器体验)

**中文** · [English](README.en.md) · [快速安装](#30-秒快速安装) · [横向对比](#为什么选择-x-bridge) · [实测基准](#实测性能基准) · [集群与安全](#企业集群安全与洁净室-dlp) · [文档与报告](#文档与基准报告)

</div>

![X-Bridge 端到端架构与实测指标](docs/assets/xbridge-overview.svg)

---

## 为什么选择 X-Bridge？

在集成电路设计（Cadence Virtuoso、Synopsys Verdi、Calibre）与高性能计算（HPC）场景中，工程师长期面临两难：
- **传统 VNC（TigerVNC / TurboVNC）** 依赖拍扁的根帧缓冲与有损 JPEG 压缩：1 像素金属细走线、DRC 标记和高对比网格会出现振铃伪影与彩边，切回纯无损 Zlib 则在大视口缩放时严重卡顿，拖动重叠窗口还会留下黑块或残影。
- **Xpra** 在重度 `MIT-SHM` / `XShmPutImage` 双缓冲画布与长时间大内存会话中容易出现延迟抖动。
- **商业方案（如 Exceed TurboX / ETX、FastX）** 体验成熟，但部署架构沉重（需中心 Web 管理集群、数据库与浮动许可证服务器），License 成本高昂，且 X11 原语代理在现代 GTK/Qt/双缓冲应用中偶有扩展兼容问题。

**X-Bridge** 采用**定制真实 `Xvfb` 内核 + 全程零 `unsafe`（`#![forbid(unsafe_code)]`）Rust 服务端 + 原生 Windows Direct3D 11 / GDI 查看器**，在不牺牲 `100%` 原生 X11 应用兼容性的前提下，提供媲美本地帧率的**逐像素无损**版图交互与开箱即用的 HPC 集群网关：

| 维度 | X-Bridge `v1.3.0` | TigerVNC / TurboVNC | Xpra | Exceed TurboX (ETX) |
|---|---|---|---|---|
| **版图画质与编码** | **`100%` 逐像素无损 `XEDA v3`**（调色板 / 平面 RCT / 原生像素瓦片 + 亚像素字形缓存） | 有损 JPEG（1px 走线易发虚）或慢速无损 Zlib | H.264 / VP9 / PNG / RGB 混编 | X11 原语代理 + 私有图像压缩 |
| **窗口合成与拖窗** | **定制 Xvfb `XBL1` 独立窗口层**（`SetScene` / `CopyLayer` 拖窗**零根屏读回**、无黑块残影） | 根屏幕盲抓，遮挡移动需反复重抓重绘 | 独立窗口重定向（无缝或桌面模式） | 服务端代理或桌面合成 |
| **传输协议与弱网适应** | **同端口 QUIC/UDP + TCP/TLS 1.3 + SSH**；在线算力/带宽代价自动选档（`LZ4` / 流式 `Zstd-1/4`）+ `80 ms` 自动无损收敛预览 | 单连接 TCP（大帧阻塞键鼠与光标） | TCP / WebSocket / SSH | 私有 TCP / SSL 协议 |
| **集群认证与安全底座** | 单二进制网关 + **权限分离 `xbridge-pam`**；PAM / NIS / LDAP / AD + **2FA**；**一键免文件 mTLS 配对**；洁净室 DLP 与 SIEM 审计 | 需手工串 SSH 隧道或配置 xstartup / 静态密码 | 依赖 SSH 或多组件代理配置 | 重型中心 Web 集群 + 数据库 + 浮动 License Server |
| **老旧 EDA 节点支持** | 通用 `glibc 2.28+` + **RHEL / CentOS 7.9（`glibc 2.17`）专用原生 RPM** | 视发行版自带版本而定（常滞后） | 新版对 RHEL 7 Python/依赖断代 | 商业支持（付费订阅） |
| **开源许可** | **`GPL-3.0-only`**（个人、高校与企业内网免费合规自用） | `GPL-2.0+` | `GPL-2.0+` | 闭源商业按并发计费 |

---

## 实测性能基准

测试环境：`3440×1440` Xfce 桌面承载真实高密度版图（`3250×1125` 活动视口），经 TLS 网关至 Windows 查看器 `1:1` 呈现，开启 **`--strict-lossless`（`100%` 逐像素无损、零有损预览）**。完整多轮交叉盲测数据与复现脚本见 [`docs/benchmarks/eda-latency.md`](docs/benchmarks/eda-latency.md) 与 [`docs/benchmarks/eda-heavy.md`](docs/benchmarks/eda-heavy.md)。

| 真实密集版图操作（严格无损） | `v1.1.2` 基线 | `v1.2.0` | **`v1.3.0`（默认 `auto`）** | 关键突破 |
|---|---:|---:|---:|---|
| **Xvfb 图层读回耗时** (`readback_us` P50) | — | `10.78 ms` | **`3.81 – 4.13 ms`** | 定制 Xvfb 合并读回 + `XBL1` `pread64` `32 MiB` 高水位缓冲池（**-58%**） |
| **双缓冲版图平移 `m`**（绘制间隔 P50 / 84 次提交） | `159.92 ms` | `42.26 ms` (`36/84`) | **`17.45 ms` (`72/84`)** | 贴近 `60 Hz` 源端刷新节拍，无损流畅度较 `1.2.0` **翻倍** |
| **窗口内自拷贝平移 `x`**（绘制间隔 P50 / 84 次提交） | `111.62 ms` | `34.00 ms` (`40/84`) | **`16.56 ms` (`78/84`)** | 同层无损 `CopyLayer` + 行主序运动估计，接近满帧呈现 |
| **连续全视口密集缩放 `Z`**（单帧 `~7.95 MB` / 40 次提交） | `163.47 ms` | `113.18 ms` (`16/40`) | **`47.33 ms` (`31–33/40`)** | `XEDA v3` 直写追加 + 均衡 6 带批解包 + `O(1)` 换缓冲（**~21 fps 全屏无损**） |
| **高频方向键叠层响应 `k`**（按键→可见 P50 / 最慢） | `187.95 ms` | `107.95 / 328.23 ms` | **`83.95 ms / < 98 ms`** | 常驻 `Lz4WorkerPool` + `256 KiB` 细粒度 6 块并行，**`>200 ms` 尖峰清零** |

---

## 30 秒快速安装

所有通用 Linux 发行包按 **glibc 2.28+** 构建，同时提供面向传统 IC 设计机房 **RHEL / CentOS 7.9（`glibc 2.17`、`systemd 219`）** 的专用包；从 [GitHub Releases](https://github.com/otpaipai/X-Bridge/releases/latest) 下载对应文件即可（可直接执行 `sha256sum -c SHA256SUMS` 校验）：

| 目标平台 | 发行包 | 一行安装 / 启动命令 |
|---|---|---|
| **RHEL / Rocky / AlmaLinux 8 & 9**（及 SLES 15） | `xbridge-1.3.0-1.el8.x86_64.rpm` | `sudo dnf install ./xbridge-1.3.0-1.el8.x86_64.rpm`（SLES 用 `zypper install`） |
| **RHEL / CentOS 7.9（专用构建）** | `xbridge-1.3.0-1.el7_9.x86_64.rpm` | `sudo yum install ./xbridge-1.3.0-1.el7_9.x86_64.rpm` |
| **Debian 11+ / Ubuntu 20.04–26.04** | `xbridge_1.3.0-1_amd64.deb` | `sudo apt install ./xbridge_1.3.0-1_amd64.deb` |
| **通用 Linux 免安装便携包**（`glibc 2.28+`） | `X-Bridge-1.3.0-linux-glibc2.28-x64.tar.gz` | 解压后运行 `./check-runtime.sh`，无需 root 与系统服务 |
| **RHEL / CentOS 7.9 免安装便携包**（`glibc 2.17`） | `X-Bridge-1.3.0-linux-rhel7.9-x64.tar.gz` | 解压后运行 `./check-runtime.sh`，无需 root 与系统服务 |
| **Windows x64 原生客户端** | `X-Bridge-1.3.0-windows-x64.zip` | 解压后直接运行 `xb-viewer.exe`（免安装，含 CLI `xb-client.exe`） |

### 三步上手（共享计算节点 / 集群推荐模式）

~~~bash
# 1. Linux 节点安装系统包后，启用多用户统一网关（默认同端口监听 14500/tcp TLS 1.3 与 14500/udp QUIC）
sudo systemctl enable --now xbridge-node

# 2. （可选）使用目标用户预检桌面环境；已有站点桌面在 Ubuntu/Debian 上可用 --no-install-recommends 精简安装
/opt/xbridge/check-runtime.sh --desktop auto --real-home

# 3. Windows 端打开 xb-viewer.exe，输入 HOST:14500 与 Linux 账号密码直接登录！
#    勾选“记住并配对此电脑”即可自动签发本机 mTLS 设备证书，下次免密直连；不勾选则为无痕临时登录。
#    连接后在 SSH / LSF / Slurm 交互作业中设置 DISPLAY=:<N> 即可将 Virtuoso / Verdi 等图形界面投屏至该桌面。
~~~

- **单人独享 / 无管理员权限场景**：个人服务默认仅监听 `127.0.0.1:14501`（需启用 systemd Linger，或直接使用免安装便携包 + SSH 子系统连接）；同一账号请选择[一种托管入口](docs/deployment.md#安装-deb-或-rpm-后先选一个入口)。
- **AD / SSSD 域账号授权**：首次直连前管理员可执行 `sudo /opt/xbridge/check-runtime.sh --auth 用户名 客户端IP` 预检 PAM 策略；经站点批准可在安装 RPM 时传入 `XBRIDGE_SSSD_AD=域名` 自动补齐远程交互映射，详见[域账号登录指引](docs/deployment.md#ad-与-sssd-的远程登录授权)。

> [!NOTE]
> **协议互通与平滑升级说明**：X-Bridge 使用自研 **`XBR2`** 协议（不兼容 RFB/VNC、Xpra、旧版 `XBR1` 或 `v1.0.0`/`v1.1.0`）。`v1.3.0` 正式版包版本严格高于历史 `<= 1.2.0~preview` 预览包，且保持 `MIN_COMPAT_FEATURES = 0x1ffffff`（与 `v1.1.1` / `v1.1.2` / `v1.2.0` 线级互通，新增位 `25`/`26`/`27` 按对端能力自动协商）。跨主机使用原生 QUIC 请放行 **`14500/udp`**（仅放行 TCP 时客户端会在 500 ms 内自动无感回退 TCP）。详见[部署说明第 5 节](docs/deployment.md#5-预览包的安装升级和移除)。

---

## `v1.3.0` 核心架构与技术亮点

- **`512 KiB` 流式窗口校准与第二阶段在线自动选档**：`--compression auto` 默认启用在线算力-带宽因果代价模型（`XB_AUTO_TIER_COST=1`），以每秒至多 1 次的空闲隔离 `512 KiB` `StreamEncoder` 微探针联合客户端 `Receipt` 处理耗时实时评估 `LZ4 / Zstd-1 / Zstd-4`（`1000 / 100 / 10 Mbit/s` 留出集 `6/6` 零损失命中；`>= 50 MB/s` 局域网硬锁 `LZ4`，低→高→低无缝重选档并自动发送 `ZSTD_STREAM_RESET`）；新增 `serve --strict-lossless` 纯无损零预览模式。
- **全链路零中转捕获与并行编解码**：定制 Xvfb 32-bpp 图层合并读回（`XB_FAST_LAYER_READ`）、`XBL1` `pread64` 直读与 `32 MiB` 高水位 `ImagePool`（`XB_CAPTURE_POOL`）、常驻 `Lz4WorkerPool` 与细粒度分块 `FEAT_LZ4_FINE_BLOCKS`（`1 << 27`，`256 KiB` 最小块 `0x61`）、`XEDA v3` `encode_append` 直写追加 + `21 KiB` L1D 工作集 + 均衡 6 带批解包，以及 `O(1)` 整层缓冲交换。
- **采集槽超时与 `BUSY` 失步自愈**：`Slot::settle()` 在捕获或 RandR 调尺寸套接字超时、迟到应答及非零 `BUSY` 锁死后自动排空恢复几何尺寸并升级强制基线（20 次故障注入重连全绿）。
- **原生双监听与多流 QUIC**：服务端同端口监听 **TCP/TLS 1.3** 与 **[QUIC/UDP](crates/transport/QUIC.md)**；支持多流免队头阻塞传输、跨网关可取消 `80 ms` 无损收敛瞬态预览（`PREVIEW_FRAME`）、内网大帧 2 帧重叠、`MIT-SHM` `64×64` 脏瓦片预过滤与 LCD 亚像素组件 Alpha 字形。

---

## 企业集群、安全与洁净室 DLP

- **权限分离的多用户网关 `xbridge-node`**：单入口承载整机多账号；口令认证交由独立隔离的 `xbridge-pam.service` 代理完成，`xbridge-node` 自身不持有 `shadow` 组权限。
- **免配置 TLS 与多轮双因素（2FA）**：`--auto-tls` 自动引导服务端证书；支持 PAM / NIS / LDAP 口令登录与交互式 **2FA / OTP / Duo MFA**。
- **一键 mTLS 设备配对与远程吊销**：客户端勾选“记住并配对此电脑”即可免密重连（每次新建连接仍实时复查 PAM 账号状态）；支持 `xb-client devices` 查看与 `xb-client revoke-device <指纹>` 实时吊销设备。
- **按会话桌面规格与 VirtualGL 联动**：通过 `/etc/xbridge/profiles.d/*.conf` 发布多种桌面规格（如 XFCE、轻量 `light-eda`、终端，支持 `opengl=auto|vgl|software` 联动 VirtualGL 硬件 OpenGL），配合 `/etc/xbridge/pre-session.d/*.sh` 注入站点模块与许可证环境。
- **多节点路由与模式 1 协同同屏**：支持 HPC 多节点会话目录与直达路由；支持管理员协助 / Shadow 同屏查看（自动隔离其他管理员桌面，协同连接物理禁入剪贴板与文件通道）。
- **洁净室数据防泄漏（DLP）与 SIEM 审计**：`--clipboard-policy bidirectional|c2s-only|s2c-only|off` 与 `--file-policy bidirectional|upload-only|download-only|off` 精细管控数据进出方向；`--audit-log stderr|off|PATH` 输出带传输文件 SHA-256 摘要的 JSONL 审计流。详见[部署说明第 6 节](docs/deployment.md#6-数据出口策略审计日志与-pam-双因素)。
- **零停机平滑升级与用户自助恢复**：`.deb` / `.rpm` 升级仅重启无状态网关与 PAM 代理，**绝不中断运行中的 `xbridge-session@<UID>` 用户桌面**；普通用户亦可通过内置 `/usr/bin/xb-restart-self [--check|--force]`（附 `man1` 手册页）无 `sudo` 自助重启本人托管服务。

---

## 原生 Windows 查看器体验

- **自适应硬件 Direct3D 11 / GDI 呈现器**：零静态 `d3d11`/`dxgi` DLL 导入，硬件可用时（含支持 vGPU 的 VM / RDP）自动启用 `DXGI Waitable SwapChain(latency=1)`、GPU `XBL1` 图层合成与 `Present1` 脏区呈现，纯软件环境自动无缝回退 GDI。
- **超宽屏与高质量缩放**：支持最高 `7680×2160`（超宽屏 / 双 4K）画布、HiDPI 视口裁剪 `Lanczos-2` / `Catmull-Rom` 滤波缩放，以及通过 `F8` 自由勾选多显示器组合。
- **零冲突单一快捷键 `F8`**：彻底取消一切 `Ctrl+Alt+*` 本地组合键，与 Linux 桌面、Cadence Virtuoso、Emacs 及嵌套 VNC **零快捷键冲突**；全屏模式下 `Alt+Tab`、`Win`、`Alt+F4` 直通远端 Linux，顶部可拖动 `Capsule` 提示条 4 秒自动收窄不挡菜单。
- **断点续传目录传输与双剪贴板同步**：支持多文件与整文件夹上传/下载、搜索浏览、Inbox/Outbox 远端重命名/移动/删除及断线前缀校验自动续传；默认同步双向 UTF-8 剪贴板与 X11 `PRIMARY` 选区（高亮即复制、鼠标中键粘贴），严格服从服务端 DLP 策略。

操作细节见[查看器操作](docs/deployment.md#查看器操作)和 [`packaging/windows.txt`](packaging/windows.txt)。

---

## 构建与测试快速入门

已在 Ubuntu 26.04 x86_64 上验证，全程以普通用户运行，不修改宿主 X Server，也不占用当前 `DISPLAY`。完整构建依赖与发行版矩阵见[部署说明](docs/deployment.md)。

~~~bash
tests/preflight.sh --all   # 检查构建工具链与源码摘要
make test                  # fmt、全工作区单测、Linux + Windows clippy --all-targets -D warnings、打包脚本语法校验
make check                 # 在 test 基础上编译定制 Xvfb 并运行逐帧像素与故障注入回归
make windows               # 交叉编译 Windows x64 客户端（xb-viewer.exe、xb-client.exe 等）
~~~

构建通用 `glibc 2.28` 与 `RHEL 7.9 (glibc 2.17)` 全套六件发行包需安装 Zig 0.13.0、`cargo-zigbuild`、`cpio` 及固定 SHA-256 的 `libmd-dev` 开发包：

~~~bash
# SHA-256: 78fdcf9b240ad5d6f52d6ed780885e494f7381a26e13975c394de5f58239433e
export LIBMD_DEB=/path/to/libmd-dev_1.1.0-2build4_amd64.deb
make release-packages                       # 全新构建 6 件发行包 + 统一 SHA256SUMS，完成 RPM 确定性重编与双 Wine 启动器验收
make release-packages-full                  # 同上，并追加完整 tests/packaged.py --full 端到端回归
~~~

复现构建时使用同一提交与工具链，并将包内 `BUILD.txt` 记录的 `SOURCE_DATE_EPOCH` 传入构建命令（`release-packages` 从不复用旧产物，仅原子替换当前版本的 7 个文件）。独立发布验收套件：

~~~bash
python3 tests/v09_commercial_readiness.py   # glibc 2.28 / .deb / .rpm、洁净室 DLP + 审计、多轮 2FA
python3 tests/v08_architecture_security.py  # 权限分离、连接安全与对抗边界
python3 tests/v07_vnc_standards.py          # 剪贴板、PRIMARY、快捷键与会话规范
python3 tests/packaged.py                   # 归档清单、许可证、符号上限与桌面联调
~~~

---

## 文档与基准报告

- **核心设计文档**：[部署与运维指南](docs/deployment.md) · [系统架构](docs/architecture.md) · [`XBR2` 协议规范](docs/protocol.md) · [原生双监听与 QUIC](crates/transport/QUIC.md) · [权属与依赖审计](docs/license-audit.md) · [演进计划](PLAN.md#12-首轮开发任务)
- **重型 EDA 与版图实测**：
  - [`W0–W2` 密集版图低延迟与在线自动选档实测 (`v1.3.0`)](docs/benchmarks/eda-latency.md) · [巨幅版图图层平移与分块并行实测 (`v1.2.0`)](docs/benchmarks/eda-heavy.md)
  - [Virtuoso 版图测试](docs/benchmarks/virtuoso.md) · [真实版图平移与缩放](docs/benchmarks/virtuoso-motion.md) · [选区与高亮](docs/benchmarks/virtuoso-selection.md) · [应用退出清理](docs/benchmarks/virtuoso-exit.md)
- **图形捕获、编码与窗口拖动**：
  - [捕获基准](docs/benchmarks/p0.md) · [传输基线](docs/benchmarks/p1.md) · [实时桌面](docs/benchmarks/p2.md) · [线段与光栅](docs/benchmarks/p5.md) · [文字与图案](docs/benchmarks/p6.md) · [无损编码对照](docs/benchmarks/p7.md)
  - [拖窗与背景恢复](docs/benchmarks/p3.md) · [可见画布](docs/benchmarks/p4.md) · [1440p 与 4K 拖窗](docs/benchmarks/p3-screens.md) · [Composite 终端拖动](docs/benchmarks/drag-composite.md) · [缩放查看器拖动](docs/benchmarks/drag-repaint.md)
- **弱网传输与交互稳定性**：
  - [交互与恢复](docs/benchmarks/p8.md) · [画面阻塞时松键保护](docs/benchmarks/p8-input.md) · [预览包与稳定性](docs/benchmarks/p9.md) · [流水发送与局部重绘](docs/benchmarks/p7-window.md) · [实测拖窗延迟](docs/benchmarks/p7-drag.md)
  - [4K 窗口复制合并](docs/benchmarks/p7-merge.md) · [唤醒、光标与点击](docs/benchmarks/p7-wake.md) · [带宽变化自适应](docs/benchmarks/p7-adaptive.md) · [rise4 对照](docs/benchmarks/p7-rise4.md) · [TCP 抖动与丢包](docs/benchmarks/p7-netem.md) · [Chromium 滚动对照](docs/benchmarks/p7-translation.md)

---

## 许可证

X-Bridge 自有部分按 **[GNU 通用公共许可证第 3 版（仅第 3 版，`GPL-3.0-only`）](LICENSE)** 发布。遵守 GPLv3 即可免费用于个人、科研及企业内部商业环境。

分发本程序或修改版的二进制时，请按 GPLv3 第 6 条提供完整对应源码与许可证文本。第三方代码及 X.Org 补丁中的上游内容保留原许可，详见[权属与依赖审计](docs/license-audit.md)和[补丁声明](xserver/NOTICE)。本授权适用于包含上述声明的版本，既往发布物的随附条款不变。

## 安全声明

本发行版二进制尚未附加 Authenticode 数字签名；生产环境部署请先核对可信渠道的 `SHA256SUMS`，并配合服务端 TLS 指纹校验、DLP 策略与组织安全规范验收。
