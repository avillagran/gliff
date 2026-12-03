# Cross-platform Gliff client

Linux, Windows, and macOS share the GTK4 and libadwaita UI in `crates/gliff` and
use `gliff-transport` to connect over SSH to `gliff-server` on a Hyprland host.
Linux retains the Vulkan and dma-buf video path and `hypr-input` integration.
Windows and macOS decode H.264 in software with `gliff-sw` (OpenH264) and handle
keyboard capture in `platform/windows.rs` and `platform/macos.rs`, respectively.

The **Cross-Platform Client** workflow runs the Linux workspace checks and
builds client artifacts for Windows x86-64 and macOS arm64. The archives
include the GTK runtime, its image loaders, icon themes, and GLib schemas.

## Windows (MSYS2 UCRT64)

Open the **MSYS2 UCRT64** shell and update MSYS2 with `pacman -Syu`. If prompted
to close the shell, reopen UCRT64 and run the update again. Keep LF line
endings in the checkout (`git clone -c core.autocrlf=false`). Run these commands
from the repository root.

```sh
pacman -S --needed \
  mingw-w64-ucrt-x86_64-{gcc,rust,nasm,pkgconf,gtk4,libadwaita,librsvg} \
  mingw-w64-ucrt-x86_64-{adwaita-icon-theme,hicolor-icon-theme,ntldd} zip
command -v cargo rustc pkg-config nasm gcc
rustc -vV
cargo build --release -p gliff --locked
./scripts/package-windows.sh target/release/gliff.exe dist
```

The tools should resolve under `/ucrt64/bin`, and `rustc -vV` should report
`x86_64-pc-windows-gnu` as the host. Extract `dist/gliff-windows-x86_64.zip`
and double-click `gliff.exe` inside the extracted folder. Keep its DLLs,
`lib/`, and `share/` beside it.

Gliff uses `ssh.exe` from Windows OpenSSH. Enable the OpenSSH Client optional
feature if `ssh.exe -V` fails in PowerShell. The remote uses its default US
keymap because the client has no local XKB keymap to send. While the session
captures the keyboard, the Windows low-level keyboard hook (`WH_KEYBOARD_LL`)
can forward the Windows key as Super. `Shift+Esc` releases capture by default.
Windows secure shortcuts such as `Ctrl+Alt+Del` stay local.

## macOS (Homebrew)

Use the Xcode Command Line Tools, Homebrew, and a native stable Rust toolchain.
Run these commands from the repository root.

```sh
brew install gtk4 libadwaita librsvg adwaita-icon-theme hicolor-icon-theme pkgconf nasm dylibbundler
prefix=$(brew --prefix)
export PKG_CONFIG_PATH="$prefix/lib/pkgconfig:$prefix/share/pkgconfig"
cargo build --release -p gliff --locked
./scripts/package-macos.sh target/release/gliff dist
```

Open `dist/Gliff.app` or extract `dist/Gliff-macos-$(uname -m).tar.gz` and move
the app into Applications. The bundle is ad-hoc signed. To call it from a
terminal, use `Gliff.app/Contents/MacOS/gliff` inside the extracted or installed
app directory.

Gliff uses the system OpenSSH client (`/usr/bin/ssh`). The remote uses its
default US keymap on macOS as well. Gliff forwards keystrokes it receives while
captured. macOS-reserved shortcuts such as `Command+Tab` remain local, and
`Shift+Esc` releases capture by default.

## Platform notes

Text and image clipboard sync use GTK4's native clipboard support on Windows
and macOS. Remote file pasting currently advertises the POSIX
`text/uri-list` format. Native Windows Explorer drag and paste support via
`CF_HDROP` is planned. `GdkContentProvider` serializes native values
synchronously, while Gliff streams the remote files asynchronously over SSH.
