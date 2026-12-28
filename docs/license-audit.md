# X-Bridge 双授权审计

2026-12-28　基线 [c95b387](https://github.com/otpaipai/X-Bridge/tree/c95b387bf2898046887fade24ac62e7b5fcb856f)（v0.9.5-preview），覆盖首次引入双授权前的主线。本文记录审计依据。授权范围见 [LICENSE](../LICENSE) 和 [COMMERCIAL.md](../COMMERCIAL.md)。

**结论**　根据权利人确认、可见代码来源和下列依赖检查，未发现阻止项目自有部分按 AGPL-3.0-only 和另行书面商业协议授权的冲突。分发时仍须遵守各第三方条款。该结论不追溯修改旧标签或已发布二进制的随附许可。

## 权属与来源

- 主线 103 次提交（含 17 次合并）的作者和提交者均为 `otpaipai`。提交说明中未发现其他共同作者标记。根提交 `b647340` 一次导入 376 个文件。Git 身份及提交记录无法证明导入前的完整来源、雇佣关系或授权链。项目方已确认有权就初始导入及协作产出中的自有部分作两种授权，指定 [@otpaipai](https://github.com/otpaipai) 为联系账号。
- 对 485 个跟踪文件检查了文件类型、来源标记、版权声明和第三方边界。无 Git 子模块。外部 EDA 应用、工艺库以及对照软件未随这四种产品包分发。ETX 仅作设计参考，见[计划](../PLAN.md)。后续接受外部代码时需保存涵盖两种授权的书面依据，单独的 AGPL 授权无法证明商业再许可权。
- 单独复核了计划中列出的旧 Xpra 实现。用本项目 253 个源文件和参考树 `1047c5ad00` 的 2,080 个源文件做同语言文本比对，去除空白并忽略少于 10 个字符的行。连续五行匹配的两对文件均为 C 标准头文件列表。另核查了 XEDA 编解码、输入与传输接口。[Rust 实现](../crates/image-codec/src/lib.rs)独立处理 XEDA v2 子集，[互操作测试](../tests/xeda.py)可选加载外部模块，产品无 Xpra 运行时依赖。未发现须纳入商业授权的上游 GPL 实现。文本比对不能排除改写、跨语言移植或未保存在 Git 中的来源。

## Rust 依赖

[逐包清单](license-audit.csv)列出声明、审查选项、目标平台和归档校验值。锁文件 SHA-256 为 `c39bbbbb7721f70a8f2e2bf5a6bbe1dd400d476f49aa602a2e57c20efd9de858`。9 个工作区包之外，191 个第三方包版本均来自 crates.io，本地 `.crate` 的 SHA-256 全部与 [Cargo.lock](../Cargo.lock) 一致。

以 `cargo metadata --format-version 1 --locked --offline` 为基线，分别加 `--filter-platform x86_64-unknown-linux-gnu` 和 `--filter-platform x86_64-pc-windows-gnu` 得到 Linux 148 个、Windows 163 个，合并去重 168 个。清单中 1 表示出现在该目标的元数据中，包含构建和测试依赖。另 23 个仅在全平台清单中出现。实际链接内容应以具体构建为准。

| 审查采用的许可路径 | 包版本数 | 处理 |
| --- | ---: | --- |
| MIT | 175 | 保留版权和许可声明，包括选用 MIT 的多许可包 |
| Apache-2.0 | 8 | 保留许可证及适用的 NOTICE，若修改上游文件需标注。含仅其他目标使用的两个 `r-efi` 版本，其 LGPL 为可选项 |
| BSD-3-Clause | 4 | 含 `zstd-native` 和上游 Zstandard，保留声明、免责和非背书条款 |
| ISC | 2 | 保留版权和许可声明 |
| Apache-2.0 AND ISC | 1 | `ring` 同时保留两套条款，以及 BoringSSL、once_cell 和 fiat 的随附文件 |
| MIT AND Unicode-3.0 | 1 | `unicode-ident` 另保留 Unicode 数据声明 |

表中选择针对包级许可。文件级例外仍需保留，例如 `futures-channel` 的 `src/mpsc/queue.rs` 另有 BSD 两条款声明。原打包仅取包根目录的部分文件。本次将嵌套许可、COPYRIGHT、该队列的完整声明和源文件署名纳入两端 `notices/cargo.txt`。没有独立许可文本且允许 Apache-2.0 的包附该许可全文。

## 非 Cargo 组件与分发

| 范围 | 审核结果与分发要求 |
| --- | --- |
| X.Org / Xvfb | [构建脚本](../xserver/build.sh)锁定 Ubuntu xorg-server-source 2:21.1.22-1ubuntu1.3，已校验源码归档。对照[补丁](../xserver/hooks.patch)涉及的 12 个上游文件，保留[原始声明](../xserver/NOTICE)。Linux 包另含完整 COPYING 和发行版声明。双授权仅覆盖项目有权授权的增量，不能单独改授上游代码 |
| Xvfb 编译输入 | 从 Ninja 命令中识别出 306 个源码树内的 C 文件。除 MIT、X11 和历史许可变体外，还核查了 GLX 的 [SGI-B-2.0](https://spdx.org/licenses/SGI-B-2.0.html)、dixutils 的 [Adobe 声明](https://spdx.org/licenses/Adobe-Display-PostScript.html)和 rrxinerama 中的 BSD 三条款。保留上游声明并遵守署名、商标及非背书条件 |
| Linux 兼容构建 | [构建脚本](../packaging/build_compat.sh)固定 libmd-dev 1.1.0-2build4。Xvfb 使用其中的 SHA-1 实现，随附文件标注为公有领域。保留 libmd 完整声明与 Zig 0.13.0 的 MIT 文本。用 ELF 依赖表区分宿主提供的 glibc、图形库和实际随包组件 |
| Windows 与 Rust | 检查 PE 导入和归档成员。两端保留 Rust 库版权清单，Windows 另附 MinGW-w64 和 GCC 的声明。GCC 运行库例外需满足适用文件和编译过程条件。若改为捆绑额外 DLL、系统库或工具链，按实际文件重新审查 |
| 发布包 | 原包说明缺少项目再分发许可，RPM 标签只列第三方许可。新构建的 ZIP 和 tar.gz 根目录含两份授权文件，DEB 和 RPM 保留在 `/opt/xbridge` 并汇入 `/usr/share/doc/xbridge/copyright`。RPM 列出公开分发路径的许可，商业权利以另签协议为准 |

## 发布时核对

1. 按[构建说明](../README.md#构建与测试快速入门)生成四包。检查 [打包验收](../tests/packaged.py)中的许可原文、第三方声明、安装路径、RPM 标签与校验清单。依赖、补丁或工具链变化后重新核对，以上快照仅覆盖本次基线。
2. 按 AGPLv3 第 6 条分发二进制时，提供该构建的完整对应源码。网络发布可依第 6(d) 条在下载处显著链接到可免费等效下载的源码，并维持可用。核对精确提交、构建和安装脚本、补丁、固定版本的 X.Org 源码及所需非系统依赖源码。GitHub 自动生成的项目快照、`Cargo.lock` 和 `BUILD.txt` 本身不能替代缺少的源码。四包构建脚本不会代为托管这些源码。
3. 修改程序后若支持远程网络交互，按第 13 条向所有通过网络与该版本交互的用户显著提供免费获取该版本对应源码的途径。商业协议另有约定时，以有权授权的范围为限，保留所有适用的第三方义务。

参考 [AGPLv3 正文](https://opensource.org/license/agpl-v3)、[Apache 基金会的兼容性说明](https://www.apache.org/licenses/GPL-compatibility.html)、[X.Org 许可资料](https://www.x.org/releases/current/doc/xorg-docs/License.html)和 [GCC 运行库例外](https://spdx.org/licenses/GCC-exception-3.1.html)。本次为工程审计，未独立鉴定合同、专利或商标事项。
