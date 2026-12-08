# Computer use (CUA)

gliff can give an AI agent the desktop of a machine you reach over ssh. The
agent is any MCP client (Claude Code, Codex, Cursor, T3 Code, Claude
Desktop). It drives the host through [trycua's](https://github.com/trycua/cua)
`cua-driver`: screenshots, clicks, typing, windows. gliff carries the MCP
session over the same ssh you use for the remote desktop. Nothing new
listens on the network, and computer use is **enabled by default** in
`standard` mode for SSH keys already authorized on the host — you can turn
it off at any time.

| Host | Server | Turn it off / on |
| --- | --- | --- |
| Linux (Hyprland) | `gliff-server` | `gliff-server --cua-disable` / `--cua-enable` |
| macOS | `gliff-osx` | the Gliff menu bar app (`--disable-cua` / `--allow-cua`) |
| Windows | `gliff-win` | `gliff-win --disable-cua` / `--allow-cua` |

All three answer the same ssh commands (`--cua-status`, `--cua-install`,
`--cua-mcp`, `--cua-stop`), so `gliff mcp` and the window work the same way
with each of them.

## Security model

- **Enabled by default, opt-out anytime.** Each host keeps its setting in
  `cua.json`: `~/.config/gliff/cua.json` on Linux,
  `~/Library/Application Support/gliff-osx/cua.json` on macOS, and
  `%ProgramData%\gliff-win\cua.json` on Windows. A missing file means enabled
  in `standard` mode; setting `enabled: false` (or using `--cua-disable` /
  the tray toggle) refuses every remote CUA request and cuts active agents.
- **Clients cannot override a disabled host.** Once turned off on the host,
  `--cua-mcp` and `--cua-install` over ssh are refused. On Linux, `--allow-cua`
  and a `--cua-permission-mode` override work only in a local session, so a
  client cannot widen what the owner set.
- **Permission modes.** The host owner picks one:
  - `standard` (the default): routine automation runs without prompts, and
    cua-driver still asks before the actions it treats as sensitive.
  - `unrestricted`: cua-driver runs with approvals bypassed. The owner
    accepts the risk that a prompt injection, such as text on a web page the
    agent reads, can make the agent do anything the user can.

  A daemon keeps its mode until it stops, so changing the mode cuts every
  session.
- **Private daemon.** One `cua-driver serve` per host session listens on a
  socket only the user can open: `$XDG_RUNTIME_DIR/gliff-cua.sock` on Linux,
  `~/Library/Caches/gliff/cua.sock` on macOS, and the pipe
  `\\.\pipe\gliff-cua` on Windows. Each MCP session gets its own
  `cua-driver mcp` proxy to it.
- **Kill switch.** Stop cuts every session and stops the daemon, including
  one started by another gliff process. You can stop from the host
  (`gliff-server --cua-stop`), from your machine (`gliff mcp --stop host`),
  from the window, or by turning computer use off.
- **Verified driver.** `--cua-install` downloads the driver from the
  official trycua/cua GitHub releases. It checks the download against the
  SHA-256 published with the release, then installs it to
  `~/.local/share/gliff/bin/cua-driver` on Linux. Without it, a
  `cua-driver` already on `PATH` is used.

## Quickstart

### 1. Turn it on at the host

On Linux, at the host itself, or in an interactive ssh session to it:

```
gliff-server --cua-enable                                      # standard mode
gliff-server --cua-enable --cua-permission-mode unrestricted   # no approvals
gliff-server --cua-install                                     # verified cua-driver
gliff-server --cua-status                                      # one line of JSON
gliff-server --cua-disable                                     # off, and stop everything
```

On macOS, turn on computer use in the Gliff menu bar app. macOS then asks
you to allow Accessibility and Screen Recording for gliff. On Windows,
start `gliff-win --allow-cua`.

`gliff-server` finds the Hyprland session itself (`XDG_RUNTIME_DIR`,
`WAYLAND_DISPLAY`, `HYPRLAND_INSTANCE_SIGNATURE`,
`DBUS_SESSION_BUS_ADDRESS`), so a driver started over ssh works on the
desktop you see. `--instance` picks a session when several run.

### 2. Check it from your machine

```
gliff mcp --status user@host       # a summary; add --json for the raw answer
gliff mcp --install user@host      # install the driver on the host
gliff mcp --stop user@host         # kill switch
```

The host can be an ssh config alias, or `host:port`. Without a port, if
the host refuses port 22 and accepts 2222, gliff connects on 2222 (the port
gliff-osx and gliff-win can serve ssh on). A port set in `~/.ssh/config`,
or a proxy, is always used as is.

### 3. Add it to your MCP client

`gliff mcp --config user@host` prints these, ready to paste:

```
claude mcp add gliff-user-host -- gliff mcp user@host
codex mcp add gliff-user-host -- gliff mcp user@host
```

For Claude Desktop, Cursor, T3 Code, and other clients with an
`mcpServers` file:

```json
{
  "mcpServers": {
    "gliff-user-host": { "command": "gliff", "args": ["mcp", "user@host"] }
  }
}
```

`gliff mcp user@host` is a plain stdio MCP server. It runs
`gliff-server --cua-mcp` on the host over ssh, and its stdout carries only
JSON-RPC. It exits with the remote status: 0 when the session ends, 2 if
computer use is off, 3 if the driver is not installed, and 4 if the host
pulled the kill switch. The client must find `gliff` on its `PATH`.
Otherwise, put the full path in `command`.

### From the window

When the tab you are looking at is an ssh machine, the computer button in
the title bar opens **CUA Agent Control**. Each time it opens, it asks the
host for its state: whether computer use is on, the OS, the driver version,
the permission mode, and running agents. If computer use is off, it says how
to turn it on for that host's OS. Its buttons install the driver, copy the
`mcpServers` entry, stop every agent, and refresh.

## Reference

`gliff mcp [--status | --install [--cua-version VER] | --stop | --config]
[--json] [--server-bin BIN] HOST`

`gliff-server` flags:

| Flag | Does |
| --- | --- |
| `--cua-status` | Print the status as one line of JSON |
| `--cua-install [--cua-version VER]` | Install the verified driver. Over ssh, it needs the opt-in |
| `--cua-mcp` | Bridge MCP on stdin and stdout; errors go to stderr |
| `--cua-stop` | Kill switch |
| `--cua-enable` / `--cua-disable` | Save the opt-in. Disabling also stops everything |
| `--cua-permission-mode MODE` | Saved with `--cua-enable`. Otherwise, a local override |
| `--allow-cua` | Turn it on for this process only (local sessions only) |

Exit codes: 0 ok, 1 error, 2 disabled, 3 not installed, and 4 stopped by
the host. A failed JSON command prints `{"ok":false,"code":…,"error":…}`.
