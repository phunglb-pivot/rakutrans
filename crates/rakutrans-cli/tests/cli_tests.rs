use std::process::Command;

use serde_json::Value;
use tempfile::tempdir;

fn cli_cmd(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rakutrans"));
    cmd.env("RAKUTRANS_HOME", home);
    cmd
}

#[test]
fn cli_info_and_cache_commands_work_in_isolated_home() {
    let tmp = tempdir().unwrap();

    let out = cli_cmd(tmp.path()).arg("info").output().unwrap();
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("RakuTrans AI"));
    assert!(stdout.contains(".pdf"));
    assert!(stdout.contains(".xlsx"));

    let stats = cli_cmd(tmp.path())
        .args(["cache", "stats"])
        .output()
        .unwrap();
    assert!(stats.status.success());
    assert!(String::from_utf8_lossy(&stats.stdout).contains("Cached items: 0"));

    let clear = cli_cmd(tmp.path())
        .args(["cache", "clear"])
        .output()
        .unwrap();
    assert!(clear.status.success());
    assert!(String::from_utf8_lossy(&clear.stdout).contains("cleared"));
}

#[test]
fn cli_inspect_json_and_convert_offline_roundtrip() {
    let tmp = tempdir().unwrap();
    let csv_path = tmp.path().join("items.csv");
    std::fs::write(&csv_path, "Name,Role\nAlice,Engineer\nBob,Designer\n").unwrap();

    let inspect_out = cli_cmd(tmp.path())
        .args(["inspect", csv_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(inspect_out.status.success(), "{:?}", inspect_out);
    let parsed: Value = serde_json::from_slice(&inspect_out.stdout).unwrap();
    assert_eq!(parsed["is_translatable"], true);
    assert_eq!(parsed["supports_bilingual"], false);
    assert_eq!(parsed["inspect"]["type"], "csv");
    assert_eq!(parsed["inspect"]["rows"], 3);

    let md_out = tmp.path().join("items.md");
    let convert_out = cli_cmd(tmp.path())
        .args([
            "convert",
            csv_path.to_str().unwrap(),
            "--to",
            "md",
            "--output",
            md_out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(convert_out.status.success(), "{:?}", convert_out);
    assert!(md_out.exists());
    let md_content = std::fs::read_to_string(&md_out).unwrap();
    assert!(md_content.contains("| Name | Role |"));
    assert!(md_content.contains("| Alice | Engineer |"));
}

#[test]
fn cli_translate_rejects_model_without_provider_and_unknown_provider() {
    let tmp = tempdir().unwrap();
    let txt_path = tmp.path().join("sample.txt");
    std::fs::write(&txt_path, "Hello world\n").unwrap();

    let res = cli_cmd(tmp.path())
        .args(["translate", txt_path.to_str().unwrap(), "--model", "gpt-4o"])
        .output()
        .unwrap();
    assert!(!res.status.success());
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(stderr.contains("--provider"));

    let res2 = cli_cmd(tmp.path())
        .args([
            "translate",
            txt_path.to_str().unwrap(),
            "--provider",
            "NoSuchAI",
        ])
        .output()
        .unwrap();
    assert!(!res2.status.success());
    let stderr2 = String::from_utf8_lossy(&res2.stderr);
    assert!(stderr2.contains("NoSuchAI"));
}
