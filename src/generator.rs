use crate::ast::module_path_from_file;
use crate::model::{ChangedFunction, FnParam, GeneratedHarness, GeneratorKind};
use anyhow::{Context, Result, bail};
use proc_macro2::{TokenStream, TokenTree};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::env;
use std::time::Duration;
use syn::visit::{self, Visit};
use syn::{
    Attribute, ExprMacro, ExprUnsafe, GenericArgument, ItemFn, ItemMacro, ItemUse, Path,
    PathArguments, Type, UseTree,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessTargetMode {
    /// Target is `pub` in a library crate; call via `crate_name::...` from an external test crate.
    ExternalCrate,
    /// Target is non-`pub` or in a binary crate; inject `#[cfg(test)] mod __refute_tests` into a copied crate.
    InCrateModule,
    /// No Cargo manifest found; inline standalone function directly.
    StandaloneInline,
}

#[derive(Debug, Clone)]
pub struct GeneratorConfig {
    pub offline: bool,
    pub api_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub cases: u32,
}

impl Default for GeneratorConfig {
    fn default() -> Self {
        Self {
            offline: false,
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
    target_mode: HarnessTargetMode,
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
    if target_mode == HarnessTargetMode::StandaloneInline
        && (func.source.contains("crate::") || func.source.contains("super::"))
    {
        return Ok(HarnessPlan::Skip(
            "standalone function references crate/super items without a Cargo package".to_string(),
        ));
    }
    if target_mode == HarnessTargetMode::InCrateModule
        && !inline_module_suffix(func).is_empty()
        && !func.signature.starts_with("pub")
    {
        return Ok(HarnessPlan::Skip(
            "private function inside an inline `mod` cannot be called from a file-level test module"
                .to_string(),
        ));
    }

    let test_name = sanitize_test_name(func);

    if !config.offline
        && let Some(resolved) = resolve_llm_settings(config)
    {
        match generate_via_llm(func, &test_name, target_mode, config.cases, &resolved) {
            Ok(harness) => return Ok(HarnessPlan::Ready(harness)),
            Err(err) => {
                let fallback_note = format!(
                    "LLM harness generation failed ({err:#}); fell back to deterministic template."
                );
                return match generate_via_template(func, &test_name, target_mode, config.cases)? {
                    HarnessPlan::Ready(mut h) => {
                        h.notes.push(fallback_note);
                        Ok(HarnessPlan::Ready(h))
                    }
                    HarnessPlan::Skip(reason) => {
                        Ok(HarnessPlan::Skip(format!("{fallback_note} {reason}")))
                    }
                };
            }
        }
    }

    generate_via_template(func, &test_name, target_mode, config.cases)
}

/// Produces a globally unique, valid Rust identifier for a changed function's test.
pub fn sanitize_test_name(func: &ChangedFunction) -> String {
    let cleaned: String = func
        .qualified_path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("__refute_{cleaned}_l{}_end", func.start_line)
}

#[derive(Debug, Clone)]
struct ResolvedLlm {
    provider: &'static str,
    url: String,
    api_key: String,
    model: String,
}

fn resolve_llm_settings(config: &GeneratorConfig) -> Option<ResolvedLlm> {
    resolve_llm_settings_with_env(
        config,
        env::var("REFUTE_API_KEY").ok(),
        env::var("OPENAI_API_KEY").ok(),
        env::var("GEMINI_API_KEY").ok(),
    )
}

fn resolve_llm_settings_with_env(
    config: &GeneratorConfig,
    env_refute_key: Option<String>,
    env_openai_key: Option<String>,
    env_gemini_key: Option<String>,
) -> Option<ResolvedLlm> {
    let explicit_key = config
        .api_key
        .clone()
        .or(env_refute_key)
        .filter(|k| !k.trim().is_empty());

    let openai_key = env_openai_key.filter(|k| !k.trim().is_empty());
    let gemini_key = env_gemini_key.filter(|k| !k.trim().is_empty());

    let (provider, api_key, default_url, default_model) =
        if let Some(key) = explicit_key.or(openai_key) {
            (
                "openai_compatible",
                key,
                "https://api.openai.com/v1/chat/completions",
                "gpt-4o-mini",
            )
        } else {
            let key = gemini_key?;
            (
                "gemini_openai",
                key,
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
                "gemini-2.5-flash",
            )
        };

    Some(ResolvedLlm {
        provider,
        url: config.api_url.clone().unwrap_or_else(|| default_url.to_string()),
        api_key,
        model: config.model.clone().unwrap_or_else(|| default_model.to_string()),
    })
}

fn generate_via_llm(
    func: &ChangedFunction,
    test_name: &str,
    target_mode: HarnessTargetMode,
    cases: u32,
    llm: &ResolvedLlm,
) -> Result<GeneratedHarness> {
    let prompt = build_llm_prompt(func, test_name, target_mode, cases);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build();

    let body = json!({
        "model": llm.model,
        "temperature": 0.1,
        "messages": [
            {
                "role": "system",
                "content": "You generate minimal, safe, panic-hunting Rust proptest harnesses. Output ONLY valid Rust code without markdown fences, unsafe blocks, filesystem/network/process I/O, or prose."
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
        .context("invalid JSON response from LLM")?;

    let raw_text = resp["choices"][0]["message"]["content"]
        .as_str()
        .context("missing choices[0].message.content in LLM response")?;

    let code = sanitize_llm_rust_code(raw_text, func, test_name, target_mode)?;

    Ok(GeneratedHarness {
        function_name: func.name.clone(),
        test_name: test_name.to_string(),
        generator: GeneratorKind::Llm {
            provider: llm.provider.to_string(),
            model: llm.model.clone(),
        },
        code,
        notes: Vec::new(),
    })
}

pub fn inline_module_suffix(func: &ChangedFunction) -> &[String] {
    let file_mods = module_path_from_file(&func.file_path);
    if func.module_path.len() > file_mods.len() && func.module_path.starts_with(&file_mods) {
        &func.module_path[file_mods.len()..]
    } else {
        &[]
    }
}

pub fn call_target_for_mode(func: &ChangedFunction, mode: HarnessTargetMode) -> Cow<'_, str> {
    match mode {
        HarnessTargetMode::ExternalCrate => Cow::Borrowed(func.qualified_path.as_str()),
        HarnessTargetMode::InCrateModule => {
            let suffix = inline_module_suffix(func);
            if suffix.is_empty() {
                Cow::Borrowed(func.name.as_str())
            } else {
                Cow::Owned(format!("{}::{}", suffix.join("::"), func.name))
            }
        }
        HarnessTargetMode::StandaloneInline => Cow::Borrowed(func.name.as_str()),
    }
}

pub fn build_llm_prompt(
    func: &ChangedFunction,
    test_name: &str,
    target_mode: HarnessTargetMode,
    cases: u32,
) -> String {
    let call_target = call_target_for_mode(func, target_mode);

    let context_instruction = match target_mode {
        HarnessTargetMode::ExternalCrate => format!(
            "Call `{call_target}` from the target crate (already in Cargo dependencies)."
        ),
        HarnessTargetMode::InCrateModule => format!(
            "This test will run inside `#[cfg(test)] mod __refute_tests {{ use super::*; ... }}`; call `{call_target}` directly without redefining it."
        ),
        HarnessTargetMode::StandaloneInline => format!(
            "Include this function definition directly in the file, then call `{call_target}`:\n```rust\n{}\n```",
            func.source
        ),
    };

    format!(
        "Write a Rust `proptest` test to check for panics (integer overflow, division by zero, out-of-bounds indexing, unwrap on None/Err) in `{}`.\n\
         Rules:\n\
         1. Output ONLY valid Rust code (no markdown, no explanation).\n\
         2. Use `use proptest::prelude::*;`.\n\
         3. Define `proptest! {{ #![proptest_config(ProptestConfig::with_cases({cases}))] #[test] fn {test_name}(...) {{ let _ = {call_target}(...); }} }}`.\n\
         4. Focus strictly on panic-freedom across unconstrained/adversarial inputs (include boundary values like 0, -1, MIN/MAX, NaN, empty/large collections via `prop_oneof!`)—do NOT invent business-logic assertions.\n\
         5. Do NOT use `unsafe`, `#[should_panic]`, `catch_unwind`, or `std::fs`/`std::net`/`std::process`/`std::env`.\n\
         6. {context_instruction}\n\n\
         Target signature:\n{}\n\nTarget source:\n{}\n",
        func.qualified_path, func.signature, func.source
    )
}

pub fn sanitize_llm_rust_code(
    raw: &str,
    func: &ChangedFunction,
    test_name: &str,
    target_mode: HarnessTargetMode,
) -> Result<String> {
    let mut cleaned = strip_markdown_fences(raw).trim().to_string();
    if target_mode == HarnessTargetMode::StandaloneInline
        && !cleaned.contains(&format!("fn {}", func.name))
    {
        cleaned = format!("{}\n\n{cleaned}", func.source);
    }
    if !cleaned.contains("use proptest::prelude::*;") {
        cleaned = format!("use proptest::prelude::*;\n\n{cleaned}");
    }

    validate_llm_rust_ast(&cleaned, func, test_name)?;
    Ok(cleaned)
}

/// Parses LLM-generated Rust with `syn` and enforces an AST/macro safety policy.
pub fn validate_llm_rust_ast(
    code: &str,
    func: &ChangedFunction,
    test_name: &str,
) -> Result<()> {
    let file = syn::parse_file(code)
        .context("LLM output failed Rust syntax validation (`syn::parse_file`)")?;

    let mut validator = SafetyValidator {
        expected_test: test_name,
        expected_fn: &func.name,
        found_proptest: false,
        found_test_name: false,
        found_target_call: false,
        violation: None,
    };
    validator.visit_file(&file);

    if let Some(reason) = validator.violation {
        bail!("LLM output rejected by safety policy: {reason}");
    }
    if !validator.found_proptest {
        bail!("LLM output did not contain a `proptest!` macro block");
    }
    if !validator.found_test_name {
        bail!("LLM output did not define expected test `{test_name}`");
    }
    if !validator.found_target_call {
        bail!("LLM output did not reference target function `{}`", func.name);
    }

    Ok(())
}

struct SafetyValidator<'a> {
    expected_test: &'a str,
    expected_fn: &'a str,
    found_proptest: bool,
    found_test_name: bool,
    found_target_call: bool,
    violation: Option<String>,
}

const FORBIDDEN_PATH_SEGMENTS: &[&str] = &[
    "unsafe",
    "should_panic",
    "catch_unwind",
    "Command",
    "OpenOptions",
    "TcpStream",
    "TcpListener",
    "UdpSocket",
    "remove_dir",
    "remove_dir_all",
    "remove_file",
];

const FORBIDDEN_STD_SUBMODULES: &[&str] = &["fs", "process", "net", "env", "os", "ffi", "thread"];

const FORBIDDEN_MACROS: &[&str] = &["include_str", "include_bytes", "include", "env", "option_env"];

impl<'a> SafetyValidator<'a> {
    fn reject(&mut self, msg: impl Into<String>) {
        if self.violation.is_none() {
            self.violation = Some(msg.into());
        }
    }

    fn check_attrs(&mut self, attrs: &[Attribute]) {
        for attr in attrs {
            if attr.path().is_ident("should_panic") {
                self.reject("`#[should_panic]` is forbidden in generated harnesses");
            }
        }
    }

    fn check_path_segments(&mut self, segments: &[String]) {
        for seg in segments {
            if FORBIDDEN_PATH_SEGMENTS.contains(&seg.as_str()) {
                self.reject(format!("forbidden path `{seg}` in generated harness"));
            }
        }
        for pair in segments.windows(2) {
            if (pair[0] == "std" || pair[0] == "core")
                && FORBIDDEN_STD_SUBMODULES.contains(&pair[1].as_str())
            {
                self.reject(format!(
                    "forbidden `{}::{}` usage in generated harness",
                    pair[0], pair[1]
                ));
            }
        }
    }

    fn check_use_tree(&mut self, prefix: &mut Vec<String>, tree: &UseTree) {
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.check_path_segments(prefix);
                self.check_use_tree(prefix, &path.tree);
                prefix.pop();
            }
            UseTree::Name(name) => {
                prefix.push(name.ident.to_string());
                self.check_path_segments(prefix);
                prefix.pop();
            }
            UseTree::Rename(rename) => {
                prefix.push(rename.ident.to_string());
                self.check_path_segments(prefix);
                prefix.pop();
            }
            UseTree::Glob(_) => {
                self.check_path_segments(prefix);
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.check_use_tree(prefix, item);
                }
            }
        }
    }

    fn check_macro_path(&mut self, path: &Path) {
        if let Some(last) = path.segments.last() {
            let ident = last.ident.to_string();
            if FORBIDDEN_MACROS.contains(&ident.as_str()) {
                self.reject(format!("forbidden macro `{ident}!` in generated harness"));
            }
        }
    }

    fn scan_tokens(&mut self, tokens: TokenStream) {
        let mut prev_was_std = false;
        let mut prev_was_colon2 = false;
        let mut last_ident: Option<String> = None;
        for tt in tokens {
            match tt {
                TokenTree::Ident(ident) => {
                    let s = ident.to_string();
                    if s == self.expected_test {
                        self.found_test_name = true;
                    }
                    if s == self.expected_fn {
                        self.found_target_call = true;
                    }
                    if FORBIDDEN_PATH_SEGMENTS.contains(&s.as_str()) {
                        self.reject(format!("forbidden identifier `{s}` in generated harness"));
                    }
                    if prev_was_std
                        && prev_was_colon2
                        && FORBIDDEN_STD_SUBMODULES.contains(&s.as_str())
                    {
                        self.reject(format!("forbidden `std::{s}` usage in generated harness"));
                    }
                    prev_was_std = s == "std" || s == "core";
                    prev_was_colon2 = false;
                    last_ident = Some(s);
                }
                TokenTree::Punct(p) => {
                    let ch = p.as_char();
                    if ch == '!'
                        && let Some(prev) = &last_ident
                        && FORBIDDEN_MACROS.contains(&prev.as_str())
                    {
                        self.reject(format!("forbidden macro `{prev}!` in generated harness"));
                    }
                    if ch == ':' {
                        prev_was_colon2 = prev_was_std;
                    } else {
                        prev_was_std = false;
                        prev_was_colon2 = false;
                    }
                    last_ident = None;
                }
                TokenTree::Group(g) => {
                    prev_was_std = false;
                    prev_was_colon2 = false;
                    last_ident = None;
                    self.scan_tokens(g.stream());
                }
                TokenTree::Literal(_) => {
                    prev_was_std = false;
                    prev_was_colon2 = false;
                    last_ident = None;
                }
            }
        }
    }
}

impl<'ast, 'a> Visit<'ast> for SafetyValidator<'a> {
    fn visit_attribute(&mut self, node: &'ast Attribute) {
        if node.path().is_ident("should_panic") {
            self.reject("`#[should_panic]` is forbidden in generated harnesses");
        }
        visit::visit_attribute(self, node);
    }

    fn visit_expr_unsafe(&mut self, node: &'ast ExprUnsafe) {
        self.reject("`unsafe` blocks are forbidden in generated harnesses");
        visit::visit_expr_unsafe(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        self.check_attrs(&node.attrs);
        if node.sig.unsafety.is_some() {
            self.reject("`unsafe fn` is forbidden in generated harnesses");
        }
        if node.sig.ident == self.expected_test {
            self.found_test_name = true;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        let mut prefix = Vec::new();
        self.check_use_tree(&mut prefix, &node.tree);
        visit::visit_item_use(self, node);
    }

    fn visit_path(&mut self, node: &'ast Path) {
        let segments: Vec<String> = node.segments.iter().map(|s| s.ident.to_string()).collect();
        self.check_path_segments(&segments);
        visit::visit_path(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
        self.check_macro_path(&node.mac.path);
        self.scan_tokens(node.mac.tokens.clone());
        visit::visit_expr_macro(self, node);
    }

    fn visit_item_macro(&mut self, node: &'ast ItemMacro) {
        if node.mac.path.is_ident("proptest") {
            self.found_proptest = true;
        }
        self.check_macro_path(&node.mac.path);
        self.scan_tokens(node.mac.tokens.clone());
        visit::visit_item_macro(self, node);
    }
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
    target_mode: HarnessTargetMode,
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

    let call_target = call_target_for_mode(func, target_mode);

    let mut sections = vec!["use proptest::prelude::*;".to_string()];
    if target_mode == HarnessTargetMode::StandaloneInline {
        sections.push(func.source.clone());
    }

    let test_block = if strategy_bindings.is_empty() {
        format!("#[test]\nfn {test_name}() {{\n    let _ = {call_target}();\n}}")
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
            "Generated with deterministic panic-hunting template.".to_string(),
        ],
    }))
}

struct ParamBinding {
    strategy: String,
    arg_expr: String,
}

fn strategy_for_param(param: &FnParam) -> Option<ParamBinding> {
    let parsed_ty = syn::parse_str::<Type>(param.ty.trim()).ok()?;
    match &parsed_ty {
        Type::Reference(type_ref) if type_ref.mutability.is_none() => match type_ref.elem.as_ref() {
            Type::Path(p) if last_ident_str(&p.path).as_deref() == Some("str") => {
                Some(ParamBinding {
                    strategy: "any::<String>()".to_string(),
                    arg_expr: format!("&{}", param.name),
                })
            }
            Type::Slice(slice) => {
                let inner_strat = strategy_for_owned_type(&slice.elem)?;
                Some(ParamBinding {
                    strategy: format!("proptest::collection::vec({inner_strat}, 0..64)"),
                    arg_expr: format!("&{}", param.name),
                })
            }
            _ => None,
        },
        _ => {
            let strat = strategy_for_owned_type(&parsed_ty)?;
            Some(ParamBinding {
                strategy: strat,
                arg_expr: param.name.clone(),
            })
        }
    }
}

fn strategy_for_owned_type(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(type_path) if type_path.qself.is_none() => {
            let last = type_path.path.segments.last()?;
            let ident = last.ident.to_string();
            if let Some(prim) = primitive_strategy(&ident) {
                return Some(prim);
            }
            if ident == "String" && matches!(last.arguments, PathArguments::None) {
                return Some("any::<String>()".to_string());
            }
            if ident == "Vec"
                && let Some(inner) = single_type_arg(&last.arguments)
            {
                let inner_strat = strategy_for_owned_type(inner)?;
                return Some(format!("proptest::collection::vec({inner_strat}, 0..64)"));
            }
            if ident == "Option"
                && let Some(inner) = single_type_arg(&last.arguments)
            {
                let inner_strat = strategy_for_owned_type(inner)?;
                return Some(format!("proptest::option::of({inner_strat})"));
            }
            None
        }
        Type::Tuple(tuple) if !tuple.elems.is_empty() && tuple.elems.len() <= 4 => {
            let mut strats = Vec::with_capacity(tuple.elems.len());
            for elem in &tuple.elems {
                strats.push(strategy_for_owned_type(elem)?);
            }
            Some(format!("({})", strats.join(", ")))
        }
        _ => None,
    }
}

fn single_type_arg(args: &PathArguments) -> Option<&Type> {
    let PathArguments::AngleBracketed(ab) = args else {
        return None;
    };
    if ab.args.len() != 1 {
        return None;
    }
    match ab.args.first()? {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    }
}

fn last_ident_str(path: &Path) -> Option<String> {
    path.segments.last().map(|s| s.ident.to_string())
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
            qualified_path: "demo::math::divide".to_string(),
            module_path: vec!["math".to_string()],
            impl_type: None,
            is_pub,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/math.rs".to_string(),
            start_line: 10,
            end_line: 12,
            signature: "pub fn divide(a: i32, b: i32) -> i32".to_string(),
            params,
            return_type: Some("i32".to_string()),
            source: "pub fn divide(a: i32, b: i32) -> i32 { a / b }".to_string(),
        }
    }

    #[test]
    fn generates_unique_test_names_and_nested_generic_strategies() {
        let f = sample_fn(
            vec![
                FnParam {
                    name: "pairs".to_string(),
                    ty: "Vec<(i32, Option<u8>)>".to_string(),
                },
                FnParam {
                    name: "items".to_string(),
                    ty: "&[u8]".to_string(),
                },
            ],
            true,
        );
        let plan = generate_harness(
            &f,
            HarnessTargetMode::ExternalCrate,
            &GeneratorConfig {
                offline: true,
                ..Default::default()
            },
        )
        .unwrap();

        match plan {
            HarnessPlan::Ready(h) => {
                assert_eq!(h.test_name, "__refute_demo__math__divide_l10_end");
                assert!(h.code.contains("pairs in proptest::collection::vec((prop_oneof!"));
                assert!(h.code.contains("proptest::option::of(prop_oneof!"));
                assert!(h.code.contains("demo::math::divide(pairs, &items)"));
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
        let plan = generate_harness(
            &f,
            HarnessTargetMode::ExternalCrate,
            &GeneratorConfig {
                offline: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(plan, HarnessPlan::Skip(_)));
    }

    #[test]
    fn strips_markdown_fences_and_validates_ast() {
        let f = sample_fn(vec![], true);
        let raw = "```rust\nproptest! {\n    #[test]\n    fn __refute_demo__math__divide_l10_end() { let _ = demo::math::divide(); }\n}\n```";
        let code = sanitize_llm_rust_code(
            raw,
            &f,
            "__refute_demo__math__divide_l10_end",
            HarnessTargetMode::ExternalCrate,
        )
        .unwrap();
        assert!(code.starts_with("use proptest::prelude::*;"));
        assert!(!code.contains("```"));
    }

    #[test]
    fn rejects_unsafe_and_std_fs_in_llm_output() {
        let f = sample_fn(vec![], true);
        let bad_unsafe = "use proptest::prelude::*;\nproptest! {\n    #[test]\n    fn __refute_demo__math__divide_l10_end() { unsafe { let _ = demo::math::divide(); } }\n}";
        assert!(
            sanitize_llm_rust_code(
                bad_unsafe,
                &f,
                "__refute_demo__math__divide_l10_end",
                HarnessTargetMode::ExternalCrate
            )
            .is_err()
        );

        let bad_fs = "use proptest::prelude::*;\nproptest! {\n    #[test]\n    fn __refute_demo__math__divide_l10_end() { let _ = std::fs::read_to_string(\"/etc/passwd\"); let _ = demo::math::divide(); }\n}";
        assert!(
            sanitize_llm_rust_code(
                bad_fs,
                &f,
                "__refute_demo__math__divide_l10_end",
                HarnessTargetMode::ExternalCrate
            )
            .is_err()
        );

        let bad_use_alias = "use proptest::prelude::*;\nuse std::fs as f;\nproptest! {\n    #[test]\n    fn __refute_demo__math__divide_l10_end() { let _ = f::read_to_string(\"/etc/passwd\"); let _ = demo::math::divide(); }\n}";
        assert!(
            sanitize_llm_rust_code(
                bad_use_alias,
                &f,
                "__refute_demo__math__divide_l10_end",
                HarnessTargetMode::ExternalCrate
            )
            .is_err()
        );

        let bad_include = "use proptest::prelude::*;\nproptest! {\n    #[test]\n    fn __refute_demo__math__divide_l10_end() { let _ = include_str!(\"/etc/passwd\"); let _ = demo::math::divide(); }\n}";
        assert!(
            sanitize_llm_rust_code(
                bad_include,
                &f,
                "__refute_demo__math__divide_l10_end",
                HarnessTargetMode::ExternalCrate
            )
            .is_err()
        );
    }

    #[test]
    fn resolves_llm_settings_precedence() {
        let cfg = GeneratorConfig::default();
        assert!(resolve_llm_settings_with_env(&cfg, None, None, None).is_none());

        let gem = resolve_llm_settings_with_env(&cfg, None, None, Some("gem-key".into())).unwrap();
        assert_eq!(gem.provider, "gemini_openai");
        assert!(gem.url.contains("generativelanguage.googleapis.com"));

        let oai =
            resolve_llm_settings_with_env(&cfg, None, Some("oai-key".into()), Some("gem-key".into()))
                .unwrap();
        assert_eq!(oai.provider, "openai_compatible");
        assert_eq!(oai.api_key, "oai-key");
    }
}
