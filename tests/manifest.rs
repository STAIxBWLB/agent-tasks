use serde_json::Value;
use std::process::Command;

#[test]
fn manifest_matches_crate_without_a_workspace() {
    let stage = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_atask"))
        .current_dir(stage.path())
        .args(["manifest", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    let manifest: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(manifest["name"], "atask");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["mcp"]["server"], "atask");
    assert_eq!(manifest["mcp"]["shared"], false);
    assert_eq!(
        manifest,
        serde_json::from_str::<Value>(include_str!("../release/manifest.json")).unwrap()
    );
    assert!(stage.path().read_dir().unwrap().next().is_none());
}

#[test]
fn manifest_requires_the_json_flag() {
    let stage = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_atask"))
        .current_dir(stage.path())
        .arg("manifest")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--json"));
}
