#!/usr/bin/env bash
# Reversible binary overlay for Gliff 0.5.1 combining all open feature and
# performance PRs from avillagran/gliff:
#   - Performance & media: #208, #169 (stream-pause), #160 (LAN startup), #170
#   - External screens & edge control: #99, #101, #102, #103, #105, #106, #108, #109
#   - Foreign desktops & VNC server: #131, #133, #134, #135, #147, #148
#   - Computer use (MCP): #195
#   - SSH setup (port 2222 fallback, clear errors, key creation): #209
#
# Also removes stale local overrides (~/.local/opt/gliff, ~/.local/bin/gliff*,
# /usr/local/bin/gliff*, ~/.local/share/applications/gliff.desktop) so the
# official /usr/share/applications/gliff.desktop menu entry and /usr/bin/gliff*
# binaries are always used.
#
# Usage: install.sh [--check | --uninstall]
set -euo pipefail

RELEASE_TAG="patch-gliff-perf-v7"
BASE_URL="https://github.com/avillagran/gliff/releases/download/${RELEASE_TAG}"
STATE_DIR="/var/lib/omarchy-patches/gliff-perf"
BINS=(gliff gliff-server gliff-probe)
RUNTIME_PKGS=(libvpx opus)

X86_TAR="gliff-perf-0.5.1-x86_64.tar.gz"
X86_TAR_SHA="e4eaa5a05156845b3254f70e13e406528e34e5c18bc08dba49e90638d21c1933"
X86_GLIFF_SHA="01e497767de4d62bb43bfd20c7608e6a5fdaf0fe813b4981e2b99998e19890a7"
X86_SERVER_SHA="cf1fe75f0a75c34837d715751ba8cc56af7c52baef2189646379f32ad38983be"
X86_PROBE_SHA="b05af39df48d77ef88d6e114c2e16995e1f610b5877a857dfc771c1e9932d65b"

ARM_TAR="gliff-perf-0.5.1-aarch64.tar.gz"
ARM_TAR_SHA="2b34db051db0f17dab07282cabbfdbcf752b62c713d616fdee2bdf052b7ccfa8"
ARM_GLIFF_SHA="97a1e7b0e5523b201a0da3ab00b40f282c14cd22ce8359a8120c9e5776434dbd"
ARM_SERVER_SHA="cf34bb345a78ef28a8a7564ece9b06b95d18d62d28ee4c7c4100b6f9153c4801"
ARM_PROBE_SHA="f9c243af437505870a43f4752b114059b613d32b96ec0b960923d2e8b93f2c43"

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

has_valid_backup() {
  local b
  [[ -d "$STATE_DIR/backup" ]] || return 1
  for b in "${BINS[@]}"; do
    [[ -f "$STATE_DIR/backup/$b" ]] || return 1
  done
  return 0
}

has_supported_pacman_pkg() {
  pacman -Q gliff >/dev/null 2>&1 || return 1
  local pkg_ver
  pkg_ver=$(pacman -Q gliff | awk '{print $2}')
  case "$pkg_ver" in
    0.4.*|0.5.*) return 0 ;;
    *) return 1 ;;
  esac
}

stock_matches_pacman() {
  has_supported_pacman_pkg || return 1
  # Verify installed /usr/bin/gliff* files are unmodified package files.
  pacman -Qkk gliff >/dev/null 2>&1
}

has_user_overrides() {
  [[ -e "$HOME/.local/share/applications/gliff.desktop" || -L "$HOME/.local/share/applications/gliff.desktop" ]] && return 0
  [[ -e "$HOME/.local/opt/gliff" || -L "$HOME/.local/opt/gliff" ]] && return 0
  local b
  for b in "${BINS[@]}"; do
    [[ -e "$HOME/.local/bin/$b" || -L "$HOME/.local/bin/$b" ]] && return 0
  done
  return 1
}

has_usr_local_overrides() {
  local b
  for b in "${BINS[@]}"; do
    [[ -e "/usr/local/bin/$b" || -L "/usr/local/bin/$b" ]] && return 0
  done
  return 1
}

cleanup_user_overrides() {
  local removed=0 b
  if [[ -e "$HOME/.local/share/applications/gliff.desktop" || -L "$HOME/.local/share/applications/gliff.desktop" ]]; then
    rm -f "$HOME/.local/share/applications/gliff.desktop"
    removed=1
  fi
  for b in "${BINS[@]}"; do
    if [[ -e "$HOME/.local/bin/$b" || -L "$HOME/.local/bin/$b" ]]; then
      rm -f "$HOME/.local/bin/$b"
      removed=1
    fi
  done
  if [[ -e "$HOME/.local/opt/gliff" || -L "$HOME/.local/opt/gliff" ]]; then
    rm -rf "$HOME/.local/opt/gliff"
    removed=1
  fi
  if (( removed )); then
    if command -v update-desktop-database >/dev/null 2>&1 && [[ -d "$HOME/.local/share/applications" ]]; then
      update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true
    fi
    echo "gliff-perf: removed local ~/.local gliff overrides and restored official menu entry."
  fi
}

cleanup_usr_local_overrides() {
  if has_usr_local_overrides; then
    sudo bash -euo pipefail -c '
      for b in "$@"; do
        rm -f "/usr/local/bin/$b"
      done
    ' _ "${BINS[@]}"
    echo "gliff-perf: removed /usr/local/bin/gliff* overrides."
  fi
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

warn_if_overrides() {
  if has_user_overrides || has_usr_local_overrides; then
    echo "Warning: stale local gliff overrides found (~/.local or /usr/local/bin). Re-run the installer to clean them up."
  fi
}

if [[ "$mode" == "check" ]]; then
  if is_patched; then
    echo "gliff-perf: installed in /usr/bin ($arch, $RELEASE_TAG)"
    warn_if_overrides
    hint_gen7
    exit 0
  elif has_valid_backup; then
    echo "gliff-perf: an older patch is installed in /usr/bin ($arch); run without flags to upgrade to $RELEASE_TAG"
    warn_if_overrides
    hint_gen7
    exit 0
  elif stock_matches_pacman; then
    echo "gliff-perf: not installed; stock $(pacman -Q gliff) ($arch) is supported"
    warn_if_overrides
    hint_gen7
    exit 0
  elif has_supported_pacman_pkg; then
    echo "gliff-perf: /usr/bin/gliff* differs from $(pacman -Q gliff) without a backup; run without flags to restore stock and install $RELEASE_TAG, or --uninstall to restore stock"
    warn_if_overrides
    hint_gen7
    exit 0
  else
    die "unsupported gliff installation (expected gliff 0.4.x/0.5.x pacman package)"
  fi
fi

if [[ "$mode" == "uninstall" ]]; then
  cleanup_user_overrides
  cleanup_usr_local_overrides

  if [[ ! -d "$STATE_DIR/backup" ]]; then
    if has_supported_pacman_pkg && ! pacman -Qkk gliff >/dev/null 2>&1; then
      echo "Restoring modified /usr/bin/gliff* from official pacman package..."
      sudo pacman -S --noconfirm gliff
      echo "gliff-perf: reinstalled stock $(pacman -Q gliff) and restored official menu entry."
      exit 0
    fi
    if is_patched; then
      die "patched binaries found in /usr/bin without backup in $STATE_DIR/backup; reinstall gliff via pacman"
    fi
    echo "gliff-perf: official /usr/bin/gliff* already active; local overrides cleaned."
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
  echo "gliff-perf: uninstalled, restored original /usr/bin binaries, and restored official menu entry."
  exit 0
fi

# Install / upgrade mode
if is_patched; then
  cleanup_user_overrides
  cleanup_usr_local_overrides
  echo "gliff-perf: already installed ($arch, $RELEASE_TAG)."
  hint_gen7
  exit 0
fi

upgrading=0
if has_valid_backup; then
  upgrading=1
elif ! stock_matches_pacman; then
  if has_supported_pacman_pkg; then
    echo "gliff-perf: /usr/bin/gliff* was previously modified without a backup; restoring stock $(pacman -Q gliff) via pacman first..."
    sudo pacman -S --noconfirm gliff
    stock_matches_pacman || die "gliff package still reports altered files after pacman reinstall"
  else
    die "expected gliff 0.4.x/0.5.x pacman package (install it first with: sudo pacman -S gliff)"
  fi
fi

missing_pkgs=()
for pkg in "${RUNTIME_PKGS[@]}"; do
  pacman -Q "$pkg" >/dev/null 2>&1 || missing_pkgs+=("$pkg")
done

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

if (( ${#missing_pkgs[@]} > 0 )); then
  echo "Installing required runtime libraries: ${missing_pkgs[*]}..."
  sudo pacman -S --needed --noconfirm "${missing_pkgs[@]}"
fi

echo "Installing verified $RELEASE_TAG binaries into /usr/bin..."
sudo bash -euo pipefail -c '
  work="$1"; state="$2"; upgrading="$3"; shift 3
  bins=("$@")
  mkdir -p "$state/backup"
  installed=()
  rollback() {
    for b in "${installed[@]}"; do
      if [[ -f "$state/backup/$b" ]]; then
        cp -a "$state/backup/$b" "/usr/bin/$b.gliff-rollback.$$" || true
        mv -f "/usr/bin/$b.gliff-rollback.$$" "/usr/bin/$b" || true
      fi
    done
    if [[ "$upgrading" == "0" ]]; then
      rm -rf "$state" || true
    fi
  }
  trap rollback ERR
  if [[ "$upgrading" == "0" ]]; then
    for b in "${bins[@]}"; do
      cp -a "/usr/bin/$b" "$state/backup/$b"
    done
  fi
  for b in "${bins[@]}"; do
    install -m 755 "$work/$b" "/usr/bin/$b.gliff-new.$$"
    mv -f "/usr/bin/$b.gliff-new.$$" "/usr/bin/$b"
    installed+=("$b")
    rm -f "/usr/local/bin/$b"
  done
  trap - ERR
' _ "$work" "$STATE_DIR" "$upgrading" "${BINS[@]}"

cleanup_user_overrides

echo "gliff-perf: installed $RELEASE_TAG ($arch). Restart running gliff/gliff-server sessions to use it."
hint_gen7
