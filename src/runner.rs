use crate::model::{
    ChangedFunction, Counterexample, FunctionResult, GeneratedHarness, VerificationStatus,
};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct CrateInfo {
    pub manifest_dir: PathBuf,
    pub package_name: String,
    pub has_lib: bool,
}

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub timeout_secs: u64,
    pub target_dir: Option<PathBuf>,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 60,
            target_dir: None,
        }
    }
}

/// Finds the nearest Cargo package manifest enclosing `file_path` within `repo_root`.
pub fn discover_crate_for_file(repo_root: &Path, file_path: &str) -> Result<Option<CrateInfo>> {
    let abs_file = repo_root.join(file_path);
    let mut dir = abs_file.parent().unwrap_or(repo_root);
    let canon_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());

    loop {
        let manifest_path = dir.join("Cargo.toml");
        if manifest_path.is_file() {
            let content = fs::read_to_string(&manifest_path)
                .with_context(|| format!("failed to read `{}`", manifest_path.display()))?;
            let parsed: toml::Value = toml::from_str(&content)
                .with_context(|| format!("failed to parse `{}`", manifest_path.display()))?;

            if let Some(pkg_name) = parsed
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
            {
                let has_lib = parsed.get("lib").is_some() || dir.join("src/lib.rs").is_file();
                return Ok(Some(CrateInfo {
                    manifest_dir: dir.to_path_buf(),
                    package_name: pkg_name.to_string(),
                    has_lib,
                }));
            }
        }

        let canon_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        if canon_dir == canon_root {
            break;
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }

    Ok(None)
}

/// Executes a generated `proptest` harness in an isolated scratch crate with a strict timeout.
pub fn run_proptest_harness(
    func: &ChangedFunction,
    harness: &GeneratedHarness,
    crate_info: Option<&CrateInfo>,
    scratch_root: &Path,
    config: &RunConfig,
) -> Result<FunctionResult> {
    let start = Instant::now();
    let case_dir = scratch_root.join(&harness.test_name);
    let tests_dir = case_dir.join("tests");
    fs::create_dir_all(&tests_dir)?;

    let mut manifest = String::from(
        "[package]\nname = \"refute-harness\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nproptest = \"1\"\n",
    );

    if let Some(info) = crate_info
        && info.has_lib
        && func.is_pub
    {
        let dep_name = info.package_name.replace('-', "_");
        let path_escaped = info
            .manifest_dir
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        if dep_name == info.package_name {
            manifest.push_str(&format!("{dep_name} = {{ path = \"{path_escaped}\" }}\n"));
        } else {
            manifest.push_str(&format!(
                "{dep_name} = {{ package = \"{}\", path = \"{path_escaped}\" }}\n",
                info.package_name
            ));
        }
    }

    fs::write(case_dir.join("Cargo.toml"), manifest)?;
    fs::write(tests_dir.join("harness.rs"), &harness.code)?;

    let target_dir = config
        .target_dir
        .clone()
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| scratch_root.join("shared-target"));

    let mut cmd = Command::new("cargo");
    cmd.arg("test")
        .arg("--manifest-path")
        .arg(case_dir.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--test")
        .arg("harness")
        .arg("--")
        .arg("--nocapture")
        .env("RUST_BACKTRACE", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("failed to spawn `cargo test`")?;
    let timeout = Duration::from_secs(config.timeout_secs.max(1));

    loop {
        if let Some(status) = child.try_wait().context("failed to poll `cargo test`")? {
            let output = child
                .wait_with_output()
                .context("failed to collect `cargo test` output")?;
            let duration_ms = start.elapsed().as_millis() as u64;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = format!("{stdout}\n{stderr}");

            if status.success() {
                return Ok(FunctionResult {
                    function: func.clone(),
                    status: VerificationStatus::PassedBounded,
                    harness: Some(harness.clone()),
                    counterexample: None,
                    duration_ms,
                    message: None,
                });
            }

            if let Some(ce) = parse_proptest_counterexample(func, crate_info, &combined) {
                return Ok(FunctionResult {
                    function: func.clone(),
                    status: VerificationStatus::CounterexampleFound,
                    harness: Some(harness.clone()),
                    counterexample: Some(ce),
                    duration_ms,
                    message: None,
                });
            }

            return Ok(FunctionResult {
                function: func.clone(),
                status: VerificationStatus::Error,
                harness: Some(harness.clone()),
                counterexample: None,
                duration_ms,
                message: Some(summarize_failure(&combined)),
            });
        }

        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(FunctionResult {
                function: func.clone(),
                status: VerificationStatus::TimedOut,
                harness: Some(harness.clone()),
                counterexample: None,
                duration_ms: start.elapsed().as_millis() as u64,
                message: Some(format!(
                    "cargo test exceeded {}s timeout",
                    config.timeout_secs
                )),
            });
        }

        thread::sleep(Duration::from_millis(50));
    }
}

/// Extracts a shrunk counterexample and panic message from `proptest` test output.
pub fn parse_proptest_counterexample(
    func: &ChangedFunction,
    crate_info: Option<&CrateInfo>,
    output: &str,
) -> Option<Counterexample> {
    let failing_input = extract_minimal_failing_input(output)?;
    let panic_message = extract_panic_message(output);
    let use_external_call = func.is_pub && crate_info.is_some_and(|c| c.has_lib);
    let reproduction_test =
        build_reproduction_test(func, &failing_input, use_external_call);

    Some(Counterexample {
        failing_input,
        panic_message,
        reproduction_test,
    })
}

fn extract_minimal_failing_input(output: &str) -> Option<String> {
    let marker = "minimal failing input:";
    let idx = output.find(marker)?;
    let after = &output[idx + marker.len()..];

    let mut lines = Vec::new();
    for line in after.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("successes:")
            || trimmed.starts_with("local rejects:")
            || trimmed.starts_with("global rejects:")
            || trimmed.starts_with("note:")
            || trimmed.starts_with("failures:")
        {
            if !lines.is_empty() {
                break;
            }
            continue;
        }
        lines.push(trimmed);
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join(" "))
    }
}

fn extract_panic_message(output: &str) -> Option<String> {
    // Prefer proptest's concise `Test failed: <reason>.` summary when present.
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Test failed:") {
            let clean = rest.trim().trim_end_matches('.').trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }

    // Fallback to standard Rust panic header: `thread '...' panicked at <loc>:\n<msg>`.
    let mut lines = output.lines();
    while let Some(line) = lines.next() {
        if line.contains("panicked at ") {
            if let Some(next_line) = lines.next() {
                let msg = next_line.trim();
                if !msg.is_empty() {
                    return Some(msg.to_string());
                }
            }
        }
    }

    None
}

fn build_reproduction_test(
    func: &ChangedFunction,
    failing_input: &str,
    use_external_call: bool,
) -> String {
    let call_target = if use_external_call {
        func.qualified_path.as_str()
    } else {
        func.name.as_str()
    };

    let mut bindings = Vec::new();
    let mut args = Vec::new();
    let assignments = split_top_level_assignments(failing_input);

    if assignments.len() == func.params.len() && !func.params.is_empty() {
        for (param, (_, val)) in func.params.iter().zip(assignments.iter()) {
            let ty = param.ty.trim();
            if ty == "&str" {
                bindings.push(format!("    let {}: &str = {val};", param.name));
                args.push(param.name.clone());
            } else if let Some(inner) = ty.strip_prefix("&[").and_then(|s| s.strip_suffix(']')) {
                bindings.push(format!(
                    "    let {}: Vec<{}> = vec!{val};",
                    param.name,
                    inner.trim()
                ));
                args.push(format!("&{}", param.name));
            } else if ty == "String" {
                bindings.push(format!("    let {}: String = ({val}).into();", param.name));
                args.push(param.name.clone());
            } else {
                bindings.push(format!("    let {}: {} = {val};", param.name, ty));
                args.push(param.name.clone());
            }
        }

        let body = if bindings.is_empty() {
            format!("    let _ = {call_target}();")
        } else {
            format!(
                "{}\n    let _ = {call_target}({});",
                bindings.join("\n"),
                args.join(", ")
            )
        };

        return format!(
            "#[test]\nfn refute_regression_{}() {{\n{body}\n}}",
            func.name
        );
    }

    format!(
        "#[test]\nfn refute_regression_{}() {{\n    // Shrunk counterexample: {failing_input}\n    todo!(\"plug in shrunk counterexample for `{call_target}`\");\n}}",
        func.name
    )
}

fn split_top_level_assignments(input: &str) -> Vec<(String, String)> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            '{' => depth_brace += 1,
            '}' => depth_brace = depth_brace.saturating_sub(1),
            ',' if depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 => {
                parts.push(input[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < input.len() {
        parts.push(input[start..].trim());
    }

    parts
        .into_iter()
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

fn summarize_failure(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail_start = lines.len().saturating_sub(12);
    lines[tail_start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FnParam;

    fn sample_fn() -> ChangedFunction {
        ChangedFunction {
            name: "divide".to_string(),
            qualified_path: "demo::divide".to_string(),
            module_path: vec![],
            impl_type: None,
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn divide(a: i32, b: i32) -> i32".to_string(),
            params: vec![
                FnParam {
                    name: "a".to_string(),
                    ty: "i32".to_string(),
                },
                FnParam {
                    name: "b".to_string(),
                    ty: "i32".to_string(),
                },
            ],
            return_type: Some("i32".to_string()),
            source: "pub fn divide(a: i32, b: i32) -> i32 { a / b }".to_string(),
        }
    }

    #[test]
    fn parses_proptest_minimal_failing_input_and_panic() {
        let output = "\
running 1 test
thread '__refute_divide' panicked at tests/harness.rs:5:9:
attempt to divide by zero
Test failed: attempt to divide by zero.
minimal failing input: a = 0, b = 0
\tsuccesses: 0
\tlocal rejects: 0
";
        let info = CrateInfo {
            manifest_dir: PathBuf::from("/tmp/demo"),
            package_name: "demo".to_string(),
            has_lib: true,
        };
        let ce = parse_proptest_counterexample(&sample_fn(), Some(&info), output).unwrap();
        assert_eq!(ce.failing_input, "a = 0, b = 0");
        assert_eq!(
            ce.panic_message.as_deref(),
            Some("attempt to divide by zero")
        );
        assert!(ce.reproduction_test.contains("let a: i32 = 0;"));
        assert!(ce.reproduction_test.contains("let b: i32 = 0;"));
        assert!(ce.reproduction_test.contains("demo::divide(a, b);"));
    }
}
