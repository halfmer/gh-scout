use std::process::Command;

#[test]
fn help_documents_required_options() {
    let output = Command::new(env!("CARGO_BIN_EXE_gh-scout"))
        .arg("--help")
        .output()
        .expect("run help");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 help");
    for option in [
        "--limit",
        "--language",
        "--min-stars",
        "--pushed-after",
        "--topic",
        "--include-forks",
        "--include-archived",
        "--json",
        "--verbose",
        "--config",
        "--no-ai",
        "--max-queries",
        "--strict-language",
        "--no-strict-language",
        "--deep-readme",
        "--readme-top",
        "--gui",
        "--mcp-stdio",
    ] {
        assert!(stdout.contains(option), "help missing {option}");
    }
}

#[test]
fn json_errors_are_valid_json_and_use_exit_code_two() {
    let output = Command::new(env!("CARGO_BIN_EXE_gh-scout"))
        .args(["", "--json"])
        .output()
        .expect("run CLI");
    assert_eq!(output.status.code(), Some(2));
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout must be valid JSON");
    assert_eq!(value["schema_version"], "1.0");
    assert_eq!(value["error"]["code"], "invalid_input");
    assert!(!output.stderr.is_empty());
}
