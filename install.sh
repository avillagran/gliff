#!/usr/bin/env bash
# Reversible binary overlay for omacom/gliff#208:
#   - Intel Ivy Bridge / Haswell i965 VBR (QP=16, rate-update debounce)
#   - Apple Silicon libva-v4l2request lazy VA-API decode surface export
#   - gliff-sw SSE4.1, zero-copy dirty-band I420, live OpenH264 rate updates,
#     1-thread single-slice on <=4-thread hosts, 30s idle hibernate
#   - gliff-server idle frame dedupe, 250ms backoff, non-blocking AsyncFd stdio
#
# Usage: install.sh [--check | --uninstall]
set -euo pipefail

RELEASE_TAG="patch-gliff-perf-v2"
BASE_URL="https://github.com/avillagran/gliff/releases/download/${RELEASE_TAG}"
STATE_DIR="/var/lib/omarchy-patches/gliff-perf"
BINS=(gliff gliff-server gliff-probe)

X86_TAR="gliff-perf-0.5.1-x86_64.tar.gz"
X86_TAR_SHA="5da4c14c8aceab59ac6aa7c0195a1a52fcbf2193667d0106d5a9a2f03a4f83e4"
X86_GLIFF_SHA="858208342721d0e95c05efbb902acf73191a529428e4a2e559478ee3a1f0acb5"
X86_SERVER_SHA="dda37d428d1af5c474dc23e36522a9295a7bec11c46e65ac107bd1b397d8b667"
X86_PROBE_SHA="0860d57682eadd8850924b85239e558c71818299edabf7b144eb535b4ed7e922"

ARM_TAR="gliff-perf-0.5.1-aarch64.tar.gz"
ARM_TAR_SHA="9993c510761b3f646f9984518abedaf875ee829bcfe75771a0bd0e33b47644e4"
ARM_GLIFF_SHA="a501a4659c65fc3c40c59070a857d4f72763f49227c23ea9cc63adef9acba23c"
ARM_SERVER_SHA="06a25000bc5040db2fe018a80ded757aeb6fbf09cf0a4975720009d89628b6f2"
ARM_PROBE_SHA="4641e6726d62bde9081002f8e0df32dd8ad02a62950eb573380f2d0d0b0d786a"

mode="install"
case "${1:-}" in
  "") mode="install" ;;
  --check) mode="check" ;;
  --uninstall) mode="uninstall" ;;
  *) echo "Usage: install.sh [--check | --uninstall]" >&2; exit 1 ;;
esac
(( $# <= 1 )) || { echo "Usage: install.sh [--check | --uninstall]" >&2; exit 1; }

die() { echo "gliff-perf: $*" >&2; exit 1; }

[[ $EUID -ne 0 ]] || die "do not run as root; sudo is requested only for the install transaction"
for dep in curl tar sha256sum pacman sudo; do
  command -v "$dep" >/dev/null 2>&1 || die "missing dependency: $dep"
done

arch=$(uname -m)
case "$arch" in
  x86_64)
    tar_name="$X86_TAR"
    tar_sha="$X86_TAR_SHA"
    want_gliff="$X86_GLIFF_SHA"
    want_server="$X86_SERVER_SHA"
    want_probe="$X86_PROBE_SHA"
    ;;
  aarch64)
    tar_name="$ARM_TAR"
    tar_sha="$ARM_TAR_SHA"
    want_gliff="$ARM_GLIFF_SHA"
    want_server="$ARM_SERVER_SHA"
    want_probe="$ARM_PROBE_SHA"
    ;;
  *)
    die "unsupported architecture: $arch (expected x86_64 or aarch64)"
    ;;
esac

want_sha_for() {
  case "$1" in
    gliff) echo "$want_gliff" ;;
    gliff-server) echo "$want_server" ;;
    gliff-probe) echo "$want_probe" ;;
  esac
}

file_sha() {
  sha256sum "$1" | awk '{print $1}'
}

is_patched() {
  local b
  for b in "${BINS[@]}"; do
    [[ -f "/usr/bin/$b" ]] || return 1
    [[ "$(file_sha "/usr/bin/$b")" == "$(want_sha_for "$b")" ]] || return 1
  done
  return 0
}

is_user_opt_patched() {
  local b resolved
  for b in "${BINS[@]}"; do
    resolved=$(command -v "$b" 2>/dev/null || true)
    [[ -n "$resolved" && -f "$resolved" ]] || return 1
    [[ "$(file_sha "$resolved")" == "$(want_sha_for "$b")" ]] || return 1
  done
  return 0
}

stock_matches_pacman() {
  pacman -Q gliff >/dev/null 2>&1 || return 1
  local pkg_ver
  pkg_ver=$(pacman -Q gliff | awk '{print $2}')
  case "$pkg_ver" in
    0.5.0-*|0.5.1-*) ;;
    *) return 1 ;;
  esac
  # Verify installed /usr/bin/gliff* files are unmodified package files.
  pacman -Qkk gliff >/dev/null 2>&1
}

hint_gen7() {
  if [[ "$arch" == "x86_64" ]] && command -v lspci >/dev/null 2>&1; then
    if lspci 2>/dev/null | grep -qiE "HD Graphics 4000|Ivy Bridge|Haswell|Iris 5100"; then
      if ! pacman -Q libva-intel-driver >/dev/null 2>&1; then
        echo "Tip: Intel Ivy Bridge/Haswell GPU detected. Install libva-intel-driver for hardware VA-API encoding:"
        echo "  sudo pacman -S libva-intel-driver"
      fi
    fi
  fi
}

if [[ "$mode" == "check" ]]; then
  if is_patched; then
    echo "gliff-perf: installed in /usr/bin ($arch, $RELEASE_TAG)"
    hint_gen7
    exit 0
  elif is_user_opt_patched; then
    echo "gliff-perf: active on PATH ($arch, $RELEASE_TAG)"
    hint_gen7
    exit 0
  elif stock_matches_pacman; then
    echo "gliff-perf: not installed; stock $(pacman -Q gliff) ($arch) is supported"
    hint_gen7
    exit 0
  else
    die "unsupported or locally modified gliff installation (expected unmodified gliff 0.5.0/0.5.1 package)"
  fi
fi

if [[ "$mode" == "uninstall" ]]; then
  if [[ ! -d "$STATE_DIR/backup" ]]; then
    if is_patched; then
      die "patched binaries found in /usr/bin without backup in $STATE_DIR/backup; reinstall gliff via pacman"
    fi
    echo "gliff-perf: not installed; nothing to remove"
    exit 0
  fi
  for b in "${BINS[@]}"; do
    [[ -f "$STATE_DIR/backup/$b" ]] || die "missing backup file: $STATE_DIR/backup/$b"
  done
  echo "Restoring backed-up /usr/bin/gliff* binaries..."
  sudo bash -euo pipefail -c '
    state="$1"; shift
    for b in "$@"; do
      cp -a "$state/backup/$b" "/usr/bin/$b.gliff-restore.$$"
      mv -f "/usr/bin/$b.gliff-restore.$$" "/usr/bin/$b"
    done
    rm -rf "$state"
  ' _ "$STATE_DIR" "${BINS[@]}"
  echo "gliff-perf: uninstalled and restored original binaries."
  exit 0
fi

# Install mode
if is_patched; then
  echo "gliff-perf: already installed ($arch, $RELEASE_TAG)."
  hint_gen7
  exit 0
fi

if ! stock_matches_pacman; then
  die "refusing to overwrite unknown or locally edited /usr/bin/gliff* (expected unmodified gliff 0.5.0/0.5.1 pacman package)"
fi

cache="${XDG_CACHE_HOME:-$HOME/.cache}/gliff-perf"
mkdir -p "$cache"
work=$(mktemp -d "$cache/install.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

url="${BASE_URL}/${tar_name}"
echo "Downloading ${tar_name}..."
curl -fLsS --proto '=https' --tlsv1.2 --retry 2 -o "$work/$tar_name" "$url"
if ! printf '%s  %s\n' "$tar_sha" "$work/$tar_name" | sha256sum --check --status; then
  die "archive SHA-256 mismatch for $url; nothing was installed"
fi

tar -xzf "$work/$tar_name" -C "$work" --no-same-owner --no-same-permissions
for b in "${BINS[@]}"; do
  [[ -f "$work/$b" ]] || die "missing binary in archive: $b"
  [[ "$(file_sha "$work/$b")" == "$(want_sha_for "$b")" ]] || die "binary SHA-256 mismatch for $b"
done

echo "Installing verified $RELEASE_TAG binaries into /usr/bin..."
sudo bash -euo pipefail -c '
  work="$1"; state="$2"; shift 2
  bins=("$@")
  mkdir -p "$state/backup"
  installed=()
  rollback() {
    for b in "${installed[@]}"; do
      if [[ -f "$state/backup/$b" ]]; then
        mv -f "$state/backup/$b" "/usr/bin/$b" || true
      fi
    done
    rm -rf "$state" || true
  }
  trap rollback ERR
  for b in "${bins[@]}"; do
    cp -a "/usr/bin/$b" "$state/backup/$b"
  done
  for b in "${bins[@]}"; do
    install -m 755 "$work/$b" "/usr/bin/$b.gliff-new.$$"
    mv -f "/usr/bin/$b.gliff-new.$$" "/usr/bin/$b"
    installed+=("$b")
  done
  trap - ERR
' _ "$work" "$STATE_DIR" "${BINS[@]}"

echo "gliff-perf: installed $RELEASE_TAG ($arch). Restart running gliff/gliff-server sessions to use it."
hint_gen7
