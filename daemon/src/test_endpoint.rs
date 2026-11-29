// Explicit opt-in isolation for native integration tests. Production defaults stay unchanged.
use anyhow::{bail, Context, Result};
use std::path::Path;

pub fn validate(token: &str, root: &Path) -> Result<()> {
    if token.is_empty() || token.len() > 48 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        bail!("Invalid SKYLINEDB_TEST_INSTANCE");
    }
    if !root.is_absolute() { bail!("Test database root must be absolute"); }
    let marker = std::fs::read_to_string(root.join(".life-test-target")).context("Missing test root marker")?;
    if marker.trim() != token { bail!("Test root marker does not match instance"); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_missing_binding_and_unsafe_names() {
        assert!(validate("../production", Path::new(".")).is_err());
        assert!(validate("", Path::new(".")).is_err());
        assert!(validate("test-1", Path::new(".")).is_err());
        let root = std::env::temp_dir().join(format!("life-endpoint-{}",std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        assert!(validate("test-1", &root).is_err());
        std::fs::write(root.join(".life-test-target"), "test-2").unwrap();
        assert!(validate("test-1", &root).is_err());
        assert!(validate("test-2", &root).is_ok());
        std::fs::remove_file(root.join(".life-test-target")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
