SHELL := /bin/bash
CARGO ?= cargo
PYTHON ?= python3
RUST_TARGET := target/release
CFLAGS ?= -O2 -g -Wall -Wextra -Werror

.PHONY: all preflight xserver rust test check suite replay benchmark report windows
all: xserver build/scene rust

preflight:
	tests/preflight.sh

xserver:
	xserver/build.sh

build/scene: tests/scene.c tests/text.c
	mkdir -p build
	$(CC) -std=c11 $(CFLAGS) $^ -o $@ $$(pkg-config --cflags --libs x11 xext xrender xcb freetype2)

build/ticker build/marker_probe build/paint_cases build/scroll build/ruler: build/%: tests/%.c
	mkdir -p build
	$(CC) -std=c11 $(CFLAGS) $< -o $@ $$(pkg-config --cflags --libs x11)

build/drag_probe: tests/drag_probe.c
	mkdir -p build
	$(CC) -std=c11 $(CFLAGS) $< -o $@ $$(pkg-config --cflags --libs x11 xtst)

.PHONY: drag-visible drag-merge drag-composite drag-repaint
# Exercise root Copy and Underlay even on automatic-redirect desktops.
# drag-composite covers native layer placement on the same workload.
drag-merge: all windows build/inspect_x11 build/drag_probe
	XB_LAYERS=0 $(PYTHON) tests/drag_visible.py --body --graphics split --merge-moves --require-merge --idle-wake --audit --period-ms 8 --seconds 3 --warm 1

drag-visible: all windows build/inspect_x11 build/drag_probe
	$(PYTHON) tests/drag_visible.py

# Optional real GTK workload, needs xfce4-terminal and xdpyinfo.
drag-composite: all build/inspect_x11
	$(PYTHON) tests/drag_composite.py

# Optional Wine regression for scaled dragging during unrelated WM_PAINTs.
drag-repaint: all windows build/inspect_x11 build/view_control.exe build/wine_input
	$(PYTHON) -B tests/drag_repaint.py

.PHONY: rtt-tools rtt
rtt-tools: build/ticker
	$(CARGO) build --locked --release -p xb-client --example rtt

rtt: all rtt-tools
	$(PYTHON) tests/rtt.py

build/view_control.exe: tests/view_control.c
	mkdir -p build
	x86_64-w64-mingw32-gcc -std=c11 $(CFLAGS) $< -o $@ -luser32 -lgdi32

# Opt-in Linux network namespaces. Do not make development or packaging
# dependent on permission to use network emulation.
.PHONY: netem-check netem-visible
netem-check: rust
	$(PYTHON) -B tests/netem.py --handshake

netem-visible: netem-check all windows build/ticker build/marker_probe build/wine_input build/inspect_x11
	$(PYTHON) -B tests/netem_matrix.py --repeats 1 --warm 2 --seconds 8

.PHONY: visible paint-cases
visible: all windows build/ticker build/marker_probe build/wine_input build/inspect_x11
	$(PYTHON) tests/rtt_viewer.py

paint-cases: all windows build/paint_cases build/view_control.exe build/wine_input build/inspect_x11
	$(PYTHON) tests/paint_viewer.py
	$(PYTHON) -B tests/initial_paint.py

rust:
	$(CARGO) build --locked --release --workspace

test:
	$(PYTHON) -B tests/eda_observer.py
	$(PYTHON) -B tests/eda_latency_checks.py
	$(PYTHON) -B tests/netem_checks.py
	$(PYTHON) -B tests/v091_packaging.py
	$(CARGO) fmt --all --check
	$(CARGO) test --workspace --locked
	$(CARGO) clippy --workspace --locked --all-targets -- -D warnings
	$(CARGO) clippy --locked --target x86_64-pc-windows-gnu -p xb-client --all-targets -- -D warnings
	for f in tests/systemd_guest.sh packaging/build_compat.sh packaging/cc-compat.sh packaging/build.sh packaging/check-runtime.sh packaging/release.sh packaging/assets/bin/xb-gateway packaging/assets/bin/xb-user-serve packaging/assets/bin/xb-session-serve packaging/assets/bin/xb-node-serve; do bash -n "$$f" || exit 1; done
	for f in packaging/assets/debian/postinst packaging/assets/debian/prerm packaging/assets/debian/postrm packaging/assets/rpm/postin.sh packaging/assets/rpm/preun.sh packaging/assets/rpm/postin.el7.sh packaging/assets/rpm/preun.el7.sh packaging/assets/rpm/postun.sh; do sh -n "$$f" || exit 1; done
	for f in packaging/assets/bin/xb-activate-daemon.py packaging/assets/bin/xb-sssd-ad.py packaging/assets/bin/xb-restart-self.py packaging/deb.py packaging/rpm.py packaging/bundle.py tests/packaged.py tests/v091_packaging.py; do $(PYTHON) -B -m py_compile "$$f" || exit 1; done

check: test suite

suite: all
	$(PYTHON) tests/capture.py
	$(PYTHON) tests/capture.py --case faults
	$(MAKE) replay

replay: rust
	$(RUST_TARGET)/xb-replay build/traces/suite probe >build/suite-replay.log
	$(RUST_TARGET)/xb-replay build/traces/suite pixels >build/pixels-replay.log
	$(RUST_TARGET)/xb-replay build/traces/faults faults >build/faults-replay.log
	$(PYTHON) tests/negative.py
	$(PYTHON) tests/summarize.py

benchmark: xserver build/scene
	$(PYTHON) tests/bench.py

report:
	$(PYTHON) tests/summarize.py --timing

windows:
	$(CARGO) build --release --locked --target x86_64-pc-windows-gnu -p xb-replay -p xb-client

.PHONY: links provision
provision: suite
	$(PYTHON) tests/provision.py

links: suite
	$(PYTHON) tests/links.py

build/inspect_x11: tests/inspect_x11.c
	mkdir -p build
	$(CC) -std=c11 $(CFLAGS) $< -o $@ $$(pkg-config --cflags --libs x11 xfixes)

.PHONY: desktop desktop-pixels ingress lifecycle cursor files clipboard
desktop: all build/inspect_x11
	$(PYTHON) tests/desktop.py

desktop-pixels: all build/inspect_x11
	$(PYTHON) tests/desktop.py --pixels

ingress: all build/inspect_x11
	$(PYTHON) tests/ingress.py

lifecycle: all build/inspect_x11
	$(PYTHON) tests/interrupt_display.py
	$(PYTHON) tests/lifecycle.py
	$(PYTHON) tests/reap.py

cursor: all build/inspect_x11
	$(PYTHON) tests/cursor.py

files: all build/inspect_x11
	$(PYTHON) tests/auxiliary.py
	$(PYTHON) tests/files.py

build/clipboard_owner: tests/clipboard_owner.c
	mkdir -p build
	$(CC) -std=c11 $(CFLAGS) $< -o $@ $$(pkg-config --cflags --libs x11)

clipboard: all build/inspect_x11 build/clipboard_owner
	$(PYTHON) tests/clipboard.py

.PHONY: ime resize grab duplex
duplex: all build/inspect_x11
	$(PYTHON) tests/duplex.py

grab: all build/inspect_x11
	$(PYTHON) tests/grab.py

ime: all build/inspect_x11
	$(PYTHON) tests/ime.py

resize: all build/inspect_x11
	$(PYTHON) tests/resize.py

build/eda_probe: tests/eda_motion.h
build/eda_probe: TEST_XI := xi
build/eda_probe: CFLAGS += -pthread
build/turn_clock: tests/button_clock.c
	mkdir -p build
	$(CC) -std=c11 $(CFLAGS) -DXB_TEST_PATH_CHANGE $< -o $@ $$(pkg-config --cflags --libs x11 xtst)

build/wine_input build/button_clock build/eda_probe: build/%: tests/%.c
	mkdir -p build
	$(CC) -std=c11 $(CFLAGS) $< -o $@ $$(pkg-config --cflags --libs x11 xtst $(TEST_XI))

# Only build the fixtures here. Starting Virtuoso requires an explicit site.
.PHONY: eda-tools
eda-tools: all windows build/inspect_x11 build/wine_input build/eda_probe build/view_control.exe

.PHONY: browser-motion wine integration window-cases drag-check drag-benchmark resource-cases pan-check
.PHONY: slow-link browser browser-viewer flow mixed navigation
mixed: all windows build/inspect_x11 build/button_clock build/wine_input
	$(PYTHON) tests/mixed.py --wake --scroll

navigation: all windows build/inspect_x11 build/paint_cases build/eda_probe build/wine_input
	$(PYTHON) tests/navigation.py --batch

.PHONY: wake-slot wake profiles cluster
cluster: all build/inspect_x11
	$(PYTHON) tests/cluster_auth_shadow.py

wake-slot: xserver build/paint_cases
	$(PYTHON) -B tests/first_paint.py
	$(PYTHON) tests/wake_slot.py

wake: all wake-slot build/inspect_x11 build/ticker
	$(PYTHON) tests/wake.py --cursor-only
	$(PYTHON) tests/wake.py --audit --modes optimized --seconds 2
	$(PYTHON) tests/window.py --idle-wake
	$(PYTHON) tests/window.py --idle-wake --adaptive

profiles: all windows build/inspect_x11 build/wine_input
	$(PYTHON) tests/launcher_profiles.py
	$(PYTHON) tests/launcher_auth.py

flow: all build/inspect_x11 build/ticker
	$(PYTHON) tests/window.py

browser: all build/inspect_x11
	$(PYTHON) tests/browser.py

browser-viewer: all windows build/inspect_x11 build/wine_input
	$(PYTHON) tests/browser.py --win32

browser-motion: all windows build/inspect_x11 build/wine_input build/ruler build/eda_probe
	$(PYTHON) tests/browser.py --win32 --motion

slow-link: all windows build/inspect_x11 build/wine_input
	$(PYTHON) tests/slow_link.py

wine: suite windows build/inspect_x11 build/wine_input
	$(PYTHON) tests/wine.py
	$(PYTHON) tests/viewer.py
	$(PYTHON) tests/exchange_viewer.py
	$(PYTHON) tests/launcher.py

window-cases: suite
	$(PYTHON) tests/capture.py --case windows
	$(PYTHON) tests/capture.py --case suite --modes split layers
	for mode in probe pixels split layers; do $(RUST_TARGET)/xb-replay build/traces/windows "$$mode" >"build/window-$$mode.log" || exit 1; done
	for mode in split layers; do $(RUST_TARGET)/xb-replay build/traces/suite "$$mode" >"build/suite-$$mode.log" || exit 1; done
	$(PYTHON) tests/windows.py

drag-check: all build/inspect_x11
	XB_LAYERS=0 $(PYTHON) tests/drag.py --quick --audit --modes pixels probe split layers

drag-benchmark: all build/inspect_x11
	$(PYTHON) tests/drag.py --rounds 5 --modes pixels probe split layers

resource-cases: window-cases
	$(PYTHON) tests/capture.py --case resources
	$(PYTHON) tests/capture.py --case suite --modes pixmaps
	$(PYTHON) tests/capture.py --case windows --modes pixmaps
	for mode in pixels split pixmaps; do $(RUST_TARGET)/xb-replay build/traces/resources "$$mode" >"build/resource-$$mode.log" || exit 1; done
	for scenario in suite windows; do $(RUST_TARGET)/xb-replay "build/traces/$$scenario" pixmaps >"build/$$scenario-pixmaps.log" || exit 1; done
	$(PYTHON) tests/resources.py

# These fixtures measure root pixmap promotion and its accounting.
pan-check: all
	XB_LAYERS=0 $(PYTHON) tests/panning.py

.PHONY: capture-stats scroll-check
capture-stats: all build/inspect_x11
	XB_LAYERS=0 $(PYTHON) tests/capture_stats.py
	XB_LAYERS=1 $(PYTHON) tests/capture_stats.py

scroll-check: all build/inspect_x11 build/scroll
	XB_LAYERS=0 $(PYTHON) tests/scroll.py
	XB_LAYERS=1 $(PYTHON) tests/scroll.py

.PHONY: raster-cases desktop-raster
raster-cases: window-cases
	$(PYTHON) tests/capture.py --case raster
	$(PYTHON) tests/capture.py --case suite --modes raster
	$(PYTHON) tests/capture.py --case windows --modes raster
	for mode in pixels split raster; do $(RUST_TARGET)/xb-replay build/traces/raster "$$mode" >"build/raster-$$mode.log" || exit 1; done
	for scenario in suite windows; do $(RUST_TARGET)/xb-replay "build/traces/$$scenario" raster >"build/$$scenario-raster.log" || exit 1; done
	$(PYTHON) tests/raster.py

desktop-raster: all build/inspect_x11
	$(PYTHON) tests/desktop.py --raster

.PHONY: text-cases desktop-masks budget-cases
budget-cases: all
	$(PYTHON) tests/capture.py --case budget
	for mode in probe flat; do $(RUST_TARGET)/xb-replay build/traces/budget "$$mode" >"build/budget-$$mode.log" || exit 1; done

text-cases: window-cases
	$(PYTHON) tests/capture.py --case text
	$(PYTHON) tests/capture.py --case suite --modes masks
	$(PYTHON) tests/capture.py --case windows --modes masks
	for mode in pixels flat masks; do $(RUST_TARGET)/xb-replay build/traces/text "$$mode" >"build/text-$$mode.log" || exit 1; done
	for scenario in suite windows; do $(RUST_TARGET)/xb-replay "build/traces/$$scenario" masks >"build/$$scenario-masks.log" || exit 1; done
	$(PYTHON) tests/text.py

desktop-masks: all build/inspect_x11
	$(PYTHON) tests/desktop.py --masks

.PHONY: codec-cases desktop-codec xeda-interop
codec-cases: resource-cases raster-cases text-cases
	$(PYTHON) tests/capture.py --case images
	$(PYTHON) tests/capture.py --case windows --modes flat
	$(PYTHON) tests/capture.py --case suite --modes flat
	for scenario in images text suite windows; do $(RUST_TARGET)/xb-replay compare "build/traces/$$scenario" flat || exit 1; done
	$(RUST_TARGET)/xb-replay compare build/traces/text masks
	$(RUST_TARGET)/xb-replay compare build/traces/raster raster
	$(RUST_TARGET)/xb-replay compare build/traces/resources pixmaps
	$(PYTHON) tests/compare.py

xeda-interop:
	$(CARGO) build --release --locked -p xb-image-codec --example vectors
	$(PYTHON) tests/xeda.py

desktop-codec: all build/inspect_x11
	$(PYTHON) tests/desktop.py --masks --xeda --delta

.PHONY: release-regression
release-regression: all windows build/inspect_x11 build/wine_input
	$(PYTHON) tests/p0_p1_profiles_integration.py
	$(PYTHON) tests/v07_vnc_standards.py
	$(PYTHON) tests/v08_architecture_security.py
	$(PYTHON) tests/v09_commercial_readiness.py --only 2
	$(PYTHON) tests/v09_commercial_readiness.py --only 3

.NOTPARALLEL: integration
integration: test links provision cluster codec-cases budget-cases desktop desktop-pixels desktop-raster desktop-masks desktop-codec lifecycle cursor files clipboard ime resize grab duplex flow wake ingress wine profiles paint-cases drag-check drag-merge pan-check capture-stats scroll-check navigation release-regression

.PHONY: package package-test package-test-full package-tools package-tools-full release-packages release-packages-full
package: xserver
	packaging/build.sh

package-tools: build/wine_input build/inspect_x11

package-tools-full: package-tools build/scene build/drag_probe build/ticker build/paint_cases build/view_control.exe build/scroll build/eda_probe

package-test: package package-tools
	$(PYTHON) tests/packaged.py --native

package-test-full: package package-tools-full
	$(PYTHON) tests/packaged.py --native --full

release-packages:
	bash packaging/release.sh

release-packages-full:
	FULL=1 bash packaging/release.sh
