use crate::model::{FunctionResult, RefuteReport, VerificationBackend, VerificationStatus};
use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const PR_COMMENT_MARKER: &str = "<!-- refute-pr-comment -->";
const SARIF_SCHEMA: &str = "https://raw.githubusercontent.com/oasis-tcs/sarif-spec/master/Schemata/sarif-schema-2.1.0.json";

pub fn to_json_pretty(report: &RefuteReport) -> Result<String> {
    Ok(serde_json::to_string_pretty(report)?)
}

pub fn to_markdown_comment(report: &RefuteReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("{PR_COMMENT_MARKER}\n"));
    if report.counterexamples_found > 0 {
        out.push_str(&format!(
            "## `refute`: {} counterexample(s) found\n\n",
            report.counterexamples_found
        ));
    } else {
        out.push_str("## `refute`: bounded checks summary\n\n");
    }

    if report.total_changed_functions == 0 {
        out.push_str("No changed Rust functions detected in this diff.\n\n");
        out.push_str(&format!("*{}*\n", report.disclaimer));
        return out;
    }

    out.push_str(
        "| Changed | Counterexamples | Passed (Bounded) | Timed Out | Skipped | Errors |\n",
    );
    out.push_str("| ---: | ---: | ---: | ---: | ---: | ---: |\n");
    out.push_str(&format!(
        "| {} | {} | {} | {} | {} | {} |\n\n",
        report.total_changed_functions,
        report.counterexamples_found,
        report.passed_bounded,
        report.timed_out,
        report.skipped,
        report.errors
    ));
    if let Some(seed) = report.seed {
        out.push_str(&format!("Seed: `{seed}`\n\n"));
    }

    for item in &report.results {
        let status_badge = match item.status {
            VerificationStatus::CounterexampleFound => "COUNTEREXAMPLE",
            VerificationStatus::PassedBounded => "PASS (bounded)",
            VerificationStatus::TimedOut => "TIMEOUT",
            VerificationStatus::Skipped => "SKIPPED",
            VerificationStatus::Error => "ERROR",
        };
        out.push_str(&format!(
            "### `[{status_badge}]` `{}` [`{}`] (`{}:{}-{}`, {} ms)\n\n",
            item.function.qualified_path,
            item.backend.as_str(),
            item.function.file_path,
            item.function.start_line,
            item.function.end_line,
            item.duration_ms
        ));

        if let Some(ce) = &item.counterexample {
            out.push_str(&format!(
                "- **Failing input:** `{}`\n",
                ce.failing_input.replace('`', "'")
            ));
            if let Some(panic_msg) = &ce.panic_message {
                out.push_str(&format!("- **Panic:** `{}`\n", panic_msg.replace('`', "'")));
            }
            let fence = safe_code_fence(&ce.reproduction_test);
            out.push_str(&format!(
                "\n<details>\n<summary>Copy-pasteable regression test</summary>\n\n{fence}rust\n{}\n{fence}\n\n</details>\n\n",
                ce.reproduction_test
            ));
        } else if let Some(msg) = &item.message {
            out.push_str(&format!("- **Detail:** {msg}\n\n"));
        }
    }

    out.push_str(&format!("---\n*{}*\n", report.disclaimer));
    out
}

/// Returns a tilde fence longer than any tilde run inside `snippet`.
pub fn safe_code_fence(snippet: &str) -> String {
    let mut max_tilde_run = 0usize;
    let mut cur = 0usize;
    for ch in snippet.chars() {
        if ch == '~' {
            cur += 1;
            max_tilde_run = max_tilde_run.max(cur);
        } else {
            cur = 0;
        }
    }
    "~".repeat(max_tilde_run.saturating_add(1).max(4))
}

/// Formats counterexamples, timeouts, and errors as GitHub Actions workflow commands.
pub fn to_github_annotations(report: &RefuteReport) -> String {
    let mut out = String::new();
    for item in &report.results {
        let level = match item.status {
            VerificationStatus::CounterexampleFound => "error",
            VerificationStatus::TimedOut | VerificationStatus::Error => "warning",
            VerificationStatus::PassedBounded | VerificationStatus::Skipped => continue,
        };

        let file = escape_gh_property(&item.function.file_path);
        let title = escape_gh_property(&format!(
            "refute {} ({})",
            match item.status {
                VerificationStatus::CounterexampleFound => "counterexample",
                VerificationStatus::TimedOut => "timeout",
                VerificationStatus::Error => "error",
                _ => "finding",
            },
            item.backend.as_str()
        ));

        let body = if let Some(ce) = &item.counterexample {
            match &ce.panic_message {
                Some(p) => format!(
                    "{}: panic `{p}` on failing input `{}`",
                    item.function.qualified_path, ce.failing_input
                ),
                None => format!(
                    "{}: failing input `{}`",
                    item.function.qualified_path, ce.failing_input
                ),
            }
        } else {
            format!(
                "{}: {}",
                item.function.qualified_path,
                item.message.as_deref().unwrap_or("verification issue")
            )
        };

        out.push_str(&format!(
            "::{level} file={file},line={},endLine={},title={title}::{}\n",
            item.function.start_line,
            item.function.end_line.max(item.function.start_line),
            escape_gh_data(&body)
        ));
    }
    out
}

fn escape_gh_data(s: &str) -> String {
    s.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn escape_gh_property(s: &str) -> String {
    escape_gh_data(s).replace(':', "%3A").replace(',', "%2C")
}

#[derive(Debug, Clone)]
pub struct RegressionCandidate<'a> {
    pub result: &'a FunctionResult,
    pub crate_manifest_dir: Option<PathBuf>,
    pub is_external_crate: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SavedTestsSummary {
    pub files_written: Vec<PathBuf>,
    pub tests_added: usize,
    pub tests_skipped_existing: usize,
    pub tests_skipped_non_external: usize,
}

fn regression_test_fn_name(qualified_path: &str) -> String {
    let cleaned: String = qualified_path
        .replace("::", "_")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("refute_regression_{cleaned}")
}

fn render_regression_test(
    func_name: &str,
    qualified_path: &str,
    repro_test: &str,
) -> (String, String) {
    let unique_fn_name = regression_test_fn_name(qualified_path);
    let old_sig = format!("fn refute_regression_{func_name}()");
    let new_sig = format!("fn {unique_fn_name}()");
    let body = if repro_test.contains(&old_sig) {
        repro_test.replacen(&old_sig, &new_sig, 1)
    } else {
        repro_test.to_string()
    };
    (unique_fn_name, body)
}

pub fn save_regression_tests(
    candidates: &[RegressionCandidate<'_>],
    repo_root: &Path,
    save_path: &Path,
) -> Result<SavedTestsSummary> {
    let mut summary = SavedTestsSummary::default();
    let mut grouped: BTreeMap<PathBuf, Vec<(&FunctionResult, String, String)>> = BTreeMap::new();

    for candidate in candidates {
        if candidate.result.status != VerificationStatus::CounterexampleFound {
            continue;
        }
        let Some(ce) = &candidate.result.counterexample else {
            continue;
        };
        if !candidate.is_external_crate || ce.reproduction_test.contains("#[ignore") {
            summary.tests_skipped_non_external += 1;
            continue;
        }

        let dest = if save_path.is_absolute() {
            save_path.to_path_buf()
        } else if let Some(manifest_dir) = &candidate.crate_manifest_dir {
            manifest_dir.join(save_path)
        } else {
            repo_root.join(save_path)
        };

        let (fn_name, rendered) = render_regression_test(
            &candidate.result.function.name,
            &candidate.result.function.qualified_path,
            &ce.reproduction_test,
        );
        if syn::parse_file(&rendered).is_err() {
            summary.tests_skipped_non_external += 1;
            continue;
        }
        grouped
            .entry(dest)
            .or_default()
            .push((candidate.result, fn_name, rendered));
    }

    for (dest, items) in grouped {
        let mut content = if dest.exists() {
            fs::read_to_string(&dest)
                .with_context(|| format!("failed to read `{}`", dest.display()))?
        } else {
            String::from(
                "// Generated by `refute --save-tests`. Fix the underlying panic before removing or updating these tests.\n",
            )
        };

        let mut file_modified = false;
        for (result, fn_name, rendered) in items {
            let fn_sig = format!("fn {fn_name}(");
            if content.contains(&fn_sig) || content.contains(rendered.trim()) {
                summary.tests_skipped_existing += 1;
                continue;
            }
            if !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&format!(
                "\n// Counterexample for `{}` ({})\n{}\n",
                result.function.qualified_path, result.function.file_path, rendered
            ));
            summary.tests_added += 1;
            file_modified = true;
        }

        if file_modified {
            if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create directory `{}`", parent.display())
                })?;
            }
            fs::write(&dest, &content)
                .with_context(|| format!("failed to write `{}`", dest.display()))?;
            summary.files_written.push(dest);
        }
    }

    Ok(summary)
}

pub fn to_text_summary(report: &RefuteReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "refute summary: {} changed function(s) — {} counterexample(s), {} passed (bounded), {} timed out, {} skipped, {} error(s)\n",
        report.total_changed_functions,
        report.counterexamples_found,
        report.passed_bounded,
        report.timed_out,
        report.skipped,
        report.errors,
    ));
    out.push_str(&format!("Note: {}\n", report.disclaimer));
    if let Some(seed) = report.seed {
        out.push_str(&format!("Seed: {seed}\n"));
    }

    for item in &report.results {
        let label = match item.status {
            VerificationStatus::CounterexampleFound => "COUNTEREXAMPLE",
            VerificationStatus::PassedBounded => "PASS (bounded)",
            VerificationStatus::TimedOut => "TIMEOUT",
            VerificationStatus::Skipped => "SKIPPED",
            VerificationStatus::Error => "ERROR",
        };

        out.push_str(&format!(
            "\n[{label}] {} [{}] ({}:{}-{}) [{}ms]\n",
            item.function.qualified_path,
            item.backend.as_str(),
            item.function.file_path,
            item.function.start_line,
            item.function.end_line,
            item.duration_ms
        ));

        if let Some(ce) = &item.counterexample {
            out.push_str(&format!("  failing input: {}\n", ce.failing_input));
            if let Some(panic_msg) = &ce.panic_message {
                out.push_str(&format!("  panic: {panic_msg}\n"));
            }
            out.push_str("  reproduction test:\n");
            for line in ce.reproduction_test.lines() {
                out.push_str(&format!("    {line}\n"));
            }
        } else if let Some(msg) = &item.message {
            out.push_str(&format!("  detail: {msg}\n"));
        }
    }

    out
}

pub fn to_sarif_json(report: &RefuteReport) -> Result<String> {
    let mut rules: BTreeMap<&'static str, Value> = BTreeMap::new();
    let mut results = Vec::new();

    for item in &report.results {
        let (rule_id, rule_name, short_desc, level) = match item.status {
            VerificationStatus::CounterexampleFound => match item.backend {
                VerificationBackend::Proptest => (
                    "refute/proptest-counterexample",
                    "Proptest Counterexample",
                    "Diff-scoped property test found a panicking input",
                    "error",
                ),
                VerificationBackend::Kani => (
                    "refute/kani-counterexample",
                    "Kani Counterexample",
                    "Kani bounded model checker found a failing input",
                    "error",
                ),
            },
            VerificationStatus::TimedOut => (
                "refute/verification-timeout",
                "Verification Timeout",
                "Verification exceeded configured execution or build timeout",
                "warning",
            ),
            VerificationStatus::Error => (
                "refute/verification-error",
                "Verification Error",
                "Verification harness failed to compile or execute",
                "warning",
            ),
            VerificationStatus::PassedBounded | VerificationStatus::Skipped => continue,
        };

        rules.entry(rule_id).or_insert_with(|| {
            json!({
                "id": rule_id,
                "name": rule_name,
                "shortDescription": { "text": short_desc },
                "defaultConfiguration": { "level": level },
                "properties": {
                    "tags": ["correctness", "panic", "rust", "refute"]
                }
            })
        });

        let mut msg = match &item.counterexample {
            Some(ce) => {
                let mut m = format!(
                    "Counterexample for `{}` ({}): {}",
                    item.function.qualified_path,
                    item.backend.as_str(),
                    ce.failing_input
                );
                if let Some(panic_msg) = &ce.panic_message {
                    m.push_str(&format!(" | Panic: {panic_msg}"));
                }
                m
            }
            None => format!(
                "{} for `{}` ({}): {}",
                rule_name,
                item.function.qualified_path,
                item.backend.as_str(),
                item.message.as_deref().unwrap_or("no detail")
            ),
        };
        if let Some(seed) = report.seed {
            msg.push_str(&format!(" [seed: {seed}]"));
        }

        let uri = item
            .function
            .file_path
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string();
        let start_line = item.function.start_line.max(1);
        let end_line = item.function.end_line.max(start_line).max(1);

        let mut properties = Map::new();
        properties.insert("backend".to_string(), json!(item.backend.as_str()));
        properties.insert(
            "qualified_path".to_string(),
            json!(item.function.qualified_path),
        );
        if let Some(ce) = &item.counterexample {
            properties.insert("failing_input".to_string(), json!(ce.failing_input));
            properties.insert("reproduction_test".to_string(), json!(ce.reproduction_test));
        }
        if let Some(seed) = report.seed {
            properties.insert("seed".to_string(), json!(seed));
        }

        results.push(json!({
            "ruleId": rule_id,
            "level": level,
            "message": { "text": msg },
            "locations": [{
                "physicalLocation": {
                    "artifactLocation": {
                        "uri": uri,
                        "uriBaseId": "%SRCROOT%"
                    },
                    "region": {
                        "startLine": start_line,
                        "endLine": end_line
                    }
                }
            }],
            "properties": properties
        }));
    }

    let sarif = json!({
        "$schema": SARIF_SCHEMA,
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "refute",
                    "version": env!("CARGO_PKG_VERSION"),
                    "informationUri": "https://github.com/omrajput14/refute",
                    "rules": rules.into_values().collect::<Vec<_>>()
                }
            },
            "results": results
        }]
    });

    Ok(serde_json::to_string_pretty(&sarif)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        ChangedFunction, Counterexample, FnParam, FunctionResult, GeneratedHarness, GeneratorKind,
        VerificationBackend,
    };

    #[test]
    fn serializes_and_deserializes_report_with_counterexample() {
        let func = ChangedFunction {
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
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn divide(a: i32, b: i32) -> i32 { a / b }".to_string(),
        };

        let result = FunctionResult {
            function: func,
            status: VerificationStatus::CounterexampleFound,
            backend: VerificationBackend::Proptest,
            harness: Some(GeneratedHarness {
                function_name: "divide".to_string(),
                test_name: "__refute_divide".to_string(),
                generator: GeneratorKind::Template,
                code: "proptest! {}".to_string(),
                notes: vec![],
            }),
            counterexample: Some(Counterexample {
                failing_input: "a = 0, b = 0".to_string(),
                panic_message: Some("attempt to divide by zero".to_string()),
                reproduction_test: "#[test]\nfn refute_regression_divide() {}".to_string(),
            }),
            duration_ms: 420,
            message: None,
        };

        let report =
            RefuteReport::from_results(Some("main".into()), Some("HEAD".into()), vec![result]);
        assert!(report.has_failures());
        assert_eq!(report.counterexamples_found, 1);

        let json = to_json_pretty(&report).unwrap();
        let roundtrip: RefuteReport = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, report);

        let text = to_text_summary(&report);
        assert!(text.contains("[COUNTEREXAMPLE] demo::divide"));
        assert!(text.contains("[proptest]"));
        assert!(text.contains("failing input: a = 0, b = 0"));
        assert!(text.contains("attempt to divide by zero"));

        let md = to_markdown_comment(&report);
        assert!(md.starts_with(PR_COMMENT_MARKER));
        assert!(md.contains("1 counterexample(s) found"));
        assert!(md.contains("`[COUNTEREXAMPLE]` `demo::divide`"));
        assert!(md.contains("[`proptest`]"));
        assert!(md.contains("`a = 0, b = 0`"));
        assert!(md.contains("~~~~rust\n#[test]\nfn refute_regression_divide() {}\n~~~~"));

        let ann = to_github_annotations(&report);
        assert!(ann.starts_with(
            "::error file=src/lib.rs,line=1,endLine=3,title=refute counterexample (proptest)::"
        ));
        assert!(ann.contains("demo::divide"));
        assert!(ann.contains("a = 0, b = 0"));
    }

    #[test]
    fn renders_kani_backend_and_deserializes_legacy_json_without_backend() {
        let func = ChangedFunction {
            name: "safe_add".to_string(),
            qualified_path: "demo::safe_add".to_string(),
            module_path: vec![],
            impl_type: None,
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn safe_add(a: u32, b: u32) -> u32".to_string(),
            params: vec![],
            return_type: Some("u32".to_string()),
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn safe_add(a: u32, b: u32) -> u32 { a.saturating_add(b) }".to_string(),
        };

        let result = FunctionResult {
            function: func,
            status: VerificationStatus::PassedBounded,
            backend: VerificationBackend::Kani,
            harness: Some(GeneratedHarness {
                function_name: "safe_add".to_string(),
                test_name: "__refute_kani_demo__safe_add_l1_end".to_string(),
                generator: GeneratorKind::Kani,
                code: "#[kani::proof]\nfn __refute_kani_demo__safe_add_l1_end() {}".to_string(),
                notes: vec![],
            }),
            counterexample: None,
            duration_ms: 150,
            message: None,
        };

        let report = RefuteReport::from_results(None, None, vec![result]);
        let text = to_text_summary(&report);
        assert!(text.contains("[PASS (bounded)] demo::safe_add [kani]"));

        let md = to_markdown_comment(&report);
        assert!(md.contains("`[PASS (bounded)]` `demo::safe_add` [`kani`]"));

        let json_without_backend = to_json_pretty(&report)
            .unwrap()
            .replace("      \"backend\": \"kani\",\n", "");
        let parsed: RefuteReport = serde_json::from_str(&json_without_backend).unwrap();
        assert_eq!(parsed.results[0].backend, VerificationBackend::Proptest);
    }

    #[test]
    fn renders_empty_diff_markdown_cleanly() {
        let report = RefuteReport::from_results(None, None, vec![]);
        let md = to_markdown_comment(&report);
        assert!(md.starts_with(PR_COMMENT_MARKER));
        assert!(md.contains("No changed Rust functions detected in this diff."));
    }

    #[test]
    fn saves_deduplicated_external_regression_tests_and_skips_private_or_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let crate_dir = tmp.path();

        let make_res = |qpath: &str, name: &str, repro: &str| FunctionResult {
            function: ChangedFunction {
                name: name.to_string(),
                qualified_path: qpath.to_string(),
                module_path: vec![],
                impl_type: None,
                is_pub: true,
                is_async: false,
                is_unsafe: false,
                has_generics: false,
                file_path: "src/lib.rs".to_string(),
                start_line: 1,
                end_line: 3,
                signature: format!("pub fn {name}(x: i32) -> i32"),
                params: vec![FnParam {
                    name: "x".to_string(),
                    ty: "i32".to_string(),
                }],
                return_type: Some("i32".to_string()),
                impl_has_default: None,
                impl_unit_variants: vec![],
                source: String::new(),
            },
            status: VerificationStatus::CounterexampleFound,
            backend: VerificationBackend::Proptest,
            harness: None,
            counterexample: Some(Counterexample {
                failing_input: "x = 0".to_string(),
                panic_message: Some("attempt to divide by zero".to_string()),
                reproduction_test: repro.to_string(),
            }),
            duration_ms: 10,
            message: None,
        };

        let r1 = make_res(
            "demo::a::divide",
            "divide",
            "#[test]\nfn refute_regression_divide() {\n    let x: i32 = 0;\n    let _ = demo::a::divide(x);\n}",
        );
        let r2 = make_res(
            "demo::b::divide",
            "divide",
            "#[test]\nfn refute_regression_divide() {\n    let x: i32 = 0;\n    let _ = demo::b::divide(x);\n}",
        );
        let r_priv = make_res(
            "demo::secret",
            "secret",
            "#[test]\nfn refute_regression_secret() {\n    let _ = secret(0);\n}",
        );
        let r_ignored = make_res(
            "demo::shrunk",
            "shrunk",
            "#[test]\n#[ignore = \"shrunk input requires manual binding\"]\nfn refute_regression_shrunk() {}",
        );
        let r_invalid = make_res(
            "demo::broken",
            "broken",
            "#[test]\nfn refute_regression_broken() { let m = {0: 1}; }",
        );

        let candidates = vec![
            RegressionCandidate {
                result: &r1,
                crate_manifest_dir: Some(crate_dir.to_path_buf()),
                is_external_crate: true,
            },
            RegressionCandidate {
                result: &r2,
                crate_manifest_dir: Some(crate_dir.to_path_buf()),
                is_external_crate: true,
            },
            RegressionCandidate {
                result: &r_priv,
                crate_manifest_dir: Some(crate_dir.to_path_buf()),
                is_external_crate: false,
            },
            RegressionCandidate {
                result: &r_ignored,
                crate_manifest_dir: Some(crate_dir.to_path_buf()),
                is_external_crate: true,
            },
            RegressionCandidate {
                result: &r_invalid,
                crate_manifest_dir: Some(crate_dir.to_path_buf()),
                is_external_crate: true,
            },
        ];

        let first = save_regression_tests(
            &candidates,
            crate_dir,
            Path::new("tests/refute_regressions.rs"),
        )
        .unwrap();
        assert_eq!(first.tests_added, 2);
        assert_eq!(first.tests_skipped_non_external, 3);
        assert_eq!(first.tests_skipped_existing, 0);

        let saved_file = fs::read_to_string(crate_dir.join("tests/refute_regressions.rs")).unwrap();
        assert!(saved_file.contains("fn refute_regression_demo_a_divide()"));
        assert!(saved_file.contains("fn refute_regression_demo_b_divide()"));
        assert!(!saved_file.contains("refute_regression_secret"));
        assert!(!saved_file.contains("refute_regression_shrunk"));
        assert!(!saved_file.contains("refute_regression_broken"));

        // Second run must be idempotent without duplicating existing tests.
        let second = save_regression_tests(
            &candidates,
            crate_dir,
            Path::new("tests/refute_regressions.rs"),
        )
        .unwrap();
        assert_eq!(second.tests_added, 0);
        assert_eq!(second.tests_skipped_existing, 2);
        assert!(second.files_written.is_empty());
    }

    #[test]
    fn renders_sarif_2_1_0_and_preserves_seed_round_trip() {
        let make_item = |status, backend, ce, msg: Option<&str>| FunctionResult {
            function: ChangedFunction {
                name: "divide".to_string(),
                qualified_path: "demo::divide".to_string(),
                module_path: vec![],
                impl_type: None,
                is_pub: true,
                is_async: false,
                is_unsafe: false,
                has_generics: false,
                file_path: "./src\\lib.rs".to_string(),
                start_line: 4,
                end_line: 8,
                signature: "pub fn divide(a: i32, b: i32) -> i32".to_string(),
                params: vec![],
                return_type: Some("i32".to_string()),
                impl_has_default: None,
                impl_unit_variants: vec![],
                source: String::new(),
            },
            status,
            backend,
            harness: None,
            counterexample: ce,
            duration_ms: 12,
            message: msg.map(|s| s.to_string()),
        };

        let report = RefuteReport::from_results(
            Some("main".to_string()),
            Some("HEAD".to_string()),
            vec![
                make_item(
                    VerificationStatus::CounterexampleFound,
                    VerificationBackend::Proptest,
                    Some(Counterexample {
                        failing_input: "a = 1, b = 0".to_string(),
                        panic_message: Some("attempt to divide by zero".to_string()),
                        reproduction_test: "#[test]\nfn t() {}".to_string(),
                    }),
                    None,
                ),
                make_item(
                    VerificationStatus::CounterexampleFound,
                    VerificationBackend::Kani,
                    Some(Counterexample {
                        failing_input: "b = 0".to_string(),
                        panic_message: Some("division by zero".to_string()),
                        reproduction_test: "#[test]\nfn tk() {}".to_string(),
                    }),
                    None,
                ),
                make_item(
                    VerificationStatus::TimedOut,
                    VerificationBackend::Proptest,
                    None,
                    Some("exceeded 60s"),
                ),
                make_item(
                    VerificationStatus::Error,
                    VerificationBackend::Proptest,
                    None,
                    Some("compile error"),
                ),
                make_item(
                    VerificationStatus::PassedBounded,
                    VerificationBackend::Proptest,
                    None,
                    None,
                ),
                make_item(
                    VerificationStatus::Skipped,
                    VerificationBackend::Proptest,
                    None,
                    Some("unsupported"),
                ),
            ],
        )
        .with_seed(Some(98765));

        assert!(to_text_summary(&report).contains("Seed: 98765"));
        assert!(to_markdown_comment(&report).contains("Seed: `98765`"));

        let sarif_text = to_sarif_json(&report).unwrap();
        let sarif: Value = serde_json::from_str(&sarif_text).unwrap();
        assert_eq!(sarif["version"], "2.1.0");
        assert_eq!(sarif["runs"][0]["tool"]["driver"]["name"], "refute");
        let rules = sarif["runs"][0]["tool"]["driver"]["rules"]
            .as_array()
            .unwrap();
        assert_eq!(rules.len(), 4);
        let results = sarif["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["ruleId"], "refute/proptest-counterexample");
        assert_eq!(results[0]["level"], "error");
        assert_eq!(
            results[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "src/lib.rs"
        );
        assert_eq!(
            results[0]["locations"][0]["physicalLocation"]["region"]["startLine"],
            4
        );
        assert_eq!(results[0]["properties"]["seed"], 98765);
        assert_eq!(results[1]["ruleId"], "refute/kani-counterexample");
        assert_eq!(results[2]["ruleId"], "refute/verification-timeout");
        assert_eq!(results[3]["ruleId"], "refute/verification-error");

        // Legacy JSON without `seed` must still deserialize cleanly.
        let legacy = to_json_pretty(&report)
            .unwrap()
            .replace("  \"seed\": 98765,\n", "");
        let parsed: RefuteReport = serde_json::from_str(&legacy).unwrap();
        assert_eq!(parsed.seed, None);
    }
}
