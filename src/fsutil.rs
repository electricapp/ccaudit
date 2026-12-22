// Small filesystem helpers shared by the caches.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::{fs, io};

/// Replace `path` with whatever `write` produces, by renaming a finished
/// temp file over it: a reader sees the old contents or the new, never
/// part of either.
///
/// The temp name carries the process id, so two runs writing the same
/// file can't truncate each other; the last rename wins. Nothing is
/// fsynced: every file written this way can be rebuilt, and on macOS a
/// sync is a full drive flush.
pub fn replace_file_with(
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = fs::File::create(&tmp)
        .and_then(|f| {
            let mut w = io::BufWriter::with_capacity(256 << 10, f);
            write(&mut w)?;
            w.flush()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// [`replace_file_with`] for bytes already in hand.
pub fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_file_with(path, |w| w.write_all(bytes))
}
