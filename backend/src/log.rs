use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static LOG: OnceLock<Mutex<File>> = OnceLock::new();
const MAX_SIZE: u64 = 256 * 1024;

fn open(path: &Path) -> io::Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Log has no parent"))?;
    crate::ipc::ensure_private_dir(parent)?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to use non-regular file as daemon log",
        ));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    if meta.len() > MAX_SIZE {
        file.set_len(0)?;
    }
    Ok(file)
}

pub fn init() -> io::Result<()> {
    let path = if let Some(path) = std::env::var_os("TIDAL_LOG_PATH") {
        std::path::PathBuf::from(path)
    } else {
        let state_dir = std::env::var_os("XDG_STATE_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                    .join(".local/state")
            });
        let legacy = state_dir.join("omarchy/tidal/daemon.log");
        let standard = state_dir.join("tidal/daemon.log");
        if legacy.exists() && !standard.exists() {
            legacy
        } else {
            standard
        }
    };
    LOG.set(Mutex::new(open(&path)?))
        .map_err(|_| io::Error::new(io::ErrorKind::AlreadyExists, "Log already initialized"))
}

pub fn safe_text(text: &str) -> String {
    let mut words = Vec::new();
    for word in text.split_whitespace().take(80) {
        let lower = word.to_ascii_lowercase();
        if lower.contains("authorization")
            || lower.contains("bearer")
            || lower.contains("_token")
            || lower.contains("token=")
            || lower == "token"
        {
            words.push("[redacted]");
            break;
        }
        words.push(if lower.contains("://") {
            "[redacted-url]"
        } else {
            word
        });
    }
    words.join(" ")
}

pub fn http_failure(path: &str, error: &ureq::Error) {
    match error {
        ureq::Error::Status(code, _) => write(&format!("API {path} failed: HTTP {code}")),
        ureq::Error::Transport(error) => {
            write(&format!("API {path} transport failure: {:?}", error.kind()))
        }
    }
}

fn write_line_to_file(file: &mut File, line: &str) -> io::Result<()> {
    let incoming = (line.len() as u64).saturating_add(1);
    if file.metadata()?.len().saturating_add(incoming) > MAX_SIZE {
        file.set_len(0)?;
    }
    writeln!(file, "{line}")
}

pub fn write_stderr(message: &str) {
    let _ = writeln!(io::stderr().lock(), "{message}");
}

pub fn write(message: &str) {
    let line = format!(
        "[{}] {}",
        crate::auth::current_unix_timestamp(),
        safe_text(message)
    );
    if let Some(log) = LOG.get() {
        match log.lock() {
            Ok(mut file) => {
                if let Err(error) = write_line_to_file(&mut file, &line) {
                    write_stderr(&format!("Failed to write daemon log: {error}"));
                }
            }
            Err(error) => write_stderr(&format!("Failed to lock daemon log: {error}")),
        }
    }
    write_stderr(&line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_private_log_append_and_startup_truncation() {
        let dir = std::env::temp_dir().join(format!("tidal-log-test-{}", std::process::id()));
        let path = dir.join("daemon.log");
        let mut file = open(&path).unwrap();
        file.write_all(b"first\n").unwrap();
        drop(file);
        let mut file = open(&path).unwrap();
        file.write_all(b"second\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        file.set_len(MAX_SIZE).unwrap();
        drop(file);
        let file = open(&path).unwrap();
        assert_eq!(file.metadata().unwrap().len(), MAX_SIZE);
        file.set_len(MAX_SIZE + 1).unwrap();
        drop(file);
        let file = open(&path).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 0);
        drop(file);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn test_log_redaction() {
        assert_eq!(
            safe_text(
                "failed https://cdn.example/stream?secret=token\nAuthorization: Bearer secret"
            ),
            "failed [redacted-url] [redacted]"
        );
        assert_eq!(
            safe_text("failed refresh_token=secret"),
            "failed [redacted]"
        );
    }

    #[test]
    fn test_runtime_log_truncation_enforces_max_size() {
        let dir = std::env::temp_dir().join(format!(
            "tidal-log-runtime-cap-test-{}",
            std::process::id()
        ));
        let path = dir.join("daemon.log");
        let mut file = open(&path).unwrap();
        file.set_len(MAX_SIZE - 10).unwrap();

        write_line_to_file(&mut file, "overflowing-runtime-entry").unwrap();
        let len = file.metadata().unwrap().len();
        assert!(len <= MAX_SIZE, "log length {len} exceeded MAX_SIZE");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "overflowing-runtime-entry\n"
        );

        drop(file);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn test_log_open_rejects_symlinked_parent_dir() {
        let target_dir = std::env::temp_dir().join(format!(
            "tidal-log-target-dir-{}",
            std::process::id()
        ));
        let link_dir = std::env::temp_dir().join(format!(
            "tidal-log-link-dir-{}",
            std::process::id()
        ));
        fs::create_dir_all(&target_dir).unwrap();
        fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let existing = target_dir.join("daemon.log");
        fs::write(&existing, vec![b'x'; (MAX_SIZE as usize) + 16]).unwrap();
        std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();

        assert!(open(&link_dir.join("daemon.log")).is_err());
        assert_eq!(
            fs::metadata(&target_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&existing).unwrap().len(),
            MAX_SIZE + 16
        );

        fs::remove_file(&link_dir).unwrap();
        fs::remove_file(&existing).unwrap();
        fs::remove_dir(&target_dir).unwrap();
    }
}
