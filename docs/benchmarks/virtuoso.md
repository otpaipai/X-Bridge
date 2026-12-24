# Virtuoso Layout 实测

2026-12-24，Virtuoso Studio IC25.1-64b.ISR7.34、GPDK045 v3.0。使用实际运放版图和一个独立的高密度测试库。本报告的随附数据只含版本摘要、检查结果和统计值，不分发工艺库、设计、窗口截图、站点配置或凭据。

[后续实测](virtuoso-motion.md)加入同机部署、连续平移与缩放、滚轮事件核对、不同图形设置的传输与计算开销，以及关闭 Tile LRU 的 Xpra 与 TigerVNC 对照。

## 显示精度与层次

在这台机器上通过 Layout 的 `hiGetBindKey` 读取快捷键，再从 X-Bridge 发出 `e` 核对真实表单。

1. 按 `Shift+F` 展开实例，确认 Display Levels 的 Start 为 0、Stop 为 31。按 `Ctrl+F` 可以收起。
2. 按 `e` 打开 **Options → Display**。在 **Resolution** 右侧将滑块拉到 **Very High**，并勾选 **Highest Resolution for P&R Objects**。点 OK。上下文为 Layout。默认 `F9` 循环切换精度，`o` 创建过孔。
3. 检查仍有疑问的图形时，另查看图层和对象可见性。分层深度、细节过滤和图层开关互相独立。

安装目录下的 IC25.1 手册 `vlehelp/Display_Options_Form.html`、`displayResolution.html`、`filterSizeForResolution.html` 和 `displayPRHighestResolution.html` 说明了这组控件。默认 Medium 的普通图形过滤阈值为 6 像素。Very High 下阈值为 0，P&R 对象默认仍有 1 像素阈值，勾选最高精度后同为 0。旧版的[图形过滤说明](https://community.cadence.com/cadence_technology_forums/f/custom-ic-design/14428/is-it-possible-to-see-a-completely-blank-window-when-zoom-out)也解释了缩小时丢失小图形的原因。

[测试脚本](../../tests/virtuoso/layout.il)仅设置临时 Layout 窗口的 `displayResolution` 和 `displayPRHighestResolution`。第一次试验只改环境，已打开的窗口保持 Medium。窗口属性写入后，`filterSize` 还会短暂保留旧值。现在等待有效值，再对每个动作核对窗口层次、显示档、实际图形过滤阈值、P&R 选项、图层状态及视口。分辨率对照仅在明确指定时短暂切回 Medium，之后恢复最高精度。

## 版图与连接

- [原设计检查](../../tests/virtuoso/check)核对库、视图、技术、打开方式及非空面积，同时测试空对象和错误名称。
- [压力版图](../../tests/virtuoso/dense)用单独的 `cds.lib` 引入原目录。`XBridgeTile` 引用原运放一次，放置 96 个六种型号的晶体管和 4 个两种型号的 MOS 电容，另有 472 个绘图对象，包含四层金属、焊盘和标注。`XBridgeStress` 用 8×6 阵列引用 48 次，加 48 个标注。冷启动读回验证了 100 个实例均有非空 PCell 子主单元，折算为额外 4,800 个器件出现位置。仅用于显示压力，没有进行 DRC、LVS 或功能验证。
- 应用运行在 CAD 主机。OpenSSH `-Y` 把 X11 输出送入本地 X-Bridge 私有 1280×800、24 位 Xvfb 和 XFCE。应用与业务数据留在远端。临时 HOME、日志目录和本地证书按次分开。旧测试向 Library Manager 发出打开请求，在窗口树中检测到同名条目。后来的独立对照发现隐藏条目也能满足该检查，不能据此确认管理器在屏幕上可见。脚本用 `deOpenCellView` 精确指定目标，以读模式打开已有版图，并检查实际打开的库、单元、视图和工艺。启动和退出时比较测试目录的 `cds.lib` 及目标 `layout.oa` 的 SHA-256、大小和修改时间。原项目另做内容校验。
- X-Bridge 服务、Linux 客户端、Wine 10.0 下的 Win32 查看器、临时 SSH 和跳板都在同一台 Ubuntu 26.04、Xeon Gold 5218R 主机。直连使用双向 TLS，SSH 两条路径用客户端内置实现。上游 X11 的网络耗时包含在测量里，三条 X-Bridge 链路使用回环。没有测物理 Windows、硬件刷新、真实跳板网络、目标 EPYC 或 ETX 的速度。
- 使用 Linux `observe` 发送真实按键和滚轮。测试进程内将平移绑定为每次 1/16 视口，放大和缩小为 1.25× 与 0.8×，另测适配、刷新和 Metal1 显隐。`--detail` 增加器件局部的闭环导航。每次输入相隔 40 个 16 ms 目标采样周期。将这 40 次的更新和命令面积归入对应动作窗口，包含桌面其他变化，可能跨越应用异步重绘。结束后比较应用画布中央 730×410 个 RGB 像素。`--audit` 另启用服务端逐次读回校验，额外耗时不用于正常时延统计。
- [可见变化探针](../../tests/eda_probe.c)分别从内层 X11 和外层 Win32 查看器注入输入。仅使用本机单调时钟，目标间隔 8 ms。记录中央区域第一次较操作前变化至少 256 个像素的时刻，以及最后一次观察到变化的时刻。动作至少持续 450 ms，须收到正确的应用响应，内外停稳至少 200 ms，且区域一致。每次查看器连接首尾还检查完整 1∶1 桌面相等。短暂的过渡画面、十字光标或分块重绘都可能影响采样。离散动作不能直接推算连续平移或缩放 FPS。

## 结果

[原版图与压力库读回](virtuoso-cases.json)通过。以下仅统计恢复键绑定、关闭窗口、从命令队列退出后，站点返回进程状态 0、源文件检查成功、控制端注销成功的三次正式运行。

| 数据 | Linux 入口 | 动作 | 图像帧 | 结束时中央区域差异 |
|---|---|---:|---:|---:|
| [原运放，逐次校验](virtuoso-original.json) | TLS | 14 | 56 | 0 |
| [压力版图，默认设置](virtuoso-layout.json) | TLS、SSH、跳板 | 3 × 22 | 86、73、78 | 均为 0 |
| [压力版图，Pixmap 与逐次校验](virtuoso-pixmaps.json) | TLS、SSH、跳板 | 3 × 22 | 84、82、82 | 均为 0 |

**最高档确实改变了缩小时的细节。** 保持 Shift+F 和初始全图视口，内层 X11、外层 TLS、SSH 直连及跳板分别执行 Medium → Very High，四次均观察到中央 299,300 像素中有 87,544 个改变，约 29.2%。这是两种设置之间的预期变化。一次单独的本地截图复核还确认切回最高精度后的画布区域与原最高精度完全相同。在器件近景切换 Metal1 时每次约 10,100 个像素改变。默认精度只看全图时曾出现图层状态已改变而可见差异为 0 的情况，因此保留近景测试。

**可见性检查。** 默认设置下，内层 X11 对照及三个 Win32 入口各执行一个 25 步区块。每步停稳后中央画布均与源端相同。查看器三次接入分别记录 119、124、115 个连续帧，六次全桌面首尾核对一致。表中每行仅统计 8 次方向平移与 5 次滚轮缩放，排除精度切换、层次展开、适配及其他动作。单位为毫秒，P90 按升序第 12 个样本计。没有注入额外 RTT。

| 输入位置 | 首次可见中位数 | 首次可见 P90 | 最后变化中位数 | 最大采样间隔 |
|---|---:|---:|---:|---:|
| 内层 X11 | 48.89 | 64.78 | 48.93 | 13.51 |
| Win32 TLS | 72.14 | 83.19 | 72.14 | 17.08 |
| Win32 SSH | 72.92 | 84.48 | 74.10 | 15.31 |
| Win32 跳板 | 73.51 | 83.81 | 73.51 | 12.90 |

全图附近的 7 次平移与缩放中，三个查看器的首次可见中位数为 80.90–81.87 ms，近景 6 次为 41.59–50.36 ms。内层直接输入两组分别为 57.20 和 22.85 ms。样本很小，未达到第 10 节的端到端验收条件。优先在应用与 X Server 同机的环境重复，区分应用出图、X11 转发、采样、传输和查看器绘制的耗时。

**复用路径。** 参考 [ETX 的 CopyArea 和上次绘制过滤](../../PLAN.md#22-etx-交叉对照)以及 [Xpra 的前帧差分与 Tile LRU 实验](../../PLAN.md#21-已有证据)，按客户端实际收到的根窗口操作统计。默认模式 24 个平移窗口累计补图 14,136,997 像素，Pixmap 加逐次校验的 24 个窗口为 15,840,432 像素。两个模式的根窗口复制和从其他画布恢复均为 0。审计开销和采样时序不同，不能用两组累计值做性能排序。现有合成画布场景的复用收益无法直接套用到这里。下一步在 X Server 侧分别统计实际源对象、裁剪、候选被覆盖和回退原因，确认是否存在可复用的像素平移，再决定是否投入滚动检测或重复图像编码。

### 失败与限制

- 初次生成时路径参数不被接受，改用库函数默认路径样式，在新的测试库完成生成及冷读。早期一次启动时同步询问 Library Manager 阻塞，当时改为明确指定目标。[新检查](virtuoso-selection.md)等实际管理器窗口建立后再选择并读回目标，最后调用编辑器打开它。未验证手动双击列表的完整路径。
- 早期几次测试在退出时收到 SIGSEGV，即使图像核对已通过也记为失败。调整为逐项恢复临时快捷键、关闭窗口再延迟退出后，以上三轮未复现。触发原因尚未隔离。原设计及工艺初始化出现的提取配置和绑定警告未改动。
- 三轮结束后，承载上游 X11 的 OpenSSH 进程仍未自行结束。收到站点进程成功退出和源文件校验回执后，测试器等待 8 秒，再终止自己的转发进程，SSH 状态为 255，报告中 `lingering_x11=true`。已另行核查本次远端进程无残留。该转发独立于被测 X-Bridge 的三个会话入口。

## 复测方法

日常构建、安装和运行不依赖 Cadence。仅在获准使用的测试站点运行。本地需项目集成测试依赖和已配置主机密钥的 SSH 别名。同机部署的试验另需 `xprop` 与 `xwininfo`。远端需可用的 X11 转发、`xdpyinfo`、`python3`、`virtuoso`、相应许可和已有的 `~/temp`。仅将可信站点的 `ssh -Y` 接入单次私有测试显示。命令行中的 `site` 是远端含 `cds.lib` 的工作目录。需在该文件直接用单个 `DEFINE` 把测试库映射到同名子目录或本次生成的 `oa` 子目录。以下为占位示例。

~~~bash
make eda-tools
python3 tests/eda.py --host cad-test --site '~/project' --lib Example \
  --cell ExampleAmp --tech gpdk045 --layer Metal1 --audit --routes tls
~~~

如需创建同类压力用例，在测试站点备好 `tests/virtuoso`、GPDK045 及支持 `scratch` 和冷启动读回的外部 `vsrun.py`。开发机可用 `--plan --bundle` 先检查并暂存脚本，无需打包源设计。创建的目标是新库，源库仍按只读方式引用。先设 `VSRUN` 为本地可用的运行器绝对路径，在含原设计映射的站点执行下列命令。保留结果目录及其依赖的原目录。

~~~bash
export XB_LIB=Example XB_CELL=ExampleAmp XB_TECH=gpdk045
python3 "$VSRUN" tests/virtuoso/dense --plan
out=$(mktemp -d "$PWD/XBridgeStress.XXXXXXXX")
python3 "$VSRUN" tests/virtuoso/dense --xvfb --cds-lib "$PWD/cds.lib" \
  --tech "$XB_TECH" --lpp Metal1 drawing --out "$out"
~~~

确认生成和重新打开均通过，把结果的 `dir` 和 `scratch` 分别用作 `--site` 与 `--lib`。回到 X-Bridge 项目运行。

~~~bash
python3 tests/eda.py --host cad-test --site "$SITE" --lib "$SCRATCH" \
  --cell XBridgeStress --tech gpdk045 --layer Metal1 --detail \
  --visible --compare-resolution --routes tls ssh jump
python3 tests/eda.py --host cad-test --site "$SITE" --lib "$SCRATCH" \
  --cell XBridgeStress --tech gpdk045 --layer Metal1 --detail \
  --mode pixmaps --audit --routes tls ssh jump
python3 tests/eda_report.py docs/benchmarks/virtuoso-{original,layout,pixmaps}.json
~~~

[复核工具](../../tests/eda_report.py)也接受每次输出的 `build/eda-results-*/` 目录。结束回执、文件校验、输入顺序、代次、实际精度、最终像素等任一检查未通过均不作为完整结果。站点私有日志位于各自的 `~/temp/xbridge-eda.*` 目录，可能含有设计路径，请勿公开。
