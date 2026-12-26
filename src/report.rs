use crate::model::{RefuteReport, VerificationStatus};
use anyhow::Result;

pub const PR_COMMENT_MARKER: &str = "<!-- refute-pr-comment -->";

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
            out.push_str(&format!("- **Failing input:** `{}`\n", ce.failing_input));
            if let Some(panic_msg) = &ce.panic_message {
                out.push_str(&format!("- **Panic:** `{panic_msg}`\n"));
            }
            out.push_str(
                "\n<details>\n<summary>Copy-pasteable regression test</summary>\n\n```rust\n",
            );
            out.push_str(&ce.reproduction_test);
            out.push_str("\n```\n\n</details>\n\n");
        } else if let Some(msg) = &item.message {
            out.push_str(&format!("- **Detail:** {msg}\n\n"));
        }
    }

    out.push_str(&format!("---\n*{}*\n", report.disclaimer));
    out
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
        assert!(md.contains("```rust\n#[test]\nfn refute_regression_divide() {}\n```"));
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
}
