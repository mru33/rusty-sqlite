//! File I/O shell functions: `readfile()`, `writefile()` and `realpath()`.
//!
//! These mirror the `ext/misc/fileio.c` extension that the SQLite shell
//! registers for every connection.

use std::{
    fs::{File, FileTimes, OpenOptions},
    io::{Read, Write},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    error::{Error, Result},
    storage::record::Value,
};

use super::shell::{value_i32, value_i64};

fn value_path_bytes(value: &Value) -> Option<Vec<u8>> {
    if value.is_null() {
        None
    } else {
        Some(match value {
            Value::Blob(blob) => blob.clone(),
            other => other.to_cli_string().into_bytes(),
        })
    }
}

fn c_bytes(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

#[cfg(unix)]
fn os_path(bytes: &[u8]) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes).to_os_string()
}

#[cfg(not(unix))]
fn os_path(bytes: &[u8]) -> std::ffi::OsString {
    std::ffi::OsString::from(String::from_utf8_lossy(bytes).into_owned())
}

fn path_display(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn data_bytes(value: &Value) -> Vec<u8> {
    match value {
        Value::Null => Vec::new(),
        Value::Blob(blob) => blob.clone(),
        other => other.to_cli_string().into_bytes(),
    }
}

/// `readfile(X)`: the file contents as a BLOB, or NULL when it cannot be
/// opened. Once opened, a read failure is reported as an I/O error.
pub(super) fn readfile(name: &str, args: &[Value]) -> Result<Value> {
    if !crate::host_functions_enabled() {
        return Err(Error::Message("host function is disabled in this context".to_owned()));
    }
    match args {
        [value] => {
            let Some(raw) = value_path_bytes(value) else {
                return Ok(Value::Null);
            };
            let path = os_path(c_bytes(&raw));
            let Ok(file) = File::open(&path) else {
                return Ok(Value::Null);
            };
            let mut bytes = Vec::new();
            // Bound reads at SQLITE_MAX_LENGTH (+1 to detect overflow) so a
            // special file or huge input cannot grow memory without limit.
            if file.take(1_000_000_001).read_to_end(&mut bytes).is_err() {
                return Err(Error::Message("disk I/O error".to_owned()));
            }
            if bytes.len() > 1_000_000_000 {
                return Err(Error::Message("string or blob too big".to_owned()));
            }
            Ok(Value::Blob(bytes))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}

const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;

enum WriteOutcome {
    /// Success; `Some(n)` for a regular file, `None` for a directory or link.
    Done(Option<i64>),
    /// The path's parent directory does not exist yet.
    MissingDirectory,
    /// An error that `writefile` reports for three- or four-argument calls.
    Failed,
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777)).is_ok()
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> bool {
    true
}

fn set_mtime(path: &Path, mtime: i64, is_symlink: bool) -> bool {
    if mtime < 0 || is_symlink {
        return true;
    }
    let Ok(modified) =
        u64::try_from(mtime).map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds))
    else {
        return false;
    };
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    let times = FileTimes::new()
        .set_accessed(SystemTime::now())
        .set_modified(modified);
    file.set_times(times).is_ok()
}

#[allow(clippy::too_many_lines)]
fn write_file(path: &Path, data: &Value, mode: u32, mtime: i64) -> WriteOutcome {
    if path.as_os_str().is_empty() {
        return WriteOutcome::MissingDirectory;
    }
    let is_symlink = mode & 0o170_000 == S_IFLNK;
    let is_dir = mode & 0o170_000 == S_IFDIR;
    if is_symlink {
        #[cfg(unix)]
        {
            let Some(target) = value_path_bytes(data) else {
                return WriteOutcome::Failed;
            };
            let target = os_path(c_bytes(&target));
            let _ = std::fs::remove_file(path);
            match std::os::unix::fs::symlink(&target, path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return WriteOutcome::MissingDirectory;
                }
                Err(_) => return WriteOutcome::Failed,
            }
        }
        #[cfg(not(unix))]
        return WriteOutcome::Failed;
    } else if is_dir {
        match std::fs::create_dir(path) {
            Ok(()) => {}
            Err(error) => {
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        return WriteOutcome::MissingDirectory;
                    }
                    return WriteOutcome::Failed;
                }
                let Ok(metadata) = std::fs::metadata(path) else {
                    return WriteOutcome::Failed;
                };
                if !metadata.is_dir() {
                    return WriteOutcome::Failed;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o777 != mode & 0o777
                        && !set_mode(path, mode)
                    {
                        return WriteOutcome::Failed;
                    }
                }
            }
        }
    } else {
        let bytes = data_bytes(data);
        let mut file = match OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return WriteOutcome::MissingDirectory;
            }
            Err(_) => return WriteOutcome::Failed,
        };
        if file.write_all(&bytes).is_err() {
            return WriteOutcome::Failed;
        }
        drop(file);
        if mode != 0 && !set_mode(path, mode) {
            return WriteOutcome::Failed;
        }
        if !set_mtime(path, mtime, false) {
            return WriteOutcome::Failed;
        }
        return WriteOutcome::Done(Some(bytes.len() as i64));
    }
    if !set_mtime(path, mtime, is_symlink) {
        return WriteOutcome::Failed;
    }
    WriteOutcome::Done(None)
}

fn make_parent_directory(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent.as_os_str().is_empty() {
        return false;
    }
    std::fs::create_dir_all(parent).is_ok()
}

/// `writefile(FILE, DATA[,MODE[,MTIME]])`.
pub(super) fn writefile(_name: &str, args: &[Value]) -> Result<Value> {
    if !crate::host_functions_enabled() {
        return Err(Error::Message("host function is disabled in this context".to_owned()));
    }
    if args.len() < 2 || args.len() > 4 {
        return Err(Error::Message(
            "wrong number of arguments to function writefile()".to_owned(),
        ));
    }
    let Some(raw) = value_path_bytes(&args[0]) else {
        return Ok(Value::Null);
    };
    let raw = c_bytes(&raw).to_vec();
    let path = bytes_to_path(&raw);
    let path_text = path_display(&raw);
    let mode = if args.len() >= 3 {
        value_i32(&args[2]) as u32
    } else {
        0
    };
    let mtime = if args.len() == 4 {
        value_i64(&args[3])
    } else {
        -1
    };
    let mut outcome = write_file(&path, &args[1], mode, mtime);
    if matches!(outcome, WriteOutcome::MissingDirectory) && make_parent_directory(&path) {
        outcome = write_file(&path, &args[1], mode, mtime);
    }
    match outcome {
        WriteOutcome::Done(result) => Ok(result.map_or(Value::Null, Value::Integer)),
        WriteOutcome::MissingDirectory | WriteOutcome::Failed => {
            if args.len() > 2 {
                let message = if mode & 0o170_000 == S_IFLNK {
                    format!("failed to create symlink: {path_text}")
                } else if mode & 0o170_000 == S_IFDIR {
                    format!("failed to create directory: {path_text}")
                } else {
                    format!("failed to write file: {path_text}")
                };
                Err(Error::Message(message))
            } else {
                Ok(Value::Null)
            }
        }
    }
}

/// Simplifies `//`, `/./` and `/../` in a path, like the tail of the shell's
/// `realpathFunc`.
fn simplify_path(path: &[u8]) -> Vec<u8> {
    let bytes = path;
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'/' {
            let next = bytes.get(index + 1).copied().unwrap_or(0);
            if next == b'/' {
                index += 1;
                continue;
            }
            if next == b'.' && index + 2 < bytes.len() && bytes[index + 2] == b'/' {
                index += 2;
                continue;
            }
            if next == b'.'
                && index + 3 < bytes.len()
                && bytes[index + 2] == b'.'
                && bytes[index + 3] == b'/'
            {
                while !out.is_empty() && *out.last().unwrap() != b'/' {
                    out.pop();
                }
                if !out.is_empty() {
                    out.pop();
                }
                index += 3;
                continue;
            }
        }
        out.push(byte);
        index += 1;
    }
    out
}

fn bytes_to_path(bytes: &[u8]) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        std::path::PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn path_to_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// Resolves the longest existing prefix of `path` and appends the missing
/// tail, mirroring the retry loop of the shell's `realpathFunc`.
fn resolve_missing_path(path: &[u8]) -> Vec<u8> {
    let mut cut = path.len();
    loop {
        let candidate = &path[..cut];
        if !candidate.is_empty()
            && let Ok(canonical) = std::fs::canonicalize(bytes_to_path(candidate))
        {
            let mut out = path_to_bytes(&canonical);
            out.extend_from_slice(&path[cut..]);
            return out;
        }
        match candidate.iter().rposition(|&b| b == b'/') {
            Some(0) => {
                if let Ok(canonical) = std::fs::canonicalize("/") {
                    let mut out = path_to_bytes(&canonical);
                    if out.last() == Some(&b'/') {
                        out.extend_from_slice(&path[1..]);
                    } else {
                        out.extend_from_slice(path);
                    }
                    return out;
                }
                return path.to_vec();
            }
            Some(position) => cut = position,
            None => {
                if let Ok(canonical) = std::fs::canonicalize(".") {
                    let mut out = path_to_bytes(&canonical);
                    out.push(b'/');
                    out.extend_from_slice(path);
                    return out;
                }
                return path.to_vec();
            }
        }
    }
}

/// `realpath(X)`: resolves the existing prefix and appends any missing tail.
pub(super) fn realpath(name: &str, args: &[Value]) -> Result<Value> {
    match args {
        [value] => {
            let Some(raw) = value_path_bytes(value) else {
                return Ok(Value::Null);
            };
            let mut path = c_bytes(&raw).to_vec();
            if path.is_empty() {
                path.push(b'.');
            }
            while path.len() > 1 && path.last() == Some(&b'/') {
                path.pop();
            }
            let resolved = match std::fs::canonicalize(bytes_to_path(&path)) {
                Ok(canonical) => path_to_bytes(&canonical),
                Err(_) => resolve_missing_path(&path),
            };
            let resolved = simplify_path(&resolved);
            Ok(Value::Text(path_display(&resolved)))
        }
        _ => Err(Error::Function(name.to_owned())),
    }
}
