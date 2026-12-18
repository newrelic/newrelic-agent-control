use crate::common::util::current_test_id;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

#[cfg(target_family = "unix")]
const FAKE_AC_BINARY_NAME: &str = "newrelic-agent-control";
#[cfg(target_family = "windows")]
const FAKE_AC_BINARY_NAME: &str = "newrelic-agent-control.exe";

#[cfg(target_family = "unix")]
pub const FAKE_OHI_BINARY_NAME: &str = "nri-fake";
#[cfg(target_family = "windows")]
pub const FAKE_OHI_BINARY_NAME: &str = "nri-fake.exe";

/// Compiles `tests/on_host/data/fake_ac.rs` into a temporary directory and returns
/// both the directory (which must be kept alive) and the path to the binary.
pub fn build_fake_ac_binary() -> (TempDir, PathBuf) {
    compile_fake_binary("fake_ac.rs")
}

/// Same as `build_fake_ac_binary` but the verification will fail.
pub fn build_invalid_fake_ac_binary() -> (TempDir, PathBuf) {
    compile_fake_binary("fake_ac_invalid.rs")
}

fn compile_fake_binary(src_file: &str) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("failed to create temp dir for fake binary");
    let binary_path = dir.path().join(FAKE_AC_BINARY_NAME);
    compile(
        src_file,
        &binary_path,
        "FAKE_AC_TEST_ID",
        &current_test_id(),
    );
    (dir, binary_path)
}

/// Compiles `tests/on_host/data/fake_ohi.rs`, a long-running fake integration that prints
/// `version` when run with the `version` argument, into `dir` and returns the binary path.
/// `dir` must exist.
pub fn build_fake_ohi_binary(dir: &Path, version: &str) -> PathBuf {
    let binary_path = dir.join(FAKE_OHI_BINARY_NAME);
    compile("fake_ohi.rs", &binary_path, "FAKE_OHI_VERSION", version);
    binary_path
}

fn compile(src_file: &str, binary_path: &Path, env_name: &str, env_value: &str) {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/on_host/data")
        .join(src_file);
    let status = std::process::Command::new("rustc")
        .arg(&src)
        .arg("-o")
        .arg(binary_path)
        .env(env_name, env_value)
        .status()
        .expect("failed to invoke rustc");
    assert!(status.success(), "failed to compile {src_file}");
}

pub fn assert_is_fake_binary(path: &Path) {
    let test_id = current_test_id();
    let output = std::process::Command::new(path)
        .arg("id")
        .output()
        .expect("failed to execute process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&test_id),
        "Expected current exe to be fake_ac built for test '{}', got id output: {}",
        test_id,
        stdout
    );
}
