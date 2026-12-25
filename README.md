# X-Bridge

面向 Linux X11 应用的实验性远程桌面。渲染端为定制 Xvfb，服务和客户端使用 Rust。原生 TCP + TLS 与 SSH 共用会话和字节流。一个原生端口可管理多个会话，不兼容 RFB 或 Xpra 协议。

[计划与进度](PLAN.md#12-首轮开发任务) · [阶段复盘与下一步](PLAN.md#13-阶段复盘与下一步) · [部署与操作](docs/deployment.md) · [架构](docs/architecture.md) · [协议](docs/protocol.md) · [捕获基准](docs/benchmarks/p0.md) · [传输](docs/benchmarks/p1.md) · [实时桌面](docs/benchmarks/p2.md)

已有真实 XFCE 会话和 Win32 查看器。打开 `xb-viewer.exe`，选择原生直连或 SSH，加载服务端会话列表。可新建桌面或双击已有桌面接回。关闭窗口保留远端应用，注销需确认。原生登录用客户端证书，SSH 可选内置 Rust 实现或系统 OpenSSH。已用 Linux 回环和 Wine 操作真实 Virtuoso Layout，原生 Windows 验收待做。

查看器支持鼠标侧键、远端光标、动态分辨率、全屏、原始尺寸滚动、手动双向文本剪贴板与文件传输。画面更新和文件限速可以按服务器分别保存。可在服务端加 `--pinyin` 启用离线中文输入。操作见[查看器快捷键](docs/deployment.md#查看器操作)。

[拖窗和背景恢复](docs/benchmarks/p3.md) · [可见画布](docs/benchmarks/p4.md) · [Virtuoso 版图测试](docs/benchmarks/virtuoso.md) · [线段和光栅](docs/benchmarks/p5.md) · [文字和图案](docs/benchmarks/p6.md) · [无损编码对照](docs/benchmarks/p7.md) · [交互与恢复](docs/benchmarks/p8.md)

[1440p 和 4K 拖窗](docs/benchmarks/p3-screens.md) · [画面阻塞时松键](docs/benchmarks/p8-input.md) · [流水发送与局部重绘](docs/benchmarks/p7-window.md) · [预览包与稳定性测试](docs/benchmarks/p9.md)

[实测拖窗位置与延迟](docs/benchmarks/p7-drag.md) · [4K 窗口复制合并](docs/benchmarks/p7-merge.md) · [唤醒、光标与点击](docs/benchmarks/p7-wake.md) · [带宽变化与画面延迟](docs/benchmarks/p7-adaptive.md) · [TCP 抖动和丢包](docs/benchmarks/p7-netem.md) · [Chromium 滚动与同机对照](docs/benchmarks/p7-translation.md) · [真实版图平移与缩放](docs/benchmarks/virtuoso-motion.md) · [选区与高亮](docs/benchmarks/virtuoso-selection.md) · [应用退出](docs/benchmarks/virtuoso-exit.md)

0.3.0 预览需配套升级两端，[核对包摘要与兼容性](docs/benchmarks/p9.md)。首选保持默认设置；面向 EDA 与多窗口高延迟或跳板链路可直接试用 `--profile eda`（整合窗口层背景恢复 `--layers`、可见画布 `--pixmaps`、跨帧字形与图案 `--masks`、光栅 `--raster`、移动合并 `--merge-moves`、平移 `--scroll`、无损少色 `--xeda`、残余矩形缓存 `--image-cache`、空闲唤醒 `--idle-wake`、自适应窗口 `--adaptive-window`、按速率自适应 `LZ4/Zstd` 压缩 `--compression auto` 以及多路服务器按会话 NUMA 绑定 `--numa auto`），也可按实际场景分项开启。启动参数和约束见[部署说明](docs/deployment.md)。

源码版的服务端可以在带宽恢复、往返时间同时上升时逐步放开在途限制。见 [rise4 对照与回归验证](docs/benchmarks/p7-rise4.md)。该行为仅影响开启 `--adaptive-window` 且协商深度至少为 3 的连接。

## 从源码验证

已在 Ubuntu 26.04 x86_64、Rust 1.100.1 上验证。以普通用户运行，不安装 X Server，不使用当前 DISPLAY。`xserver/build.sh` 需要 Ubuntu `xorg-server-source 2:21.1.22-1ubuntu1.3` 的归档，默认路径 `/usr/src/xorg-server.tar.xz`。可以用 `XORG_ARCHIVE` 指向相同摘要的备份。不同发行版先审阅差异、检查补丁并重新跑无补丁与增强版的对照，再更新固定摘要。

~~~bash
tests/preflight.sh --all
make check
make links
make provision
make desktop desktop-pixels ingress
make lifecycle grab cursor files clipboard ime resize
make windows
make wine
~~~

- `make preflight` 验证构建工具和源码摘要。需要 GCC、Make、Meson、Ninja、pkg-config、patch、tar、Python 3.11+、libatomic、xauth、xdpyinfo、FreeType 和 X11 开发库。Xorg 还需要 xorgproto、xtrans、pixman、XKB、xfont2、OpenSSL、Mesa GL、DRI、libdrm 与 xshmfence。实际配置可查 `build/xserver/stock/setup.log`。Cargo 使用锁定依赖，已有缓存可设置 `CARGO_NET_OFFLINE=true`。
- `make test` 运行 Rust 测试、格式、Clippy 以及版图观测和网络模拟器的离线检查。`make check` 还构建两个 Xvfb 和合成客户端，运行逐帧及故障回归。使用 `build/` 下约 600 MiB 本机数据，Rust 产物在 `target/`。`make replay` 单独重跑已有记录。`make benchmark && make report` 生成五轮性能摘要。
- `make links` 生成回归数据并启动临时的回环 TLS 和 OpenSSH 测试实例，要求 openssl、ssh、sshd、ssh-keygen。只使用测试密钥。`make windows` 需要 Rust 的 `x86_64-pc-windows-gnu` 目标和 MinGW，产物在 `target/x86_64-pc-windows-gnu/release/`。
- `make provision` 验证 [首次原生直连配置](docs/deployment.md#1-用户独立服务)，涵盖设备独立授权、拒绝未列入名单的设备、两次 35 帧回放和已有文件保护。
- `make desktop` 与 `make desktop-pixels` 分别在增强和纯像素模式上运行独立 XFCE、终端、编辑器和文件管理器。需 dbus-run-session、XFCE、xterm、Mousepad、Thunar、xwininfo 和 xprop。`make ingress` 检查同端口的证书路由、双向 UID 校验和入口退出后的桌面存活。
- `make wine` 需要 Wine 64 位及系统字体，在临时前缀和单独的 Xvfb 中操作实际 Windows 二进制。客户端使用系统字体，中文界面建议安装 Noto Sans CJK SC 或微软雅黑。`make integration` 串行执行以上功能测试，不含长时间性能采样。
- `tests/preflight.sh --all` 另检查集成环境，包括 xclip、xrandr、fcitx5、fcitx5-pinyin、xfonts-base、fonts-noto-cjk 和 Wine。`make codec-cases` 包含绘制回归与无损编码对照。`make xeda-interop` 为可选测试，需要本机已有的 Xpra Cython 编解码器。
- `make package-test` 生成 `dist/` 下的配套预览包和 SHA256SUMS，核对解包内容，再从包内程序运行 Windows 会话选择器。`make package-test-full` 还从解包目录核对会话、文件、剪贴板、输入、显示和慢链路。预览包未签名。打包和试用无需安装系统服务。
- `make flow` 验证流水确认、字节限额及链失效恢复。`make rtt` 使用隔离的延迟中继和独立的 X11 出图程序。`make visible paint-cases` 另需 Wine，核对真正可见的帧号及局部重绘。
- `make drag-visible` 用真实窗口和独立可见位置探针测试拖动。`make browser-motion` 用 Chromium 本地页面分别核对源端与查看器滚动。`make package-test-full` 构建并从解包目录执行配套回归。
- `make netem-check` 可选。使用临时网络命名空间核对内核 TCP 丢包与重传、字节完整性和三条入口。`make netem-visible` 再做一次短的抖动、丢包与显示回归。需要支持用户命名空间及 netem 的 Linux、iproute2、ethtool 和 util-linux。
- `make profiles` 在 Wine 中核对中英文最近连接、画面更新、文件限速和清空确认。`make wake-slot` 单测 X Server 的变化通知，`make wake` 再比较静止流量、首个更新和故障恢复。
- `make duplex` 用高熵图像塞满本地套接字，检查松键和旧输入隔离。`make slow-link` 在 Wine 中对照 TLS、内置 SSH 和跳板的下行暂停与恢复。两项均使用隔离显示和测试密钥。
- `make browser browser-viewer` 可选，需要 Chromium。用本地页面在 Linux 和 Wine 中检查后退、前进、滚动和跨入口重连。[侧键实测及进程组回收](docs/benchmarks/p8.md#应用级侧键与滚轮)
- `make capture-stats scroll-check navigation` 核对本地统计、合成画布水平和垂直平移、滚轮与方向键。`--scroll` 开启无损平移检测，详见[平移路径](docs/architecture.md#画面平移与密集覆盖)。
- 服务端与客户端分别使用 `target/release/xb-server --help` 和 `target/release/xb-client --help` 查看命令。独立用户服务使用双向证书或管理员配置的 SSH 子系统。证书、私钥、真实桌面内容和用户数据不得提交到仓库。

## 接入方式

TLS 登录需要受信 CA、个人证书和对应私钥。SSH 输入目标及可选跳板，使用预置主机公钥的内置配置或已配置 known_hosts 的系统客户端。SSH 入口固定为 `xbridge` 子系统，运行安装目录下的 `xb-server gateway --socket /absolute/path/service.sock`。服务目录须属当前账户且权限为 0700，客户端不需要 X11 显示号。独立的 `xb-server ingress` 可将同一个原生端口上的多个用户分别路由到已有用户服务。

~~~bash
target/release/xb-client --tls host.example:14500 --ca ca.pem --cert user.pem --key user.key list
target/release/xb-client --ssh workstation list
target/release/xb-client --ssh workstation --jump gateway list
target/release/xb-client --ssh workstation --ssh-profile profile.json --jump gateway list
~~~

服务尚在开发，先用隔离测试环境。录制模式的 `--trace build/traces/suite/probe` 仅用于协议验证，每次接入从第一帧开始。`--verify build/traces/suite/stock` 由客户端读取独立判据。

## 源码来源

项目使用本机分发的 Xorg 源码。构建脚本校验归档并在忽略目录应用最小补丁。分发修改过的 X Server 前，保留上游源码版权和许可材料，核对该版本的 `COPYING`、各源文件声明和发行版的 `/usr/share/doc/xorg-server-source/copyright`。Rust 第三方版本见 `Cargo.lock`，发布时还需带齐各依赖的许可证。Xpra 作为算法和行为对照，ETX 仅作设计参照，构建和运行均不依赖这两个项目或临时分析目录。
