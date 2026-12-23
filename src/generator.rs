use crate::model::{ChangedFunction, FnParam, GeneratedHarness, GeneratorKind};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::env;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmProvider {
    OpenAiCompatible,
    Anthropic,
    Gemini,
}

#[derive(Debug, Clone)]
pub struct GeneratorConfig {
    pub offline: bool,
    pub provider: Option<LlmProvider>,
    pub api_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub cases: u32,
}

impl Default for GeneratorConfig {
    fn default() -> Self {
        Self {
            offline: false,
            provider: None,
            api_url: None,
            api_key: None,
            model: None,
            cases: 256,
        }
    }
}

#[derive(Debug, Clone)]
pub enum HarnessPlan {
    Ready(GeneratedHarness),
    Skip(String),
}

pub fn generate_harness(
    func: &ChangedFunction,
    crate_has_lib: bool,
    config: &GeneratorConfig,
) -> Result<HarnessPlan> {
    if func.is_async {
        return Ok(HarnessPlan::Skip(
            "async functions require an executor runtime (outside MVP scope)".to_string(),
        ));
    }
    if func.is_unsafe {
        return Ok(HarnessPlan::Skip(
            "unsafe functions are skipped by default in MVP".to_string(),
        ));
    }
    if func.has_generics {
        return Ok(HarnessPlan::Skip(
            "generic functions require monomorphization hints (outside MVP scope)".to_string(),
        ));
    }
    if func.impl_type.is_some() {
        return Ok(HarnessPlan::Skip(
            "impl methods require receiver construction (outside MVP scope)".to_string(),
        ));
    }
    if !func.is_pub && !is_self_contained_inlineable(func) {
        return Ok(HarnessPlan::Skip(
            "private function references crate/super items and cannot be called from an external harness"
                .to_string(),
        ));
    }
    if func.is_pub && !crate_has_lib && !is_self_contained_inlineable(func) {
        return Ok(HarnessPlan::Skip(
            "binary-only crate function references crate/super items without a library target"
                .to_string(),
        ));
    }

    let use_external_call = func.is_pub && crate_has_lib;
    let test_name = sanitize_test_name(&func.name);

    if !config.offline
        && let Some(resolved) = resolve_llm_settings(config)
    {
        let harness = generate_via_llm(func, &test_name, use_external_call, config.cases, &resolved)?;
        return Ok(HarnessPlan::Ready(harness));
    }

    generate_via_template(func, &test_name, use_external_call, config.cases)
}

pub fn sanitize_test_name(fn_name: &str) -> String {
    let cleaned: String = fn_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect();
    format!("__refute_{cleaned}")
}

fn is_self_contained_inlineable(func: &ChangedFunction) -> bool {
    !func.source.contains("crate::") && !func.source.contains("super::")
}

#[derive(Debug, Clone)]
struct ResolvedLlm {
    provider: LlmProvider,
    url: String,
    api_key: String,
    model: String,
}

fn resolve_llm_settings(config: &GeneratorConfig) -> Option<ResolvedLlm> {
    let provider = config.provider.or_else(|| {
        if let Some(url) = &config.api_url {
            if url.contains("anthropic.com") {
                return Some(LlmProvider::Anthropic);
            }
            if url.contains("generativelanguage.googleapis.com") && !url.contains("/openai/") {
                return Some(LlmProvider::Gemini);
            }
            return Some(LlmProvider::OpenAiCompatible);
        }
        if env::var("OPENAI_API_KEY").is_ok() || env::var("REFUTE_API_KEY").is_ok() {
            Some(LlmProvider::OpenAiCompatible)
        } else if env::var("ANTHROPIC_API_KEY").is_ok() {
            Some(LlmProvider::Anthropic)
        } else if env::var("GEMINI_API_KEY").is_ok() {
            Some(LlmProvider::Gemini)
        } else {
            None
        }
    })?;

    let api_key = config.api_key.clone().or_else(|| match provider {
        LlmProvider::OpenAiCompatible => env::var("REFUTE_API_KEY")
            .ok()
            .or_else(|| env::var("OPENAI_API_KEY").ok()),
        LlmProvider::Anthropic => env::var("REFUTE_API_KEY")
            .ok()
            .or_else(|| env::var("ANTHROPIC_API_KEY").ok()),
        LlmProvider::Gemini => env::var("REFUTE_API_KEY")
            .ok()
            .or_else(|| env::var("GEMINI_API_KEY").ok()),
    })?;

    if api_key.trim().is_empty() {
        return None;
    }

    let model = config.model.clone().unwrap_or_else(|| match provider {
        LlmProvider::OpenAiCompatible => "gpt-4o-mini".to_string(),
        LlmProvider::Anthropic => "claude-3-5-haiku-latest".to_string(),
        LlmProvider::Gemini => "gemini-2.5-flash".to_string(),
    });

    let url = config.api_url.clone().unwrap_or_else(|| match provider {
        LlmProvider::OpenAiCompatible => {
            "https://api.openai.com/v1/chat/completions".to_string()
        }
        LlmProvider::Anthropic => "https://api.anthropic.com/v1/messages".to_string(),
        LlmProvider::Gemini => format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
        ),
    });

    Some(ResolvedLlm {
        provider,
        url,
        api_key,
        model,
    })
}

fn generate_via_llm(
    func: &ChangedFunction,
    test_name: &str,
    use_external_call: bool,
    cases: u32,
    llm: &ResolvedLlm,
) -> Result<GeneratedHarness> {
    let prompt = build_llm_prompt(func, test_name, use_external_call, cases);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build();

    let raw_text = match llm.provider {
        LlmProvider::OpenAiCompatible => {
            let body = json!({
                "model": llm.model,
                "temperature": 0.1,
                "messages": [
                    {
                        "role": "system",
                        "content": "You generate minimal, panic-hunting Rust proptest harnesses. Output ONLY valid Rust code without markdown fences or prose."
                    },
                    {
                        "role": "user",
                        "content": prompt
                    }
                ]
            });
            let resp: Value = agent
                .post(&llm.url)
                .set("Authorization", &format!("Bearer {}", llm.api_key))
                .set("Content-Type", "application/json")
                .send_json(body)
                .context("OpenAI-compatible LLM request failed")?
                .into_json()
                .context("invalid JSON response from OpenAI-compatible LLM")?;
            resp["choices"][0]["message"]["content"]
                .as_str()
                .context("missing choices[0].message.content in LLM response")?
                .to_string()
        }
        LlmProvider::Anthropic => {
            let body = json!({
                "model": llm.model,
                "max_tokens": 1024,
                "temperature": 0.1,
                "system": "You generate minimal, panic-hunting Rust proptest harnesses. Output ONLY valid Rust code without markdown fences or prose.",
                "messages": [
                    {
                        "role": "user",
                        "content": prompt
                    }
                ]
            });
            let resp: Value = agent
                .post(&llm.url)
                .set("x-api-key", &llm.api_key)
                .set("anthropic-version", "2023-06-01")
                .set("Content-Type", "application/json")
                .send_json(body)
                .context("Anthropic LLM request failed")?
                .into_json()
                .context("invalid JSON response from Anthropic")?;
            resp["content"][0]["text"]
                .as_str()
                .context("missing content[0].text in Anthropic response")?
                .to_string()
        }
        LlmProvider::Gemini => {
            let body = json!({
                "contents": [{
                    "parts": [{ "text": prompt }]
                }],
                "generationConfig": {
                    "temperature": 0.1
                }
            });
            let resp: Value = agent
                .post(&llm.url)
                .set("x-goog-api-key", &llm.api_key)
                .set("Content-Type", "application/json")
                .send_json(body)
                .context("Gemini LLM request failed")?
                .into_json()
                .context("invalid JSON response from Gemini")?;
            resp["candidates"][0]["content"]["parts"][0]["text"]
                .as_str()
                .context("missing candidates[0].content.parts[0].text in Gemini response")?
                .to_string()
        }
    };

    let code = sanitize_llm_rust_code(&raw_text, func, test_name, use_external_call)?;
    let provider_name = match llm.provider {
        LlmProvider::OpenAiCompatible => "openai_compatible",
        LlmProvider::Anthropic => "anthropic",
        LlmProvider::Gemini => "gemini",
    };

    Ok(GeneratedHarness {
        function_name: func.name.clone(),
        test_name: test_name.to_string(),
        generator: GeneratorKind::Llm {
            provider: provider_name.to_string(),
            model: llm.model.clone(),
        },
        code,
        notes: Vec::new(),
    })
}

pub fn build_llm_prompt(
    func: &ChangedFunction,
    test_name: &str,
    use_external_call: bool,
    cases: u32,
) -> String {
    let call_target = if use_external_call {
        func.qualified_path.as_str()
    } else {
        func.name.as_str()
    };

    let inline_instruction = if use_external_call {
        format!("Call `{call_target}` from the target crate (already in Cargo dependencies).")
    } else {
        format!(
            "Include this function definition directly in the file, then call `{call_target}`:\n```rust\n{}\n```",
            func.source
        )
    };

    format!(
        "Write a Rust `proptest` test file to hunt panics (integer overflow, division by zero, out-of-bounds indexing, unwrap on None/Err) in the function `{}`.\n\
         Rules:\n\
         1. Output ONLY valid Rust code (no markdown, no explanation).\n\
         2. Use `use proptest::prelude::*;`.\n\
         3. Define `proptest! {{ #![proptest_config(ProptestConfig::with_cases({cases}))] #[test] fn {test_name}(...) {{ let _ = {call_target}(...); }} }}`.\n\
         4. Focus strictly on panic-freedom across unconstrained/adversarial inputs (include boundary values like 0, -1, MIN/MAX, NaN, empty/large collections via `prop_oneof!`)—do NOT invent business-logic assertions.\n\
         5. {inline_instruction}\n\n\
         Target signature:\n{}\n\nTarget source:\n{}\n",
        func.qualified_path, func.signature, func.source
    )
}

pub fn sanitize_llm_rust_code(
    raw: &str,
    func: &ChangedFunction,
    test_name: &str,
    use_external_call: bool,
) -> Result<String> {
    let mut cleaned = strip_markdown_fences(raw).trim().to_string();
    if !cleaned.contains("proptest!") {
        bail!("LLM output did not contain a `proptest!` macro block");
    }
    if !cleaned.contains(test_name) {
        bail!("LLM output did not define expected test `{test_name}`");
    }
    if !cleaned.contains(&func.name) {
        bail!("LLM output did not call target function `{}`", func.name);
    }
    if !use_external_call && !cleaned.contains(&format!("fn {}", func.name)) {
        cleaned = format!("{}\n\n{cleaned}", func.source);
    }
    if !cleaned.contains("use proptest::prelude::*;") {
        cleaned = format!("use proptest::prelude::*;\n\n{cleaned}");
    }
    Ok(cleaned)
}

fn strip_markdown_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("```") {
        let body = match after_open.find('\n') {
            Some(idx) => &after_open[idx + 1..],
            None => after_open,
        };
        return body.strip_suffix("```").unwrap_or(body).trim();
    }
    trimmed
}

pub fn generate_via_template(
    func: &ChangedFunction,
    test_name: &str,
    use_external_call: bool,
    cases: u32,
) -> Result<HarnessPlan> {
    let mut strategy_bindings = Vec::new();
    let mut call_args = Vec::new();

    for param in &func.params {
        match strategy_for_param(param) {
            Some(ParamBinding { strategy, arg_expr }) => {
                strategy_bindings.push(format!("{} in {}", param.name, strategy));
                call_args.push(arg_expr);
            }
            None => {
                return Ok(HarnessPlan::Skip(format!(
                    "offline template generator does not yet support parameter `{}: {}`; set an LLM API key to synthesize a custom strategy",
                    param.name, param.ty
                )));
            }
        }
    }

    let call_target = if use_external_call {
        func.qualified_path.clone()
    } else {
        func.name.clone()
    };

    let mut sections = vec!["use proptest::prelude::*;".to_string()];
    if !use_external_call {
        sections.push(func.source.clone());
    }

    let test_block = if strategy_bindings.is_empty() {
        format!(
            "#[test]\nfn {test_name}() {{\n    let _ = {call_target}();\n}}"
        )
    } else {
        format!(
            "proptest! {{\n    #![proptest_config(ProptestConfig::with_cases({cases}))]\n    #[test]\n    fn {test_name}({bindings}) {{\n        let _ = {call_target}({args});\n    }}\n}}",
            bindings = strategy_bindings.join(", "),
            args = call_args.join(", "),
        )
    };
    sections.push(test_block);

    Ok(HarnessPlan::Ready(GeneratedHarness {
        function_name: func.name.clone(),
        test_name: test_name.to_string(),
        generator: GeneratorKind::Template,
        code: sections.join("\n\n") + "\n",
        notes: vec![
            "Generated with deterministic panic-hunting template (no LLM API key configured or --offline set)."
                .to_string(),
        ],
    }))
}

struct ParamBinding {
    strategy: String,
    arg_expr: String,
}

fn strategy_for_param(param: &FnParam) -> Option<ParamBinding> {
    let ty = param.ty.trim();
    if ty == "&str" {
        return Some(ParamBinding {
            strategy: "any::<String>()".to_string(),
            arg_expr: format!("&{}", param.name),
        });
    }
    if let Some(inner) = ty.strip_prefix("&[").and_then(|s| s.strip_suffix(']')) {
        let inner_strat = primitive_strategy(inner.trim())?;
        return Some(ParamBinding {
            strategy: format!("proptest::collection::vec({inner_strat}, 0..64)"),
            arg_expr: format!("&{}", param.name),
        });
    }
    let strat = composite_strategy(ty)?;
    Some(ParamBinding {
        strategy: strat,
        arg_expr: param.name.clone(),
    })
}

fn composite_strategy(ty: &str) -> Option<String> {
    if let Some(prim) = primitive_strategy(ty) {
        return Some(prim);
    }
    if ty == "String" {
        return Some("any::<String>()".to_string());
    }
    if let Some(inner) = ty.strip_prefix("Vec<").and_then(|s| s.strip_suffix('>')) {
        let inner_strat = composite_strategy(inner.trim())?;
        return Some(format!("proptest::collection::vec({inner_strat}, 0..64)"));
    }
    if let Some(inner) = ty.strip_prefix("Option<").and_then(|s| s.strip_suffix('>')) {
        let inner_strat = composite_strategy(inner.trim())?;
        return Some(format!("proptest::option::of({inner_strat})"));
    }
    if let Some(inner) = ty.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        if !parts.is_empty() && parts.len() <= 4 {
            let mut strats = Vec::with_capacity(parts.len());
            for part in parts {
                strats.push(composite_strategy(part)?);
            }
            return Some(format!("({})", strats.join(", ")));
        }
    }
    None
}

fn primitive_strategy(ty: &str) -> Option<String> {
    match ty {
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" => Some(format!(
            "prop_oneof![1 => Just(0{ty}), 1 => Just(1{ty}), 1 => Just(-1{ty}), 1 => Just({ty}::MIN), 1 => Just({ty}::MAX), 4 => any::<{ty}>()]"
        )),
        "u8" | "u16" | "u32" | "u64" | "u128" | "usize" => Some(format!(
            "prop_oneof![1 => Just(0{ty}), 1 => Just(1{ty}), 1 => Just({ty}::MAX), 4 => any::<{ty}>()]"
        )),
        "f32" | "f64" => Some(format!(
            "prop_oneof![1 => Just(0.0{ty}), 1 => Just(-0.0{ty}), 1 => Just({ty}::NAN), 1 => Just({ty}::INFINITY), 1 => Just({ty}::NEG_INFINITY), 4 => any::<{ty}>()]"
        )),
        "bool" | "char" => Some(format!("any::<{ty}>()")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fn(params: Vec<FnParam>, is_pub: bool) -> ChangedFunction {
        ChangedFunction {
            name: "divide".to_string(),
            qualified_path: "demo::divide".to_string(),
            module_path: vec![],
            impl_type: None,
            is_pub,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn divide(a: i32, b: i32) -> i32".to_string(),
            params,
            return_type: Some("i32".to_string()),
            source: "pub fn divide(a: i32, b: i32) -> i32 { a / b }".to_string(),
        }
    }

    #[test]
    fn generates_template_proptest_for_primitives_and_slices() {
        let f = sample_fn(
            vec![
                FnParam {
                    name: "a".to_string(),
                    ty: "i32".to_string(),
                },
                FnParam {
                    name: "items".to_string(),
                    ty: "&[u8]".to_string(),
                },
            ],
            true,
        );
        let plan = generate_harness(&f, true, &GeneratorConfig { offline: true, ..Default::default() })
            .unwrap();
        match plan {
            HarnessPlan::Ready(h) => {
                assert_eq!(h.test_name, "__refute_divide");
                assert!(h.code.contains("a in prop_oneof!"));
                assert!(h.code.contains("any::<i32>()"));
                assert!(h.code.contains("items in proptest::collection::vec("));
                assert!(h.code.contains("any::<u8>()"));
                assert!(h.code.contains("demo::divide(a, &items)"));
            }
            HarnessPlan::Skip(reason) => panic!("unexpected skip: {reason}"),
        }
    }

    #[test]
    fn skips_unsupported_param_types_cleanly_in_offline_mode() {
        let f = sample_fn(
            vec![FnParam {
                name: "cfg".to_string(),
                ty: "CustomConfig".to_string(),
            }],
            true,
        );
        let plan = generate_harness(&f, true, &GeneratorConfig { offline: true, ..Default::default() })
            .unwrap();
        assert!(matches!(plan, HarnessPlan::Skip(_)));
    }

    #[test]
    fn strips_markdown_fences_from_llm_output() {
        let f = sample_fn(vec![], true);
        let raw = "```rust\nproptest! {\n    #[test]\n    fn __refute_divide() { let _ = demo::divide(); }\n}\n```";
        let code = sanitize_llm_rust_code(raw, &f, "__refute_divide", true).unwrap();
        assert!(code.starts_with("use proptest::prelude::*;"));
        assert!(!code.contains("```"));
    }
}
