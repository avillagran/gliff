//! Files on the clipboard: listing what a local `text/uri-list` points at for
//! an offer, and spooling a peer's files to disk when something pastes them.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gliff_proto::clipboard::{
    safe_relative_path, top_level, validate_files, FilesError, MAX_FILES_TOTAL, MAX_FILE_ENTRIES,
};
use gliff_proto::{ClipboardFile, ClipboardItem};

use super::progress::Meter;
use super::{ChunkSink, TransferError, Transfers, WriteSink};

/// The files behind a local offer: the entries sent to the peer and, at the
/// same index, the local path each one is served from.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LocalFiles {
    pub entries: Vec<ClipboardFile>,
    pub paths: Vec<PathBuf>,
}

impl LocalFiles {
    pub fn path_for(&self, item: &ClipboardItem) -> Option<&Path> {
        match item {
            ClipboardItem::File(i) => self.paths.get(*i as usize).map(PathBuf::as_path),
            ClipboardItem::Mime(_) => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ListError {
    #[error(transparent)]
    Files(#[from] FilesError),
    #[error("{0}: {1}")]
    Io(PathBuf, io::Error),
    #[error("{0} has no file name")]
    NoName(PathBuf),
}

/// Walk the copied paths. Directories are listed recursively; symlinks inside
/// them are skipped so a loop cannot run the walk forever. Fails when the
/// caps are exceeded, so a huge selection is not offered at all rather than
/// offered in part.
pub fn list_files(roots: &[PathBuf]) -> Result<LocalFiles, ListError> {
    let mut out = LocalFiles::default();
    let mut total = 0u64;
    for root in roots {
        let name = root
            .file_name()
            .ok_or_else(|| ListError::NoName(root.clone()))?;
        let meta = std::fs::metadata(root).map_err(|e| ListError::Io(root.clone(), e))?;
        walk(
            root,
            Path::new(name),
            meta.is_dir(),
            meta.len(),
            &mut out,
            &mut total,
        )?;
    }
    validate_files(&out.entries)?;
    Ok(out)
}

fn walk(
    path: &Path,
    rel: &Path,
    is_dir: bool,
    size: u64,
    out: &mut LocalFiles,
    total: &mut u64,
) -> Result<(), ListError> {
    if out.entries.len() >= MAX_FILE_ENTRIES {
        return Err(FilesError::TooMany(out.entries.len() + 1).into());
    }
    let rel_str = rel
        .components()
        .map(|c| match c {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| FilesError::BadPath(rel.to_string_lossy().into_owned()))?
        .join("/");
    if is_dir {
        out.entries.push(ClipboardFile {
            path: rel_str,
            size: 0,
            dir: true,
        });
        out.paths.push(path.to_path_buf());
        let dir = std::fs::read_dir(path).map_err(|e| ListError::Io(path.to_path_buf(), e))?;
        for entry in dir {
            let entry = entry.map_err(|e| ListError::Io(path.to_path_buf(), e))?;
            let ty = entry
                .file_type()
                .map_err(|e| ListError::Io(entry.path(), e))?;
            if ty.is_symlink() {
                continue;
            }
            let size = if ty.is_dir() {
                0
            } else {
                entry
                    .metadata()
                    .map_err(|e| ListError::Io(entry.path(), e))?
                    .len()
            };
            walk(
                &entry.path(),
                &rel.join(entry.file_name()),
                ty.is_dir(),
                size,
                out,
                total,
            )?;
        }
    } else {
        *total = total.saturating_add(size);
        if *total > MAX_FILES_TOTAL {
            return Err(FilesError::TooLarge(*total).into());
        }
        out.entries.push(ClipboardFile {
            path: rel_str,
            size,
            dir: false,
        });
        out.paths.push(path.to_path_buf());
    }
    Ok(())
}

/// A directory that holds one offer's files on the pasting side. Removed when
/// dropped, i.e. when the peer's offer is replaced or the session ends.
pub struct Spool {
    dir: PathBuf,
}

impl Spool {
    /// Create a fresh spool directory under `GLIFF_CLIPBOARD_DIR`, the user
    /// cache, or the system temp directory.
    pub fn create() -> io::Result<Self> {
        Self::create_in(&default_base())
    }

    pub fn create_in(base: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(base)?;
        sweep_stale(base);
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            // Pasted files can be private, regardless of the umask.
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        let pid = std::process::id();
        for n in 0u32.. {
            let dir = base.join(format!("{pid}-{n}"));
            match builder.create(&dir) {
                Ok(()) => return Ok(Self { dir }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// How long a replaced offer's spool stays on disk, so an application that
/// was just handed a URI list into it can still open the files.
pub const SPOOL_GRACE: Duration = Duration::from_secs(300);

/// Keep a spool alive for [`SPOOL_GRACE`] after its offer is replaced. The
/// end of the session drops the task, and with it the spool, earlier.
pub fn retire(spool: Rc<Spool>) {
    tokio::task::spawn_local(async move {
        tokio::time::sleep(SPOOL_GRACE).await;
        drop(spool);
    });
}

impl Drop for Spool {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!(dir = %self.dir.display(), error = %e, "clipboard spool not removed");
            }
        }
    }
}

/// Remove spools left by processes that no longer exist (a killed session
/// never runs its `Drop`). Directory names are `<pid>-<n>`.
fn sweep_stale(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.split('-').next())
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        if pid != std::process::id() && !process_alive(pid) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(target_os = "linux")]
fn process_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(all(unix, not(target_os = "linux")))]
#[allow(unsafe_code)]
fn process_alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().filter(|&pid| pid > 0) else {
        return false;
    };
    // SAFETY: a positive PID and signal 0 only check for process existence.
    unsafe {
        libc::kill(pid, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    // SAFETY: OpenProcess takes scalar arguments and returns an owned handle on success.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        // SAFETY: read the calling thread's error immediately after OpenProcess failed.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    // SAFETY: process is open with synchronize access. A zero timeout never blocks.
    let alive = unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
    // SAFETY: process is the handle owned by this function and is no longer used.
    unsafe { CloseHandle(process) };
    alive
}

fn default_base() -> PathBuf {
    if let Some(d) = std::env::var_os("GLIFF_CLIPBOARD_DIR") {
        return PathBuf::from(d);
    }
    #[cfg(windows)]
    let cache = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            let home = PathBuf::from(std::env::var_os("HOME")?);
            #[cfg(target_os = "macos")]
            let subdir = "Library/Caches";
            #[cfg(not(target_os = "macos"))]
            let subdir = ".cache";
            Some(home.join(subdir))
        });
    cache
        .unwrap_or_else(std::env::temp_dir)
        .join("gliff")
        .join("clipboard")
}

/// Stream every entry of the peer's offer into `spool` and return the
/// absolute paths of the top-level entries, in offer order, for the URI list.
/// Entries are validated first; any bad path fails the whole paste.
pub async fn fetch_files(
    transfers: &Transfers,
    files: &[ClipboardFile],
    serial: u32,
    spool: &Spool,
    meter: &Meter,
) -> Result<Vec<PathBuf>, TransferError> {
    validate_files(files).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    for (i, f) in files.iter().enumerate() {
        let rel = safe_relative_path(&f.path).expect("validated");
        let dest = spool.dir().join(rel);
        if f.dir {
            tokio::fs::create_dir_all(&dest).await?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .await?;
        let got = transfers
            .fetch(
                ClipboardItem::File(i as u32),
                serial,
                meter.wrap(WriteSink(file)),
                Some(f.size),
            )
            .await?;
        if got != f.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: got {got} of {} bytes", f.path, f.size),
            )
            .into());
        }
    }
    Ok(top_level(files)
        .map(|f| {
            spool
                .dir()
                .join(safe_relative_path(&f.path).expect("validated"))
        })
        .collect())
}

/// Serve one of our offered files to the peer.
pub async fn open_source(path: &Path) -> io::Result<super::ReadSource<tokio::fs::File>> {
    Ok(super::ReadSource(tokio::fs::File::open(path).await?))
}

/// Write a whole in-memory body through a sink (a paste target), used for the
/// regenerated URI list.
pub async fn write_body<S: ChunkSink>(mut sink: S, body: String) -> io::Result<()> {
    sink.write(body.into_bytes().into()).await?;
    sink.finish().await
}
