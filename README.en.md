<div align="center">

# X-Bridge

**High-Performance Pixel-Exact Lossless X11 Remote Desktop for Linux EDA, CAD & HPC Clusters**

[![Release](https://img.shields.io/badge/Release-v2.0.0-0284c7?style=flat-square)](https://github.com/otpaipai/X-Bridge/releases/latest)
[![License](https://img.shields.io/badge/License-GPL--3.0--only-059669?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89_%C2%B7_forbid(unsafe__code)-d97706?style=flat-square)](Cargo.toml)
[![Transport](https://img.shields.io/badge/Transport-QUIC_%C2%B7_TLS_1.3_%C2%B7_SSH-6366f1?style=flat-square)](crates/transport/QUIC.md)
[![Linux](https://img.shields.io/badge/Linux-glibc_2.28%2B_%26_RHEL_7.9-334155?style=flat-square)](#30-second-installation)
[![Viewer](https://img.shields.io/badge/Viewer-Windows_x64_(D3D11_%2F_GDI)-0f766e?style=flat-square)](#native-windows-viewer-experience)

**English** · [中文](README.md) · [Install](#30-second-installation) · [Comparison](#why-x-bridge) · [Benchmarks](#measured-benchmarks) · [Cluster & DLP](#enterprise-cluster-security-and-cleanroom-dlp) · [Docs](#documentation)

</div>

![X-Bridge End-to-End Architecture and Measured KPIs](docs/assets/xbridge-overview.svg)

*Note: Most deep-dive deployment, protocol, architecture and benchmark documents in `docs/` are currently written in Chinese.*

---

## Why X-Bridge?

In IC design (Cadence Virtuoso, Synopsys Verdi, Calibre) and HPC environments, engineers have long been stuck between painful trade-offs:
- **Traditional VNC (TigerVNC / TurboVNC)** scrapes a flattened root framebuffer and relies on lossy JPEG for speed—introducing ringing artifacts on 1-pixel metal wires, DRC markers, and fine schematic grids, stalling severely when switched to lossless Zlib, and leaving black or ghost trails when dragging overlapping windows.
- **Xpra** can suffer latency jitter under heavy `MIT-SHM` / `XShmPutImage` double-buffered canvases and long-lived multi-gigabyte sessions.
- **Commercial suites (Exceed TurboX / ETX, FastX)** deliver strong WAN ergonomics but require heavyweight web/database/license-server infrastructure, high per-seat licensing fees, and X11 protocol proxying that can trip over modern toolkit extensions.

**X-Bridge** pairs a **custom real `Xvfb` server** with a **`100%` safe Rust (`#![forbid(unsafe_code)]`) daemon** and a **native Windows Direct3D 11 / GDI viewer**—preserving `100%` native X11 compatibility while delivering near-local **bit-exact lossless** EDA responsiveness and zero-database HPC cluster deployment:

| Capability | X-Bridge `v2.0.0` | TigerVNC / TurboVNC | Xpra | Exceed TurboX (ETX) |
|---|---|---|---|---|
| **EDA Image Quality** | **`100%` bit-exact lossless `XEDA v3`** (palette / planar-RCT / raw tiles + LCD subpixel glyph cache) | Lossy JPEG (1-px wire ringing) or slow lossless Zlib | H.264 / VP9 / PNG / RGB mix | X11 primitive proxy + proprietary image codec |
| **Window Compositing & Drag** | **Custom Xvfb `XBL1` window layers** (`SetScene` / `CopyLayer` **zero root readback**, no drag trails) | Flattened root framebuffer re-scraping | Per-window redirect (seamless or desktop) | Server-side proxy or composited desktop |
| **Transport & WAN Adaptation** | **Same-port QUIC/UDP + TCP/TLS 1.3 + SSH**; online CPU+network cost auto-tiering (`LZ4` / streaming `Zstd-1/4`) + `80 ms` lossless-converging preview | Single TCP stream (large frames block input & cursor) | TCP / WebSocket / SSH | Proprietary TCP / SSL |
| **Cluster Auth & Footprint** | Single binary + **privilege-separated `xbridge-pam`**; PAM / NIS / LDAP / AD + **2FA**; **1-click fileless mTLS pairing**; Cleanroom DLP & SIEM JSONL | Manual SSH tunnels, `xstartup` scripts & static VNC passwords | SSH or multi-component proxy setup | Heavy web manager cluster + DB + floating License Server |
| **Legacy EDA Distros** | Universal `glibc 2.28+` + **dedicated RHEL / CentOS 7.9 (`glibc 2.17`) native RPM** | Depends on distro packages | Modern versions drop RHEL 7 Python/deps | Commercial support (paid) |
| **License** | **`GPL-3.0-only`** (free for personal, academic & internal commercial use) | `GPL-2.0+` | `GPL-2.0+` | Proprietary per-seat commercial |

---

## Measured Benchmarks

Workload: `3440×1440` Xfce desktop replaying a real high-density layout (`3250×1125` active viewport) through the TLS gateway to the Windows viewer at `1:1`, with **`--strict-lossless` (`100%` pixel-exact lossless, zero lossy previews)**. Full A/B data and reproduction scripts are in [`docs/benchmarks/eda-latency.md`](docs/benchmarks/eda-latency.md) and [`docs/benchmarks/eda-heavy.md`](docs/benchmarks/eda-heavy.md).

| Dense Layout Operation (Strict-Lossless) | `v1.1.2` Baseline | `v1.2.0` | **`v1.3.0` (Default `auto`)** | Key Architectural Driver |
|---|---:|---:|---:|---|
| **Xvfb Layer Readback** (`readback_us` P50) | — | `10.78 ms` | **`3.81 – 4.13 ms`** | Fused 32-bpp Xvfb layer readback + `XBL1` `pread64` `32 MiB` `ImagePool` (**-58%**) |
| **Double-Buffered Pan `m`** (paint interval P50 / 84 submits) | `159.92 ms` | `42.26 ms` (`36/84`) | **`17.45 ms` (`72/84`)** | Approaches `60 Hz` source cadence; **2×** smoother frame delivery over `1.2.0` |
| **Intra-Window Self-Copy Pan `x`** (paint interval P50 / 84 submits) | `111.62 ms` | `34.00 ms` (`40/84`) | **`16.56 ms` (`78/84`)** | Intra-layer lossless `CopyLayer` + row-major motion voting |
| **Continuous Full-Viewport Zoom `Z`** (`~7.95 MB`/frame, 40 submits) | `163.47 ms` | `113.18 ms` (`16/40`) | **`47.33 ms` (`31–33/40`)** | `XEDA v3` direct-append + balanced 6-band batch unpack + `O(1)` swap (**~21 fps lossless**) |
| **Arrow-Key Overlay Latency `k`** (key-to-visible P50 / max) | `187.95 ms` | `107.95 / 328.23 ms` | **`83.95 ms / < 98 ms`** | Persistent `Lz4WorkerPool` + `256 KiB` fine 6-block parallel LZ4; **`0` spikes `>200 ms`** |

---

## 30-Second Installation

Universal Linux packages target **glibc 2.28+**, alongside dedicated **RHEL / CentOS 7.9 (`glibc 2.17`, `systemd 219`)** packages. Download from [GitHub Releases](https://github.com/otpaipai/X-Bridge/releases/latest) and verify directly with `sha256sum -c SHA256SUMS`:

| Target Platform | Package | One-Command Install / Run |
|---|---|---|
| **RHEL / Rocky / AlmaLinux 8 & 9** (and SLES 15) | `xbridge-2.0.0-1.el8.x86_64.rpm` | `sudo dnf install ./xbridge-2.0.0-1.el8.x86_64.rpm` (`zypper install` on SLES) |
| **RHEL / CentOS 7.9 (dedicated)** | `xbridge-2.0.0-1.el7_9.x86_64.rpm` | `sudo yum install ./xbridge-2.0.0-1.el7_9.x86_64.rpm` |
| **Debian 11+ / Ubuntu 20.04–26.04** | `xbridge_2.0.0-1_amd64.deb` | `sudo apt install ./xbridge_2.0.0-1_amd64.deb` |
| **Portable Linux** (`glibc 2.28+`, rootless) | `X-Bridge-2.0.0-linux-glibc2.28-x64.tar.gz` | Unpack and run `./check-runtime.sh`; no service install required |
| **Portable RHEL / CentOS 7.9** (`glibc 2.17`, rootless) | `X-Bridge-2.0.0-linux-rhel7.9-x64.tar.gz` | Unpack and run `./check-runtime.sh`; no service install required |
| **Windows x64 Native Client** | `X-Bridge-2.0.0-windows-x64.zip` | Unpack and run `xb-viewer.exe` (zero install; includes `xb-client.exe` CLI) |

### 3-Step Quickstart (Recommended Multi-User Node / Cluster Mode)

~~~bash
# 1. After installing the .deb or .rpm on a Linux node, enable the multi-user gateway
#    (listens on 14500/tcp TLS 1.3 and 14500/udp QUIC by default)
sudo systemctl enable --now xbridge-node

# 2. (Optional) Verify desktop readiness as a target user; on Ubuntu/Debian use
#    --no-install-recommends if reusing an existing site desktop
/opt/xbridge/check-runtime.sh --desktop auto --real-home

# 3. Launch xb-viewer.exe on Windows, enter HOST:14500 and your Linux username/password!
#    Tick "Remember and pair this PC" for automatic 1-click mTLS device pairing (passwordless reconnects),
#    or leave unticked for an ephemeral fileless login.
#    Inside SSH / LSF / Slurm interactive jobs, export DISPLAY=:<N> to project EDA GUIs onto your desktop.
~~~

- **Single-user / unprivileged mode**: Personal services bind only to `127.0.0.1:14501` by default (requires `loginctl enable-linger`, or use the portable archive over SSH); choose one service mode per account.
- **AD / SSSD domain accounts**: Run `sudo /opt/xbridge/check-runtime.sh --auth USER CLIENT_IP` to preflight PAM policies. With site approval, pass `XBRIDGE_SSSD_AD=example.com` during RPM install to configure SSSD remote interactive mappings automatically (see [deployment guide](docs/deployment.md#ad-与-sssd-的远程登录授权)).

> [!NOTE]
> **`v2.0.0` uses `XBR3` and cannot interoperate with `v1.3.0` (`XBR2`).** Save your work and log out of old desktops before upgrading the client, gateway and session service together. Native QUIC uses UDP port 14500. Auto mode can fall back to TCP when UDP is unavailable. See the [protocol](docs/protocol.md) and [deployment guide](docs/deployment.md).

---

## `v2.0.0` Architecture & Technical Highlights

- **Progressive display**. When both peers support slices, XBR3 sends large frames in horizontal strips. The viewer can display the first strip on arrival and enables input once the baseline is complete. Each transport fragment refreshes the idle timeout.
- **Predictive window move**. The Windows viewer previews window positions at the local pointer by default. Toggle **Display → Predictive window move** from the menu bar, the F8 menu or the full-screen toolbar. The change takes effect immediately and persists for the current user.
- **Desktop defaults**. `xb-server serve` enables the full graphics pipeline with `--compression auto`, choosing LZ4, Zstd-1 or Zstd-4 based on throughput and processing time. Use `--strict-lossless` to suppress temporary previews and predictive window movement.
- **Capture and encoding**. Xvfb reads compatible 32-bit layers directly. XBL1 patches go straight into reusable storage. The service uses fine LZ4 blocks, persistent workers and direct XEDA v3 encoding.
- **Capture/resize socket-timeout & `BUSY` slot self-healing**: `Slot::settle()` drains late replies, restores geometry, and upgrades forced baselines across timeouts and stuck non-zero `BUSY` slots (`20/20` fault-injection reconnects).
- **Default dual listeners & multi-stream QUIC**: `serve`/`node`/`ingress` listen on both **TCP/TLS 1.3** and **[QUIC/UDP](crates/transport/QUIC.md)** on the same port, with head-of-line-free streams, cross-gateway cancellable `80 ms` lossless-converging `PREVIEW_FRAME`s, bounded 2-frame LAN overlap, `MIT-SHM` `64×64` dirty-tile pre-filtering, and LCD subpixel glyphs.

---

## Enterprise Cluster, Security and Cleanroom DLP

- **Privilege-separated multi-user gateway `xbridge-node`**: one entry point serves all accounts on a host; password checks run inside an isolated `xbridge-pam.service` broker so `xbridge-node` never holds the `shadow` group.
- **Zero-config TLS & multi-round 2FA**: `--auto-tls` bootstraps server certificates automatically; supports PAM / NIS / LDAP login with interactive **2FA / OTP / Duo MFA**.
- **1-click mTLS device pairing & remote revocation**: pair a workstation at login for passwordless reconnects (re-checking PAM account validity on every connection); inspect or revoke paired certificates remotely via `xb-client devices` and `xb-client revoke-device <fingerprint>`.
- **Per-session Desktop Profiles & VirtualGL**: publish profiles in `/etc/xbridge/profiles.d/*.conf` (XFCE, lightweight `light-eda`, terminal, with `opengl=auto|vgl|software` VirtualGL GPU integration) and environment hooks in `/etc/xbridge/pre-session.d/*.sh`.
- **Cluster routing & Mode-1 Admin Co-Viewing**: multi-node session catalog and routing; Mode-1 Admin Assist / Shadow co-viewing (isolates other admins' desktops and blocks clipboard/file channels on shadow links).
- **Cleanroom DLP & SIEM JSONL audit**: directional `--clipboard-policy bidirectional|c2s-only|s2c-only|off` and `--file-policy bidirectional|upload-only|download-only|off`; `--audit-log stderr|off|PATH` emits JSONL SIEM records with SHA-256 file digests (see [deployment guide section 6](docs/deployment.md#6-数据出口策略审计日志与-pam-双因素)).
- **Zero-downtime upgrades & user self-service**: `.deb` / `.rpm` upgrades gracefully restart only stateless gateway/PAM units and **never interrupt running `xbridge-session@<UID>` desktops**; users can manage their own daemon via `/usr/bin/xb-restart-self [--check|--force]` (with `man1` manual pages) without `sudo`.

---

## Native Windows Viewer Experience

- **Adaptive Direct3D 11 / GDI presenter**: zero static `d3d11`/`dxgi` PE imports; automatically enables `DXGI Waitable SwapChain(latency=1)`, hardware `XBL1` layer composition, and `Present1` dirty rectangles when GPU acceleration is available (including vGPU VMs and RDP), falling back cleanly to GDI otherwise.
- **Ultrawide & HiDPI scaling**: up to `7680×2160` (ultrawide / dual-4K) canvases, viewport-clipped `Lanczos-2` / `Catmull-Rom` scaling, and arbitrary multi-monitor selection via `F8`.
- **Single host shortcut `F8` (zero key collisions)**: eliminates all `Ctrl+Alt+*` host bindings so nothing collides with Linux desktops, Cadence Virtuoso, Emacs, or nested VNC; fullscreen mode passes `Alt+Tab`, `Win`, and `Alt+F4` straight to Linux, with a draggable auto-slimming top `Capsule`.
- **Resumable directory transfers & dual clipboard sync**: batch file and folder upload/download, search, remote Inbox/Outbox rename/move/delete, and prefix-verified interrupted transfer resume; bidirectional UTF-8 clipboard and X11 `PRIMARY` selection (highlight-to-copy, middle-click-to-paste) governed by server DLP policy.

See [viewer operation](docs/deployment.md#查看器操作) and [`packaging/windows.txt`](packaging/windows.txt) for details.

---

## Build and test quickstart

Verified on Ubuntu 26.04 x86_64. Runs entirely as an unprivileged user without installing an X server or touching the host `DISPLAY`. See the [deployment guide](docs/deployment.md) for full dependencies and target matrices.

~~~bash
tests/preflight.sh --all   # check build tools and source digests
make test                  # fmt, workspace unit tests, Linux + Windows clippy --all-targets -D warnings, packaging syntax
make check                 # test + build custom Xvfb and run frame-by-frame pixel and fault-injection regressions
make windows               # cross-build Windows x64 client binaries (xb-viewer.exe, xb-client.exe, etc.)
~~~

Building the universal `glibc 2.28` and dedicated `RHEL 7.9 (glibc 2.17)` 6-package release set requires Zig 0.13.0, `cargo-zigbuild`, `cpio`, and the pinned Ubuntu amd64 `libmd-dev` package:

~~~bash
# SHA-256: 78fdcf9b240ad5d6f52d6ed780885e494f7381a26e13975c394de5f58239433e
export LIBMD_DEB=/path/to/libmd-dev_1.1.0-2build4_amd64.deb
make release-packages                       # fresh build of all 6 deliverables + unified SHA256SUMS, deterministic RPM check & dual Wine tests
make release-packages-full                  # same, plus full tests/packaged.py --full end-to-end acceptance
~~~

To reproduce a release build, use the same commit and toolchain and pass the `SOURCE_DATE_EPOCH` recorded in `BUILD.txt` (`release-packages` never reuses stale artifacts and atomically replaces only the current version's seven files). Standalone release verification suites:

~~~bash
python3 tests/v09_commercial_readiness.py   # glibc 2.28 / .deb / .rpm, Cleanroom DLP + audit, multi-round 2FA
python3 tests/v08_architecture_security.py  # privilege separation, transport security, adversarial bounds
python3 tests/v07_vnc_standards.py          # clipboard, PRIMARY selection, shortcut & session standards
python3 tests/packaged.py                   # archive manifests, licenses, GLIBC ceilings & live desktop checks
~~~

---

## Documentation

- **Core guides**: [Deployment and operations](docs/deployment.md) · [Architecture](docs/architecture.md) · [`XBR3` protocol specification](docs/protocol.md) · [Dual listeners & QUIC](crates/transport/QUIC.md) · [Licensing audit](docs/license-audit.md) · [Roadmap](PLAN.md#12-首轮开发任务)
- **Heavy EDA & layout benchmarks**:
  - [`W0–W2` dense layout latency & online auto-tiering (`v1.3.0`)](docs/benchmarks/eda-latency.md) · [Giant layout layer copy & parallel LZ4 blocks (`v1.2.0`)](docs/benchmarks/eda-heavy.md)
  - [Virtuoso layout](docs/benchmarks/virtuoso.md) · [Layout pan and zoom](docs/benchmarks/virtuoso-motion.md) · [Selection and highlight](docs/benchmarks/virtuoso-selection.md) · [Application exit](docs/benchmarks/virtuoso-exit.md)
- **Capture, codecs & window dragging**:
  - [Capture baseline](docs/benchmarks/p0.md) · [Transport baseline](docs/benchmarks/p1.md) · [Live desktop](docs/benchmarks/p2.md) · [Lines and raster](docs/benchmarks/p5.md) · [Text and patterns](docs/benchmarks/p6.md) · [Lossless codec comparison](docs/benchmarks/p7.md)
  - [Drag and background recovery](docs/benchmarks/p3.md) · [Visible canvas](docs/benchmarks/p4.md) · [1440p and 4K drag](docs/benchmarks/p3-screens.md) · [Composite terminal drag](docs/benchmarks/drag-composite.md) · [Scaled viewer drag](docs/benchmarks/drag-repaint.md)
- **WAN transport & interactive resilience**:
  - [Interaction and recovery](docs/benchmarks/p8.md) · [Key release under blocked frames](docs/benchmarks/p8-input.md) · [Preview packets and stability](docs/benchmarks/p9.md) · [Pipelined send and partial repaint](docs/benchmarks/p7-window.md) · [Measured drag latency](docs/benchmarks/p7-drag.md)
  - [4K window copy merge](docs/benchmarks/p7-merge.md) · [Wake, cursor and click](docs/benchmarks/p7-wake.md) · [Adaptive bandwidth](docs/benchmarks/p7-adaptive.md) · [rise4 comparison](docs/benchmarks/p7-rise4.md) · [TCP jitter and loss](docs/benchmarks/p7-netem.md) · [Chromium scrolling](docs/benchmarks/p7-translation.md)

---

## Licensing

Original X-Bridge material is licensed under the **[GNU General Public License version 3 only (`GPL-3.0-only`)](LICENSE)**. Personal, academic and internal commercial use are permitted under the GPLv3.

When distributing binaries of this program or modified versions, provide Corresponding Source and license notices under GPLv3 section 6. Third-party code and upstream X.Org patch context retain their own licenses; see the [licensing audit (Chinese)](docs/license-audit.md) and [patch notices](xserver/NOTICE). This license applies to versions carrying these notices; earlier releases retain their accompanying terms.

## Security notice

This release binary does not yet carry an Authenticode digital signature. For production deployments, verify `SHA256SUMS` from a trusted channel first and validate together with server TLS fingerprint pinning, DLP policy and your organisation's security requirements.
