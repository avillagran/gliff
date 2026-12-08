//! Shared integration of the `trycua/cua` computer-use driver (`cua-driver`)
//! for every gliff server: `gliff-server` on Linux, `gliff-osx`, and
//! `gliff-win`.
//!
//! - [`config`]: the host settings (`cua.json`, enabled by default in
//!   `standard` mode), the permission
//!   mode, and the per-OS paths.
//! - [`protocol`]: the SSH exec contract (`--cua-status`, `--cua-install`,
//!   `--cua-mcp`, `--cua-stop`) and its JSON answers.
//! - [`download`]: finding the driver and the checksum-verified install from
//!   the official releases.
//! - [`daemon`]: [`CuaManager`], which owns the private driver daemon, bridges
//!   MCP sessions, and holds the kill switch.
//!
//! A server only parses the exec line and hands it over:
//!
//! ```no_run
//! # async fn serve(stdin: tokio::io::Stdin, stdout: tokio::io::Stdout) -> anyhow::Result<u32> {
//! use gliff_cua::{parse_exec_command, CuaManager, CuaPaths, HostOptions};
//!
//! let manager = CuaManager::new(HostOptions::new(CuaPaths::default_for_host(None)));
//! if let Some(cmd) = parse_exec_command("gliff-server --cua-mcp") {
//!     return manager.handle_exec_command(cmd, stdin, stdout).await;
//! }
//! # Ok(0)
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod config;
pub mod daemon;
pub mod download;
pub mod protocol;

pub use config::{CuaConfig, CuaPaths, ParsePermissionModeError, PermissionMode, DRIVER_BIN_NAME};
pub use daemon::{error_response, exit_code_for, CuaError, CuaManager, HostOptions};
pub use download::{
    extract_binary_from_tar_gz, extract_binary_from_zip, install_driver, parse_sha256_for_asset,
    release_asset_name, resolve_driver_binary, sha256_hex, verify_sha256,
    DEFAULT_CUA_DRIVER_VERSION,
};
pub use protocol::{
    format_exec_command, is_valid_version, parse_exec_command, CuaCommand, CuaErrorResponse,
    CuaInstallResult, CuaStatus, CuaStopResult, EXIT_DISABLED, EXIT_ERROR, EXIT_NOT_INSTALLED,
    EXIT_OK, EXIT_STOPPED,
};
