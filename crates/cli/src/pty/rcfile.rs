use crate::INIT_BASH;
use gesh_engine::fs_util::ensure_private_dir;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct TempRcFile(PathBuf);

impl TempRcFile {
    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRcFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn current_uid_or_pid() -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata("/proc/self") {
            return meta.uid();
        }
    }
    std::process::id()
}

pub(super) fn pick_runtime_rc_dir_from(
    xdg_runtime_dir: Option<&str>,
    xdg_data_home: Option<&str>,
    home: Option<&str>,
    uid_or_pid: u32,
) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join("gesh");
    }
    if let Some(dir) = xdg_data_home.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join("gesh").join("run");
    }
    if let Some(dir) = home.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir)
            .join(".local")
            .join("share")
            .join("gesh")
            .join("run");
    }
    std::env::temp_dir().join(format!("gesh-run-{uid_or_pid}"))
}

pub(super) fn generate_osc_token() -> std::io::Result<String> {
    let mut raw = [0u8; 16];
    #[cfg(unix)]
    {
        let mut file = std::fs::File::open("/dev/urandom")?;
        file.read_exact(&mut raw)?;
    }
    #[cfg(not(unix))]
    {
        static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let pid = std::process::id() as u64;
        let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
        let hi =
            (now.as_nanos() as u64) ^ pid.rotate_left(17) ^ seq.wrapping_mul(0x9e3779b97f4a7c15);
        let lo = ((now.as_nanos() >> 64) as u64) ^ now.as_secs().rotate_left(31) ^ seq;
        raw[..8].copy_from_slice(&hi.to_le_bytes());
        raw[8..].copy_from_slice(&lo.to_le_bytes());
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in &raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}


pub(super) fn write_temp_rcfile_with_token(token: &str) -> std::io::Result<TempRcFile> {
    let xdg_runtime = std::env::var("XDG_RUNTIME_DIR").ok();
    let xdg_data = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").ok();
    let dir = pick_runtime_rc_dir_from(
        xdg_runtime.as_deref(),
        xdg_data.as_deref(),
        home.as_deref(),
        current_uid_or_pid(),
    );
    write_temp_rcfile_in_with_token(&dir, Some(token))
}

#[cfg(test)]
pub(super) fn write_temp_rcfile_in(dir: &Path) -> std::io::Result<TempRcFile> {
    write_temp_rcfile_in_with_token(dir, None)
}

pub(super) fn write_temp_rcfile_in_with_token(dir: &Path, token: Option<&str>) -> std::io::Result<TempRcFile> {
    static RC_SEQ: AtomicU64 = AtomicU64::new(0);
    ensure_private_dir(dir)?;

    let pid = std::process::id();
    let seq = RC_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("gesh-rc-{pid}-{seq}.bash"));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(&path)?;
    let guard = TempRcFile(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }

    let token_line = match token {
        Some(tok) if !tok.is_empty() => {
            let escaped = tok.replace('\'', "'\\''");
            format!("_GESH_OSC_TOKEN='{escaped}'\n")
        }
        _ => String::new(),
    };

    let content = format!(
        r#"# Wrapper rcfile gerado pelo gesh
{token_line}if [[ -f "$HOME/.bashrc" ]]; then
  # Evita carregar o ble.sh antigo quando rodando dentro do gesh
  if command grep -qE 'blesh/ble\.sh|ble-attach' "$HOME/.bashrc" 2>/dev/null; then
    source <(command sed -E '/blesh\/ble\.sh|ble-attach/c\:' "$HOME/.bashrc")
  else
    source "$HOME/.bashrc"
  fi
fi
{INIT_BASH}
unset _GESH_OSC_TOKEN
command rm -f -- "${{BASH_SOURCE[0]}}" 2>/dev/null || true
"#
    );
    file.write_all(content.as_bytes())?;
    file.flush()?;
    Ok(guard)
}
