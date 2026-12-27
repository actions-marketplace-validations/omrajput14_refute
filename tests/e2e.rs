use refute::kani::is_kani_available;
use refute::model::{RefuteReport, VerificationBackend, VerificationStatus};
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
fn end_to_end_finds_counterexamples_across_pub_private_submodules_and_same_named_fns() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"sample_target\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/math.rs"),
        r#"
fn submod_checked_idx(items: &[u8], idx: usize) -> u8 {
    items.get(idx).copied().unwrap_or(0)
}

pub fn use_submod(items: &[u8], idx: usize) -> u8 {
    submod_checked_idx(items, idx)
}
"#,
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        r#"
use std::num::NonZeroI32;

pub mod math;

pub mod a {
    pub fn parse(x: i32) -> i32 {
        x.saturating_add(1)
    }
}

pub mod b {
    pub fn parse(x: i32) -> i32 {
        x.saturating_sub(1)
    }
}

mod internal {
    pub fn inner_div(x: i32) -> i32 {
        if x == 0 { 0 } else { 10 / x }
    }
}

fn secret_denom_check(d: i32) -> Option<NonZeroI32> {
    NonZeroI32::new(d)
}

fn private_div(a: i32, b: i32) -> i32 {
    match secret_denom_check(b) {
        Some(nz) => a.saturating_div(nz.get()),
        None => 0,
    }
}

pub fn divide(a: i32, b: i32) -> i32 {
    let _ = internal::inner_div(a);
    let _ = private_div(a, b);
    if b == 0 { 0 } else { a.saturating_div(b) }
}

pub fn add_saturating(a: i32, b: i32) -> i32 {
    a.saturating_add(b)
}
"#,
    )
    .unwrap();

    git(repo, &["init"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Refute Test"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial"]);

    // Introduce panics in:
    // - `src/lib.rs`: `a::parse` (pub), `internal::inner_div` (pub in private inline mod), `private_div` (private fn using sibling + `use`), `divide` (pub)
    // - `src/math.rs`: `submod_checked_idx` (private fn in submodule file)
    // Keep `b::parse` and `add_saturating` panic-free.
    fs::write(
        repo.join("src/math.rs"),
        r#"
fn submod_checked_idx(items: &[u8], idx: usize) -> u8 {
    items[idx]
}

pub fn use_submod(items: &[u8], idx: usize) -> u8 {
    submod_checked_idx(items, idx)
}
"#,
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        r#"
use std::num::NonZeroI32;

pub mod math;

pub mod a {
    pub fn parse(x: i32) -> i32 {
        100 / x
    }
}

pub mod b {
    pub fn parse(x: i32) -> i32 {
        x.saturating_sub(2)
    }
}

mod internal {
    pub fn inner_div(x: i32) -> i32 {
        10 / x
    }
}

fn secret_denom_check(d: i32) -> Option<NonZeroI32> {
    NonZeroI32::new(d)
}

fn private_div(a: i32, b: i32) -> i32 {
    let nz = secret_denom_check(b).unwrap();
    a.saturating_div(nz.get())
}

pub fn divide(a: i32, b: i32) -> i32 {
    a / b
}

pub fn add_saturating(a: i32, b: i32) -> i32 {
    a.saturating_add(b).saturating_add(1)
}
"#,
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_refute");
    let target_cache = repo.join("target-cache");
    let md_out = repo.join("refute-comment.md");
    let output = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--offline",
            "--format",
            "json",
            "--markdown-out",
            md_out.to_str().unwrap(),
            "--cases",
            "64",
            "--timeout",
            "60",
            "--build-timeout",
            "180",
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute binary should execute");

    let md_content = fs::read_to_string(&md_out).expect("markdown comment file should be written");
    assert!(md_content.contains("<!-- refute-pr-comment -->"));
    assert!(md_content.contains("counterexample(s) found"));

    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit code 1;\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let report: RefuteReport = serde_json::from_slice(&output.stdout).expect("valid JSON report");
    assert_eq!(report.total_changed_functions, 7);
    assert_eq!(report.counterexamples_found, 5);
    assert_eq!(report.passed_bounded, 2);
    assert_eq!(report.errors, 0);

    for expected_ce in [
        "sample_target::divide",
        "sample_target::private_div",
        "sample_target::a::parse",
        "sample_target::internal::inner_div",
        "sample_target::math::submod_checked_idx",
    ] {
        let res = report
            .results
            .iter()
            .find(|r| r.function.qualified_path == expected_ce)
            .unwrap_or_else(|| panic!("missing result for {expected_ce}"));
        assert_eq!(
            res.status,
            VerificationStatus::CounterexampleFound,
            "expected counterexample for {expected_ce}: {:?}",
            res
        );
    }

    for expected_pass in ["sample_target::b::parse", "sample_target::add_saturating"] {
        let res = report
            .results
            .iter()
            .find(|r| r.function.qualified_path == expected_pass)
            .unwrap_or_else(|| panic!("missing result for {expected_pass}"));
        assert_eq!(res.status, VerificationStatus::PassedBounded);
    }
}

#[test]
fn end_to_end_covers_impl_methods_generics_and_kani_flag() {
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
        r#"
#[derive(Default)]
pub struct Divider {
    pub bias: i32,
}

impl Divider {
    pub fn checked_ratio(a: i32, b: i32) -> i32 {
        if b == 0 { 0 } else { a.saturating_div(b) }
    }

    pub fn div_self(&self, x: i32) -> i32 {
        let denom = self.bias.saturating_add(x);
        if denom == 0 { 0 } else { 10 / denom }
    }
}

pub fn pick_first<T: Clone>(items: &[T]) -> Option<T> {
    items.first().cloned()
}

pub fn safe_saturating(a: i32, b: i32) -> i32 {
    a.saturating_add(b)
}
"#,
    )
    .unwrap();

    git(repo, &["init"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Refute Test"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial"]);

    fs::write(
        repo.join("src/lib.rs"),
        r#"
#[derive(Default)]
pub struct Divider {
    pub bias: i32,
}

impl Divider {
    pub fn checked_ratio(a: i32, b: i32) -> i32 {
        a / b
    }

    pub fn div_self(&self, x: i32) -> i32 {
        10 / (self.bias + x)
    }
}

pub fn pick_first<T: Clone>(items: &[T]) -> Option<T> {
    Some(items[items.len()].clone())
}

pub fn safe_saturating(a: i32, b: i32) -> i32 {
    a.saturating_add(b).saturating_add(1)
}
"#,
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_refute");
    let target_cache = repo.join("target-cache");
    let md_out = repo.join("refute-kani.md");
    let output = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--offline",
            "--kani",
            "--format",
            "json",
            "--markdown-out",
            md_out.to_str().unwrap(),
            "--cases",
            "64",
            "--timeout",
            "60",
            "--build-timeout",
            "180",
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute binary should execute");

    let md_content = fs::read_to_string(&md_out).expect("markdown comment file should be written");
    assert!(md_content.contains("<!-- refute-pr-comment -->"));
    assert!(md_content.contains("[`proptest`]"));
    assert!(md_content.contains("[`kani`]"));

    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit code 1;\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let report: RefuteReport = serde_json::from_slice(&output.stdout).expect("valid JSON report");
    assert_eq!(report.total_changed_functions, 8);
    assert_eq!(report.errors, 0);

    for expected_ce in [
        "sample_target::Divider::checked_ratio",
        "sample_target::Divider::div_self",
        "sample_target::pick_first",
    ] {
        let res = report
            .results
            .iter()
            .find(|r| {
                r.function.qualified_path == expected_ce
                    && r.backend == VerificationBackend::Proptest
            })
            .unwrap_or_else(|| panic!("missing proptest result for {expected_ce}"));
        assert_eq!(
            res.status,
            VerificationStatus::CounterexampleFound,
            "expected counterexample for {expected_ce}: {res:?}"
        );
    }

    let proptest_pass = report
        .results
        .iter()
        .find(|r| {
            r.function.qualified_path == "sample_target::safe_saturating"
                && r.backend == VerificationBackend::Proptest
        })
        .expect("missing proptest result for safe_saturating");
    assert_eq!(proptest_pass.status, VerificationStatus::PassedBounded);

    for skipped_kani in [
        "sample_target::Divider::checked_ratio",
        "sample_target::Divider::div_self",
        "sample_target::pick_first",
    ] {
        let res = report
            .results
            .iter()
            .find(|r| {
                r.function.qualified_path == skipped_kani && r.backend == VerificationBackend::Kani
            })
            .unwrap_or_else(|| panic!("missing kani result for {skipped_kani}"));
        assert_eq!(res.status, VerificationStatus::Skipped);
    }

    let kani_safe = report
        .results
        .iter()
        .find(|r| {
            r.function.qualified_path == "sample_target::safe_saturating"
                && r.backend == VerificationBackend::Kani
        })
        .expect("missing kani result for safe_saturating");
    if is_kani_available() {
        assert!(matches!(
            kani_safe.status,
            VerificationStatus::PassedBounded | VerificationStatus::CounterexampleFound
        ));
    } else {
        assert_eq!(kani_safe.status, VerificationStatus::Skipped);
        assert_eq!(
            kani_safe.message.as_deref(),
            Some("cargo-kani is not installed; skipping Kani pass")
        );
    }
}

#[test]
fn end_to_end_tests_binary_functions_in_dual_lib_bin_crate() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"dual_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn lib_ok(x: i32) -> i32 { x.saturating_add(1) }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/main.rs"),
        "pub fn bin_div(a: i32, b: i32) -> i32 {\n    if b == 0 { 0 } else { a.saturating_div(b) }\n}\nfn main() {}\n",
    )
    .unwrap();

    git(repo, &["init"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Refute Test"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial"]);

    fs::write(
        repo.join("src/main.rs"),
        "pub fn bin_div(a: i32, b: i32) -> i32 {\n    a / b\n}\nfn main() {}\n",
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
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute binary should execute");

    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit code 1;\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let report: RefuteReport = serde_json::from_slice(&output.stdout).expect("valid JSON report");
    assert_eq!(report.total_changed_functions, 1);
    assert_eq!(report.counterexamples_found, 1);
    assert_eq!(report.errors, 0);
    assert_eq!(report.results[0].function.name, "bin_div");
    assert_eq!(
        report.results[0].status,
        VerificationStatus::CounterexampleFound
    );
}

#[test]
fn end_to_end_supports_staged_and_include_untracked_modes() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"staged_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub mod unstaged;\npub fn staged_div(a: i32, b: i32) -> i32 { if b == 0 { 0 } else { a.saturating_div(b) } }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/unstaged.rs"),
        "pub fn unstaged_div(a: i32, b: i32) -> i32 { a.saturating_add(b) }\n",
    )
    .unwrap();

    git(repo, &["init"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Refute Test"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial"]);

    // Stage a panicking change to `staged_div`, then modify `src/unstaged.rs` without staging.
    fs::write(
        repo.join("src/lib.rs"),
        "pub mod unstaged;\npub fn staged_div(a: i32, b: i32) -> i32 { a / b }\n",
    )
    .unwrap();
    git(repo, &["add", "src/lib.rs"]);

    fs::write(
        repo.join("src/unstaged.rs"),
        "pub fn unstaged_div(a: i32, b: i32) -> i32 { a / b }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/extra.rs"),
        "pub fn new_untracked_div(x: i32) -> i32 { 10 / x }\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_refute");
    let target_cache = repo.join("target-cache");

    // 1. `--staged` checks only the staged change (`staged_div`), ignoring unstaged `unstaged_div`.
    let staged_out = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--staged",
            "--offline",
            "--format",
            "json",
            "--cases",
            "64",
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute --staged should run");
    assert_eq!(staged_out.status.code(), Some(1));
    let staged_report: RefuteReport =
        serde_json::from_slice(&staged_out.stdout).expect("valid staged JSON");
    assert_eq!(staged_report.total_changed_functions, 1);
    assert_eq!(staged_report.results[0].function.name, "staged_div");
    assert_eq!(
        staged_report.results[0].status,
        VerificationStatus::CounterexampleFound
    );

    // 2. `--include-untracked` picks up `src/extra.rs` alongside working-tree diff.
    fs::write(
        repo.join("src/lib.rs"),
        "pub mod unstaged;\npub mod extra;\npub fn staged_div(a: i32, b: i32) -> i32 { a / b }\n",
    )
    .unwrap();
    let untracked_out = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--include-untracked",
            "--offline",
            "--format",
            "json",
            "--cases",
            "64",
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute --include-untracked should run");
    assert_eq!(untracked_out.status.code(), Some(1));
    let untracked_report: RefuteReport =
        serde_json::from_slice(&untracked_out.stdout).expect("valid untracked JSON");
    assert!(
        untracked_report
            .results
            .iter()
            .any(
                |r| r.function.qualified_path == "staged_pkg::extra::new_untracked_div"
                    && r.status == VerificationStatus::CounterexampleFound
            )
    );
}

#[test]
fn end_to_end_saves_and_compiles_regression_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"reg_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub mod a { pub fn divide(x: i32) -> i32 { x } }\npub mod b { pub fn divide(x: i32) -> i32 { x } }\nfn secret(x: i32) -> i32 { x }\n",
    )
    .unwrap();

    git(repo, &["init"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Refute Test"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial"]);

    fs::write(
        repo.join("src/lib.rs"),
        "pub mod a { pub fn divide(x: i32) -> i32 { 10 / x } }\npub mod b { pub fn divide(x: i32) -> i32 { 20 / x } }\nfn secret(x: i32) -> i32 { 30 / x }\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_refute");
    let target_cache = repo.join("target-cache");
    let out = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--offline",
            "--save-tests",
            "--annotations",
            "--format",
            "json",
            "--cases",
            "64",
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute --save-tests should run");

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("::error file=src/lib.rs"));
    assert!(stderr.contains("saved 2 regression test(s)"));

    let regressions_path = repo.join("tests/refute_regressions.rs");
    let saved = fs::read_to_string(&regressions_path).expect("refute_regressions.rs should exist");
    assert!(saved.contains("fn refute_regression_reg_pkg_a_divide()"));
    assert!(saved.contains("fn refute_regression_reg_pkg_b_divide()"));
    assert!(!saved.contains("refute_regression_reg_pkg_secret"));

    // Generated tests must compile and fail on the planted panics.
    let failing_test = Command::new("cargo")
        .current_dir(repo)
        .env("CARGO_TARGET_DIR", &target_cache)
        .args(["test", "--test", "refute_regressions"])
        .output()
        .expect("cargo test --test refute_regressions should run");
    assert!(
        !failing_test.status.success(),
        "saved regression tests should fail while the bugs exist"
    );
    let test_stdout = String::from_utf8_lossy(&failing_test.stdout);
    assert!(
        test_stdout.contains("2 failed"),
        "expected 2 failing regression tests, got:\n{test_stdout}"
    );

    // Fixing both bugs must make the generated regression tests compile and pass.
    fs::write(
        repo.join("src/lib.rs"),
        "pub mod a { pub fn divide(x: i32) -> i32 { if x == 0 { 0 } else { 10 / x } } }\npub mod b { pub fn divide(x: i32) -> i32 { if x == 0 { 0 } else { 20 / x } } }\nfn secret(x: i32) -> i32 { 30 / x }\n",
    )
    .unwrap();
    let passing_test = Command::new("cargo")
        .current_dir(repo)
        .env("CARGO_TARGET_DIR", &target_cache)
        .args(["test", "--test", "refute_regressions"])
        .output()
        .expect("cargo test --test refute_regressions should pass after fix");
    assert!(
        passing_test.status.success(),
        "expected regression tests to pass after fix:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&passing_test.stdout),
        String::from_utf8_lossy(&passing_test.stderr)
    );
}

#[test]
fn end_to_end_supports_init_doctor_config_sarif_and_seed() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"cfg_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub mod ignored;\npub fn boom(x: i32) -> i32 { x }\npub fn legacy_skip_me(x: i32) -> i32 { x }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/ignored.rs"),
        "pub fn ignored_div(x: i32) -> i32 { x }\n",
    )
    .unwrap();

    git(repo, &["init"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Refute Test"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial"]);

    let bin = env!("CARGO_BIN_EXE_refute");

    // 1. `refute init --dry-run` does not write files; `refute init` creates workflow & config.
    let dry = Command::new(bin)
        .args(["init", "--repo", repo.to_str().unwrap(), "--dry-run"])
        .output()
        .expect("refute init --dry-run should run");
    assert_eq!(dry.status.code(), Some(0));
    assert!(!repo.join(".github/workflows/refute.yml").exists());
    assert!(!repo.join(".refute.toml").exists());

    let init = Command::new(bin)
        .args(["init", "--repo", repo.to_str().unwrap()])
        .output()
        .expect("refute init should run");
    assert_eq!(init.status.code(), Some(0));
    let wf = fs::read_to_string(repo.join(".github/workflows/refute.yml")).unwrap();
    assert!(wf.contains("omrajput14/refute@v"));
    assert!(repo.join(".refute.toml").exists());

    // 2. `refute doctor --json` succeeds and reports cargo, git, and config checks.
    let doctor = Command::new(bin)
        .args(["doctor", "--repo", repo.to_str().unwrap(), "--json"])
        .output()
        .expect("refute doctor --json should run");
    assert_eq!(doctor.status.code(), Some(0));
    let doc_json: serde_json::Value =
        serde_json::from_slice(&doctor.stdout).expect("valid doctor JSON");
    assert_eq!(doc_json["has_errors"], false);
    let checks = doc_json["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "cargo" && c["status"] == "ok")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "git" && c["status"] == "ok")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "config" && c["status"] == "ok")
    );

    // 3. Configure `.refute.toml` with exclusions, cases, and deterministic seed.
    fs::write(
        repo.join(".refute.toml"),
        "cases = 64\nseed = 12345\nexclude = [\"src/ignored.rs\"]\nexclude_functions = [\"*_skip_me\"]\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub mod ignored;\npub fn boom(x: i32) -> i32 { 10 / x }\npub fn legacy_skip_me(x: i32) -> i32 { 20 / x }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/ignored.rs"),
        "pub fn ignored_div(x: i32) -> i32 { 30 / x }\n",
    )
    .unwrap();

    let sarif_path = repo.join("out.sarif");
    let target_cache = repo.join("target-cache");
    let out = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--offline",
            "--format",
            "json",
            "--sarif-out",
            sarif_path.to_str().unwrap(),
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute with .refute.toml and --sarif-out should run");
    assert_eq!(out.status.code(), Some(1));

    let report: RefuteReport = serde_json::from_slice(&out.stdout).expect("valid JSON report");
    assert_eq!(report.seed, Some(12345));
    assert_eq!(report.total_changed_functions, 2);
    assert!(
        !report
            .results
            .iter()
            .any(|r| r.function.file_path == "src/ignored.rs")
    );
    let skipped = report
        .results
        .iter()
        .find(|r| r.function.name == "legacy_skip_me")
        .expect("legacy_skip_me should be listed as skipped");
    assert_eq!(skipped.status, VerificationStatus::Skipped);
    assert_eq!(skipped.message.as_deref(), Some("excluded by .refute.toml"));
    let boom = report
        .results
        .iter()
        .find(|r| r.function.name == "boom")
        .expect("boom should be checked");
    assert_eq!(boom.status, VerificationStatus::CounterexampleFound);

    let sarif: serde_json::Value =
        serde_json::from_slice(&fs::read(&sarif_path).expect("out.sarif should exist"))
            .expect("valid SARIF JSON");
    assert_eq!(sarif["version"], "2.1.0");
    let results = sarif["runs"][0]["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["ruleId"], "refute/proptest-counterexample");
    assert_eq!(
        results[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "src/lib.rs"
    );
    assert_eq!(
        results[0]["locations"][0]["physicalLocation"]["region"]["startLine"],
        2
    );
    assert_eq!(results[0]["properties"]["seed"], 12345);
}

#[test]
fn end_to_end_staged_compiles_index_blob_and_seed_is_deterministic() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"idx_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn checked_fn(x: i32) -> i32 { x.saturating_add(1) }\n",
    )
    .unwrap();

    git(repo, &["init"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Refute Test"]);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "initial"]);

    let bin = env!("CARGO_BIN_EXE_refute");
    let target_cache = repo.join("target-cache");

    // 1. Stage a BUGGY version, then make the working tree SAFE without staging.
    // `--staged` MUST compile the staged index blob and find the counterexample.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn checked_fn(x: i32) -> i32 { 10 / x }\n",
    )
    .unwrap();
    git(repo, &["add", "src/lib.rs"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn checked_fn(x: i32) -> i32 { x.saturating_add(1) }\n",
    )
    .unwrap();

    let staged_bug = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--staged",
            "--offline",
            "--format",
            "json",
            "--cases",
            "64",
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute --staged should run on buggy staged blob");
    assert_eq!(staged_bug.status.code(), Some(1));
    let bug_report: RefuteReport =
        serde_json::from_slice(&staged_bug.stdout).expect("valid JSON report");
    assert_eq!(
        bug_report.results[0].status,
        VerificationStatus::CounterexampleFound
    );

    // 2. Stage a SAFE version, then put a BUGGY edit in the working tree.
    // `--staged` MUST compile the staged safe blob and report pass (0 counterexamples).
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn checked_fn(x: i32) -> i32 { x.saturating_add(2) }\n",
    )
    .unwrap();
    git(repo, &["add", "src/lib.rs"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn checked_fn(x: i32) -> i32 { 10 / x }\n",
    )
    .unwrap();

    let staged_safe = Command::new(bin)
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "--staged",
            "--offline",
            "--format",
            "json",
            "--cases",
            "64",
            "--target-dir",
            target_cache.to_str().unwrap(),
        ])
        .output()
        .expect("refute --staged should pass on safe staged blob");
    assert_eq!(staged_safe.status.code(), Some(0));
    let safe_report: RefuteReport =
        serde_json::from_slice(&staged_safe.stdout).expect("valid JSON report");
    assert_eq!(
        safe_report.results[0].status,
        VerificationStatus::PassedBounded
    );

    // 3. Verify `--seed` produces identical failing inputs across repeated runs.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn checked_fn(x: i32) -> i32 { let y = (x as u32).wrapping_mul(2654435761); if x > 100 && y % 64 == 0 { panic!(\"hit\"); } x }\n",
    )
    .unwrap();
    let run_with_seed = || {
        let out = Command::new(bin)
            .args([
                "--repo",
                repo.to_str().unwrap(),
                "--offline",
                "--format",
                "json",
                "--cases",
                "512",
                "--seed",
                "424242",
                "--target-dir",
                target_cache.to_str().unwrap(),
            ])
            .output()
            .expect("refute --seed should run");
        assert_eq!(out.status.code(), Some(1));
        let report: RefuteReport = serde_json::from_slice(&out.stdout).expect("valid JSON");
        report.results[0]
            .counterexample
            .as_ref()
            .expect("should find counterexample")
            .failing_input
            .clone()
    };
    let first_input = run_with_seed();
    let second_input = run_with_seed();
    assert_eq!(first_input, second_input);
}
