//! Shared boundaries for local automation plans, ledgers and CLI subprocesses.

use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use usagi_core::infrastructure::bounded_process::{
    ChildOutputObservation, ChildPolicy, observe_command_output,
};

/// Consumes a prepared command. Keep successful bytes intact, never expose diagnostics.
pub(super) fn run(command: &mut Command, timeout_secs: u64) -> Result<Vec<u8>> {
    let policy = ChildPolicy {
        timeout: Duration::from_secs(timeout_secs),
        terminate_grace: Duration::from_millis(100),
        output_limit: 16 * 1024 * 1024,
    };
    let owned = std::mem::replace(command, Command::new(""));
    match observe_command_output(owned, policy) {
        ChildOutputObservation::Success { stdout, .. } => Ok(stdout),
        _ => bail!("automation command failed or exceeded its limits"),
    }
}

/// Lock the directory itself, interoperating with the original flock-based scripts.
// Express Unix group/other permissions with their standard octal mask.
#[allow(clippy::verbose_bit_mask)]
pub(super) fn lock_private(path: &Path) -> Result<File> {
    if let Err(error) = DirBuilder::new().mode(0o700).create(path) {
        ensure!(
            error.kind() == std::io::ErrorKind::AlreadyExists,
            "cannot create private directory"
        );
    }
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = directory.metadata()?;
    // SAFETY: geteuid reads the process identity without taking pointers.
    ensure!(
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "expected private directory"
    );
    fs2::FileExt::try_lock_exclusive(&directory)?;
    Ok(directory)
}

// serde_json::Value normally keeps the last occurrence of each key. Reject
// ambiguous instructions, including nested duplicates and escaped aliases.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueVisitor).map(Self)
    }
}

struct UniqueVisitor;

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unambiguous JSON")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Value, M::Error> {
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(M::Error::custom("duplicate JSON field"));
            }
            object.insert(key, map.next_value::<Unique>()?.0);
        }
        Ok(Value::Object(object))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Value, S::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<Unique>()? {
            items.push(item.0);
        }
        Ok(Value::Array(items))
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
}

pub(super) fn decode(data: &[u8]) -> Result<Value> {
    Ok(serde_json::from_slice::<Unique>(data)?.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn unambiguous_json_only() {
        let valid = br#"{"x":[true,null,-1,2,1.5,"ok"]}"#;
        assert_eq!(
            decode(valid).unwrap(),
            serde_json::from_slice::<Value>(valid).unwrap()
        );
        assert!(decode(br#"{"x":[{"y":1,"\u0079":2}]}"#).is_err());
        assert!(decode(b"{}[]").is_err());
        assert_eq!(
            format!("{}", &UniqueVisitor as &dyn serde::de::Expected),
            "unambiguous JSON"
        );
    }

    #[test]
    fn process_output_is_exact_and_errors_are_redacted() {
        assert_eq!(run(Command::new("printf").arg("a\n"), 5).unwrap(), b"a\n");
        let error = run(
            Command::new("sh").args(["-c", "echo secret >&2; exit 1"]),
            5,
        )
        .unwrap_err();
        assert!(!error.to_string().contains("secret"));
    }

    #[test]
    fn ledger_directory_is_private_and_exclusive() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private");
        let held = lock_private(&path).unwrap();
        assert!(lock_private(&path).is_err());
        drop(held);
        assert!(lock_private(&path).is_ok());
        let link = root.path().join("alias");
        symlink(&path, &link).unwrap();
        assert!(lock_private(&link).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(lock_private(&path).is_err());
        assert!(lock_private(&root.path().join("missing/child")).is_err());
    }
}
