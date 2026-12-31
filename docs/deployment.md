# X-Bridge 试用与部署

[构建](../README.md) · [接入记录](benchmarks/p2.md) · [交互验证](benchmarks/p8.md) · [协议](protocol.md)

建议先用测试账号及回环监听。以普通用户操作，需要管理员权限的步骤标出了 `sudo`。示例假定当前路径为源码根目录。0.9.0 起通用 Linux 程序统一按 glibc 2.28 构建（`packaging/build_compat.sh`），目标为 Ubuntu 20.04+、Debian 10+、RHEL / Rocky / AlmaLinux 8 与 9、SLES 15；1.1.2 起另提供 **RHEL / CentOS 7.9 专用构建**（`packaging/build_compat.sh --el7`，`glibc 2.17`、`systemd 219`，产物为 `X-Bridge-<ver>-preview-linux-rhel7.9-x64.tar.gz` 与 `xbridge-<ver>.preview-1.el7_9.x86_64.rpm`）。开发验证仍在 Ubuntu 26.04 上进行，其他发行版请在本地核对 Xorg、桌面和库版本（运行 `check-runtime.sh`）。

### RHEL / CentOS 7.9 专用版说明

* **系统与认证**：针对 RHEL / CentOS `7.9`（`glibc 2.17`、内核 `3.10.0-693+`、`rpm 4.11.3`、`systemd 219`）。`.el7_9.x86_64.rpm` 不包含弱依赖 `Recommends` 标签，仅依赖 EL7.9 基础源中原生存在的运行库（`libXfont2`、`libxkbfile`、`libxshmfence`、`libdrm`、`mesa-libGL`、`mesa-dri-drivers`、`pixman` 等）。
* **运行模式**：`systemd 219` 不支持用户级 `systemctl --user` 服务，因此在 EL7.9 上请使用**系统网关模式**（`sudo yum install ./xbridge-<ver>.preview-1.el7_9.x86_64.rpm && sudo systemctl enable --now xbridge-node`）或**免 root 便携 / 独立命令行模式**（`xb-server serve`）。
* **SSH 与 TLS**：RHEL 7.9 自带 OpenSSH 7.4 不加载 `/etc/ssh/sshd_config.d/*.conf`；如需 SSH 传输，请管理员在 `/etc/ssh/sshd_config` 全局段（首个 `Match` 前）手工添加一行 `Subsystem xbridge /opt/xbridge/xb-gateway`，执行 `sudo sshd -t && sudo systemctl reload sshd`。由于 EL7.9 的 OpenSSL 为 1.0.2k，请使用纯 Rust 的 `--auto-tls` 自举配对流程（`init-tls` 仍需要 OpenSSL 1.1.1+）。
* **Locale 与桌面**：EL7.9 不包含 `C.UTF-8`，包装脚本与服务端在未设置 `LANG` 时会自动回退到 `en_US.UTF-8`。默认可选 GNOME Classic、KDE 或 `xterm`，启用 EPEL 后也可使用 MATE / XFCE。

## 安装 DEB 或 RPM 后先选一个入口

在容器里试用时先用 `df -h /dev/shm` 检查可用共享内存。按最大画布预留的空间可能超过 Docker 默认的 64 MiB，哪怕初始桌面只有 1280 × 800。单桌面试用可在创建容器时加 `--shm-size=512m`。并发桌面需另行估算，启动报错会给出所需容量。

同一节点上的同一个账号只选一种托管服务。用目标普通账号执行 `/opt/xbridge/check-runtime.sh --desktop auto --real-home`。精简安装没有可用 X11 桌面时，可先装 `sudo apt install xterm` 或 `sudo dnf install xterm`。xterm 能提供持久终端，完整桌面请安装 XFCE 等环境。Ubuntu 最小 MATE 的 familiar 面板若出现小程序加载失败，可核对 `mate-indicator-applet`、`mate-applet-brisk-menu` 和 `mate-applets`。

| 使用场景 | 启动操作 | Windows 连接地址 |
|---|---|---|
| 需要远程直连或多人共用服务器 | 管理员执行 `sudo systemctl enable --now xbridge-node` | 原生直连填服务器名或 `HOST:14500` |
| 本机个人服务 | 按下方步骤确认允许注销后继续运行 | SSH 填服务器名。TLS 默认仅监听服务器的 `127.0.0.1:14501`，需先建隧道 |

**多人共用节点**　优先由管理员启用系统网关。个人服务默认都监听同一回环端口。第二位用户启动前，先在自己的 `~/.config/xbridge/user.env` 设置 `XBRIDGE_NO_LISTEN=1`（仅用 SSH，需已配置子系统），或将 `XBRIDGE_LISTEN` 设为未占用的地址，例如 `127.0.0.1:14502`，再按下方步骤检查。个人服务请用 SSH 或对应端口的隧道接入。若遇到端口冲突，检查 `journalctl --user -u xbridge`，修正后手动启动。切换服务前保存工作，停止会话后端会关闭其中的应用。

个人服务跟随 systemd 用户管理器。未启用 Linger 时，最后一个登录退出后可能连带关闭桌面。从 0.9.3 起，个人单元在启动前检查该项。经管理员同意后执行以下命令。Linger 影响该用户的全部用户服务，安装包不会代为启用。

~~~bash
sudo loginctl enable-linger "$USER"
/opt/xbridge/check-runtime.sh --personal && systemctl --user enable --now xbridge
xb-server list
~~~

`xb-server list` 只查询现有服务，文本模式在标准错误中显示实际套接字。没有服务时，`xb-server create NAME` 和 SSH 入口可按需激活系统服务。若升级前已经有两个服务，请分别检查 `xb-server list --socket "/run/xbridge-$(id -u)/service.sock"` 与 `xb-server list --socket "/run/user/$(id -u)/xbridge/service.sock"`。先保存工作、注销不再使用的桌面，再停用对应服务。关闭查看器可以保留桌面，注销桌面、结束会话、停止后端服务或重启服务器都会结束应用。

若需 SSH，管理员执行 `sudo /opt/xbridge/check-runtime.sh --ssh`。部分 EL8 系统未加载 `sshd_config.d`。按检查结果确认全局配置中只有一条 `Subsystem xbridge /opt/xbridge/xb-gateway`，位于首个 Match 前。保留已有管理连接，先用 `sudo /usr/sbin/sshd -t` 和上述命令复查，通过后重载本机 SSH 服务并另开连接验证。安装包不会改写站点主配置。

## 1. 用户独立服务

以下是独立运行的另一种方式。已使用托管服务时无需再执行。每个服务可管理多个桌面，手工启动的前台进程需保持运行。基础依赖、桌面检查和升级见第 5 节。

### 首次配置原生直连

0.5.0 起提供**免手动导证书（`--auto-tls`）**与**传统离线签发（`init-tls`）**两种配置方式。已有证书或只用 SSH 的用户可跳过本小节。使用源码时先构建程序。

~~~bash
make all
~~~

**推荐方式：自动自举 TLS + 账号口令临时登录 / 一键自动配对（单机多客户端与集群通用）**

个人单台服务器可先设置登录口令（或安装为系统服务对接 Linux PAM），然后直接加 `--auto-tls` 启动监听，服务会自动在 `~/.config/xbridge/tls` 生成本机 P-256 服务端证书，并实时热加载 `~/.config/xbridge/authorized_clients/` 下的已配对设备证书，后续新增或吊销客户端均无需重启服务：

~~~bash
printf '%s\n' '请替换为强口令' | target/release/xb-server passwd --stdin
run="${XDG_RUNTIME_DIR:-$HOME/.local/share/xbridge/run}/xbridge"
profiles="$HOME/.local/share/xbridge/desktops"
install -d -m 700 "$run" "$profiles"
target/release/xb-server serve \
  --socket "$run/service.sock" --profiles "$profiles" \
  --xvfb "$PWD/build/xserver/probe/Xvfb" \
  --listen 0.0.0.0:14500 --auto-tls --profile eda
~~~

- 客户端首次连接时核对一次服务端 SHA-256 指纹（TOFU）：勾选“记住并配对此电脑”即在本机生成私钥并自动把公开证书写入服务端 `authorized_clients/`，下次免密直连；不勾选则为**临时登录**，客户端本机与服务端均不留任何设备证书。
- 已连通 SSH 的客户端也可直接在启动器点击“一键配对 TLS”（或命令行 `xb-client ... pair-tls`），自动拉取服务端指纹并切换至原生直连。
- 查看或即时吊销已配对设备：`target/release/xb-server devices list`、`target/release/xb-server devices revoke <设备名或指纹前缀>`。

**保留方式：离线 `init-tls` 手动分发证书**

AlmaLinux 8 等系统若只有 OpenSSL 1.1.1，可用前面的 `--auto-tls` 配对流程，或由站点提供现有证书和私钥。

`init-tls` 只在本机运行，依赖 `/usr/bin/openssl` 1.1.1 或 3.x，不监听端口，适合完全关闭口令登录（纯双向证书）的环境。要从另一台 Windows 机器访问，在**生成前**把 `--host` 替换或增加为实际输入的服务器名或 IP，如 `--host desktop.example --host 192.0.2.10`。不写端口或方括号。

~~~bash
base="$HOME/.config/xbridge"
install -d -m 700 "$base"
target/release/xb-server init-tls --output "$base/pair" \
  --host localhost --host 127.0.0.1 --host ::1
~~~

输出目录必须是新路径。父目录由当前用户独占。成功后有两份配置。

| 目录 | 保管方式 |
|---|---|
| `pair/server/` | 留在服务端，含 `ca.pem`、`server.pem`、`server.key` 和授权设备的公开证书 `client.pem` |
| `pair/client/` | 通过可信的保密渠道交给这台设备，将其中的 `ca.pem`、`client.pem`、`client.key` 三个文件放入受保护的 `%USERPROFILE%\.xbridge`，或在启动器选择该目录。核对传输后从服务器移除这份设备凭据 |

如有多台设备，可首次生成时加 `--clients 3`，额外得到 `client-2/`、`client-3/`，各用独立私钥。服务端按需追加 `--allow-client "$keys/client-2.pem"` 等参数。共享一个用户服务的授权设备均可看到该服务的所有桌面。不同用户按第 4 节配置。仅有同一 CA 签发的证书仍需明确授权。

默认有效期 90 天，可用 `--days` 指定 1–365 天。CA 签名私钥只通过内存文件交给 OpenSSL，生成后关闭，无法用它继续签发。到期前或新增设备时，在新目录生成整套配置、重新分发并按计划重启监听服务。直接重启 `serve` 会关闭桌面，请先保存工作。需要持续签发或吊销管理时请使用独立管理的证书体系。密钥是无口令文件，不要附在日志、代码或安装包里。

### 启动服务

~~~bash
run="${XDG_RUNTIME_DIR:-$HOME/.local/share/xbridge/run}/xbridge"
profiles="$HOME/.local/share/xbridge/desktops"
install -d -m 700 "$run" "$profiles"
keys="$HOME/.config/xbridge/pair/server"
target/release/xb-server serve \
  --socket "$run/service.sock" --profiles "$profiles" \
  --xvfb "$PWD/build/xserver/probe/Xvfb" \
  --listen 127.0.0.1:14500 --ca "$keys/ca.pem" \
  --cert "$keys/server.pem" --key "$keys/server.key" \
  --allow-client "$keys/client.pem"
~~~

- 首次试跑可直接执行 `make desktop`，测试自动生成短期证书、临时配置并回收测试进程。若使用已有证书，修改 `keys` 与文件名。服务端证书应含客户端实际输入的 DNS 名称或 IP 的 SAN，客户端证书用于 clientAuth。客户端、服务端的私钥分别保管。命令行只接受路径。
- 服务只绑定显式指定的地址。回环示例只能从本机接入（`.deb` 个人单用户服务 `/etc/xbridge/user.env` 默认监听 `127.0.0.1:14501`，避免与占用 `0.0.0.0:14500` 的系统多用户网关 `xbridge-node.service` 端口冲突）。部署到内网时将它替换为服务器相应接口地址，按实际访问范围配置网络策略。一个端口承载该服务内的所有授权桌面。`14500` 是启动器补全的默认端口，不随桌面或 X11 显示号递增。
- 要仅用 SSH，去掉 `--listen`、`--ca`、`--cert`、`--key`、`--allow-client` 五项。保留本机 Unix 套接字及会话进程。两种入口同时启用时也共用一个会话目录。
- 新会话默认 1920×1080，可用 `--width`、`--height` 改初值，也可在启动器新建桌面时单独选择初始分辨率。0.7.0 起单会话像素预算上限提升至 `7680×2160`（最多 `16,588,800` 像素，单边最多 `8192`，原生支持 `5120×1440` 32∶9 带鱼屏、`1440×2560` 竖屏 2K、`5120×2880` 与双 4K `7680×2160` 跨屏铺展）。可用 `--max-size 2560x1440` 等限制每个桌面的容量。显式上限分别约束宽度和高度，对普通新建、按规格新建及在线调整都生效。超限调整会保留原有画面尺寸。未指定上限时，新建可按初始尺寸扩展默认画布。普通 1280×800 会话通常可在线调整至 4096×2160。要用 1440×2560 或 5120×1440，请按目标尺寸新建。Windows 新建菜单会显示当前节点的可调上限。
- 默认桌面环境由 `--desktop auto|xfce|mate|gnome|openbox|xterm|xstartup` 控制（默认 `auto`），同时支持**按会话动态选择桌面规格**：客户端连接后可自动拉取当前节点已安装的 `/usr/share/xsessions/*.desktop`、管理员发布的 `/etc/xbridge/profiles.d/*.conf`（如 `id=light-eda`、`label=轻量 EDA 环境 (xfwm4 + 终端)`、`exec=...`）以及内置 `light-eda` / `xterm` / `xstartup` 目录项，在同一用户守护进程内按需并存启动完整桌面或超轻量 EDA 窗口环境。
- **GNOME Classic 只有欢迎页或空白背景**。先确认所选桌面和 Xvfb 的图形扩展。GNOME Shell 依赖 GLX 和 Composite。随包的 Xvfb 会在构建时的驱动目录、`/usr/lib64/dri`、`/usr/lib/dri` 查找 Mesa 软件驱动 `swrast_dri.so`（EL 的 `mesa-dri-drivers`、Debian 的 `libgl1-mesa-dri`）。创建这类桌面时服务端检查实际的 Xvfb，缺少扩展时拒绝创建并将原因记入服务日志。静态 `check-runtime.sh --desktop auto --real-home` 只解析入口。升级后请新建桌面验证，重连旧桌面仍使用原有 Xvfb 进程。
- 启用 `--real-home`（`.deb` 与生产服务默认开启）时，会话使用用户真实 `HOME`、`USER` 与登录 Shell（兼容 `bash`/`zsh`/`sh`/`ksh`/`tcsh`/`csh`，自动加载 `/etc/profile.d/*` 环境模块与用户配置），并在启动桌面或 `xstartup` 前按字典序执行管理员只读前置钩子 `/etc/xbridge/pre-session.d/*.sh`（仅加载 `root` 拥有且非组/全局可写的脚本，可用于统一预载 Environment Modules、许可证变量或开启 `XBRIDGE_CLEAN_DE_LIBS=1` 将用户 `LD_LIBRARY_PATH` 转存至 `XB_USER_LD_LIBRARY_PATH` 以保护桌面守护进程），再按 `~/.config/xbridge/xstartup` → `profiles/xstartup` → `/etc/xbridge/xstartup` → 系统原生 `Xsession`（Debian/Ubuntu `/etc/X11/Xsession`、RHEL/Rocky `/etc/X11/xinit/Xsession`）顺序启动桌面，同时将 `XDG_RUNTIME_DIR`、`ICEAUTHORITY` 与会话日志隔离在节点本地目录，避免共享 NFS `$HOME` 锁竞争与 `.xsession-errors` 互相覆盖。不带 `--real-home` 时保持独立测试沙箱目录 `profiles/<session_id>`。
- 在服务端本机可直接通过本地 Unix 套接字免证书管理会话：`xb-server create "工作台" --size 2560x1440 --desktop-profile light-eda --socket "$run/service.sock" --profiles "$profiles"`、`xb-server list --socket "$run/service.sock"`、`xb-server kill 工作台 --socket "$run/service.sock"`（或设置 `XBRIDGE_SOCKET` 省略 `--socket`），便于在集群登录机预建后台会话后再由 Windows 客户端接回。
- **SSH / LSF / Slurm 命令行 `DISPLAY=:<N>` 投屏接入**：用户会话守护进程（`xbridge-session@<UID>.service` 与 `xbridge.service`）不启用 `PrivateTmp` 挂载空间隔离，所有会话的 X11 Unix 域套接字统一注册在宿主机共享 `/tmp/.X11-unix/X<N>`（服务端 `Xvfb` 仍校验对端 `SO_PEERCRED` UID 与 `MIT-MAGIC-COOKIE-1`）。工程师通过 SSH 登录计算节点或在 LSF / Slurm 交互式作业中，查询当前桌面显示号（如 `xb-server list` 输出的 `:<N>`）后，可直接执行 `DISPLAY=:<N> virtuoso &` 或 `DISPLAY=:<N> xterm &` 将图形界面投放到持久运行的 X-Bridge 桌面中。
- `--pinyin` 为新会话启用 Fcitx5 离线拼音。服务端需有 `fcitx5`、`fcitx5-pinyin`、相应应用的输入法前端及中文字体。每个会话有独立的字典和总线。关闭云拼音和 Fcitx5 的剪贴板插件。
- `--pixels` 强制只发无损补图。`--audit` 为测试取整屏并逐像素核对，会影响性能。`--trace` 只接收合成记录，不能代替桌面。实验图形开关见[架构](architecture.md)。
- 每个新桌面的 `HOME`、Xauthority、运行目录、D-Bus 和桌面配置位于 `profiles/<session_id>` 下。会话不会读取原有桌面的自动启动项。应用仍享有所属 Linux UID 的权限，同 UID 下的多个桌面无操作系统级隔离。新 HOME 会影响应用配置、许可证搜索路径和文件保存位置。
- 关闭客户端仅断开，应用继续运行。注销会终止桌面及其应用，保留该 HOME 的文件。服务进程本身退出也会终止它管理的桌面。服务重启不能恢复原进程，可将 TLS 监听独立为第 4 节的入口以便维护。不要把持久目录放在临时文件系统中。

### 投屏、文件位置与迁移旧启动脚本

- 新建桌面与查看器的分辨率菜单提供常用预设，另有“超宽屏”（含 3440×1440、5120×1440 等）和“竖屏”（含 1440×2560 等）。连接后仅列出当前会话画布能容纳的预设。当前节点提供上限信息时，会先展示本次选择的画布上限。客户端按站点保存尺寸，新建时默认名称自动避开现有名称。点“结束会话”前核对账号、节点、分辨率和 ID，旧后端可能缺少账号或节点。
- 自定义 `xstartup` 应让最后一个程序在前台运行，例如 `exec xterm`。预检只检查入口，不执行脚本。创建时服务端观察自定义脚本约 3 秒，期间退出就拒绝创建。观察期之后退出仍会结束桌面。个人服务用 `journalctl --user -u xbridge`、系统实例用 `journalctl -u xbridge-session@$(id -u)` 查看原因。
- 在 Windows 按 **F8 → 连接状态**，或用同一账号执行 `xb-client <连接参数> info <ID>`。从 0.9.3 起，两端协商后，主控可查看节点、画布上限、显示号、X11 授权文件路径和收发目录。在同一个节点上用同一账号设置 `DISPLAY` 和 `XAUTHORITY` 即可投屏。示例为 `DISPLAY=:7 XAUTHORITY="/实际路径/.run/Xauthority" xterm`。显示号和路径每个桌面不同。
- 系统包的托管服务默认使用真实主目录，收件目录为 `~/X-Bridge/Inbox`。上面的便携示例默认使用 `~/.local/share/xbridge/desktops/<ID>/X-Bridge/Inbox`。发给 Windows 的文件放在同级 `Outbox`。独立桌面的文件在注销后仍保留。
- X-Bridge 不自动导入 `~/.vnc/xstartup`、`~/.config/tigervnc/xstartup` 或 `~/.xinitrc`。先检查旧脚本依赖及环境，再显式指定 `--xstartup /绝对路径`。也可将审阅过的副本保存到 `~/.config/xbridge/xstartup`（真实主目录模式）或 `"$profiles/xstartup"`（独立模式），设为可执行并限制写权限，例如 `chmod 700`。保留正确的解释器首行，最后以前台命令接管，例如 `exec xterm`。只有 `xterm &` 时脚本会立即退出，服务会拒绝这次创建。
- `check-runtime.sh --xstartup /绝对路径` 只检查入口，不执行脚本。启动失败可查前台标准错误、`journalctl --user -u xbridge` 或 `sudo journalctl -u xbridge-session@$(id -u)`。独立模式还可查 `"$profiles/<ID>/.run/session.log"`。如果只需检查公共依赖，可运行 `./check-runtime.sh --basic`。

## 2. Windows 端

打开 `xb-viewer.exe`，选择原生直连或 SSH，填入服务器地址或 SSH 别名，点“加载会话”。双击已有会话即可接回，也可在右下角“新建远程桌面”卡片填入名称、按会话选择桌面环境规格（默认跟随服务端，或选择节点发布的 XFCE / MATE / GNOME / 轻量 EDA 环境 / 终端等规格）与目标计算节点（多节点集群下可直接指定在某台节点上新建会话），并选择初始分辨率（默认使用服务端尺寸，或选匹配本机屏幕、1080p、2K、4K）后点“新建并连接”。忙碌的桌面不会抢占。关闭查看窗口会回到列表，点击“注销会话”需再次确认。界面随系统语言选择中英文，也可用 `XBRIDGE_LANG=zh` 或 `en`。缺少中文字体时回退为英文。

桌面打开后，可回到启动器刷新列表或连接另一个桌面。关闭启动器会保留已打开的查看器。多个查看器共用一个启动器时，只有最近激活的查看器参与剪贴板自动同步。

自动模式会在虚拟机和 RDP 会话中尝试硬件 Direct3D 11。无法使用硬件加速时会自动改用 GDI。“会话 → 连接状态”显示实际使用的呈现器，使用 GDI 时还会显示绘制次数、失败次数与启动时的窗口采样结果。

本节按当前源码构建的界面说明。使用默认凭据时，可直接查看连接区的就绪提示。要更换证书目录、指定 SSH 配置和跳板或调整性能预设，展开“高级设置”。凭据文件就绪后仍需通过服务器认证。

**下次再连**　启动器记住上一次使用的连接。在“最近连接”中切换服务器后，点“加载会话”重新认证，即可看到当前可用的桌面。切换时清空上一个服务器的会话列表。即使换了电脑，只要能以同一身份接入原用户服务，也能找到仍在运行的桌面。

启动器在 `%LOCALAPPDATA%\X-Bridge\connection.json` 保留至多八项连接记录，按入口、主机、配置路径和跳板区分。每项分别保存画面流水、文件限速、本地渲染方式和上次选中的会话 ID。可以读取旧版的两个连接页。旧记录中已有的帧数继续生效，缺少渲染设置时默认局部重绘。记录中没有证书内容、私钥、口令或桌面画面。选择“清空最近连接…”并确认，只清除本机这些记录，凭据文件和远端会话都保留。

原生直连支持账号口令登录（临时登录或勾选“记住并配对此电脑”自动生成并配对设备证书），也支持从 `%USERPROFILE%\.xbridge` 或其他受保护目录加载手动签发的 `ca.pem`、`client.pem`、`client.key`。输入 `host.example:14500` 或带方括号的 IPv6 地址，没有 SSH 依赖。

鼠标第 4、5 个实体键（Windows XBUTTON1 和 XBUTTON2）转发为 X11 Button8 和 Button9，供远端应用处理后退和前进。垂直滚轮保留 Button4 和 Button5，水平滚轮对应 Button6 和 Button7。关闭窗口或失去焦点时释放远端按键。鼠标驱动若将侧键改成键盘宏，查看器接收到的是该宏发出的键盘事件。

0.3.0 的服务端默认给同方向的相邻滚轮按下保留至少 4 ms 间隔，降低网络集中送达时应用合并缩放动作的概率。连续快速滚动可能增加后续输入的等待。在 `serve` 的 Xvfb 参数中加 `--wheel-gap-ms 0` 可关闭，允许范围 0–8。这个选项不改变滚动方向、步数或侧键映射。

0.2.0 起，查看器默认通过同一主连接独立发送键鼠事件，不必等正在接收的大图结束。只在排查问题时，可在本次启动的环境里设置 `XBRIDGE_INPUT=inline` 恢复跟随 Poll 的发送方式。两个程序需使用同一版本。

**性能预设**　新连接默认使用“自动均衡”。展开“高级设置”后，可在性能菜单切换整套预设，也可单独调整画面流水、文件限速和本地渲染方式。帧数表示最多同时等待确认的回复数。更深的流水在高延迟下有助于保持更新，也可能增加流量和排队时间。

| 预设 | 画面流水 | 文件限速 | 本地重绘 |
|---|---|---|---|
| 自动均衡 | 6 帧 | 默认 | 局部 |
| 弱网 / 跨城办公 | 4 帧 | 6 Mbps | 局部 |
| 局域网高刷 | 8 帧 | 默认 | 局部 |
| 保守兼容 | 单帧 | 默认 | 整屏 |

启动器可用进程环境变量 `XBRIDGE_WINDOW=1` 临时覆盖已保存的选择。命令行直达桌面时，`--window` 优先于 `XBRIDGE_WINDOW`，取值 1–8。都未设置时默认 6 帧。使用 `XBRIDGE_INPUT=inline` 时默认单帧，显式指定大于 1 的值会报错。流水发送时查看器请求的采样间隔为 16 ms。静止时仍有无变化回复。服务端启动 `serve` 时可另加 `--idle-wake`，试用在静止后由画面变化或输入唤醒采样。此选项只对流水发送生效。

**自适应窗口与拥塞控制**　从 `v1.0.0-preview`（`XBR2`）起，当客户端使用 3 至 8 帧流水时，BBR 风格 RTT 膨胀自适应窗口**默认开启**（保留 `--adaptive-window` 参数以兼容既有脚本）。服务端会按实际回执与 38 字节回执中的微秒时间戳临时调整在途帧数，客户端设置仍是上限。低带宽或高抖动下，边长 ≥ 128 px 的更新可先下发 `PreviewPatch` 半分辨率预览，并在 80 ms 后通过防饿死定时器无损收敛。大面积平移和斜向拖动可另试 `--scroll`，它会增加服务端的像素比较。

**原生直连**　`xb-server serve --listen`、`node` 和 `ingress` 默认同端口接受 TCP/TLS 与 QUIC/UDP。UDP 绑定失败时记录警告，TCP 继续可用。`--no-quic` 仅启用 TCP，`--quic` 要求两种监听都成功。对外提供 QUIC 需要单独允许 UDP，网关默认使用 14500 端口。无需为只走 SSH 或 Unix 套接字的服务增加监听。

Windows 启动器直接填主机名，默认先探测 QUIC。DNS 解析后最多等待 500 ms 获取 QUIC 握手参数，UDP 不通时用相同的身份与信任配置连接 TCP/TLS。收到握手参数后沿用正常握手时限。证书、指纹、协议或登录校验失败会报错。切换到 TCP 不会再发一次密码或二次验证码。原生直连页可以直接选择自动优先 QUIC、强制 QUIC 或仅 TCP，选项与「高级设置 → 性能 → 原生传输协议」同步。也可直接输入 `tcp://`、`quic://` 或 `auto://` 地址。查看器顶部胶囊和「会话 → 连接信息」显示当前连接实际使用的协议，重连后同步更新。选择影响新连接和重新拨号，已打开的连接保持现状。

命令行使用 `xb-client --auto HOST[:PORT]` 自动探测，`--tls HOST[:PORT]` 固定 TCP，`--quic HOST[:PORT]` 固定 QUIC。`whoami` 返回 `transport`。网关与用户服务共同支持预览转发时，QUIC 能取消已过时的预览。旧后端保留可靠帧。集群还可显式指定 `--peer-node NAME=quic://...`。详见 [QUIC 指南](../crates/transport/QUIC.md)。

**VirtualGL**　`/etc/xbridge/profiles.d/*.conf` 支持 `opengl=auto|vgl|software` 按会话启用 VirtualGL GPU 加速或强制软件 GLX。

使用 `--profile eda` 或同时开启 `--idle-wake` 和 `--adaptive-window` 时，查看器可在左键拖动期间临时加快画面更新。客户端需使用 4–8 帧流水和默认 16 ms 采样间隔。服务端检测到窗口搬移或较大范围的像素平移，且传输有余量时，采样间隔可缩短到 8 ms。松手、停止移动或传输积压后恢复常规节奏。实际更新速度取决于应用绘制、链路和本机显示。此优化可用于启用或禁用 X Server Composite 扩展的桌面。

**拖动与 Composite**　默认保留 X Server 的 Composite 扩展。使用 `--profile eda` 或同时开启 `--layers` 和 `--scroll` 时，服务端会从本机窗口树获取顶层窗口的位移。对重定向的窗口只记录身份和几何信息，跳过子树和裁剪区域。即使窗口没有独立标题栏，也可以用这个位移尝试复用画面。缺少窗口信息时还可尝试同帧复制和上次位移。转向后若原位移解释不了画面变化，服务端会重新搜索或发送补图。每个复制区域都与当前可见画面逐字节核对。

对只运行传统 X11 应用的桌面，可在对应的 `/etc/xbridge/profiles.d/*.conf` 设置 `composite=off`，再按该规格新建桌面。服务端只给这个桌面的 Xvfb 增加 `-extension COMPOSITE`。GNOME 或需要透明窗口、客户端装饰的 GTK 应用建议保持 `composite=on`。省略该项也默认开启。此设置不会改变已有桌面，也不会修改窗口管理器的合成设置。

### 如何选择试用设置

服务端参数加在上面 `xb-server serve` 命令末尾。同一个服务的两种入口共用服务端图形选项。客户端从“自动均衡”开始即可。如需对照排查画面问题，可切换到“保守兼容”。

| 场景 | 服务端可试 | 查看器可试 |
|---|---|---|
| 首次接入或排查画面差异 | 保持默认，必要时单独用 `--pixels` 取得纯像素对照 | 单帧、完整重绘 |
| 通用 EDA 与多窗口桌面（推荐组合） | `--profile eda`（一键启用四路图形复用、跨帧掩码、残余图像缓存、平移、XEDA、自适应压缩与唤醒） | 六帧、局部重绘，优先 1∶1 |
| 经常拖动带遮挡的大窗口 | `--split --layers --idle-wake`，输入频繁时可加 `--merge-moves` | 六帧、局部重绘，优先 1∶1 |
| 密集版图平移、滚动网页 | `--pixmaps --masks --raster --xeda --delta --scroll --image-cache --idle-wake` | 六帧、局部重绘 |
| 带宽波动、跨网跳板或长队列 | 在试用配置上加 `--adaptive-window --compression auto`，同时传文件可设文件限速 | 六至八帧，比较恢复时的画面年龄和松键 |

当输入速度高于画面采样速度时，同一窗口可能在一次采样里被搬动多次。服务端的 `--merge-moves` 可[合并同一帧的重复复制](architecture.md#同一帧内连续移动)，减少查看器的内存搬运量。默认关闭，不与 `--pixels` 同用。若每帧只有一次窗口位移，或移动的是应用窗口内部的版图，通常无此收益。可用 `xb-server serve --help` 核对当前构建是否有此选项。

组合选项增加 CPU 与缓存使用。图形问题应先保留相同应用、显示尺寸和操作记录，逐项对照。切换服务端启动参数需要重启该服务，运行中的桌面会受影响。建议在独立试验服务上验证。

用 `xb-viewer.exe --open 会话ID` 加上相同的连接参数直达桌面时，可另加 `--presentation-log 新文件.csv`，以本地单调时钟记录收帧、解码、应用、确认和本地绘制的时间点，单位为微秒。文件必须不存在，默认不记录。绘制记录的 `presenter` 列标明实际使用的 `gdi` 或 `d3d11`。日志包含帧号、消息字节数、计时和绘制像素数，不保存按键或像素内容。最多暂存 65,536 条记录，超出时在末行记录跳过数量，正常关闭时才写入。这项诊断不能测得显示器的物理刷新时间。

**本地重绘**　局部重绘支持原始尺寸和缩放显示。缩放时会一并更新变化区域周围参与滤波的像素，切换尺寸时会重新绘制整个画面。启动前设置 `XBRIDGE_PAINT=full` 或 `XBRIDGE_PAINT=dirty` 可覆盖启动器保存的初始选择。连接后，在“显示 → 高级显示选项”勾选或取消“局部脏区重绘”立即切换。切换只影响本次查看的本地绘制，不改变远端分辨率或像素精度。

### 查看器操作

**指定显示器组合**　0.9.5 起，窗口“显示”菜单与 F8 提供“指定显示器组合”。菜单按本机空间位置列出最多 16 块屏幕，标明序号、主屏、像素尺寸和起点坐标。窗口模式下选择第一块屏幕后，再次打开菜单可勾选更多屏幕。从单屏或跨所有显示器进入时，以原有屏幕为起点增减选择。取消最后一块会恢复原窗口。组合仅对当前查看窗口生效。

所选屏幕使用系统物理坐标。非相邻、错位或高度不同的屏幕之间可能留下空隙，对应部分的远端画面会被裁掉，未选显示器仍可用于本机工作。建议选择连续、对齐的屏幕。按 F8 可以切回单屏。拔掉某一块时保留仍可用的选择，全部断开时改用可用屏幕。若无法定位或裁剪，退回窗口模式。屏幕组合不改变会话画布上限。

在 Wine 10 的 X11 环境中，跨屏全屏窗口可能只显示在一块屏上，从 XRandR 直接关闭输出时还可能收不到显示器变更通知。出现这种情况时按 F8 退回窗口模式。部署 Windows 客户端时请在实际显示器布局上检查组合、缩放和热插拔。

窗口顶部的“会话”提供“发送按键”子菜单、“连接状态…”和“断开并保留桌面”（协同旁路连接另有“仅查看（只读）”/“协同键鼠控制”切换）。“传输”集中处理自动剪贴板同步、手动取回/发送剪贴板文本、文件和限速。“显示”菜单中有两组独立选择，每组只有一项打勾。

- **窗口形态**　选择窗口模式、当前显示器全屏或跨所有显示器。切换时保留画面适配方式。例如选择 125% 后进入全屏，画面仍按 125% 显示。
- **画面适配**　默认“自动缩放（适应窗口）”，按原宽高比显示整个桌面。“不缩放”按 100% 显示原始像素。“指定缩放比例”可选 50%、75%、125%、150% 或 200%。200% 时每个远端像素占本机 2 × 2 像素。固定比例下，画面超出窗口的方向可用滚动条平移，未铺满的方向居中留黑边。

**远端尺寸自动跟随窗口** 属于第二组，默认关闭。启用后，查看器请求远端桌面适应当前窗口，后续窗口调整停稳 350 ms 后再次请求。关闭跟随会回到自动缩放。选择任一本地缩放方式也会关闭跟随，本地缩放本身不会改变远端分辨率。

**更改远端分辨率**　“匹配当前窗口”会退出跟随，切回自动缩放并按当前客户区大小调整远端桌面一次。也可直接选择 1280 × 800、1920 × 1080、2560 × 1440 或 3840 × 2160。选择预设尺寸会关闭跟随，保留已选的固定缩放比例。

**唯一本地热键 `F8`**　0.9.0 起查看器只保留 **`F8`** 一个本地热键，其余按键（包括所有 `Ctrl+Alt+*` 组合）原样发往远端，避免与 Linux 桌面、EDA 工具、Emacs 以及嵌套 VNC / 远程桌面的快捷键冲突。早期版本的 11 个 `Ctrl+Alt+字母/数字` 快捷键已全部移除，对应功能统一放在菜单中。右 Alt 仍作为 AltGr 发送。

| 按键 | 用法 |
|---|---|
| F8 | 在窗口或全屏模式下呼出查看器快捷菜单：仅查看 / 协同键鼠（协同连接）、退出全屏 / 全屏 / 跨所有显示器、“发送按键”、“显示”、“传输与剪贴板”、“连接状态…”和“断开并保留桌面”。全屏时由低层键盘钩子截获，不会发往远端 |
| 发送按键 → 发送 F8 | 需要远端应用收到 F8 时使用 |
| 发送按键 → Alt + Tab / Alt + F4 / Super / Windows 键 / Ctrl + Alt + Del / PrintScreen | 向远端发送 Windows 本机会拦截的系统组合键 |
| 发送按键 → 切换远端输入法 | 向远端发送 Ctrl+Space。使用 `--pinyin` 时切换 Fcitx5 拼音，输入拼音并按空格选词，无需改动剪贴板 |
| Alt+F4 | 仅在**窗口模式**下关闭查看窗口（断开并保留桌面）。全屏时转发给远端，关闭远端当前窗口 |

**全屏系统键转发**　全屏且查看窗口位于前台、没有打开模态对话框时，查看器安装 `WH_KEYBOARD_LL` 低层键盘钩子，把 `Alt+Tab`、左右 `Win`、`Alt+F4`、`Alt+Esc` / `Ctrl+Esc` 直接转发给远端桌面，不再切换或关闭本机窗口。退出全屏、失去焦点或打开对话框时停止拦截，并释放已发往远端的按键。钩子由 RAII 句柄管理，回调经 `catch_unwind` 保护。

**顶部胶囊工具条（Capsule）**　全屏时将鼠标移到屏幕顶边，会出现浮动胶囊工具条，提供同一组菜单和“退出全屏”，移开鼠标后自动收起。胶囊可沿顶边**水平拖动**，避开远端应用的标签栏或菜单。空闲时自动收窄为细条，减少遮挡。传文件时工具条保持显示进度，可直接点“取消”。

**断线检测与自动重连**　实时连接连续 6 秒没有收到任何画面、Idle 心跳或回执，即判定对端或网络路径失效（服务端空闲时约每 128 ms 发一次心跳）。查看器保留最后一帧画面，提示“连接中断 — 正在自动重连（第 n/8 次）…”，按 0.5、1、2、4、6、8、10、12 秒指数退避重新认证并接回原会话。若同一账户已在另一台设备上接回该会话（同主人接管，epoch 更大），本端主动让出，不再争抢。会话已注销、认证失败、角色禁止或版本不兼容时立即停止重试。

**断开、注销与启动器**　关闭查看窗口或选择“断开并保留桌面”只断开连接，应用继续运行。在远端桌面内注销、桌面进程退出或会话被终止时，服务端发送 `Control::Complete`，查看器回复 `Detach` 后干净关闭窗口，不进入自动重连。启动器会话列表中的“注销会话”需再次确认后终止桌面。会话正被其他查看器使用时，启动器提供“结束”（Terminate）按钮，确认后强制断开所有接入画面并关闭桌面及应用。仍有查看窗口打开时，关闭启动器只会隐藏到后台，等所有查看器退出后再结束进程。

**数据出口策略（DLP）提示**　0.9 查看器连接后通过 `QueryPolicy` 获取服务端生效策略：被禁止方向的“自动同步剪贴板”、“取回远端剪贴板文本”、“发送本机剪贴板文本”、“发送文件到远端 Inbox（可多选）…”、“发送整个文件夹到 Inbox…”、“浏览、批量保存与管理文件…”、“从远端 Outbox 保存…”菜单项置灰，“连接状态…”对话框中显示“安全策略 (DLP)”一行。策略配置见第 6 节。

**自动双向剪贴板与 X11 `PRIMARY` 选区同步**　0.7.0 起连接期间默认开启双向 UTF-8 文本剪贴板自动同步（单次上限 1 MiB，自动执行 Windows `CRLF` 与 Linux `LF` 换行转换），同时桥接 Linux X11 `CLIPBOARD` 与 **`PRIMARY` 选区**：在远端 `xterm`、Cadence Virtuoso CIW、`gvim` 等 EDA 工具中用鼠标拖选高亮文本即可直接回到 Windows 粘贴；在 Windows 复制文本后也可直接在远端窗口点击**鼠标中键**（或按 `Ctrl+V` / `Shift+Insert`）粘贴。接收时若本机刚复制了更新内容，保留本机新内容。需要手动同步时，使用“传输 → 取回远端剪贴板文本 / 发送本机剪贴板文本”。协同旁路（Shadow）连接不访问宿主剪贴板与文件通道。

**文件限速**　在启动器的性能菜单里选择“自定义文件传输限速”，可按连接保存。连接期间也能在“传输 → 文件传输限速”修改当前会话的选择，勾选项从下一次上传或下载开始生效。正在传输的文件沿用发起时的上限，启动器记录保持不变。若传文件时鼠标操作明显变慢，例如在 8 Mbit/s 链路上，可先选 6 Mbps 给交互留出余量。远程桌面、其他进程和协议开销也会占用链路。上限按单个文件计算。

命令行在子命令前指定 `--file-mbps 6`，也可设进程环境变量 `XBRIDGE_FILE_MBPS=6`。两者接受整数 0–65535，0 明确取消限速。选择“默认”时跟随环境变量，未设置时不限速。启动时，明确选择的连接设置或命令行参数优先于环境变量。设置不影响剪贴板、画面或键鼠。

单文件上限 8 GiB。单文件菜单仅列出 Outbox 中当前用户拥有的合格普通文件。自 0.9.4 起，两端支持按文件名排序，分包取回目录。Windows 超过 16 项可翻页或搜索，搜索覆盖已取回的所有页。一次最多扫描 16,384 个目录项，含不合格项。若达到上限或服务端较旧，菜单将明确提示，并提供按完整文件名下载的入口。`xb-client files <ID>` 的 JSON 字段 `complete` 分别以 `true`、`false`、`null` 表示完整、达到扫描上限、旧协议无法确认。旧客户端连接新版服务器时，目录超过旧格式的限制会收到拒绝。已知文件名可使用 `xb-client <连接参数> receive <ID> <文件名> --out <新路径>`。

请使用跨平台合法文件名，避免隐藏文件、软链接、硬链接和特殊文件。双方均拒绝覆盖。Windows 下载目录在 NTFS 上用硬链接原子发布；FAT32、exFAT 和 SMB 共享等不支持硬链接的位置自动改用独占创建（`CREATE_NEW`）后复制，同样不会覆盖已有文件。

### 断点续传

同一桌面中，上传或下载中断、手动取消后，重新选择**同一个文件和同一个目标位置**。命令行可重复原来的单文件 `send` 或 `receive` 命令。客户端、网关和桌面后端均支持续传时自动校验已有内容，只传剩余部分。若内容不符或残片比当前源文件更长，则从头传。遇到旧端时使用原传输方式。连接恢复后需用户重新选择文件，客户端不会自行启动传输。

- **批量与目录**　只重选尚未完成的顶层项目。未完成的文件夹应从原来的顶层文件夹重新选择，目录结构会重新建立，其中断开的文件可复用已传部分。同名成品不会被覆盖。若在最后确认时掉线，先检查目标是否已经保存。
- **进度与核对**　校验通过后，进度条从已确认的位置继续。查看器完成提示显示复用量。命令行结果中 `bytes` 表示完整大小，`resumed_bytes` 为复用量，`transferred_bytes` 为本次传输的文件内容字节数。批量结果按文件累加。
- **残片与空间**　未传完的内容保留在接收端顶层目标目录的 `.xbridge-*.resume` 文件中，上传时在远端 Inbox，下载时在本机保存目录。完成后自动移除。放弃续传时，可在没有传输进行时删除对应残片。下载重试会将通过校验的内容复制到新临时文件，校验阶段需额外预留一份残片的空间。

### 批量收发与文件夹

批量和目录操作要求客户端、沿途网关及桌面后端均支持 0.9.5。升级网关后保留的旧桌面可继续使用原单文件收发。若工作尚未保存，请保留旧桌面，另建一个新版桌面使用新功能。

- **发送文件**　在查看器“传输”中选择“发送文件到远端 Inbox（可多选）…”，用 Ctrl 或 Shift 多选同一位置的文件。要保留目录结构，选择“发送整个文件夹到 Inbox…”，通过“浏览”选择文件夹或粘贴完整本机路径。
- **取回文件**　选“浏览、批量保存与管理文件…”，双击文件夹进入下一级。可搜索当前目录、刷新、返回上一级、Ctrl / Shift 多选或全选当前筛选结果。选择一个文件夹并点“保存所选”会连同其内容保存。请选择已有的本机目录。原单文件入口仍可另存为新文件名。
- **完成与取消**　一个批次沿用开始时的限速和方向策略。按顶层项目顺序处理，逐文件传输，保留空目录。每个顶层文件夹在其内容全部收到后才提交。同名冲突、不可传输的子项或取消会停止该批次，已提交的项目保留。不会合并、覆盖或删除已有目标。中断后先确认两端已完成的项目，再选余项重试。
- **范围**　仅处理 Inbox 与 Outbox，最多 32 层目录，每批最多 16,384 个项目（含子目录），单文件最多 8 GiB。每次目录扫描最多检查 16,384 个条目。隐藏名、特殊文件、链接、不可移植名称或同层仅大小写不同的名称可能阻止整目录传输。目录列表不完整时可选择已列出的文件，递归取回不完整目录时会停止。只传文件内容和目录结构，不复制权限、时间戳或扩展属性。

### 远端文件管理

在查看器中打开“传输 → 浏览、批量保存与管理文件 → 管理远端文件”。默认管理当前 Outbox 目录。点击右上方的 Inbox 或 Outbox 切换到相应根目录。此功能要求客户端、网关和桌面服务均支持文件管理，且网关和桌面均允许双向传输。协助连接不能使用。

- **重命名**　选中一个文件或目录，点击“重命名”，直接输入新名称。只改当前项目的名称。
- **移动**　点击“移动”，双击进入目标文件夹，或点“上一级”，再点“移到这里”。只能移到同一个交换区的已有目录。重命名和移动均拒绝覆盖同名目标。
- **删除**　确认框默认选择取消。确认后会永久删除，文件夹包含其中的全部内容。请先停下仍在写入这些文件的应用。递归删除会在开始前检查整个目录，遇到链接、隐藏文件、不支持的项目或超过深度和数量上限会拒绝。执行期间发生并发改动、权限变化或断线，目录可能只删除了一部分。重新查看目录再决定是否重试。
- **结果核对**　客户端会核对选中项目的版本。列表过期、操作中断或未收到回执时请刷新目录，客户端不会自动重试修改操作。若升级后保留了旧版会话进程，保存工作并切换到新版服务后再使用管理功能。

### 命令行

服务器返回的 ID 为 32 位十六进制字符串。`observe` 适合无界面检查，`attach --verify` 仅供录制轨迹使用。剪贴板、文件和改尺寸命令在执行期间会取得独占控制权，若已有查看器连接，请直接用窗口菜单。注销前通过 `info` 读取最新 epoch。

~~~bash
target/release/xb-client --tls host.example:14500 --ca ca.pem --cert client.pem --key client.key list
target/release/xb-client --ssh workstation catalog
target/release/xb-client --ssh workstation create "项目 A" --size 1920x1080 --desktop-profile light-eda
target/release/xb-client --ssh workstation resize "$id" 2560x1440
target/release/xb-client --ssh workstation clipboard-set "$id" local.txt
target/release/xb-client --ssh workstation clipboard-get "$id" --out remote.txt
target/release/xb-client --ssh workstation send "$id" layout.txt
target/release/xb-client --ssh workstation files "$id"
# 0.9.5 多项发送，查看根目录和子目录，将所选项目保存到已有目录
target/release/xb-client --ssh workstation send "$id" notes.txt runs/
target/release/xb-client --ssh workstation files "$id" --directory .
target/release/xb-client --ssh workstation files "$id" --directory results/tt
target/release/xb-client --ssh workstation receive "$id" --from results/tt wave.csv logs --into ./saved
target/release/xb-client --ssh workstation receive "$id" result.txt --out new-result.txt
# 管理现有项目。默认使用 Outbox，添加 --inbox 可改用 Inbox。点号表示根目录。
target/release/xb-client --ssh workstation files "$id" --inbox --directory .
target/release/xb-client --ssh workstation rename "$id" results/tt/wave.csv wave-final.csv
target/release/xb-client --ssh workstation move "$id" results/tt/wave-final.csv .
# 仅在确认不再需要相应文件或目录后执行。非空目录必须显式追加 --recursive。
# target/release/xb-client --ssh workstation delete "$id" old.log --yes
# target/release/xb-client --ssh workstation delete "$id" old-run --inbox --yes --recursive
target/release/xb-client --ssh workstation info "$id"
target/release/xb-client --ssh workstation observe "$id" --ticks 20
target/release/xb-client --ssh workstation terminate "$id" --epoch "$epoch"
target/release/xb-client --tls host.example:14500 --ca ca.pem --cert client.pem --key client.key devices
target/release/xb-client --tls host.example:14500 --ca ca.pem --cert client.pem --key client.key revoke-device "$fingerprint"
~~~

`devices` 列出该账户已配对的设备证书（指纹和标签），`revoke-device` 按指纹吊销其中一台。吊销立即生效，服务端热加载 `authorized_clients/` 后，被吊销的证书不能再建立双向 TLS 连接，需要重新登录配对。服务端与客户端都需 0.8.0 及以上（`FEAT_DEVICE_MGMT`）。

## 3. SSH 子系统和两种客户端

目标 SSH 服务器需要管理员配置固定的 `xbridge` 子系统。在用户模式下指定上文服务套接字的实际绝对路径，下面路径仅示意。系统模式可省略 `--socket`，届时由入口按实际 UID 查找 `/run/xbridge-<UID>/service.sock`。不将用户输入拼入远端命令。命令和文件必须由管理员按实际安装位置配置。

~~~text
Subsystem xbridge /opt/xbridge/xb-server gateway --socket /run/user/1000/xbridge/service.sock
~~~

**内置 SSH** 使用 Rust 和 russh，无需安装系统 OpenSSH。支持以下几种登录方式：

- **交互式口令登录**：直接填写服务器、端口和 NIS/LDAP 账户，按提示输入口令，不需要预先准备任何文件。
- **多轮 `keyboard-interactive`**：服务器的 PAM 要求口令之后再输入 OTP、Duo 选项等时，查看器逐轮弹出提示（按服务器要求决定是否回显），命令行在终端提示。
- **主机密钥核验**：首次连接时显示目标主机公钥的 SHA-256 指纹，核对后信任（TOFU），之后指纹变化即拒绝连接。也可在 JSON 配置中预置主机公钥。
- **私钥登录**：支持 OpenSSH 格式的 Ed25519 身份文件。有口令保护的私钥会提示输入口令，口令只在本次连接的内存中使用。
- **静态 JSON 配置**：选择可信的 JSON 配置文件，在界面填别名和可选跳板别名。私钥路径和每一跳单独核实的主机公钥路径可相对于该 JSON。

请按用户限制配置和私钥文件的访问权限。需要密钥代理等能力时可用系统 OpenSSH。

~~~json
[
  {"alias":"workstation","host":"workstation.example","port":22,"user":"alice",
   "identity":"id_ed25519","host_key":"desk.pub"},
  {"alias":"jump","host":"jump.example","port":22,"user":"alice",
   "identity":"jump_identity","host_key":"jump.pub"}
]
~~~

~~~bash
target/release/xb-client --ssh workstation --ssh-profile profile.json --jump jump list
~~~

**系统 OpenSSH** 使用系统默认配置或选择普通 SSH 配置文件。界面选择扩展名为 `.json` 的文件会启用内置模式。只使用受信的本地配置文件。先为目标、跳板分别配置正确的 known_hosts 和非交互凭证。在跳板配置中明确启用严格校验。跳板只需要到目标的 TCP 转发。客户端用 `-G` 预检跳板的有效配置，选择跳板时使用别名，端口和账号在文件中填写。

~~~text
Host workstation
    HostName workstation.example
    User alice
Host jump
    HostName jump.example
    User alice
Host *
    BatchMode yes
    StrictHostKeyChecking yes
    UpdateHostKeys no
    VerifyHostKeyDNS no
    ForwardAgent no
    ControlMaster no
    ControlPath none
~~~

~~~bash
target/release/xb-client --ssh workstation --ssh-config ./ssh_config --jump jump list
~~~

## 4. 常驻原生入口与多个账户

独立运行 `xb-server ingress`。它以一个专用普通账户运行，验证 TLS 1.3 和客户证书，按完整叶证书找到配置的一条路由。用户服务和入口通过 Linux 抽象 Unix 套接字通信，双方各自核验内核报告的对端 UID。入口和用户服务需在同一网络命名空间内。入口账户可访问其代理的用户服务，不能与普通桌面用户共用。用户独立 TLS 模式无需这一步。

[用户服务模板](../packaging/systemd/xbridge-session@.service) 的实例名是数字 UID，每个需要使用的账号启一个实例（`.deb` 包中由 `xbridge-activate.socket` 按需激活），启用 `PAMName=xbridge-session`（对应 `/etc/pam.d/xbridge-session` 的 `pam_nologin.so` + `common-account` + `common-session`，在维护期支持 `/etc/nologin` 拦截，并完整应用 `/etc/security/limits.conf` 资源限制、用户默认 `umask` 与 `systemd-logind` 会话，内置 `LimitNOFILE=524288` 保底，同时共享 `/tmp/.X11-unix` 以便 SSH `DISPLAY=:<N>` 投屏），并声明 `After=local-fs.target remote-fs.target systemd-user-sessions.service nss-user-lookup.target` 确保在 NFS `$HOME` 与 NIS/LDAP 就绪后启动。`.deb` 包中的 `/etc/xbridge/node.env` 遵循 Debian Policy §10.7.3 保持纯静态 conffile（升级绝不 `sed` 篡改：未指定 `--node-name` 时自动回退为系统主机名，`INGRESS_UID` 留空时由 `xb-session-serve` 自动解析 `xbridge-node` 系统账户 UID），`xbridge-node.service` 不持有 `SupplementaryGroups=shadow`，而是通过 `XB_PAM_SOCKET=/run/xbridge-pam/pam.sock` 调用独立特权隔离服务 `xbridge-pam.service` 执行 PAM 校验，并在 `ProtectSystem=strict` 下显式放行 `-/run/faillock` PAM 锁定计数、将认证审计日志写入 `journald`（`authpriv`）。[入口模板](../packaging/systemd/xbridge-ingress.service) 只启动一个实例（所有单元模板与脚本统一维护在 `packaging/assets/` 下）。在独立静态 `ingress` 模式的 `/etc/xbridge/ingress.env` 中填写 `INGRESS_UID=实际数字`。按实际环境配置模板中的账户、程序路径、证书、监听地址和端口。便携包的示例不会自动注册为系统服务。SSH 子系统使用 `/opt/xbridge/xb-server gateway`（或 `.deb` / `.rpm` 封装的 `/opt/xbridge/xb-gateway`，自动将无 `XDG_RUNTIME_DIR` 时的运行套接字与缓存放在节点本地 `/tmp/xbridge-run-<UID>` 和 `/var/tmp/xbridge-<UID>`，遇到不兼容的存活会话守护进程时直接报错而非重复拉起分脑进程），不依赖 TLS 入口进程。

`/etc/xbridge/routes.json` 示例中每条记录绑定一个受信客户端公开证书。路由和证书路径必须是绝对路径，文件归 root 或入口账户所有，不能允许组或其他用户写。目录也应由受信管理员维护。服务私钥仅对入口账户可读。同一证书不能映射两次。`channel` 默认值为 `default`，与用户服务的 `--channel` 相同。

~~~json
[
  {"uid":1000,"certificate":"/etc/xbridge/clients/alice.pem"},
  {"uid":1001,"certificate":"/etc/xbridge/clients/bob.pem"}
]
~~~

~~~bash
/opt/xbridge/xb-server ingress --listen 127.0.0.1:14500 \
  --ca /etc/xbridge/ca.pem --cert /etc/xbridge/server.pem \
  --key /etc/xbridge/server.key --routes /etc/xbridge/routes.json
~~~

更新路由及证书后需重启 `ingress`，已有 TLS 流会断开，用户服务维持会话。

### HPC 多节点集群与 NIS/LDAP 管理员协同网关（`xb-server node`）

在 NIS/LDAP 统一认证与共享 `$HOME` 的多服务器 HPC 环境中，可在各节点运行 `xb-server node` 作为统一 `14500` 端口入口（兼容保留上面的静态 `ingress`）：

~~~bash
target/release/xb-server node --listen 0.0.0.0:14500 --auto-tls \
  --password-auth pam --pam-service xbridge \
  --admin-group xbridge-admins --node-name cad01 \
  --advertise-endpoint cad01.hpc.internal:14500
~~~

- **多节点发现与点对点（P2P）直连**：各计算节点的用户服务仅在存在活跃桌面时于 `~/.config/xbridge/cluster/nodes/` 维护节点快照（空闲零会话时不产生 NFS 心跳写入），节点网关通过用户自有后端查询跨节点列表（兼容 `0700` 权限的共享 NFS `$HOME`）；客户端连接任意节点即可查看各台服务器上的会话并在新建桌面时指定目标节点，优先点对点直连目标节点，网络不直通时自动经当前网关 `RouteNode` 转发。
- **集群级桌面规格目录与前置环境钩子**：管理员可在 `/etc/xbridge/profiles.d/*.conf`（参考 `.deb` 内置 `light-eda.conf.example`）发布自定义桌面/EDA 工作台规格，并在 `/etc/xbridge/pre-session.d/*.sh`（参考 `00-site-env.sh.example`）统一注入站点 Environment Modules 与 EDA 许可证配置。
- **NIS/LDAP 管理员角色与管理员间硬隔离**：网关实时查询系统 NSS（`getent` / `id -Gn`）用户组。属于 `--admin-group` 的管理员可跨用户协助任意普通用户的桌面，但**技术底层硬性屏蔽并拒绝管理员查看或连接另一位管理员及 `root` 的桌面**，所有跨用户操作均输出 `AUDIT` 审计日志。
- **模式 1 协同同屏（Shadow / 远程协助）**：管理员协助或个人多设备同时打开同一桌面时，原用户不断线；支持在查看器“会话”菜单中实时切换“仅查看（只读）”与“协同键鼠控制”，并在被协助端窗口标题与全屏顶栏实时显示协助者身份提示。Shadow 连接禁止更改远端分辨率、终止会话或访问文件与剪贴板通道。

## 5. 预览包的安装、升级和移除

DEB 和 RPM 升级会保留正在运行的系统会话与个人桌面服务。重启网关后可以重新连接。新版可执行文件安装到磁盘后，已运行的会话进程仍使用旧代码。请等用户保存工作、退出桌面后再切换服务版本。卸载前也请先保存工作。卸载会停止当前系统服务和活跃的个人服务，保留用户数据和已有的 linger 设置。

0.2.0 增加独立输入消息，0.3.0 增加流水发送、无损平移补图、自适应帧压缩与跨帧掩码，0.4.0 增加服务端本机建会话与 `xstartup` 桌面环境配置、启动器分级预设与新建桌面规格卡片、全屏浮动工具条与正交缩放开关，0.5.0 增加 `--auto-tls` 免手动导证书、账号口令临时登录与多客户端热配对、SSH 一键自动配对 TLS、HPC 多节点会话发现与 NIS/LDAP 管理员模式 1 协同同屏，0.5.1 增加跨发行版原生 `Xsession` + 登录 Shell（含 `tcsh/csh`）桌面启动链、多用户按需会话激活、`Lanczos-2`/`Catmull-Rom` 高清缩放重采样与全屏悬浮胶囊窗亚像素抗锯齿渲染，0.6.0 增加每会话桌面规格目录（`/etc/xbridge/profiles.d/*.conf`）与客户端按会话选桌面环境及目标计算节点、集群全局前置环境钩子（`/etc/xbridge/pre-session.d/*.sh`）、完整 PAM 会话栈（`/etc/pam.d/xbridge-session` 继承 `limits.conf`/用户 `umask`/`logind` 并设 `LimitNOFILE=524288`）及共享 NFS `$HOME` 节点本地运行时隔离，0.7.0 增加 `F8` 查看器菜单与特殊按键快捷键、自动双向剪贴板与 X11 `PRIMARY` 中键选区同步、`7680×2160` 超宽/双 4K 像素容量、共享 `/tmp/.X11-unix` 支持 SSH `DISPLAY=:<N>` 投屏、完整无头 `Xvfb`/Mesa `llvmpipe` 运行时依赖声明及零停机 `.deb` 热升级，0.8.0 增加向后兼容能力位协商、独立 `xbridge-pam.service` 权限分离（移除 `xbridge-node.service` 的 `SupplementaryGroups=shadow`）、企业 LDAP/SSSD/AD 高 UID（`>= 100000` 等，排除 `65534` 与 `4294967295`）按需激活与并发线程池、已配对设备管理与吊销、独立 `packaging/assets/` 资源目录及基于 `SOURCE_DATE_EPOCH` 的可复现 `.deb` 构建，0.9.0 增加 glibc 2.28 通用 Linux 构建、纯 Python 可复现 `.rpm`（RHEL/Rocky/Alma 8–9、SLES）、XFCE 改为 `Recommends`、数据出口策略（DLP）与 SHA-256 JSON 审计日志、多轮 PAM 双因素登录、`F8` 唯一本地热键与全屏系统键转发、断线自动重连及内置 SSH 交互式口令/`keyboard-interactive` 登录，0.9.1 修正新网关接回 `0.6.0`/`0.7.0` 存量会话后端的握手兼容性、按需激活脚本兼容 Python 3.6+（含 EL8 `platform-python`）、加引号的 DLP 配置样例、`--max-size` 显式分辨率上限约束、GitHub 资产文件名统一 `.preview`（包内仍保留 `~preview`）及 `make release-packages` 干净目录四包一键构建验收。已在本机实测 `0.6.0–0.9.0` 与 `0.9.1` 客户端/服务端在 TLS、OpenSSH、内置 SSH、跳板上的双向列表，以及 `0.9.1` 网关接回在运行 `0.6.0–0.9.0` 桌面（保留桌面 ID、首帧、输入与两次附加）均通过。仍建议尽量成对更新 Linux 服务和 Windows 程序。新版握手会核对基础能力与消息上限。旧端可能只报连接提前关闭。同版不同预览构建也请手工核对 BUILD.txt 的源码摘要。

两个包分别供 Linux x86_64（glibc 2.28 及以上）和 Windows x64 使用。核对从可信渠道得到的发行包 SHA256SUMS，解压到独立目录，再核对两端 BUILD.txt 末行的源码摘要。包内 SHA256SUMS 可用于发现解压损坏，摘要本身不提供发布方身份认证。这是未签名的开发预览。

**用户独立运行**　在 Linux 解压目录用普通用户运行 `sha256sum -c SHA256SUMS` 和 `./check-runtime.sh`，再按第 1 节启动。预检要求 D-Bus、`xkbcomp` 和 XKB 的 `evdev` 键盘规则。默认同时解析 auto 桌面。可选组件缺失只提示，指定的入口不可用则失败。按实际选择准备桌面，例如 `--desktop xterm` 需要 xterm，内置 `light-eda` 需要 xfwm4 和一种终端（xfce4-terminal 或 xterm）。Windows 端解压后运行 `xb-viewer.exe`。无需写入系统安装目录。不要把私钥放在将来会替换的发行目录。只有管理员选择系统部署时，才需要放置程序、配置 systemd 模板、SSH 子系统和证书路由。

**构建通用包**　在装有 Zig 0.13.0、`cargo-zigbuild`、`meson`/`ninja` 与固定 `libmd-dev` 包的构建机上直接执行 `make release-packages`（或 `bash packaging/release.sh`）：脚本会先编译 `build/compat/bin`（通用 `glibc 2.28`）、`build/compat-el7/bin`（RHEL 7.9 专用 `glibc 2.17`，校验仅依赖 EL7.9 基础源动态库）与 `build/package-target` 下的 Windows x64 二进制，在输出目录下新建临时目录打包全部六件交付物，写入与 GitHub Release 下载名一致的统一六行 `SHA256SUMS`，完成两个 RPM 的 `rpm.py --verify` 与 `tests/packaged.py` 验收（含两套 Linux 二进制的 Wine `launcher.py` 实跑；`make release-packages-full` 附加 `--full`）后，仅通过 `os.replace` 替换本版的七个文件（`SHA256SUMS` 最后更新），保留输出目录中的其他历史版本与无关文件。

**安装目录校验**　从 0.9.2 起，DEB 和 RPM 安装后可执行 `(cd /opt/xbridge && sha256sum -c SHA256SUMS)`。该清单按安装内容生成，覆盖此目录内除清单自身以外的文件，包括五个辅助程序和 `systemd/` 下的两个示例。系统服务单元另装在 `/usr/lib/systemd/`，配置在 `/etc/`，两者由包管理器管理。0.9.1 安装包沿用了便携包清单，按安装目录校验会报两个模板缺失，请用下载页的清单校验原始包。

**复现构建**　0.9.2 起，构建脚本在编译前固定一次 `SOURCE_DATE_EPOCH` 并写入各包各自的 `BUILD.txt`。Windows 程序的 PE 文件头时间戳固定为 0，避免复用编译缓存时混入前次构建时间；1.1.2 起 Windows ZIP 内条目时间戳也由 `SOURCE_DATE_EPOCH`（UTC）确定性推导，不再固定为 `2026-12-24`。优先使用显式设置的 Unix 秒数，默认取当前 Git 提交时间，解压的无 Git 源码树默认取 0。复现时使用同一提交、相同工具链和打包依赖，将记录的值作为环境变量传给 `make release-packages`。0.9.1 沿用了最后一次代码提交的时间，之后还有一次文档提交。复现该版时，在 `v0.9.1-preview` 源码树运行 `SOURCE_DATE_EPOCH=1798367252 make release-packages`。单独从新版 Linux 便携包重打 DEB 或 RPM 时，未显式指定时间则沿用包内记录。

**RHEL / Rocky / AlmaLinux 8–9 与 SLES 的 `.rpm` 安装**　`sudo dnf install ./xbridge-1.3.0-1.el8.x86_64.rpm`（RHEL / CentOS 7.9 专用版使用 `sudo yum install ./xbridge-1.3.0-1.el7_9.x86_64.rpm`；SLES：`sudo zypper install ./xbridge-*.rpm`；自 `v1.3.0` 正式版起包名与内部 `VERSION` 均为 `1.3.0`，可直接从 `<= 1.2.0~preview` 升级）。依赖 `glibc >= 2.28`、`pam`、`shadow-utils`、`systemd`、`openssh-clients`、`xorg-x11-xauth`、`xorg-x11-xkb-utils`、`xorg-x11-server-utils`、`xkeyboard-config`、`libXfont2`、`mesa-libGL`、`mesa-dri-drivers`、`pixman`、`libXau`、`libXdmcp`、`freetype`、`libfontenc`、`libzstd`、`bzip2-libs`、`libpng`、`/usr/bin/dbus-run-session`、提供 `libbrotlidec.so.1` 的包（EL 上为 `brotli`）和 `/usr/bin/python3`（按需激活脚本 `xb-activate-daemon` 兼容 Python 3.6+，含 EL8 `platform-python`）；XFCE（`xfce4-session`、`xfwm4`、`xfce4-panel`、`xfce4-terminal`、`xterm`）仅为 `Recommends`，EL 上需先启用 EPEL，或改用 `light-eda` / `xterm` / `xstartup` 桌面规格。`/etc/xbridge/*`、`/etc/pam.d/xbridge*` 与 `/etc/ssh/sshd_config.d/xbridge.conf` 以 `%config(noreplace)` 安装，升级保留本地修改。`%post` 用 `getent … || groupadd -r` / `useradd -r -g xbridge-node -d /nonexistent -s /sbin/nologin xbridge-node` 创建服务账户，默认升级时同 `.deb` 一样只重启 `xbridge-node`、`xbridge-pam` 与 `xbridge-activate.socket`，不动运行中的 `xbridge-session@<UID>`。EL 的 RPM 版用 `password-auth` 完成口令认证和账号授权，启动桌面的 `session` 阶段保留 `system-auth`。其他发行版安装前应确认本机有对应的 PAM 栈。EL 启用 SELinux 或 firewalld 时，`restorecon` 由 `%post` 执行，安装程序不修改防火墙。使用默认网关端口时，按站点策略允许 `14500/tcp` 和 `14500/udp`。只允许 TCP 时，自动模式会在探测超时后回退。本 RPM 由纯 Python 构建且未签名，EL 的 PAM、SELinux 与桌面行为尚待在目标发行版上实测。

> **开发分支升级提示**　当前源码使用 `XBR3`，需要配套部署客户端、网关和会话服务。已发布的 `v1.3.0` 仍使用 `XBR2`。下方为已发布版本的安装与升级说明。

**`v1.3.0`（`XBR2`）发布说明**　首个去掉 `-preview` 后缀的正式版，项目自有代码统一按 **`GPL-3.0-only`** 发布（移除双商业许可文件），并完成重型密集版图全链路无损加速与第二阶段在线代价自动选档：`--compression auto` 默认启用基于 `512 KiB` 隔离流式微探针与客户端 `Receipt` 耗时反馈的在线代价模型（局域网 `>= 50 MB/s` 硬锁 `LZ4`，中低速链路自动切入流式 `Zstd-1` / `Zstd-4` 并随档位切换自动发送 `ZSTD_STREAM_RESET`；支持 `XB_AUTO_TIER_COST=0` 回退固定阈值与 `serve --strict-lossless` 纯无损模式）；默认开启自编 Xvfb 32-bpp 图层合并读回（`XB_FAST_LAYER_READ`）、`XBL1` `pread64` 直读高水位缓冲池（`XB_CAPTURE_POOL`）、常驻 `Lz4WorkerPool` 与新增可选位 `FEAT_LZ4_FINE_BLOCKS = 1 << 27`（`512 KiB..6 MiB` 帧 `256 KiB` 细粒度 6 块标志 `0x61`），完成 `XEDA v3` `encode_append` 直写追加、`21 KiB` `TileScratch`、均衡 6 带批解包、`O(1)` 整层缓冲交换与采集槽超时/`BUSY` 失步自愈（`Slot::settle()`）。协议基线保持 `MIN_COMPAT_FEATURES = 0x1ffffff`（与 `1.1.1`/`1.1.2`/`1.2.0` 互通），完整 `NEGOTIATE = 0xfffffff`。

**`v1.2.0-preview`（`XBR2`）发布说明**　首次公开发布合并后的原生默认双监听（TCP/TLS 1.3 + QUIC/UDP 同端口）、客户端 QUIC 自动探测（500 ms 预算，UDP 不通回退 TCP，证书/指纹/登录被拒绝不降级，启动器可选自动 / 仅 TCP / 仅 QUIC）、跨认证网关可取消临时预览与重型版图优化（`FEAT_LAYER_COPY = 1 << 25` 同层平移 `op 19`、`FEAT_LZ4_BLOCKS = 1 << 26` 并行分块 LZ4、局域网低延迟大帧 2 帧重叠、`covering_layer` 零拷贝直读），同时首次公开发布 RHEL / CentOS 7.9 专用构建（`glibc 2.17`、`systemd 219`）与 `xb-restart-self --force`。协议基线保持 `MIN_COMPAT_FEATURES = 0x1ffffff`（与 `1.1.1`/`1.1.2` 互通），完整 `NEGOTIATE = 0x7ffffff`；升级至新版网关/客户端时请按站点策略放行 `14500/udp`。

**`v1.1.2-preview`（`XBR2`）发布说明**　新增面向 RHEL / CentOS 7.9（`glibc 2.17`、`systemd 219`、`rpm 4.11.3`）的专用包 `X-Bridge-1.1.2-preview-linux-rhel7.9-x64.tar.gz` 与 `xbridge-1.1.2.preview-1.el7_9.x86_64.rpm`（省略弱依赖 `Recommends`、适配 `/etc/locale.conf` 与 `en_US.UTF-8` 回退、`ensure_user_state_dir` 及 `systemd 219` 服务单元），新增 `xb-restart-self --force` 便于跨协议升级后自助强关本人旧会话，并使 Windows ZIP 条目时间随 `SOURCE_DATE_EPOCH`（UTC）确定性生成。本版与 `v1.1.1-preview` 保持 `NEGOTIATE = 0x1ffffff` 线级兼容（无协议变更）。

历史 **`v1.1.1-preview`（`XBR2`）** 变更要点：新增 **`FEAT_V111_LAYER_CAPACITY = 1 << 24`**，将 **`NEGOTIATE` / `MIN_COMPAT_FEATURES` 由 `1.1.0` 的 `0xffffff` 提升至 `0x1ffffff`**（**从 `1.1.0` / `1.0.0` 升级时请同步更新全部转发网关、桌面服务与查看器**）。将 `XBL1` 顶层窗口层上限由 `16` 提升至 **`32`**（`MAX_LAYER_DROPS = 128`）、离屏捕获与窗口层总预算（`MAX_CAPTURE_RESOURCES` / `XB_RESOURCE_BUDGET`）由 `128 MiB` 提升至 **`256 MiB`**（`MAX_RESOURCES = 272 MiB`）、单帧正文上限（`MAX_BODY` / `MAX_WIRE_BODY`）由 `72 MiB` 提升至 **`192 MiB`**，并新增 `/usr/bin/xb-restart-self` 与 `man1` 手册页。

历史 **`v1.1.0-preview`（`XBR2`）** 变更要点：新增 **`FEAT_V11_GRAPHICS_STREAM = 1 << 23`**（`0xffffff`）（同时纳入 `05a1676` / `f3a6caf` 的 Windows 与 RDP 启动器及 GDI/D3D11 修复）：
- **`RedirectDrawAutomatic` 与顶层 `XBL1` 原生窗口层**：隐式 depth-32 及自动重定向的顶层 depth-24 子窗口纳入 `XBL1` GPU 层（`opaque = true` / `PictOpSrc` 语义一致），拖动零根画面读回，保持 `DoGetImage` / `ProcShmGetImage` 叠加读取兼容，并在回退或检测到外部合成器时无缝刷新并取消重定向。
- **多流 QUIC 与临时 `PREVIEW_FRAME`（`tag = 4`）**：外部 QUIC 跳点逐跳协商（扩展位 `1 << 31`）Stream 0（`High` + 8 B 依赖序号）与 Stream 1（`Bulk` + 16 B 依赖序号与 `preview_floor`）；服务端经 `open_uni()`（`max_concurrent_uni_streams`：客户端 8，服务端 0）发送可 `RESET_STREAM(1)` 取消的纯预览 `tag = 4` 并配对零操作可靠 `FRAME` 标记；接收端以非续发 `Receipt` 的 `retired_preview` 戳水位过滤排空后残留预览（`APPLIED` 清空），客户端通过 `Desktop::apply_ephemeral_preview`、`preview_overlay`、`visible_revision` 缓存键与 `View::advance_or_preview` 实现无漂移即时预览。
- **流式 Zstd、安全向量化与 LCD 亚像素字形**：可靠 Zstd 实时帧升级为 512 KiB（`window_log = 19`）流式窗口（`ZSTD_STREAM` / `ZSTD_STREAM_RESET`）；`crates/raster` 采用安全无 `unsafe` `[u8; 32]` 自动向量化块扫描微内核；`xserver` 新增 `xb_shm_put_image_fast` `64×64` `MIT-SHM` 脏瓦片预过滤；新增 XRender `A8R8G8B8` LCD 亚像素组件 Alpha 字形（`width | 0x80`）。
- **Windows DXGI `Waitable SwapChain` 与启动器/GDI 增强**：D3D11 默认使用 `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` 与 `SetMaximumFrameLatency(1)`（严格 1:1 `WAIT_OBJECT_0` 令牌语义、`WAIT_TIMEOUT` 16 ms 重试、`ResizeBuffers` 保留标志、回退非 waitable，零静态 `d3d11` / `dxgi` / `d3dcompiler_47` PE 导入）；包含启动器多查看器并发释放、GDI 条带回读黑屏恢复与远端 RDP/VM 硬件 D3D11 探测。

历史 **`v1.0.0-preview`（`XBR2`）** 变更要点：升级至 `XBR2`（`VERSION = 2`、`0x7fffff`，移除旧版 `XBR1` 兼容层）、`12 B` `XM` 微首部与 `48 KiB` High/Bulk 分片多路复用、`XEDA v3`、`256×256` `TileGrid` CoW 镜像、常驻 `RenderWorker`、`depth >= 3` 默认 BBR 自适应窗口、A8 字形与 `RedirectDrawManual` 窗口层、零静态导入 D3D11 呈现器、`PreviewPatch` 80 ms 无损收敛、可选原生 QUIC 与 VirtualGL 联动。

**升级（含 `.deb` 保留桌面升级）**　在 Debian / Ubuntu 系统部署中使用 `sudo apt install ./xbridge_1.3.0-1_amd64.deb`（控制字段 `Version: 1.3.0-1`，排序严格高于 `<= 1.2.0~preview-1`，可直接平滑升级）安装或升级时，包管理器会自动补齐无头计算节点所需的 `libxfont2`、`libfreetype6`、`libfontenc1`、`libzstd1`、`libbz2-1.0`、`libpng16-16t64`（或 `libpng16-16`）、`libbrotli1`、`libgl1`、`libglx-mesa0`、`libgl1-mesa-dri`（Mesa `llvmpipe` 软件 OpenGL）等运行时依赖，`libc6 (>= 2.28)` 即可运行；仅当 `Xvfb` 实际链接 `libcrypto.so.3` 时才增加 `libssl3t64 | libssl3`。`xfce4-session`、`xfwm4`、`xfce4-panel`、`xfce4-terminal`、`thunar`、`xfdesktop4`、`xterm`、`fcitx5`、`fcitx5-chinese-addons`、`fonts-noto-cjk` 为 `Recommends`，无头节点可用 `--no-install-recommends` 精简安装。**升级过程中 `postinst` 仅重载 systemd 并平滑重启无状态的 `xbridge-node.service`、`xbridge-pam.service` 与 `xbridge-activate.socket`，绝不重启或中断任何运行中的 `xbridge-session@<UID>.service` 用户守护进程**——注意从 `0.9.x`（`XBR1`）、`1.0.0`（`0x7fffff`）或 `1.1.0`（`0xffffff`）升级至 `1.1.1`/`1.1.2`/`1.2.0`/`1.3.0`（基线 `0x1ffffff`）时，正在运行的旧版桌面需待用户保存工作、注销并重启 `xbridge-session@<UID>.service` 后方可由新版查看器连接（而在同一能力基线版本之间热升级仍保持无感切换）。独立解压目录部署方式则先保留旧的配套包和配置，解压到新目录；切换用户服务或 `Xvfb` 前请先通知用户保存工作、注销并停止旧用户服务，保留原有 `profiles` 数据。升级后用新建桌面验证列表、断开、重连、输入和注销。回退时也同时切回两端程序。

**普通用户重启自己的系统托管服务**。先保存工作、注销该账号的全部桌面（含已断开的桌面），关闭自动重连，并在独立 SSH 终端执行。先用 `xb-restart-self --check`（`/usr/bin/xb-restart-self`，系统包已加入默认 `PATH`）只读检查，再用 `xb-restart-self` 重启。若跨协议升级后旧会话守护进程无法被新客户端或列表查询，可在确认放弃未保存工作后执行 **`xb-restart-self --force`**，仅强关本人账号下的旧 `xbridge-session@UID.service` 及其名下桌面并自动拉起新版。系统包同时在 `/usr/share/man/man1/` 注册了 `xb-server(1)`、`xb-client(1)`、`xb-restart-self(1)` 和 `xb-replay(1)` 手册页。该命令不接受目标 UID，只处理当前普通账号的 `xbridge-session@UID.service`，要求系统按需激活器可用。工具会两次检查会话列表（`--force` 跳过空闲检查），确认主进程属于自己后请求正常退出，再通过原有激活器启动并核对新 PID。检查与退出之间请勿并发新建或接入桌面。若服务已停止，正常连接即可按需启动。个人模式则使用 `systemctl --user restart xbridge.service`，须先保存工作。以上操作均不会更新磁盘上的程序或重启节点网关及 SSSD。

**移除**　DEB 从 0.9.4 起在移除时清理未修改的默认 SSH 子系统片段。自定义内容、主配置中的手工改动和旧包已有配置应由管理员复核，清除包配置前先备份。移除后核对 `sudo sshd -T` 中是否仍有指向已移除文件的条目。Linger 不会自动关闭，确认此账号无其他服务依赖后再决定是否停用。

先检查会话列表并保存远端工作。关闭查看器不会终止会话。通过客户端显式注销后，停止自己启动的进程。系统部署需由管理员停用对应服务和本项目的 SSH 子系统配置。移除发行目录不影响其他 Linux 服务。Windows 的连接偏好位于 `%LOCALAPPDATA%\X-Bridge`。证书目录、SSH 配置、私钥、用户资料和应用文档应分别按实际保留要求处理。不要批量清理整个 HOME、SSH 目录、X11 套接字或显示号。

## 6. 数据出口策略、审计日志与 PAM 双因素

以下参数同时适用于 `xb-server serve`（会话服务）与 `xb-server node`（网关）。系统部署时写入 `/etc/xbridge/node.env` 的 `XBRIDGE_NODE_EXTRA_ARGS`（`xbridge-node.service`）与 `XBRIDGE_SESSION_EXTRA_ARGS`（`xbridge-session@<UID>.service`），个人服务写入 `user.env` 的 `XBRIDGE_EXTRA_ARGS`。启动脚本通过 Bash 的 `source` 读取上述配置文件。含空格的整串参数要用单引号括起。脚本随后用 `read -r -a` 按空白切分参数，单个参数中不应含空格。网关会把自身策略与用户会话服务上报的策略取交集（逐方向取更严格者），用户自建的宽松会话服务无法绕过网关策略；建议网关与会话单元写入同一策略，使经 SSH 网关的连接同样受限。

- `--clipboard-policy bidirectional|c2s-only|s2c-only|off`（默认 `bidirectional`）：限制剪贴板方向。`c2s-only` 只允许本机 → 远端粘贴（远端 `Clipboard::Read` 返回 `Unsupported`，后台 `Watch` 不下发任何远端文本）；`s2c-only` 只允许远端 → 本机复制；`off` 双向关闭。
- `--file-policy bidirectional|upload-only|download-only|off`（默认 `bidirectional`）：限制 `~/X-Bridge/Inbox`（上传）与 `~/X-Bridge/Outbox`（列表/下载）文件通道方向，被拒绝的请求返回 `FileMessage::Rejected`。Shadow（协同）连接始终不能访问剪贴板与文件通道。
- 桌面配置 `/etc/xbridge/profiles.d/*.conf` 可再写 `clipboard_policy=` / `file_policy=`（取值同上）对单个桌面进一步收紧，与命令行策略取交集。可选的 `composite=on|off` 控制 X Server Composite 扩展；`opengl=auto|vgl|software` 控制 VirtualGL GPU 加速联动（`auto` 探测 `vglrun` 与 `/dev/dri/renderD*` 并自动回退，`vgl` 强制启用，`software` 强制软件 GLX）。取值非法时该配置拒绝加载。
- `--audit-log stderr|off|<路径>`：结构化 JSON 审计日志（每行一个对象：`{"ts_ms","event","user","peer","node","session","outcome","details"}`）。事件包括 `auth_login`、`auth_mfa_challenge`、`device_pair`、`device_revoke`、`session_create`、`session_attach`、`session_terminate`、`shadow_attach`、`file_upload` / `file_download`（`details` 含 `filename`、`bytes` 与 `sha256:<64 位十六进制>`）、`file_rename` / `file_move` / `file_delete`（交换区、相对路径、目标与递归标记）以及 `dlp_blocked`（`channel`、`operation`、`policy`）。网关默认 `stderr`（进入 `journald`），会话服务默认 `off`。指定路径时以追加方式、`0600` 权限打开（拒绝符号链接），文件须可由服务账户写入（网关为 `xbridge-node`，`/var/lib/xbridge-node/` 已在单元的 `ReadWritePaths` 中）。原有 `AUDIT ...` / `xbridge-auth:` 文本行保持不变。

~~~text
# /etc/xbridge/node.env —— 洁净室：允许粘贴/上传进入，禁止任何数据流出（含空格值须加单引号）
XBRIDGE_NODE_EXTRA_ARGS='--clipboard-policy c2s-only --file-policy upload-only --audit-log /var/lib/xbridge-node/audit.jsonl'
XBRIDGE_SESSION_EXTRA_ARGS='--clipboard-policy c2s-only --file-policy upload-only'
~~~

从 0.9.1 起，查看器在首连和重连时均先用 `Get` 选定目标桌面，再通过同一连接的 `QueryPolicy` 获取该桌面的生效策略，将被禁止的复制/发送/上传/下载菜单置灰并在“连接状态…”中显示；0.6–0.8 查看器不感知策略，但服务端照常拒绝。

### 原生直连的域账号登录

RPM 和 DEB 新装的 `xbridge-node.service` 与 `systemctl --user` 个人服务默认使用 `XBRIDGE_PASSWORD_AUTH=pam`。本机普通账号使用现有 Linux 密码，不需要 SSSD、域账号或另设 X-Bridge 密码。升级保留现有站点配置，请核对 `/etc/xbridge/node.env`、`/etc/xbridge/user.env` 和个人覆盖文件 `~/.config/xbridge/user.env`。旧的 `auto` 会先查独立口令，仅在无对应记录时尝试 PAM。如需改为 `pam`，修改后重启相应服务。重启网关会短暂断开连接，重启个人服务会关闭其桌面，请先保存工作。

便携包直接启动 `xb-server serve --auto-tls` 或 `xb-server node` 时默认使用 `passwd` 独立口令，先用 `xb-server passwd --stdin` 设置。手动启动时可指定 `--password-auth pam`。未启用自动 TLS 的 `serve` 默认关闭密码登录。

**已配对设备**　在系统服务上，TLS 或 QUIC 校验证书之后，每条新连接的第一条业务请求都要通过 `xbridge` 的 PAM 账户检查。它使用证书对应的用户名和本次来源 IP，不询问密码或 OTP，也不缓存批准结果。拒绝、超时或代理异常都会阻止该次连接。已建立的连接不受此次复查影响，目录变更的可见时间取决于站点与 SSSD 的缓存策略。手工启动时 `pam`、`auto` 模式自动复查，系统服务另传 `--pam-check-devices`，即使显式关闭密码登录也保留账户检查。

按需启动用户桌面时 systemd 还会通过 `xbridge-session` 检查账号。两者保留独立的服务名和 `pam_nologin` 检查，均不依赖 SSH。EL 环境升级前应核对站点在 `system-auth` 和 `password-auth` 中配置的访问限制和多因素规则。若 RPM 保留了本地修改，请比较 `/etc/pam.d/xbridge*.rpmnew`，合并时保留站点规则。DEB 继续使用 `common-auth`、`common-account` 和 `common-session`。

用实际的短用户名或域用户名替换 `alice`，用网关日志中的客户端 IP 替换示例地址。以下检查不会提交密码、配对设备或启动桌面。

~~~bash
sudo /opt/xbridge/check-runtime.sh --auth alice 192.0.2.1
sudo journalctl -u xbridge-node -u xbridge-pam --since "10 minutes ago" --no-pager
~~~

预检以网关账号查询 NSS，比较已配置的 files、SSSD 和 NIS 来源的 UID/GID，随后分别运行两个服务的 `pam_acct_mgmt`。可选地址只用于网关的 `PAM_RHOST`。预检成功仍需实际登录验证，部分模块会依据前面的密码认证结果作出决定。多来源同名账号应核对站点的 NSS 顺序、域名和用户映射。停止 SSSD 不会自动切换到 NIS。

| 网关 `auth_login` 审计的 `details.reason` | 检查方向 |
|---|---|
| `unknown_user` | 网关查不到系统账号或收到不支持的用户名格式 |
| `pam_auth_denied` | PAM 认证未通过，包括验证码失败。旧版代理的通用拒绝也会归在这里 |
| `pam_account_denied` | 账号授权阶段被拒绝。若 `method=device`，这是配对证书的账户复查。核对账号有效期、远程登录限制及域日志 |
| `auth_backend_error` | 检查 `xbridge-pam.service`、代理套接字、认证模块及目录服务可用性 |
| `invalid_credentials` | 检查 X-Bridge 独立口令文件。`auto` 会优先匹配已有记录 |

#### AD 与 SSSD 的远程登录授权

`pam_sss(xbridge:auth): authentication success` 后紧接 `pam_sss(xbridge:account): Access denied` 表示该次密码验证已成功，账户授权被拒。单独执行 `sssctl user-checks -a acct` 可能成功。请对照登录时间、用户名、来源 IP 和对应域的 `/var/log/sssd/sssd_*.log` 查明原因。若 SSSD 已停止，先按站点部署恢复服务。

安装或升级 RPM 和 DEB 时，检测到 `/etc/sssd/sssd.conf` 或 `/etc/sssd/conf.d/*.conf` 会默认只读检查服务映射。可运行 `sudo /opt/xbridge/xb-sssd-ad` 重看报告。以 root 运行 `--auth` 且 SSSD 身份与网关一致时也会显示此报告。报告只反映磁盘配置，不能证明某次拒绝来自 GPO。

在 AD 强制执行 GPO 且未映射的服务默认被拒绝时，SSSD 可能已识别 `sshd`，仍未识别两个 X-Bridge 服务。**请先取得站点对两个服务使用远程交互式登录权限的批准**。以下方式均需要 `sssd-tools` 提供的 `sssctl`。重启 SSSD 会短暂影响本机其他目录服务用户，请保留管理员终端，在维护窗口执行。

**随 RPM 安装、升级或同版本重装自动配置**。依赖已满足时，用活动域名替换 `example.com`，仅在本次安装命令中传入选项。将域名换成 `auto` 时必须恰好有一个活动域。

~~~bash
sudo env XBRIDGE_SSSD_AD=example.com rpm -Uvh ./xbridge-1.3.0-1.el8.x86_64.rpm
~~~

从 `1.1.1`（`1.1.1~preview-1.el8`）、`1.2.0`（`1.2.0~preview-1.el8`）或其他版本升至 `1.3.0`（`1.3.0-1.el8`）时可直接运行上述命令；RHEL 7.9 专用版对应 `xbridge-1.3.0-1.el7_9.x86_64.rpm`；同一版本的 RPM 发行号由 `1.el8` 升至 `2.el8` 时亦同。升级后用 `rpm -q xbridge` 确认发行号，用 `rpm -V xbridge` 检查安装文件，注意区分站点自行修改的配置。仅重装同一发行号时才需追加 `--replacepkgs`。

脚本仅在检测到 `Unmapped under AD default deny` 且没有冲突策略时添加映射。已映射时报告 `Both PAM services use remote interactive rights`，不重复写入或重启。新建映射后，原本运行的 SSSD 会重启并检查状态，成功时显示 `SSSD restarted and active`。已停止的 SSSD 保持停止，下次启动时生效。若重启失败，脚本撤回本次新增文件并尝试恢复原服务。若看到 `WARNING`，请检查前面的诊断信息，RPM 安装成功不代表映射成功。卸载不会删除站点已启用的映射。

**已安装时手动配置**。先检查报告和域日志。确认缺少映射后，可将写入和重启分开执行。单域可省略 `--domain example.com`。

~~~bash
sudo /opt/xbridge/xb-sssd-ad --domain example.com --apply
sudo sssctl config-check && sudo systemctl restart sssd
sudo /opt/xbridge/check-runtime.sh --auth alice 192.0.2.1
~~~

工具在写入前后执行配置校验，仅新建 root 专用的 `/etc/sssd/conf.d/90-xbridge-<域名>.conf`，写入后校验失败则撤回。映射为 `ad_gpo_map_remote_interactive = +xbridge, +xbridge-session`，账号仍受 AD 的允许和拒绝规则约束。手动 `--apply` 不会重启服务。若已有自定义远程交互列表，按报告在原配置中只追加缺项，保留原有加减项。遇到明确拒绝、服务已归入其他类别、域配置冲突或使用其他访问提供者时，交由站点管理员检查相应策略。参见 [SSSD 服务映射](https://manpages.debian.org/trixie/sssd-ad/sssd-ad.5.en.html)及[配置片段优先级](https://manpages.debian.org/trixie/sssd-common/sssd.conf.5.en.html)。

最后用 Windows 客户端选择临时登录，从原客户端重新验证密码登录和启动桌面两步。已配对设备的免密连接不会测试网关口令流程。若仍被拒绝，检查账号状态、域访问过滤和远程交互登录权。要撤销本工具生成的未修改片段，在卸载软件前执行 `sudo /opt/xbridge/xb-sssd-ad --domain example.com --remove`，再按上面的步骤校验、重启并复查。

**PAM 双因素（2FA）**　网关口令登录经 `xbridge-pam.service` 使用 `/etc/pam.d/xbridge`。安装一次性口令模块后（Debian/Ubuntu 为 `libpam-google-authenticator`，RHEL 系为 EPEL 的 `google-authenticator`），在 `auth` 行之后增加：

~~~text
auth required pam_google_authenticator.so nullok
~~~

各用户先运行 `google-authenticator` 登记；全部登记后去掉 `nullok`。这是 PAM 配置，`/etc/pam.d/xbridge` 作为配置文件升级时保留。会话服务的 `/etc/pam.d/xbridge-session` 只包含 `account` 与 `session`，不要加入 `auth`。修改后用测试账户验证再对外开放；PAM 失败计数写入 `/run/faillock`，锁定的账户请用 `faillock --user <名> --reset` 解除。

网关把 PAM 的追加提示（OTP、Duo 菜单等，最多 6 轮、整段对话 90 秒内完成）以 `AuthChallenge` 转发给客户端：Windows 查看器弹出“双因素身份验证 / Two-Factor Authentication”对话框，`xb-client` 命令行在终端提示输入（关闭回显）；无终端的自动化脚本可设置 `XB_OTP_RESPONSE`。挑战令牌仅在当前连接内有效，断开即取消 PAM 对话。0.8 及更早的客户端无法完成多因素登录，会收到 `Unauthorized`；已配对设备免输密码和 OTP，系统服务仍会检查 PAM 账户权限。

