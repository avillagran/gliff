# gliff-perf full patch (`patch-gliff-perf-v8`)

Reversible pre-built binary overlay (`x86_64` and `aarch64`) on top of stock Gliff `0.4.x` / `0.5.x`, bundling all 20 open feature and performance pull requests from [avillagran/gliff](https://github.com/avillagran/gliff).

## Install or upgrade

```bash
curl -fsSL https://raw.githubusercontent.com/avillagran/gliff/patch/gliff-perf/install.sh | bash
```

## Check status

```bash
curl -fsSL https://raw.githubusercontent.com/avillagran/gliff/patch/gliff-perf/install.sh | bash -s -- --check
```

## Uninstall (restore stock Gliff & official menu)

```bash
curl -fsSL https://raw.githubusercontent.com/avillagran/gliff/patch/gliff-perf/install.sh | bash -s -- --uninstall
```

## What's included

### Performance & Media
- **[omacom/gliff#208](https://github.com/omacom/gliff/pull/208)**: Intel Ivy Bridge/Haswell (`i965`) VA-API VBR encoding (`QP=16`, debounced rate updates), Apple Silicon (`libva-v4l2request`) lazy VA-API decode surface export, `gliff-sw` SSE4.1 / zero-copy dirty-band I420 / live OpenH264 rate updates / 1-thread single-slice on `<=4`-thread hosts / 30 s idle hibernate, `gliff-server` idle frame dedupe, 250 ms capture backoff, and non-blocking `AsyncFd` stdio.
- **[omacom/gliff#169](https://github.com/omacom/gliff/pull/169)**: Pause video streaming (`stream-pause`) for background tabs and minimized/hidden-workspace windows (retaining the latest capture for instant resume; falls back to DPB-only decode discard on older servers).
- **[omacom/gliff#160](https://github.com/omacom/gliff/pull/160)**: Sharp local-network startup bitrate and VBV window on LAN round trips.
- **[omacom/gliff#170](https://github.com/omacom/gliff/pull/170)**: Skip forwarding password-manager clipboard selections (`x-kde-passwordManagerHint`) from `gliff-server`.

### Multi-Machine, External Screens & Foreign Desktops
- **[#99](https://github.com/omacom/gliff/pull/99), [#101](https://github.com/omacom/gliff/pull/101), [#102](https://github.com/omacom/gliff/pull/102), [#103](https://github.com/omacom/gliff/pull/103)**: Remote `gliff-server` install, `--stdio` viewer, `--position` headless placement, and using another machine's screen as an external monitor.
- **[#105](https://github.com/omacom/gliff/pull/105), [#106](https://github.com/omacom/gliff/pull/106), [#108](https://github.com/omacom/gliff/pull/108), [#109](https://github.com/omacom/gliff/pull/109)**: Edge control (`--control`), in-window control UI, offering updated `gliff-server` to older hosts, and bidirectional control clipboard.
- **[#131](https://github.com/omacom/gliff/pull/131), [#135](https://github.com/omacom/gliff/pull/135), [#147](https://github.com/omacom/gliff/pull/147), [#148](https://github.com/omacom/gliff/pull/148)**: Native RDP, VNC, and RustDesk tabs, RustDesk multi-monitor picker and detached monitor windows, and RustDesk remote audio playback.
- **[#133](https://github.com/omacom/gliff/pull/133), [#134](https://github.com/omacom/gliff/pull/134)**: `gliff-server --vnc` and using a tablet as an external screen from the window.

### SSH setup
- **[omacom/gliff#209](https://github.com/omacom/gliff/pull/209)**: Inline ports (`user@host:2222`), a bare `user@host` that also reaches gliff-osx and gliff-win on port 2222 when the system's own SSH server answers on port 22, clear SSH errors, and one-click SSH key creation.

### Computer Use (MCP)
- **[omacom/gliff#195](https://github.com/omacom/gliff/pull/195)**: `gliff mcp` and title-bar CUA control over SSH.

## Safety & verification

- Verifies that `/usr/bin/gliff*` matches an unmodified `gliff` `0.4.x` / `0.5.x` pacman package on first install, and preserves the original backup in `/var/lib/omarchy-patches/gliff-perf/backup` across in-place upgrades.
- Removes stale local overrides (`~/.local/opt/gliff`, `~/.local/bin/gliff*`, `/usr/local/bin/gliff*`, and `~/.local/share/applications/gliff.desktop`) on both install and `--uninstall` so the launcher always uses the official `/usr/share/applications/gliff.desktop` and `/usr/bin/gliff`.
- Installs missing runtime packages (`libvpx`, `opus`) via `pacman -S --needed` when needed.
- Checks SHA-256 hashes of both the release archive from [`patch-gliff-perf-v8`](https://github.com/avillagran/gliff/releases/tag/patch-gliff-perf-v8) and each extracted binary (`gliff`, `gliff-server`, `gliff-probe`), rolling back automatically on error.
