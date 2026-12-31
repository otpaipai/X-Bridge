# X-Bridge

**English** · [中文](README.md)

> **v1.3.0-preview** · Lossless X11 remote desktop for Linux EDA / CAD / HPC workloads (`XBR2`)

*Most of the linked deployment, protocol, architecture and benchmark documents are currently written in Chinese.*

## Core value

X-Bridge delivers a lossless remote desktop for graphical Linux EDA, CAD and HPC applications using **ThinX X11 semantics** and **XEDA tile** encoding:

- The renderer is a custom `Xvfb` (captures X11 drawing semantics, no GPU required); the server is written in Rust.
- Clients are the Win32 GUI viewer `xb-viewer.exe` and the `xb-client` CLI.
- Native listeners use **TCP/TLS 1.3** and **[QUIC/UDP](crates/transport/QUIC.md)** on the same port by default. The Windows launcher tries QUIC first and falls back to TCP when UDP is unavailable. Both transports and the **SSH** subsystem share sessions. `1.1.x` servers listen on UDP only with `--quic` (new clients automatically fall back to TCP); allow `14500/udp` through firewalls for cross-host QUIC.
- **Not compatible with RFB (VNC), Xpra, legacy `XBR1` (`0.9.x` and earlier), `v1.0.0` (`0x7fffff`), or `v1.1.0` (`0xffffff`).** `v1.3.0-preview` keeps the **`XBR2`** (`VERSION = 2`) baseline at **`MIN_COMPAT_FEATURES = 0x1ffffff`** (interoperates with `v1.1.1`/`v1.1.2`/`v1.2.0`), with full `NEGOTIATE = 0xfffffff`; optional feature bits (`25`/`26`/`27`) are used only when both peers support them. When upgrading from `1.1.0` or earlier, update clients, gateways, and servers together. See [deployment guide section 5](docs/deployment.md#5-预览包的安装升级和移除).

## One-command installation

Universal Linux binaries are built against **glibc 2.28+**, alongside a dedicated **RHEL / CentOS 7.9 (`glibc 2.17`, `systemd 219`)** build:

| Target | Package | Install |
|---|---|---|
| RHEL / Rocky / AlmaLinux 8 & 9 | `xbridge-1.3.0.preview-1.el8.x86_64.rpm` | `sudo dnf install ./xbridge-1.3.0.preview-1.el8.x86_64.rpm` |
| RHEL / CentOS 7.9 (dedicated) | `xbridge-1.3.0.preview-1.el7_9.x86_64.rpm` | `sudo yum install ./xbridge-1.3.0.preview-1.el7_9.x86_64.rpm` |
| Debian 11+ / Ubuntu 20.04–26.04 | `xbridge_1.3.0.preview-1_amd64.deb` | `sudo apt install ./xbridge_1.3.0.preview-1_amd64.deb` |
| Other Linux (portable, glibc 2.28+) | `X-Bridge-1.3.0-preview-linux-glibc2.28-x64.tar.gz` | Unpack and run `./check-runtime.sh`; no service install needed |
| RHEL / CentOS 7.9 (portable, glibc 2.17) | `X-Bridge-1.3.0-preview-linux-rhel7.9-x64.tar.gz` | Unpack and run `./check-runtime.sh`; no service install needed |
| Windows x64 | `X-Bridge-1.3.0-preview-windows-x64.zip` | Unpack and run `xb-viewer.exe` |

On Ubuntu and Debian the recommended packages include XFCE, CJK fonts and input methods. To reuse a site desktop, run `sudo apt install --no-install-recommends ./xbridge_1.3.0.preview-1_amd64.deb` and install any required desktop or terminal separately. Prefer the system gateway on shared hosts. Personal services need distinct ports or SSH-only access.

SLES 15 can install the `.rpm` with `zypper install`. Release filenames use `.preview` to match GitHub Release download names verbatim (so `sha256sum -c SHA256SUMS` works directly on downloaded files), while `.deb`/`.rpm` internal metadata retains `~preview` for proper package sorting. The on-demand activator supports Python 3.6+ (including EL8 `platform-python`). See the [deployment guide](docs/deployment.md#5-预览包的安装升级和移除) for installation, upgrade, removal and the per-distribution test matrix. Packages are unsigned previews; verify `SHA256SUMS` obtained from a trusted channel first.

After installing, run `/opt/xbridge/check-runtime.sh --desktop auto --real-home` as the desktop user. For remote access, start the system gateway with `sudo systemctl enable --now xbridge-node` and connect to `HOST:14500`. The personal service requires linger and defaults to loopback at `127.0.0.1:14501`. Choose one service per account. Press F8 for connection details, canvas limits and transfer paths.

The packaged gateway and personal service default to Linux login through the dedicated `xbridge` PAM service. Paired devices need account approval on each new connection without another password prompt. The portable archive defaults to the separate password set with `xb-server passwd`.

For AD accounts, run `sudo /opt/xbridge/check-runtime.sh --auth USER CLIENT_IP` as an administrator to check the gateway and desktop PAM policies. Installations and upgrades check SSSD mappings without changing them by default. With site approval, set `XBRIDGE_SSSD_AD=example.com` on the RPM command to add a missing mapping and restart an active SSSD in the same transaction. See the [deployment guide](docs/deployment.md#ad-与-sssd-的远程登录授权).

## `v1.3.0-preview` highlights

- **`512 KiB` stream-calibrated Stage-2 online auto-compression**: `--compression auto` now selects `LZ4 / Zstd-1 / Zstd-4` online via a causal CPU + network cost model (`XB_AUTO_TIER_COST=1`), combining `<= 1/s` idle isolated `512 KiB` `StreamEncoder` micro-probes with client `Receipt` decode/apply feedback (`6/6` zero-loss hit across `1000 / 100 / 10 Mbit/s` held-out projections; `>= 50 MB/s` LAN hard lock to `LZ4`, seamless low→high→low re-seeding with automatic `ZSTD_STREAM_RESET`); adds `serve --strict-lossless`.
- **2× smoother strict-lossless dense EDA pipeline over `1.2.0`**: promotes fused Xvfb 32-bpp layer readback (`XB_FAST_LAYER_READ`), `XBL1` `pread64` direct read + `32 MiB` high-water `ImagePool` (`XB_CAPTURE_POOL`), persistent `Lz4WorkerPool`, optional `FEAT_LZ4_FINE_BLOCKS` (`1 << 27`, `256 KiB` min-block `0x61`), `XEDA v3` `encode_append` + `21 KiB` `TileScratch` + balanced 6-band batch unpack, and `O(1)` full-layer buffer swaps. [Dense benchmarks](docs/benchmarks/eda-latency.md): Xvfb readback `10.78 → 3.81–4.13 ms` (`-58%`), pan intervals `42.26 / 34.00 → 17.45 / 16.56 ms` (`72–78 / 84` frames painted), continuous dense zoom interval `113.18 → 47.33 ms` (`16 → 31–33 / 40` frames painted), arrow-key-to-visible `107.95 → 83.95–85.78 ms` (`0` spikes `>200 ms`).
- **Capture/resize socket-timeout & `BUSY` slot self-healing**: `Slot::settle()` drains late replies, restores geometry, and upgrades forced baselines across timeouts and stuck non-zero `BUSY` slots (`20/20` fault-injection reconnects).
- **Retains all `v1.2.0` / `v1.1.x` capabilities**: default dual TCP/TLS 1.3 + QUIC/UDP listeners & 500 ms client auto-probe, cross-gateway cancellable previews, `FEAT_LAYER_COPY` / `FEAT_LZ4_BLOCKS` & 2-frame LAN overlap, dedicated RHEL / CentOS 7.9 (`glibc 2.17`, `systemd 219`) builds, `xb-restart-self --force`: `XBL1` `32` layers / `256 MiB` budget / `192 MiB` `MAX_BODY` (`FEAT_V111_LAYER_CAPACITY = 1 << 24`), `/usr/bin/xb-restart-self` and `man1` pages, `RedirectDrawAutomatic` GPU layers, multi-stream QUIC & ephemeral `PREVIEW_FRAME` (`tag = 4`), 512 KiB streaming Zstd, safe SIMD kernels, `MIT-SHM` `64×64` dirty-tile filter, LCD subpixel glyphs, DXGI `Waitable SwapChain(latency=1)`, and launcher/GDI recovery (`05a1676` / `f3a6caf`).

## Enterprise and cluster features

- **Multi-user gateway** `xbridge-node`: one entry point serves many accounts. Password checks go through a separate, privilege-separated `xbridge-pam.service` broker, so `xbridge-node` does not hold the `shadow` group.
- **Zero-config TLS**: `--auto-tls` generates certificates; NIS / LDAP / PAM password login with interactive multi-round **2FA / OTP / Duo MFA**.
- **1-click mTLS device pairing**: tick "remember and pair this PC" at login for password-less reconnects; list and revoke devices remotely with `xb-client devices` and `xb-client revoke-device <fingerprint>`.
- **Per-session Desktop Profiles**: `/etc/xbridge/profiles.d/*.conf` publishes desktop environments (for example lightweight `light-eda`); `/etc/xbridge/pre-session.d/*.sh` adds global environment hooks.
- **Cluster and collaboration**: multi-node session routing; Mode-1 Admin Assist / Shadow co-viewing (other admins' desktops stay isolated).
- **Seamless X11 projection**: user sessions share `/tmp/.X11-unix`; SSH, LSF and Slurm interactive jobs can set `DISPLAY=:<N>` to show GUI/EDA programs on an existing desktop.
- **Cleanroom DLP and audit**: `--clipboard-policy bidirectional|c2s-only|s2c-only|off`, `--file-policy bidirectional|upload-only|download-only|off`; `--audit-log stderr|off|PATH` emits JSON SIEM audit logs with SHA-256 digests. See [deployment guide section 6](docs/deployment.md#6-数据出口策略审计日志与-pam-双因素).
- **Zero-downtime upgrades**: `.deb` / `.rpm` upgrades only gracefully restart the stateless gateway and PAM services and never interrupt running `xbridge-session@<UID>` desktops (check the directional compatibility matrix in [deployment guide section 5](docs/deployment.md#5-预览包的安装升级和移除) before upgrading live nodes).

## Viewer experience

- **Batch transfers and folders**　Send multiple files or an entire directory. After an interruption, reselect the same file and destination to verify and resume the transfer. With bidirectional file access, you can rename, move or permanently delete items within Inbox or Outbox. Browse Outbox to filter, open subfolders and select items with Ctrl or Shift. Existing items are preserved.
- **Selected monitors**　Use F8 to select displays individually. Uncheck the last one to restore the window. Gaps between selected displays hide the corresponding part of the remote desktop. Prefer adjacent screens.

- **Scaling**: HiDPI, viewport-clipped `Lanczos-2` / `Catmull-Rom` scaling; up to `7680×2160` ultrawide or dual-4K.
- **One host shortcut, `F8`**: opens the viewer menu (full screen / all monitors, send keys, display and zoom, transfer and clipboard, connection status, disconnect). There are no `Ctrl+Alt+*` combinations, so nothing conflicts with Linux desktops, EDA tools, Emacs or nested VNC.
- **Fullscreen system-key passthrough**: `Alt+Tab`, `Win` and `Alt+F4` go straight to the remote Linux desktop in fullscreen; windowed mode keeps normal Windows behaviour.
- **Top `Capsule`**: horizontally draggable and auto-slimming when a notice appears.
- **Seamless reconnect**: transient network drops reconnect automatically; the same owner can take over the primary seat; a desktop logout exits the viewer cleanly.
- **Clipboard**: bidirectional UTF-8 clipboard and X11 `PRIMARY` selection (select to copy, middle-click to paste) are ON by default, governed by server DLP policy; prohibited directions are grayed out.

See [viewer operation](docs/deployment.md#查看器操作) and [`packaging/windows.txt`](packaging/windows.txt) for details.

## Build and test quickstart

Verified on Ubuntu 26.04 x86_64. Run as a normal user; no X server is installed and the current `DISPLAY` is not used. See the [deployment guide](docs/deployment.md) for full dependencies and per-target tests.

~~~bash
tests/preflight.sh --all   # check build tools and source digests
make test                  # fmt, workspace tests, Linux + Windows clippy --all-targets -D warnings, packaging syntax
make check                 # test + build Xvfb and run frame-by-frame and fault regressions
make windows               # cross-build Windows x64 (xb-viewer.exe etc.)
~~~

The glibc 2.28 package build also requires Zig 0.13.0, `cargo-zigbuild`, `cpio`, and the Ubuntu amd64 development package shown below. Set `LIBMD_DEB` to the local file. The builder verifies its SHA-256 digest.

~~~bash
# SHA-256 78fdcf9b240ad5d6f52d6ed780885e494f7381a26e13975c394de5f58239433e
export LIBMD_DEB=/path/to/libmd-dev_1.1.0-2build4_amd64.deb
make release-packages                       # fresh build of all 6 deliverables (incl. RHEL 7.9), staged validation, 6-line SHA256SUMS
make release-packages-full                  # same, plus full tests/packaged.py --full acceptance
~~~

`release-packages` (`packaging/release.sh`) never reuses stale packages and replaces only this version's seven files (preserving any other versions in `dist/`).

To reproduce a release, use the same commit and toolchain and set `SOURCE_DATE_EPOCH` to the value in the package’s `BUILD.txt`. For v0.9.1-preview use `SOURCE_DATE_EPOCH=1798367252`.

Release acceptance tests:

~~~bash
python3 tests/v09_commercial_readiness.py   # glibc 2.28 / .deb / .rpm, DLP + audit, multi-round 2FA
python3 tests/v08_architecture_security.py
python3 tests/v07_vnc_standards.py
python3 tests/packaged.py
~~~

## Documentation

- [Plan and progress](PLAN.md#12-首轮开发任务) · [Retrospective and next steps](PLAN.md#13-阶段复盘与下一步)
- [Deployment and operation](docs/deployment.md) · [Architecture](docs/architecture.md) · [Protocol](docs/protocol.md)

**Benchmarks and measurement reports**

- Capture and transport: [capture](docs/benchmarks/p0.md) · [transport](docs/benchmarks/p1.md) · [live desktop](docs/benchmarks/p2.md)
- Window drag and canvas: [drag and background recovery](docs/benchmarks/p3.md) · [visible canvas](docs/benchmarks/p4.md) · [1440p and 4K drag](docs/benchmarks/p3-screens.md) · [Composite terminal drag and app startup](docs/benchmarks/drag-composite.md) · [scaled viewer terminal drag](docs/benchmarks/drag-repaint.md)
- EDA scenarios: [Virtuoso layout](docs/benchmarks/virtuoso.md) · [layout pan and zoom](docs/benchmarks/virtuoso-motion.md) · [selection and highlight](docs/benchmarks/virtuoso-selection.md) · [application exit](docs/benchmarks/virtuoso-exit.md)
- Encoding: [lines and raster](docs/benchmarks/p5.md) · [text and patterns](docs/benchmarks/p6.md) · [lossless codec comparison](docs/benchmarks/p7.md)
- Interaction and recovery: [interaction and recovery](docs/benchmarks/p8.md) · [key release under blocked frames](docs/benchmarks/p8-input.md) · [preview package and stability](docs/benchmarks/p9.md)
- Transport tuning: [pipelined send and partial repaint](docs/benchmarks/p7-window.md) · [measured drag position and latency](docs/benchmarks/p7-drag.md) · [4K window copy merge](docs/benchmarks/p7-merge.md) · [wake, cursor and click](docs/benchmarks/p7-wake.md) · [bandwidth changes and frame latency](docs/benchmarks/p7-adaptive.md) · [rise4 comparison](docs/benchmarks/p7-rise4.md) · [TCP jitter and loss](docs/benchmarks/p7-netem.md) · [Chromium scrolling and same-host comparison](docs/benchmarks/p7-translation.md)

## Licensing

Original X-Bridge material is dual-licensed under the **[GNU AGPL version 3 only](LICENSE)** or a **[separate commercial agreement](COMMERCIAL.md)**. Commercial use is permitted under the AGPL. Contact [@otpaipai](https://github.com/otpaipai) to arrange alternative terms in writing.

When distributing binaries, provide Corresponding Source under section 6. If you modify the program and your version supports remote network interaction, section 13 requires a prominent offer of free access to that version's Corresponding Source for all users interacting with it remotely over a network.

Third-party code and upstream X.Org patch context retain their own licenses. See the [licensing audit (Chinese)](docs/license-audit.md) and [patch notices](xserver/NOTICE). Dual licensing applies to versions carrying these notices. Earlier releases retain their accompanying terms.

## Security notice

This preview binary does not yet carry an Authenticode digital signature. For production deployments, validate it together with server TLS fingerprint pinning, DLP policy and your organisation's security requirements.
