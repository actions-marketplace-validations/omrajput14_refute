use refute::model::{RefuteReport, VerificationStatus};
use std::fs;
use std::process::Command;

fn git(dir: &std::path::Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .status()
        .expect("git command should run");
    assert!(status.success(), "git {:?} failed", args);
}

#[test]
fn end_to_end_finds_counterexample_and_bounded_pass_in_git_diff() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"sample_target\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn divide(a: i32, b: i32) -> i32 {\n    if b == 0 { 0 } else { a.saturating_div(b) }\n}\n\npub fn add_saturating(a: i32, b: i32) -> i32 {\n    a.saturating_add(b)\n}\n",
    )
    .unwrap();

    git(repo, &["init"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Refute Test"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial"]);

    // Introduce a division-by-zero / overflow regression in `divide`, and touch `add_saturating`.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn divide(a: i32, b: i32) -> i32 {\n    a / b\n}\n\npub fn add_saturating(a: i32, b: i32) -> i32 {\n    a.saturating_add(b).saturating_add(1)\n}\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_refute");
    let target_cache = repo.join("target-cache");
    let output = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--offline",
            "--format",
            "json",
            "--cases",
            "64",
            "--timeout",
            "120",
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute binary should execute");

    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit code 1 when counterexample is found;\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let report: RefuteReport = serde_json::from_slice(&output.stdout).expect("valid JSON report");
    assert_eq!(report.total_changed_functions, 2);
    assert_eq!(report.counterexamples_found, 1);
    assert_eq!(report.passed_bounded, 1);

    let div_res = report
        .results
        .iter()
        .find(|r| r.function.name == "divide")
        .expect("divide result");
    assert_eq!(div_res.status, VerificationStatus::CounterexampleFound);
    let ce = div_res.counterexample.as_ref().expect("counterexample");
    assert!(!ce.failing_input.is_empty());
    assert!(
        ce.panic_message
            .as_deref()
            .is_some_and(|m| m.contains("divide by zero") || m.contains("overflow")),
        "unexpected panic message: {:?}",
        ce.panic_message
    );
    assert!(ce.reproduction_test.contains("sample_target::divide"));

    let add_res = report
        .results
        .iter()
        .find(|r| r.function.name == "add_saturating")
        .expect("add_saturating result");
    assert_eq!(add_res.status, VerificationStatus::PassedBounded);
}
