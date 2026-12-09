//! Locating the driver, and the verified on-demand install from the official
//! `trycua/cua` GitHub releases.

use std::ffi::OsString;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::{write_atomic, CuaConfig, CuaPaths, DRIVER_BIN_NAME};
use crate::protocol::{is_valid_version, CuaInstallResult};

pub use crate::config::DEFAULT_CUA_DRIVER_VERSION;

/// The `--cua-version` that asks for the newest stable release instead of
/// [`DEFAULT_CUA_DRIVER_VERSION`].
pub const LATEST_VERSION: &str = "latest";

const RELEASES_API: &str = "https://api.github.com/repos/trycua/cua/releases?per_page=100";
const DOWNLOAD_BASE: &str = "https://github.com/trycua/cua/releases/download";
const TAG_PREFIX: &str = "cua-driver-rs-v";
/// Checksum sources, most specific first. Each is tried until one lists the asset.
const CHECKSUM_FILES: [&str; 3] = ["SHA256SUMS", "checksums.txt", "release-manifest.json"];
const MAX_TEXT: u64 = 4 << 20;
const MAX_ARCHIVE: u64 = 512 << 20;
const MAX_FILE: u64 = 512 << 20;

/// Find the driver to run, in order: the configured `driver_bin`, one shipped
/// next to the running executable, the managed install, then `PATH` (and
/// `~/.local/bin` on Unix). Same as
/// [`resolve_driver_binary_with_trust`] for an unprivileged host.
pub fn resolve_driver_binary(cfg: &CuaConfig, paths: &CuaPaths) -> Option<PathBuf> {
    resolve_driver_binary_with_trust(cfg, paths, false)
}

/// [`resolve_driver_binary`] for a host that may run with more privileges
/// than the users who can write to its config or `PATH`, such as the
/// gliff-win service running as SYSTEM. With `privileged_host`, `PATH` and
/// `~/.local/bin` are never searched, and a configured `driver_bin` is only
/// used when it lies in the managed install directory or next to the running
/// executable; otherwise only those two locations are considered.
pub fn resolve_driver_binary_with_trust(
    cfg: &CuaConfig,
    paths: &CuaPaths,
    privileged_host: bool,
) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let (path_var, home) = if privileged_host {
        (None, None)
    } else {
        (std::env::var_os("PATH"), std::env::var_os("HOME"))
    };
    resolve_in(
        cfg,
        paths,
        exe_dir.as_deref(),
        path_var,
        home,
        privileged_host,
    )
}

fn resolve_in(
    cfg: &CuaConfig,
    paths: &CuaPaths,
    exe_dir: Option<&Path>,
    path_var: Option<OsString>,
    home: Option<OsString>,
    privileged_host: bool,
) -> Option<PathBuf> {
    let trusted_dirs: Vec<&Path> = paths
        .managed_bin
        .parent()
        .into_iter()
        .chain(exe_dir)
        .collect();
    let configured = cfg
        .driver_bin
        .iter()
        .filter(|p| !privileged_host || is_inside_any(p, &trusted_dirs))
        .cloned();
    let bundled = exe_dir.map(|d| d.join(DRIVER_BIN_NAME));
    let managed = Some(paths.managed_bin.clone());
    let (path_var, home) = if privileged_host {
        (None, None)
    } else {
        (path_var, home)
    };
    let on_path = path_var
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.join(DRIVER_BIN_NAME))
        .collect::<Vec<_>>();
    let local_bin = if cfg!(unix) {
        home.map(|h| PathBuf::from(h).join(".local/bin").join(DRIVER_BIN_NAME))
    } else {
        None
    };
    configured
        .chain(bundled)
        .chain(managed)
        .chain(on_path)
        .chain(local_bin)
        .find(|p| p.is_file())
}

/// Whether `path` resolves (symlinks and `..` included) to a file inside one
/// of `dirs`. A path that cannot be resolved is not inside anything.
fn is_inside_any(path: &Path, dirs: &[&Path]) -> bool {
    let Ok(real) = std::fs::canonicalize(path) else {
        return false;
    };
    dirs.iter()
        .filter_map(|d| std::fs::canonicalize(d).ok())
        .any(|d| real.starts_with(d))
}

/// The release asset holding the driver for `os`/`arch` (Rust's
/// `std::env::consts` spelling).
pub fn release_asset_name(version: &str, os: &str, arch: &str) -> Result<String> {
    let target = match (os, arch) {
        ("macos", _) => "darwin-universal-binary.tar.gz",
        ("linux", "x86_64") => "linux-x86_64-binary.tar.gz",
        ("linux", "aarch64") => "linux-arm64-binary.tar.gz",
        ("windows", "x86_64") => "windows-x86_64-binary.zip",
        ("windows", "aarch64") => "windows-arm64-binary.zip",
        _ => bail!("cua-driver has no release build for {os}/{arch}"),
    };
    Ok(format!("cua-driver-rs-{version}-{target}"))
}

/// Pull the SHA-256 for `asset_name` out of a `SHA256SUMS`/`checksums.txt`
/// listing (`<hex>  <name>`) or a `release-manifest.json`
/// (`{"assets":[{"name":…,"sha256":…}]}`). Returns lowercase hex.
pub fn parse_sha256_for_asset(checksums_text: &str, asset_name: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Manifest {
        assets: Vec<ManifestAsset>,
    }
    #[derive(Deserialize)]
    struct ManifestAsset {
        name: String,
        sha256: Option<String>,
    }

    let found = if checksums_text.trim_start().starts_with('{') {
        let manifest: Manifest = serde_json::from_str(checksums_text).ok()?;
        manifest
            .assets
            .into_iter()
            .find(|a| a.name == asset_name)?
            .sha256?
    } else {
        checksums_text.lines().find_map(|line| {
            let (hex, name) = line.trim().split_once(char::is_whitespace)?;
            let name = name.trim_start().trim_start_matches('*');
            let name = name.strip_prefix("./").unwrap_or(name);
            (name == asset_name).then(|| hex.to_owned())
        })?
    };
    let hex = found.strip_prefix("sha256:").unwrap_or(&found);
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Fail unless `bytes` hash to `expected` (hex, any case).
pub fn verify_sha256(bytes: &[u8], expected: &str) -> Result<String> {
    let actual = sha256_hex(bytes);
    ensure!(
        actual.eq_ignore_ascii_case(expected),
        "checksum mismatch: expected {expected}, got {actual}"
    );
    Ok(actual)
}

/// Download, verify, and install the driver into `paths.managed_bin`.
///
/// `version` of `None` installs [`DEFAULT_CUA_DRIVER_VERSION`], the release
/// this crate was tested with. [`LATEST_VERSION`] (`"latest"`) asks GitHub
/// for the newest stable `cua-driver-rs` release (no drafts, nightlies, or
/// other pre-release tags) and fails if that lookup fails; any other value is
/// an exact version such as `0.73.7`. The archive is installed only if its
/// SHA-256 matches the checksum published with the release; a missing or
/// malformed checksum fails the install. Blocking; call it from a blocking
/// thread.
pub fn install_driver(
    paths: &CuaPaths,
    version: Option<&str>,
    mut progress: impl FnMut(&str),
) -> Result<CuaInstallResult> {
    let agent = agent();
    let version = match version {
        None => DEFAULT_CUA_DRIVER_VERSION.to_owned(),
        Some(v) if v.eq_ignore_ascii_case(LATEST_VERSION) => {
            progress("looking up the latest cua-driver release");
            latest_version(&agent)?
        }
        Some(v) => {
            let v = v.strip_prefix('v').unwrap_or(v);
            ensure!(is_valid_version(v), "invalid cua-driver version {v:?}");
            v.to_owned()
        }
    };
    let asset = release_asset_name(&version, std::env::consts::OS, std::env::consts::ARCH)?;
    let base = format!("{DOWNLOAD_BASE}/{TAG_PREFIX}{version}");

    let expected = CHECKSUM_FILES
        .iter()
        .find_map(|file| {
            let text = fetch(&agent, &format!("{base}/{file}"), MAX_TEXT).ok()?;
            parse_sha256_for_asset(&String::from_utf8_lossy(&text), &asset)
        })
        .with_context(|| format!("no published checksum for {asset} in release {version}"))?;

    progress(&format!("downloading {asset}"));
    let archive = fetch(&agent, &format!("{base}/{asset}"), MAX_ARCHIVE)?;
    let sha256 =
        verify_sha256(&archive, &expected).with_context(|| format!("verifying {asset}"))?;
    progress("checksum verified");

    let files = if asset.ends_with(".zip") {
        extract_from_zip(&archive, is_driver_file)?
    } else {
        extract_from_tar_gz(&archive, is_driver_file)?
    };
    let (driver, companions): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|(name, _)| name == DRIVER_BIN_NAME);
    let (_, driver) = driver
        .into_iter()
        .next()
        .with_context(|| format!("{asset} does not contain {DRIVER_BIN_NAME}"))?;

    // Helpers first, the driver last: a present driver means a complete install.
    let dir = paths
        .managed_bin
        .parent()
        .context("managed driver path has no parent directory")?;
    for (name, bytes) in &companions {
        write_atomic(&dir.join(name), bytes, true)?;
    }
    write_atomic(&paths.managed_bin, &driver, true)?;
    let path = paths.managed_bin.display().to_string();
    progress(&format!("installed cua-driver {version} at {path}"));

    Ok(CuaInstallResult {
        ok: true,
        message: format!("installed cua-driver {version} ({asset})"),
        version,
        path,
        sha256,
    })
}

/// The driver itself plus the helper executables it ships with
/// (`cua-cursor-theme`, `cua-driver-uia.exe`); libraries and headers are not
/// needed to run it.
fn is_driver_file(name: &str) -> bool {
    let stem = name.strip_suffix(".exe").unwrap_or(name);
    name == DRIVER_BIN_NAME || (stem.starts_with("cua-") && !stem.contains('.'))
}

fn agent() -> ureq::Agent {
    // rustls on ring builds with just a C compiler on every target (no CMake,
    // NASM, or system OpenSSL). ring lacks post-quantum key exchange, which a
    // checksum-verified public download does not need.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(Arc::new(provider))
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(600)))
        .user_agent(concat!("gliff-cua/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn fetch(agent: &ureq::Agent, url: &str, limit: u64) -> Result<Vec<u8>> {
    agent
        .get(url)
        .call()
        .and_then(|mut resp| resp.body_mut().with_config().limit(limit).read_to_vec())
        .with_context(|| format!("GET {url}"))
}

fn latest_version(agent: &ureq::Agent) -> Result<String> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
        #[serde(default)]
        draft: bool,
    }
    let releases: Vec<Release> = agent
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .call()
        .and_then(|mut resp| resp.body_mut().read_json())
        .context("listing trycua/cua releases")?;
    pick_latest(releases.into_iter().map(|r| (r.tag_name, r.draft)))
        .context("no stable cua-driver-rs release found")
}

/// The first (newest) stable `cua-driver-rs` version among `(tag, draft)`
/// pairs: drafts and pre-release tags (`-nightly`, `-rc.1`, …) are skipped.
fn pick_latest(releases: impl IntoIterator<Item = (String, bool)>) -> Option<String> {
    releases.into_iter().find_map(|(tag, draft)| {
        let v = tag.strip_prefix(TAG_PREFIX)?;
        let stable = !draft
            && is_valid_version(v)
            && !v.contains('-')
            && v.split('.')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        stable.then(|| v.to_owned())
    })
}

/// Extract the file named `bin_name` from a `.tar.gz` archive.
pub fn extract_binary_from_tar_gz(bytes: &[u8], bin_name: &str) -> Result<Vec<u8>> {
    single(extract_from_tar_gz(bytes, |n| n == bin_name)?, bin_name)
}

/// Extract the file named `bin_name` from a `.zip` archive.
pub fn extract_binary_from_zip(bytes: &[u8], bin_name: &str) -> Result<Vec<u8>> {
    single(extract_from_zip(bytes, |n| n == bin_name)?, bin_name)
}

fn single(files: Vec<(String, Vec<u8>)>, bin_name: &str) -> Result<Vec<u8>> {
    files
        .into_iter()
        .next()
        .map(|(_, bytes)| bytes)
        .with_context(|| format!("archive does not contain {bin_name}"))
}

/// The regular files whose name passes `wanted`, keyed by file name (first
/// occurrence wins). Any entry that could escape the extraction directory
/// rejects the whole archive.
fn extract_from_tar_gz(
    bytes: &[u8],
    wanted: impl Fn(&str) -> bool,
) -> Result<Vec<(String, Vec<u8>)>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in archive.entries().context("reading tar archive")? {
        let entry = entry.context("reading tar entry")?;
        let path = entry.path().context("tar entry path")?.into_owned();
        let name = checked_name(&path)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        if let Some(name) = name.filter(|n| wanted(n) && !out.iter().any(|(o, _)| o == n)) {
            out.push((name, read_limited(entry, &path)?));
        }
    }
    Ok(out)
}

fn extract_from_zip(bytes: &[u8], wanted: impl Fn(&str) -> bool) -> Result<Vec<(String, Vec<u8>)>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).context("reading zip archive")?;
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..archive.len() {
        let file = archive.by_index(i).context("reading zip entry")?;
        let path = file
            .enclosed_name()
            .with_context(|| format!("unsafe path in archive: {:?}", file.name()))?;
        let name = checked_name(&path)?;
        if !file.is_file() {
            continue;
        }
        if let Some(name) = name.filter(|n| wanted(n) && !out.iter().any(|(o, _)| o == n)) {
            out.push((name, read_limited(file, &path)?));
        }
    }
    Ok(out)
}

/// Reject absolute paths and `..`; return the entry's file name.
fn checked_name(path: &Path) -> Result<Option<String>> {
    for c in path.components() {
        if !matches!(c, Component::Normal(_) | Component::CurDir) {
            bail!("unsafe path in archive: {}", path.display());
        }
    }
    Ok(path.file_name().and_then(|n| n.to_str()).map(str::to_owned))
}

fn read_limited(reader: impl Read, path: &Path) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(MAX_FILE + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("extracting {}", path.display()))?;
    ensure!(
        buf.len() as u64 <= MAX_FILE,
        "{} is too large",
        path.display()
    );
    ensure!(!buf.is_empty(), "{} is empty", path.display());
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(gz);
        for (path, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_entry_type(tar::EntryType::Regular);
            // Written raw so tests can plant names `tar::Builder` would refuse.
            let name = &mut header.as_old_mut().name;
            name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (path, data) in entries {
            writer.start_file(*path, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn paths(dir: &Path) -> CuaPaths {
        CuaPaths {
            config_file: dir.join("cua.json"),
            managed_bin: dir.join("managed").join(DRIVER_BIN_NAME),
            socket_path: dir.join("cua.sock"),
        }
    }

    #[test]
    fn asset_names_for_every_target() {
        let v = "0.73.7";
        let cases = [
            (
                "macos",
                "aarch64",
                "cua-driver-rs-0.73.7-darwin-universal-binary.tar.gz",
            ),
            (
                "macos",
                "x86_64",
                "cua-driver-rs-0.73.7-darwin-universal-binary.tar.gz",
            ),
            (
                "linux",
                "x86_64",
                "cua-driver-rs-0.73.7-linux-x86_64-binary.tar.gz",
            ),
            (
                "linux",
                "aarch64",
                "cua-driver-rs-0.73.7-linux-arm64-binary.tar.gz",
            ),
            (
                "windows",
                "x86_64",
                "cua-driver-rs-0.73.7-windows-x86_64-binary.zip",
            ),
            (
                "windows",
                "aarch64",
                "cua-driver-rs-0.73.7-windows-arm64-binary.zip",
            ),
        ];
        for (os, arch, want) in cases {
            assert_eq!(release_asset_name(v, os, arch).unwrap(), want);
        }
        assert!(release_asset_name(v, "linux", "riscv64").is_err());
        assert!(release_asset_name(v, "windows", "x86").is_err());
        assert!(release_asset_name(v, "freebsd", "x86_64").is_err());
    }

    const LIN: &str = "cua-driver-rs-0.73.7-linux-x86_64-binary.tar.gz";
    const HEX: &str = "dd1fe766084961b7b13117b87321d7fc501ace870eb2d50330ef94921ba1081e";

    #[test]
    fn sha256sums_listing() {
        let text = format!(
            "c21e49dc08416f4f7027df9451564a7d0539a80079d23bde255c18ff0bc34ecf  _install-rust.sh\n\
             {}  {LIN}.sigstore.json\n\
             {HEX}  {LIN}\n",
            "0".repeat(64)
        );
        assert_eq!(parse_sha256_for_asset(&text, LIN).as_deref(), Some(HEX));
        assert_eq!(parse_sha256_for_asset(&text, "missing.tar.gz"), None);
    }

    #[test]
    fn checksums_txt_with_markdown_and_binary_marker() {
        let text = format!(
            "## SHA256 Checksums\n```\n{}  *./{LIN}\n```\n",
            HEX.to_ascii_uppercase()
        );
        assert_eq!(parse_sha256_for_asset(&text, LIN).as_deref(), Some(HEX));
    }

    #[test]
    fn release_manifest_json() {
        let text = format!(
            r#"{{"assets":[
                {{"bytes":1,"name":"SHA256SUMS","sha256":"{}"}},
                {{"bytes":2,"name":"{LIN}","sha256":"{HEX}"}},
                {{"bytes":3,"name":"no-hash.zip"}}
            ]}}"#,
            "1".repeat(64)
        );
        assert_eq!(parse_sha256_for_asset(&text, LIN).as_deref(), Some(HEX));
        assert_eq!(parse_sha256_for_asset(&text, "no-hash.zip"), None);
        assert_eq!(parse_sha256_for_asset(&text, "other"), None);
    }

    #[test]
    fn rejects_malformed_hashes() {
        assert_eq!(parse_sha256_for_asset(&format!("abc123  {LIN}"), LIN), None);
        let bad = "g".repeat(64);
        assert_eq!(parse_sha256_for_asset(&format!("{bad}  {LIN}"), LIN), None);
        assert_eq!(parse_sha256_for_asset("{not json", LIN), None);
    }

    #[test]
    fn checksum_verification() {
        let data = b"cua-driver";
        let hex = sha256_hex(data);
        assert_eq!(hex.len(), 64);
        assert_eq!(verify_sha256(data, &hex.to_ascii_uppercase()).unwrap(), hex);
        assert!(verify_sha256(b"tampered", &hex).is_err());
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn extracts_from_tar_gz() {
        let archive = tar_gz(&[
            ("README.md", b"docs"),
            ("cua-driver-rs/cua-driver", b"ELF driver"),
            ("cua-driver", b"second copy"),
        ]);
        assert_eq!(
            extract_binary_from_tar_gz(&archive, "cua-driver").unwrap(),
            b"ELF driver"
        );
        assert!(extract_binary_from_tar_gz(&archive, "cua-driver.exe").is_err());
    }

    #[test]
    fn extracts_from_zip() {
        let archive = zip(&[
            ("cua-driver-uia.exe", b"uia"),
            ("cua-driver.exe", b"MZ driver"),
        ]);
        assert_eq!(
            extract_binary_from_zip(&archive, "cua-driver.exe").unwrap(),
            b"MZ driver"
        );
        assert!(extract_binary_from_zip(&archive, "cua-driver").is_err());
    }

    #[test]
    fn rejects_path_traversal() {
        let archive = tar_gz(&[("../cua-driver", b"evil")]);
        let err = extract_binary_from_tar_gz(&archive, "cua-driver").unwrap_err();
        assert!(err.to_string().contains("unsafe path"), "{err:#}");
        let archive = tar_gz(&[("/usr/bin/cua-driver", b"evil")]);
        assert!(extract_binary_from_tar_gz(&archive, "cua-driver").is_err());
        // An unrelated traversal entry poisons the whole archive.
        let archive = tar_gz(&[("cua-driver", b"ok"), ("x/../../etc/passwd", b"evil")]);
        assert!(extract_binary_from_tar_gz(&archive, "cua-driver").is_err());

        let archive = zip(&[("../../cua-driver.exe", b"evil")]);
        let err = extract_binary_from_zip(&archive, "cua-driver.exe").unwrap_err();
        assert!(err.to_string().contains("unsafe path"), "{err:#}");
    }

    #[test]
    fn rejects_garbage_and_empty_entries() {
        assert!(extract_binary_from_tar_gz(b"not gzip", "cua-driver").is_err());
        assert!(extract_binary_from_zip(b"not zip", "cua-driver.exe").is_err());
        let archive = tar_gz(&[("cua-driver", b"")]);
        assert!(extract_binary_from_tar_gz(&archive, "cua-driver").is_err());
    }

    #[test]
    fn picks_driver_and_helpers_only() {
        let archive = tar_gz(&[
            ("cua-driver", b"driver"),
            ("cua-cursor-theme", b"theme"),
            ("libcua_driver_sdk.so", b"lib"),
            ("cua_driver_abi.h", b"hdr"),
            ("cua_driver_node_runtime.node", b"node"),
            ("wayland-helper/install.sh", b"sh"),
        ]);
        let names: Vec<_> = extract_from_tar_gz(&archive, is_driver_file)
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, ["cua-driver", "cua-cursor-theme"]);
        assert!(is_driver_file("cua-driver-uia.exe"));
        assert!(!is_driver_file("cua_driver_sdk.dll"));
    }

    #[test]
    fn resolution_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = paths(root);
        let touch = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
            path.to_path_buf()
        };
        let exe_dir = root.join("exe");
        let path_dir = root.join("path");
        let home = root.join("home");
        let path_var = Some(std::env::join_paths([&path_dir]).unwrap());
        let resolve = |cfg: &CuaConfig| {
            resolve_in(
                cfg,
                &p,
                Some(&exe_dir),
                path_var.clone(),
                Some(home.clone().into()),
                false,
            )
        };

        let mut cfg = CuaConfig::default();
        assert_eq!(resolve(&cfg), None);

        if cfg!(unix) {
            let local = touch(&home.join(".local/bin").join(DRIVER_BIN_NAME));
            assert_eq!(resolve(&cfg), Some(local));
        }
        let on_path = touch(&path_dir.join(DRIVER_BIN_NAME));
        assert_eq!(resolve(&cfg), Some(on_path));
        let managed = touch(&p.managed_bin);
        assert_eq!(resolve(&cfg), Some(managed.clone()));
        let bundled = touch(&exe_dir.join(DRIVER_BIN_NAME));
        assert_eq!(resolve(&cfg), Some(bundled.clone()));

        cfg.driver_bin = Some(root.join("missing"));
        assert_eq!(resolve(&cfg), Some(bundled));
        let explicit = touch(&root.join("custom-driver"));
        cfg.driver_bin = Some(explicit.clone());
        assert_eq!(resolve(&cfg), Some(explicit));

        // A directory with the driver's name is not a driver.
        std::fs::remove_file(&managed).unwrap();
        std::fs::create_dir(&managed).unwrap();
        cfg.driver_bin = None;
        std::fs::remove_file(exe_dir.join(DRIVER_BIN_NAME)).unwrap();
        assert_eq!(resolve(&cfg), Some(path_dir.join(DRIVER_BIN_NAME)));
    }

    /// Downloads the real release; run with `cargo test -p gliff-cua -- --ignored`.
    #[test]
    #[ignore = "downloads from GitHub"]
    fn installs_the_default_release() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(dir.path());
        let result = install_driver(&p, Some(DEFAULT_CUA_DRIVER_VERSION), |_| {}).unwrap();
        assert!(result.ok);
        assert_eq!(result.version, DEFAULT_CUA_DRIVER_VERSION);
        assert_eq!(result.sha256.len(), 64);
        assert!(std::fs::metadata(&p.managed_bin).unwrap().len() > 1 << 20);
        let cfg = CuaConfig::default();
        assert_eq!(
            resolve_in(&cfg, &p, None, None, None, false),
            Some(p.managed_bin)
        );
    }

    #[test]
    fn privileged_hosts_only_trust_their_own_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = paths(root);
        let touch = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
            path.to_path_buf()
        };
        let exe_dir = root.join("exe");
        std::fs::create_dir_all(&exe_dir).unwrap();
        let path_dir = root.join("path");
        let path_var = Some(std::env::join_paths([&path_dir]).unwrap());
        let home = root.join("home");
        let resolve = |cfg: &CuaConfig, privileged| {
            resolve_in(
                cfg,
                &p,
                Some(&exe_dir),
                path_var.clone(),
                Some(home.clone().into()),
                privileged,
            )
        };

        // PATH and ~/.local/bin are never searched.
        let on_path = touch(&path_dir.join(DRIVER_BIN_NAME));
        touch(&home.join(".local/bin").join(DRIVER_BIN_NAME));
        let mut cfg = CuaConfig::default();
        assert_eq!(resolve(&cfg, false), Some(on_path));
        assert_eq!(resolve(&cfg, true), None);

        // A configured driver elsewhere (or escaping with ..) is ignored.
        let foreign = touch(&root.join("users/evil.exe"));
        cfg.driver_bin = Some(foreign.clone());
        assert_eq!(resolve(&cfg, false), Some(foreign));
        assert_eq!(resolve(&cfg, true), None);
        cfg.driver_bin = Some(p.managed_bin.parent().unwrap().join("../users/evil.exe"));
        assert_eq!(resolve(&cfg, true), None);
        let managed = touch(&p.managed_bin);
        assert_eq!(resolve(&cfg, true), Some(managed.clone()));

        // One inside the managed or the executable's directory is used.
        let custom = touch(&exe_dir.join("custom-driver"));
        cfg.driver_bin = Some(custom.clone());
        assert_eq!(resolve(&cfg, true), Some(custom));
        let sibling = touch(&p.managed_bin.with_file_name("other-driver"));
        cfg.driver_bin = Some(sibling.clone());
        assert_eq!(resolve(&cfg, true), Some(sibling));
    }

    #[test]
    fn latest_skips_drafts_and_prereleases() {
        let rel = |tag: &str, draft| (tag.to_owned(), draft);
        assert_eq!(
            pick_latest([
                rel("cua-driver-rs-v0.80.0", true),
                rel("cua-driver-rs-v0.79.0-nightly.3", false),
                rel("cua-driver-rs-v0.78.0-rc.1", false),
                rel("cua-agent-v9.0.0", false),
                rel("cua-driver-rs-v0.77.1", false),
                rel("cua-driver-rs-v0.77.0", false),
            ])
            .as_deref(),
            Some("0.77.1")
        );
        assert_eq!(pick_latest([rel("cua-driver-rs-vnightly", false)]), None);
        assert_eq!(pick_latest(Vec::new()), None);
    }

    #[test]
    fn rejects_invalid_explicit_version_offline() {
        let dir = tempfile::tempdir().unwrap();
        let err = install_driver(&paths(dir.path()), Some("1.0;reboot"), |_| {}).unwrap_err();
        assert!(err.to_string().contains("invalid"), "{err:#}");
        assert!(!dir.path().join("managed").exists());
    }
}
