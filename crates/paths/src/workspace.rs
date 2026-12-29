//! Workspace-relative I/O. Treat source paths, shard paths and cache contents
//! as untrusted. Only the workspace root itself may be an alias.
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

pub const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

pub fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "unsafe workspace path")
}

/// Check every path component, including existing parents of new files.
pub fn checked_path(root: &Path, relative_path: &Path) -> io::Result<PathBuf> {
    if !relative(relative_path) {
        return Err(invalid());
    }
    let mut current = root.to_path_buf();
    for part in relative_path.components() {
        current.push(part);
        match current.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() => return Err(invalid()),
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    Ok(current)
}

pub fn directory(root: &Path, relative_path: &str) -> io::Result<PathBuf> {
    let path = checked_path(root, Path::new(relative_path))?;
    fs::create_dir_all(&path)?;
    Ok(path)
}

/// Open each component relative to its parent descriptor, so replacing a
/// directory with a link during a source read cannot redirect the read.
#[cfg(unix)]
fn open(root: &Path, path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, openat};
    let mut parent = File::open(root)?;
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        if parts.peek().is_some() {
            flags |= OFlags::DIRECTORY
        }
        parent = openat(&parent, part.as_os_str(), flags, Mode::empty())?.into();
    }
    Ok(parent)
}

#[cfg(not(unix))]
fn open(root: &Path, path: &Path) -> io::Result<File> {
    File::open(checked_path(root, path)?)
}

pub fn read(root: &Path, path: &str, limit: u64) -> io::Result<Vec<u8>> {
    let path = Path::new(path);
    if !relative(path) {
        return Err(invalid());
    }
    let file = open(root, path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid());
    }
    Ok(bytes)
}

pub fn source(root: &Path, path: &str) -> Option<String> {
    String::from_utf8(read(root, path, MAX_SOURCE_BYTES).ok()?).ok()
}
