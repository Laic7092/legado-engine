use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;

/// `0700` for directories that hold cookies, variables and credentials.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        if mode != 0o700 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

pub fn set_private_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    let _ = path;
    Ok(())
}

/// Write a small file atomically: temp file in the same directory, fsync,
/// rename. A crash leaves either the old file or the new one, never half of it.
pub fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure_private_dir(parent)?;
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(format!(".tmp-{}", std::process::id()));
    let temp = PathBuf::from(temp);
    let _ = fs::remove_file(&temp);
    {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        let mut file = options
            .open(&temp)
            .with_context(|| format!("create {}", temp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("flush {}", temp.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(windows)]
    {
        let _ = fs::remove_file(path);
    }
    fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Read the token file, creating it on first start. The file is `0600`.
pub fn load_or_create_token(path: &Path, create: bool) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let token = text.trim().to_string();
            anyhow::ensure!(
                token.len() >= 16,
                "token file {} is too short (at least 16 characters)",
                path.display()
            );
            set_private_file(path)
                .with_context(|| format!("tighten permissions on {}", path.display()))?;
            Ok(token)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
            let mut bytes = [0u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut bytes);
            let token = URL_SAFE_NO_PAD.encode(bytes);
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                ensure_private_dir(parent)?;
            }
            atomic_write(path, token.as_bytes(), 0o600)
                .with_context(|| format!("write {}", path.display()))?;
            Ok(token)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            anyhow::bail!(
                "no token at {}; run `legado token --generate` or pass --token",
                path.display()
            )
        }
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// A pid-based single-instance lock in the storage directory.
///
/// Without it two `legado serve` processes on different ports would race on
/// `sources.json` and the engine's cookie files. The lock is best-effort on
/// non-Linux systems: a stale file there needs to be removed by hand.
pub struct StorageLock {
    path: PathBuf,
}

impl StorageLock {
    pub fn acquire(dir: &Path) -> Result<Self> {
        ensure_private_dir(dir)?;
        let path = dir.join(".lock");
        match Self::try_create(&path) {
            Ok(()) => Ok(Self { path }),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let pid = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                if pid.is_some_and(process_alive) {
                    anyhow::bail!(
                        "storage {} is already in use by pid {} (remove {} if that process is gone)",
                        dir.display(),
                        pid.unwrap_or_default(),
                        path.display()
                    );
                }
                let _ = fs::remove_file(&path);
                Self::try_create(&path)
                    .with_context(|| format!("take the storage lock at {}", path.display()))?;
                Ok(Self { path })
            }
            Err(error) => {
                Err(error).with_context(|| format!("take the storage lock at {}", path.display()))
            }
        }
    }

    fn try_create(path: &Path) -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        write!(file, "{}", std::process::id())?;
        file.sync_all()?;
        set_private_file(path)?;
        Ok(())
    }
}

impl Drop for StorageLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        true
    }
}

/// Best-effort read of a file we are about to overwrite, for backups.
#[allow(dead_code)]
pub fn read_if_exists(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}
