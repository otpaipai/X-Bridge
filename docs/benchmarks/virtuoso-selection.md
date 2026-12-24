# 压力版图的选区与高亮

2026-12-25，Virtuoso Studio IC25.1-64b.ISR7.34，GPDK045 v3.0。[独立压力库](virtuoso.md#版图与连接)多出 4,800 个 PCell 出现位置。只在一次性会话内选择已有实例，不修改设计。短选区轨迹与单遍完整轨迹在原版 Xvfb 和 X-Bridge 上通过。将它插入两遍完整导航后出现[原生应用退出异常](virtuoso-exit.md#管理器窗口复核)，这些轮次未参与计时。

## 验证了什么

1. 在与应用同机的私有 1280×800 XFCE 桌面上，等窗口管理器实际列出 Library Manager，再设置并读回目标库、单元和版图视图。三项一致才以只读方式打开该版图。复核临时窗口的 Very High、过滤阈值 0 和最高 P&R 显示精度。由键盘发送 Ctrl+F 和 Shift+F，核对收起时 Stop 0，展开时 Stop 31。
2. [临时 Layout 按键](../../tests/virtuoso/layout.il)从已核对的 48 个顶层实例中选中靠近中央的一个，再把余下 47 个加入选区。通过 `geGetSelectedSet` 读取实际选择数、属于指定阵列的数量和中央实例是否在内。带选区向右平移、滚轮放大、回到全图，随后取消两次。选集必须依次为 1、48、48、48、48、0、0。这里用单独的按键调用真实编辑器选择接口，未测试鼠标框选或人工双击列表。
3. 对 730×410 的中央区域保留临时内存参考画面。非空选区必须有可见变化。回全图时须逐像素等于刚增选后的参考。取消后必须等于选中前，空选区再取消一次不得产生变化。参考编号按每次轨迹独立分配，1、2、3 分别表示无选区、单个、全部。原图和图像摘要不写入公开结果。
4. 在短选区试验中，先由源端 X11 探针操作，再在同一编辑器从 Windows 查看器外层发起输入并观察结果。每条轨迹单独使用本机的单调时钟。查看器运行于 Wine，测试通过 SSH 通道连接临时用户服务，采用实际 `99fdadfb` 查看器、同源 glibc 2.28 兼容服务端、6 帧上限、局部重绘、组合图形、平移复用、唤醒与自适应上限。逐次对齐双方停稳的中央区域，整屏另核对接入后、应用退出前和退出后。
5. [复核器](../../tests/onsite_report.py)核对顺序、[选区判据](../../tests/eda_selection.py)、三次接入的控制代次、真实进程正常退出、源文件摘要和桌面恢复。操作后还独立复核原项目的文件摘要和测试进程。旧版图对照使用原有管理器观测方法，区别见[窗口复核](virtuoso-exit.md#管理器窗口复核)。

## 短选区轨迹

[操作记录](virtuoso-selection.csv)共 45 步。第 1 轮是系统 Xvfb 上单独操作 9 步，未启动 X-Bridge。第 2 轮开启逐帧审核，第 3 轮关闭审核计时，各含两条 9 步轨迹。两个查看器轮次各有 9 次区域、3 次整屏比对，停稳画面一致。[运行与退出记录](virtuoso-manager.csv)的第 4 至 6 行对应这三轮，进程均返回 0。摘要见[测试程序清单](round4-programs.csv)中的 `onsite-lcv-select-`。

| 操作 | 选中实例 | 最终变化像素 | 源端首次变化 ms | 查看器首次变化 ms |
|---|---:|---:|---:|---:|
| 单选 | 1 | 7,344 | 27.66 | 33.16 |
| 增选 | 48 | 252,312 | 50.44 | 89.74 |
| 向右平移 | 48 | 221,137 | 106.30 | 138.03 |
| 滚轮放大 | 48 | 257,552 | 80.95 | 153.99 |
| 回到全图 | 48 | 251,186 | 126.04 | 105.38 |
| 取消选择 | 0 | 259,656 | 19.57 | 41.05 |
| 再次取消 | 0 | 0 | 无 | 无 |

表中每个时间只来自第 3 轮的一次动作，像素数相对于该动作开始前的画面。两列在同一应用中先后测量，源端探针的采样间隙也更大。不能将两列直接相减估计传输耗时，也不足以判断某个操作的长期性能。各动作的采样次数、最大采样间隙、最后变化时刻和参考编号见 CSV。

## 每个进程执行一遍完整轨迹

在前述七个动作前加入显示精度切换，之后继续平移、滚轮缩放、细节视图、图层开关、重绘和层级收放，总计 32 步。[独立进程的记录](virtuoso-selection-long.csv)共有 96 步。第 1 轮用原版 Xvfb，仅源端驱动。第 2、3 轮使用 `--single-viewer`，保留独立的源端观察与输入检查，省去查看器操作前的整遍源端输入。两个查看器轮次各有 32 次区域、3 次整屏检查。三轮均正常退出，见[窗口与退出记录](virtuoso-manager.csv)的第 7 至 9 行。

| 路径 | 单选 ms | 增选 ms | 取消 ms | 15 个平移或滚轮动作的首次变化中位数 ms | 退出 ms |
|---|---:|---:|---:|---:|---:|
| 原版 Xvfb | 27.83 | 60.17 | 20.39 | 56.48 | 8,713 |
| 查看器逐帧审核 | 57.72 | 113.57 | 81.55 | 98.14 | 8,632 |
| 查看器独立计时 | 33.51 | 97.40 | 41.51 | 81.86 | 8,635 |

三轮七个动作的变化像素数均与上表短轨迹一致，单次取消后的第二次取消均为零。从中档切到最高档，原版中央区域改变了 87,544 个像素，两个查看器轮次各改变 87,528 个。这里跨进程比较的是变化数量，未要求不同 X Server 及新开的应用窗口初始画面完全相同。每轮查看器均须与其自己的服务端停稳画面逐像素一致。三次成功不足以排除[两遍长轨迹的异常退出](virtuoso-exit.md#管理器窗口复核)。

## 复测

按[同机试验准备](virtuoso-motion.md#复现与已知异常)构建工具并设置 Bash 数组 `fixture`。应用主机另需 `xprop` 与 `xwininfo`。下列命令分别启动三个独立进程，先检查每次运行的退出状态。最后一条使用对应的三个输出目录。

~~~bash
pick=("${fixture[@]}" --selection-only --bin build/compat/bin)
viewer=(--mode optimized --scroll --wake --adaptive --visible --exit-attached)
python3 -B tests/eda_onsite.py "${pick[@]}" --mode stock
python3 -B tests/eda_onsite.py "${pick[@]}" "${viewer[@]}" --audit
python3 -B tests/eda_onsite.py "${pick[@]}" "${viewer[@]}"
python3 -B tests/onsite_report.py "$STOCK" "$AUDIT" "$TIMED" --prefix build/selection
~~~

`--selection-only` 将范围限制在一轮收起、展开和七个选区动作。`--selection` 在完整轨迹中插入这些选区动作。下面每次启动只跑一遍。`--single-viewer` 要求由已连接的查看器独立输入，不能与 `--source-input`、`--repeat-direct` 或多轮 `--blocks` 合用。

~~~bash
long=("${fixture[@]}" --selection --compare-resolution --bin build/compat/bin)
python3 -B tests/eda_onsite.py "${long[@]}" --mode stock
python3 -B tests/eda_onsite.py "${long[@]}" "${viewer[@]}" --single-viewer --audit
python3 -B tests/eda_onsite.py "${long[@]}" "${viewer[@]}" --single-viewer
python3 -B tests/onsite_report.py "$LONG_STOCK" "$LONG_AUDIT" "$LONG_TIMED" --prefix build/long-selection
~~~
