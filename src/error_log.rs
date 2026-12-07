//! Bounded, secret-redacted runtime error log at `~/.config/lightrs/errors.log`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_LOG_BYTES: u64 = 256 * 1024;
const MAX_MESSAGE_CHARS: usize = 2048;

static LOG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub fn path() -> PathBuf {
    crate::paths::lightrs_config_dir().join("errors.log")
}

/// Best-effort logging: diagnostics must never make the agent fail.
pub fn log_error(component: &str, message: &str) {
    let lock = LOG_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    append_at(&path(), component, message);
}

fn append_at(path: &Path, component: &str, message: &str) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }

    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let rotated = path.with_file_name("errors.log.1");
        let _ = std::fs::remove_file(&rotated);
        if std::fs::rename(path, rotated).is_err() {
            return;
        }
    }

    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(mut file) = options.open(path) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }

    let message = crate::tools::redact::redact_secrets(message);
    let message: String = message.chars().take(MAX_MESSAGE_CHARS).collect();
    let record = serde_json::json!({
        "ts": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "component": component.chars().take(64).collect::<String>(),
        "error": message,
    });
    if let Ok(mut line) = serde_json::to_vec(&record) {
        line.push(b'\n');
        let _ = file.write_all(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log(label: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "lightrs-error-log-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        (dir.join("errors.log"), dir)
    }

    #[test]
    fn writes_redacted_bounded_jsonl_with_private_permissions() {
        let (log, dir) = temp_log("record");
        append_at(
            &log,
            "provider",
            "request failed with sk-abcdefghijklmnopqrstuvwx",
        );
        let text = std::fs::read_to_string(&log).unwrap();
        let record: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(record["component"], "provider");
        assert!(record["error"].as_str().unwrap().contains("[REDACTED]"));
        assert!(!text.contains("abcdefghijklmnopqrstuvwx"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rotates_oversized_log_and_caps_each_record() {
        let (log, dir) = temp_log("rotate");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "x".repeat(MAX_LOG_BYTES as usize + 1)).unwrap();
        append_at(&log, "tool", &"e".repeat(MAX_MESSAGE_CHARS + 100));

        let rotated = log.with_file_name("errors.log.1");
        let text = std::fs::read_to_string(&log).unwrap();
        let record: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert!(rotated.exists());
        assert_eq!(record["error"].as_str().unwrap().chars().count(), MAX_MESSAGE_CHARS);
        let _ = std::fs::remove_dir_all(dir);
    }
}
