# gliff-perf patch (`patch-gliff-perf-v2`)

Reversible pre-built binary overlay (`x86_64` and `aarch64`) for [omacom/gliff#208](https://github.com/omacom/gliff/pull/208) on top of stock Gliff `0.5.0` / `0.5.1` (`cf31e7d`).

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/avillagran/gliff/patch/gliff-perf/install.sh | bash
```

## Check status

```bash
curl -fsSL https://raw.githubusercontent.com/avillagran/gliff/patch/gliff-perf/install.sh | bash -s -- --check
```

## Uninstall (restore stock Gliff)

```bash
curl -fsSL https://raw.githubusercontent.com/avillagran/gliff/patch/gliff-perf/install.sh | bash -s -- --uninstall
```

## What's included

- **Intel Ivy Bridge / Haswell (`i965`)**: hardware VA-API VBR encoding (`QP=16`, debounced rate updates). Install `libva-intel-driver` if not already present (`sudo pacman -S libva-intel-driver`).
- **Apple Silicon (`libva-v4l2request`)**: lazy VA-API decode surface export.
- **`gliff-sw` (CPU tier)**: SSE4.1 conversion, zero-copy dirty-band I420, live OpenH264 rate updates, single-slice 1-thread mode on `<=4`-thread hosts, and 30 s idle hibernate.
- **`gliff-server`**: idle frame dedupe, 250 ms capture backoff, non-blocking `AsyncFd` stdio, and forced recapture on CPU stream reconfigure / hibernated keyframe requests.

## Safety & verification

- Verifies that `/usr/bin/gliff*` matches an unmodified `gliff` `0.5.0` / `0.5.1` pacman package before installing.
- Checks SHA-256 hashes of both the release archive from [`patch-gliff-perf-v2`](https://github.com/avillagran/gliff/releases/tag/patch-gliff-perf-v2) and each extracted binary (`gliff`, `gliff-server`, `gliff-probe`).
- Backs up the original binaries to `/var/lib/omarchy-patches/gliff-perf/backup` and rolls back automatically on error.
