use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns `(dev, ino)` for `meta` on Unix platforms, or `None` elsewhere.
#[cfg(unix)]
pub fn metadata_file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
pub fn metadata_file_id(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Returns the current effective UID on Unix by inspecting `/proc/self`.
#[cfg(unix)]
pub fn current_euid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

/// Ensures `dir` exists as a private directory (`0700` on Unix), is not a symlink,
/// and is owned by the current effective UID.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let check_dir_meta = |meta: &fs::Metadata| -> io::Result<()> {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing symlink or non-directory path: {}",
                        dir.display()
                    ),
                ));
            }
            if let Some(euid) = current_euid() {
                if meta.uid() != euid {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "refusing directory not owned by current user ({} != {euid}): {}",
                            meta.uid(),
                            dir.display()
                        ),
                    ));
                }
            }
            Ok(())
        };

        match fs::symlink_metadata(dir) {
            Ok(meta) => check_dir_meta(&meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let meta = fs::symlink_metadata(dir)?;
        check_dir_meta(&meta)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// Opens `path` for private append (`0600` on Unix), rejecting symlinks, non-regular
/// files, and files not owned by the current effective UID.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing symlink target: {}", path.display()),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        {
            // O_NOFOLLOW on Linux x86/x86_64 (no libc dependency under #![forbid(unsafe_code)])
            opts.custom_flags(0o400000);
        }
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let lmeta = fs::symlink_metadata(path)?;
        let fmeta = file.metadata()?;
        if lmeta.file_type().is_symlink()
            || !fmeta.is_file()
            || lmeta.dev() != fmeta.dev()
            || lmeta.ino() != fmeta.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing non-regular or replaced file: {}", path.display()),
            ));
        }
        if let Some(euid) = current_euid() {
            if fmeta.uid() != euid || lmeta.uid() != euid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing file not owned by current user: {}", path.display()),
                ));
            }
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Allocates a unique sibling temporary file next to `target_path` with `O_CREAT | O_EXCL`.
pub fn open_unique_temp_file(
    target_path: &Path,
    unix_mode: Option<u32>,
) -> io::Result<(PathBuf, File)> {
    let base_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let pid = std::process::id();

    for _ in 0..32 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = target_path.with_file_name(format!(".{base_name}.tmp.{pid}.{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = unix_mode;

        match opts.open(&tmp_path) {
            Ok(file) => {
                #[cfg(unix)]
                if let Some(mode) = unix_mode {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(err) = file.set_permissions(fs::Permissions::from_mode(mode)) {
                        drop(file);
                        let _ = fs::remove_file(&tmp_path);
                        return Err(err);
                    }
                }
                return Ok((tmp_path, file));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary file",
    ))
}

/// Writes `bytes` atomically via a sibling temporary file, `flush`, `sync_all`, and `rename`.
///
/// When `create_parent` is true, ensures the parent directory exists (privately with `0700`
/// if `unix_mode == Some(0o600)`).
pub fn atomic_write_bytes(
    target_path: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
    create_parent: bool,
) -> io::Result<()> {
    if create_parent {
        let parent = target_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if unix_mode == Some(0o600) {
            ensure_private_dir(parent)?;
        } else {
            fs::create_dir_all(parent)?;
        }
    }

    let (tmp_path, mut file) = open_unique_temp_file(target_path, unix_mode)?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}
