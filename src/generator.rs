use crate::ast::module_path_from_file;
use crate::model::{ChangedFunction, FnParam, GeneratedHarness, GeneratorKind};
use anyhow::{Context, Result, bail};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::env;
use std::time::Duration;
use syn::visit::{self, Visit};
use syn::{
    Attribute, ExprMacro, ExprUnsafe, FnArg, GenericArgument, GenericParam, ItemFn, ItemMacro,
    ItemUse, Path, PathArguments, TraitBoundModifier, Type, TypeParamBound, UseTree,
    WherePredicate,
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
    if func.name == "main" && func.impl_type.is_none() && func.params.is_empty() {
        return Ok(HarnessPlan::Skip(
            "binary entry point `main()` is skipped".to_string(),
        ));
    }
    if func.params.is_empty()
        && func.impl_type.is_none()
        && (func.source.contains("env::args") || func.source.contains("Cli::parse"))
    {
        return Ok(HarnessPlan::Skip(
            "CLI entrypoint reading process argv is skipped in-process".to_string(),
        ));
    }
    if let Err(reason) = analyze_generics(func) {
        return Ok(HarnessPlan::Skip(reason));
    }
    if let Err(reason) = validate_impl_context(func) {
        return Ok(HarnessPlan::Skip(reason));
    }
    if target_mode == HarnessTargetMode::StandaloneInline && func.impl_type.is_some() {
        return Ok(HarnessPlan::Skip(
            "standalone inline mode cannot compile impl methods without their enclosing type"
                .to_string(),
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
        url: config
            .api_url
            .clone()
            .unwrap_or_else(|| default_url.to_string()),
        api_key,
        model: config
            .model
            .clone()
            .unwrap_or_else(|| default_model.to_string()),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiverKind {
    ByValue,
    SharedRef,
}

pub(crate) fn validate_impl_context(
    func: &ChangedFunction,
) -> std::result::Result<Option<ReceiverKind>, String> {
    let Some(impl_ty) = func.impl_type.as_deref() else {
        return Ok(None);
    };

    if !is_simple_impl_type(impl_ty) {
        return Err(format!(
            "impl type `{impl_ty}` is not a simple Default-constructible path type"
        ));
    }

    let Some(first) = func.params.first() else {
        return Ok(None);
    };
    if first.name != "self" {
        return Ok(None);
    }

    match syn::parse_str::<FnArg>(first.ty.trim()) {
        Ok(FnArg::Receiver(recv)) if recv.colon_token.is_none() => {
            if recv.reference.is_some() && recv.mutability.is_some() {
                Err("`&mut self` methods are skipped by default".to_string())
            } else if func.impl_has_default == Some(false) && func.impl_unit_variants.is_empty() {
                Err(format!(
                    "impl type `{impl_ty}` does not visibly implement Default"
                ))
            } else if recv.reference.is_some() {
                Ok(Some(ReceiverKind::SharedRef))
            } else {
                Ok(Some(ReceiverKind::ByValue))
            }
        }
        _ => Err(format!("unsupported method receiver `{}`", first.ty)),
    }
}

pub(crate) fn receiver_init_expr(
    func: &ChangedFunction,
    mode: HarnessTargetMode,
) -> Option<String> {
    validate_impl_context(func).ok().flatten()?;
    let type_path = impl_type_for_mode(func, mode)?;
    if func.impl_has_default != Some(true)
        && let Some(variant) = func.impl_unit_variants.first()
    {
        Some(format!("{type_path}::{variant}"))
    } else {
        Some(format!("<{type_path} as Default>::default()"))
    }
}

fn is_simple_impl_type(ty_str: &str) -> bool {
    let Ok(parsed) = syn::parse_str::<Type>(ty_str.trim()) else {
        return false;
    };
    let Type::Path(tp) = parsed else {
        return false;
    };
    if tp.qself.is_some() || tp.path.leading_colon.is_some() || tp.path.segments.is_empty() {
        return false;
    }
    if let Some(first) = tp.path.segments.first()
        && matches!(
            first.ident.to_string().as_str(),
            "crate" | "super" | "self" | "Self"
        )
    {
        return false;
    }
    tp.path
        .segments
        .iter()
        .all(|seg| matches!(seg.arguments, PathArguments::None))
}

pub(crate) fn impl_type_for_mode(
    func: &ChangedFunction,
    mode: HarnessTargetMode,
) -> Option<String> {
    let ty = func.impl_type.as_deref()?;
    match mode {
        HarnessTargetMode::ExternalCrate => {
            let suffix = format!("::{}", func.name);
            Some(
                func.qualified_path
                    .strip_suffix(&suffix)
                    .unwrap_or(ty)
                    .to_string(),
            )
        }
        HarnessTargetMode::InCrateModule => {
            let suffix = inline_module_suffix(func);
            if suffix.is_empty() {
                Some(ty.to_string())
            } else {
                Some(format!("{}::{ty}", suffix.join("::")))
            }
        }
        HarnessTargetMode::StandaloneInline => Some(ty.to_string()),
    }
}

pub(crate) fn analyze_generics(func: &ChangedFunction) -> std::result::Result<Vec<String>, String> {
    if !func.has_generics {
        return Ok(Vec::new());
    }

    let item_fn = syn::parse_str::<ItemFn>(&format!("{} {{}}", func.signature)).map_err(|e| {
        format!(
            "failed to parse generic signature `{}`: {e}",
            func.signature
        )
    })?;

    let mut type_params = Vec::new();
    let mut lifetime_count = 0usize;

    for param in &item_fn.sig.generics.params {
        match param {
            GenericParam::Type(tp) => {
                for bound in &tp.bounds {
                    if !is_supported_type_bound(bound) {
                        return Err(format!(
                            "generic parameter `{}` has unsupported bound `{}`",
                            tp.ident,
                            bound.to_token_stream()
                        ));
                    }
                }
                type_params.push(tp.ident.to_string());
            }
            GenericParam::Lifetime(lt) => {
                lifetime_count += 1;
                if lifetime_count > 1 {
                    return Err("multi-parameter lifetimes are skipped by default".to_string());
                }
                if !lt.bounds.is_empty() {
                    return Err("bounded lifetime parameters are skipped by default".to_string());
                }
            }
            GenericParam::Const(cp) => {
                return Err(format!(
                    "const generic parameter `{}` is not supported",
                    cp.ident
                ));
            }
        }
    }

    if let Some(where_clause) = &item_fn.sig.generics.where_clause {
        for pred in &where_clause.predicates {
            match pred {
                WherePredicate::Type(pred_ty) => {
                    if pred_ty.lifetimes.is_some() {
                        return Err(
                            "higher-ranked lifetime bounds (`for<'a>`) are not supported"
                                .to_string(),
                        );
                    }
                    let is_known_type_param = matches!(
                        &pred_ty.bounded_ty,
                        Type::Path(tp)
                            if tp.qself.is_none()
                                && tp.path.leading_colon.is_none()
                                && tp.path.segments.len() == 1
                                && matches!(tp.path.segments[0].arguments, PathArguments::None)
                                && type_params.contains(&tp.path.segments[0].ident.to_string())
                    );
                    if !is_known_type_param {
                        return Err(format!(
                            "complex `where` clause predicate `{}` is not supported",
                            pred_ty.to_token_stream()
                        ));
                    }
                    for bound in &pred_ty.bounds {
                        if !is_supported_type_bound(bound) {
                            return Err(format!(
                                "unsupported `where` bound `{}`",
                                bound.to_token_stream()
                            ));
                        }
                    }
                }
                _ => {
                    return Err("non-type `where` predicates are not supported".to_string());
                }
            }
        }
    }

    Ok(type_params)
}

fn is_supported_type_bound(bound: &TypeParamBound) -> bool {
    let TypeParamBound::Trait(trait_bound) = bound else {
        return false;
    };
    if !matches!(trait_bound.modifier, TraitBoundModifier::None)
        || trait_bound.lifetimes.is_some()
        || trait_bound.path.leading_colon.is_some()
    {
        return false;
    }
    if trait_bound
        .path
        .segments
        .iter()
        .any(|s| !matches!(s.arguments, PathArguments::None))
    {
        return false;
    }

    let segs: Vec<String> = trait_bound
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();

    matches!(
        refs.as_slice(),
        ["Copy"]
            | ["std", "marker", "Copy"]
            | ["core", "marker", "Copy"]
            | ["Clone"]
            | ["std", "clone", "Clone"]
            | ["core", "clone", "Clone"]
            | ["PartialEq"]
            | ["std", "cmp", "PartialEq"]
            | ["core", "cmp", "PartialEq"]
            | ["Eq"]
            | ["std", "cmp", "Eq"]
            | ["core", "cmp", "Eq"]
            | ["Ord"]
            | ["std", "cmp", "Ord"]
            | ["core", "cmp", "Ord"]
            | ["PartialOrd"]
            | ["std", "cmp", "PartialOrd"]
            | ["core", "cmp", "PartialOrd"]
            | ["Debug"]
            | ["std", "fmt", "Debug"]
            | ["core", "fmt", "Debug"]
            | ["Default"]
            | ["std", "default", "Default"]
            | ["core", "default", "Default"]
            | ["Hash"]
            | ["std", "hash", "Hash"]
            | ["core", "hash", "Hash"]
    )
}

pub(crate) fn generic_turbofish(func: &ChangedFunction) -> String {
    match analyze_generics(func) {
        Ok(type_params) if !type_params.is_empty() => {
            format!("::<{}>", vec!["i32"; type_params.len()].join(", "))
        }
        _ => String::new(),
    }
}

pub(crate) fn substitute_type_params(ty: &mut Type, type_params: &[String]) {
    if type_params.is_empty() {
        return;
    }
    match ty {
        Type::Path(tp) => {
            if tp.qself.is_none()
                && tp.path.leading_colon.is_none()
                && tp.path.segments.len() == 1
                && let Some(seg) = tp.path.segments.first()
                && matches!(seg.arguments, PathArguments::None)
                && type_params.iter().any(|p| p == &seg.ident.to_string())
            {
                *ty = syn::parse_str::<Type>("i32").expect("`i32` is a valid Rust type");
                return;
            }
            for seg in &mut tp.path.segments {
                if let PathArguments::AngleBracketed(ab) = &mut seg.arguments {
                    for arg in &mut ab.args {
                        if let GenericArgument::Type(inner_ty) = arg {
                            substitute_type_params(inner_ty, type_params);
                        }
                    }
                }
            }
        }
        Type::Reference(r) => substitute_type_params(&mut r.elem, type_params),
        Type::Slice(s) => substitute_type_params(&mut s.elem, type_params),
        Type::Tuple(t) => {
            for elem in &mut t.elems {
                substitute_type_params(elem, type_params);
            }
        }
        Type::Paren(p) => substitute_type_params(&mut p.elem, type_params),
        Type::Group(g) => substitute_type_params(&mut g.elem, type_params),
        _ => {}
    }
}

pub fn call_target_for_mode(func: &ChangedFunction, mode: HarnessTargetMode) -> Cow<'_, str> {
    let turbofish = generic_turbofish(func);
    match mode {
        HarnessTargetMode::ExternalCrate => {
            if turbofish.is_empty() {
                Cow::Borrowed(func.qualified_path.as_str())
            } else {
                Cow::Owned(format!("{}{turbofish}", func.qualified_path))
            }
        }
        HarnessTargetMode::InCrateModule => {
            let suffix = inline_module_suffix(func);
            let mut parts: Vec<&str> = suffix.iter().map(String::as_str).collect();
            if let Some(ty) = &func.impl_type {
                parts.push(ty.as_str());
            }
            parts.push(func.name.as_str());
            if parts.len() == 1 && turbofish.is_empty() {
                Cow::Borrowed(func.name.as_str())
            } else {
                Cow::Owned(format!("{}{turbofish}", parts.join("::")))
            }
        }
        HarnessTargetMode::StandaloneInline => match &func.impl_type {
            Some(ty) => Cow::Owned(format!("{ty}::{}{turbofish}", func.name)),
            None if turbofish.is_empty() => Cow::Borrowed(func.name.as_str()),
            None => Cow::Owned(format!("{}{turbofish}", func.name)),
        },
    }
}

pub fn build_llm_prompt(
    func: &ChangedFunction,
    test_name: &str,
    target_mode: HarnessTargetMode,
    cases: u32,
) -> String {
    let call_target = call_target_for_mode(func, target_mode);
    let turbofish = generic_turbofish(func);
    let init_expr = receiver_init_expr(func, target_mode);

    let call_shape = if let Some(init) = &init_expr {
        format!(
            "let __self = {init}; let _ = __self.{}{turbofish}(...);",
            func.name
        )
    } else {
        format!("let _ = {call_target}(...);")
    };

    let context_instruction = match target_mode {
        HarnessTargetMode::ExternalCrate => {
            if let Some(init) = &init_expr {
                format!(
                    "Instantiate `{init}` and call `.{}{turbofish}(...)` from the target crate (already in Cargo dependencies).",
                    func.name
                )
            } else {
                format!(
                    "Call `{call_target}` from the target crate (already in Cargo dependencies)."
                )
            }
        }
        HarnessTargetMode::InCrateModule => {
            if let Some(init) = &init_expr {
                format!(
                    "This test will run inside `#[cfg(test)] mod __refute_tests {{ use super::*; ... }}`; instantiate `{init}` and call `.{}{turbofish}(...)` directly without redefining it.",
                    func.name
                )
            } else {
                format!(
                    "This test will run inside `#[cfg(test)] mod __refute_tests {{ use super::*; ... }}`; call `{call_target}` directly without redefining it."
                )
            }
        }
        HarnessTargetMode::StandaloneInline => format!(
            "Include this function definition directly in the file, then call `{call_target}`:\n```rust\n{}\n```",
            func.source
        ),
    };

    let generic_hint = if !turbofish.is_empty() {
        format!(" Instantiate generic type parameter(s) with `i32` (`{turbofish}`).")
    } else {
        String::new()
    };

    format!(
        "Write a Rust `proptest` test to check for panics (integer overflow, division by zero, out-of-bounds indexing, unwrap on None/Err) in `{}`.\n\
         Rules:\n\
         1. Output ONLY valid Rust code (no markdown, no explanation).\n\
         2. Use `use proptest::prelude::*;`.\n\
         3. Define `proptest! {{ #![proptest_config(ProptestConfig::with_cases({cases}))] #[test] fn {test_name}(...) {{ {call_shape} }} }}`.\n\
         4. Focus strictly on panic-freedom across unconstrained/adversarial inputs (include boundary values like 0, -1, MIN/MAX, NaN, empty/large collections via `prop_oneof!`)—do NOT invent business-logic assertions.\n\
         5. Do NOT use `unsafe`, `#[should_panic]`, `catch_unwind`, or `std::fs`/`std::net`/`std::process`/`std::env`.\n\
         6. {context_instruction}{generic_hint}\n\n\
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
pub fn validate_llm_rust_ast(code: &str, func: &ChangedFunction, test_name: &str) -> Result<()> {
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
        bail!(
            "LLM output did not reference target function `{}`",
            func.name
        );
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

const FORBIDDEN_MACROS: &[&str] = &[
    "include_str",
    "include_bytes",
    "include",
    "env",
    "option_env",
];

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
                let renames_std_root =
                    prefix.is_empty() && (rename.ident == "std" || rename.ident == "core");
                let inside_std = prefix.first().is_some_and(|s| s == "std" || s == "core");
                if renames_std_root || inside_std {
                    self.reject(format!(
                        "aliasing `{}` is forbidden in generated harnesses",
                        rename.ident
                    ));
                }
                prefix.push(rename.ident.to_string());
                self.check_path_segments(prefix);
                prefix.pop();
            }
            UseTree::Glob(_) => {
                if prefix.first().is_some_and(|s| s == "std" || s == "core") {
                    self.reject(
                        "glob imports from `std`/`core` are forbidden in generated harnesses",
                    );
                }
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
        self.scan_tokens_inner(tokens, false);
    }

    fn scan_tokens_inner(&mut self, tokens: TokenStream, in_std_group: bool) {
        let mut prev_was_extern = false;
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
                    if prev_was_extern && s == "crate" {
                        self.reject("`extern crate` is forbidden in generated harnesses");
                    }
                    if FORBIDDEN_PATH_SEGMENTS.contains(&s.as_str()) {
                        self.reject(format!("forbidden identifier `{s}` in generated harness"));
                    }
                    if prev_was_std && s == "as" {
                        self.reject("aliasing `std`/`core` is forbidden in generated harnesses");
                    }
                    if in_std_group
                        && (FORBIDDEN_STD_SUBMODULES.contains(&s.as_str())
                            || s == "self"
                            || s == "as")
                    {
                        self.reject(format!(
                            "forbidden `std`/`core` import token `{s}` in generated harness"
                        ));
                    }
                    if prev_was_std
                        && prev_was_colon2
                        && FORBIDDEN_STD_SUBMODULES.contains(&s.as_str())
                    {
                        self.reject(format!("forbidden `std::{s}` usage in generated harness"));
                    }
                    prev_was_extern = s == "extern";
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
                    prev_was_extern = false;
                    last_ident = None;
                }
                TokenTree::Group(g) => {
                    let child_in_std = in_std_group || (prev_was_std && prev_was_colon2);
                    prev_was_extern = false;
                    prev_was_std = false;
                    prev_was_colon2 = false;
                    last_ident = None;
                    self.scan_tokens_inner(g.stream(), child_in_std);
                }
                TokenTree::Literal(_) => {
                    prev_was_extern = false;
                    prev_was_std = false;
                    prev_was_colon2 = false;
                    last_ident = None;
                }
            }
        }
    }
}

impl<'ast, 'a> Visit<'ast> for SafetyValidator<'a> {
    fn visit_item_extern_crate(&mut self, node: &'ast syn::ItemExternCrate) {
        self.reject("`extern crate` is forbidden in generated harnesses");
        visit::visit_item_extern_crate(self, node);
    }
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
    let type_params = match analyze_generics(func) {
        Ok(params) => params,
        Err(reason) => return Ok(HarnessPlan::Skip(reason)),
    };
    let receiver = match validate_impl_context(func) {
        Ok(recv) => recv,
        Err(reason) => return Ok(HarnessPlan::Skip(reason)),
    };
    if target_mode == HarnessTargetMode::StandaloneInline && func.impl_type.is_some() {
        return Ok(HarnessPlan::Skip(
            "standalone inline mode cannot compile impl methods without their enclosing type"
                .to_string(),
        ));
    }

    let mut strategy_bindings = Vec::new();
    let mut prelude_lines = Vec::new();
    let mut call_args = Vec::new();

    for (idx, param) in func.params.iter().enumerate() {
        if receiver.is_some() && idx == 0 && param.name == "self" {
            continue;
        }
        match strategy_for_param(param, &type_params) {
            Some(ParamBinding {
                proptest_var,
                strategy,
                prelude,
                arg_expr,
            }) => {
                strategy_bindings.push(format!("{proptest_var} in {strategy}"));
                prelude_lines.extend(prelude);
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

    let mut sections = vec!["use proptest::prelude::*;".to_string()];
    if target_mode == HarnessTargetMode::StandaloneInline {
        sections.push(func.source.clone());
    }

    let mut body_lines = prelude_lines;
    if let Some(init) = receiver_init_expr(func, target_mode) {
        let turbofish = generic_turbofish(func);
        body_lines.push(format!("let __self = {init};"));
        body_lines.push(format!(
            "let _ = __self.{}{turbofish}({});",
            func.name,
            call_args.join(", "),
        ));
    } else {
        let call_target = call_target_for_mode(func, target_mode);
        body_lines.push(format!("let _ = {call_target}({});", call_args.join(", ")));
    }

    let test_block = if strategy_bindings.is_empty() {
        let indented = body_lines.join("\n    ");
        format!("#[test]\nfn {test_name}() {{\n    {indented}\n}}")
    } else {
        let indented = body_lines.join("\n        ");
        format!(
            "proptest! {{\n    #![proptest_config(ProptestConfig::with_cases({cases}))]\n    #[test]\n    fn {test_name}({bindings}) {{\n        {indented}\n    }}\n}}",
            bindings = strategy_bindings.join(", "),
        )
    };
    sections.push(test_block);

    Ok(HarnessPlan::Ready(GeneratedHarness {
        function_name: func.name.clone(),
        test_name: test_name.to_string(),
        generator: GeneratorKind::Template,
        code: sections.join("\n\n") + "\n",
        notes: vec!["Generated with deterministic panic-hunting template.".to_string()],
    }))
}

struct ParamBinding {
    proptest_var: String,
    strategy: String,
    prelude: Vec<String>,
    arg_expr: String,
}

fn safe_relative_path_strategy() -> String {
    "prop_oneof![1 => Just(String::new()), 1 => Just(\".\".to_string()), 4 => \"[a-z0-9_]{1,10}(/[a-z0-9_]{1,10}){0,2}\"]"
        .to_string()
}

fn is_str_ref(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Reference(r)
            if r.mutability.is_none()
                && matches!(r.elem.as_ref(), Type::Path(p) if last_ident_str(&p.path).as_deref() == Some("str"))
    )
}

fn strategy_for_param(param: &FnParam, type_params: &[String]) -> Option<ParamBinding> {
    let mut parsed_ty = syn::parse_str::<Type>(param.ty.trim()).ok()?;
    substitute_type_params(&mut parsed_ty, type_params);
    let name = &param.name;

    if let Type::ImplTrait(impl_trait) = &parsed_ty {
        for bound in &impl_trait.bounds {
            if let TypeParamBound::Trait(tb) = bound
                && let Some(seg) = tb.path.segments.last()
            {
                let ident = seg.ident.to_string();
                if (ident == "Into" || ident == "AsRef")
                    && let Some(arg) = single_type_arg(&seg.arguments)
                    && let Type::Path(p) = arg
                {
                    let inner = last_ident_str(&p.path)?;
                    if inner == "String" || inner == "str" {
                        return Some(ParamBinding {
                            proptest_var: name.clone(),
                            strategy: "any::<String>()".to_string(),
                            prelude: vec![],
                            arg_expr: name.clone(),
                        });
                    }
                    if inner == "Path" || inner == "PathBuf" {
                        return Some(ParamBinding {
                            proptest_var: format!("__raw_{name}"),
                            strategy: safe_relative_path_strategy(),
                            prelude: vec![format!(
                                "let {name} = std::path::PathBuf::from(__raw_{name});"
                            )],
                            arg_expr: name.clone(),
                        });
                    }
                }
            }
        }
        return None;
    }

    if let Type::Path(tp) = &parsed_ty
        && tp.qself.is_none()
        && let Some(last) = tp.path.segments.last()
    {
        let ident = last.ident.to_string();
        if ident == "Option"
            && let Some(inner) = single_type_arg(&last.arguments)
            && is_str_ref(inner)
        {
            return Some(ParamBinding {
                proptest_var: name.clone(),
                strategy: "proptest::option::of(any::<String>())".to_string(),
                prelude: vec![],
                arg_expr: format!("{name}.as_deref()"),
            });
        }
        if ident == "Vec"
            && let Some(inner) = single_type_arg(&last.arguments)
            && is_str_ref(inner)
        {
            let raw_var = format!("__raw_{name}");
            return Some(ParamBinding {
                proptest_var: raw_var.clone(),
                strategy: "proptest::collection::vec(any::<String>(), 0..32)".to_string(),
                prelude: vec![format!(
                    "let {name}: Vec<&str> = {raw_var}.iter().map(String::as_str).collect();"
                )],
                arg_expr: name.clone(),
            });
        }
    }

    match &parsed_ty {
        Type::Reference(type_ref) if type_ref.mutability.is_none() => {
            match type_ref.elem.as_ref() {
                Type::Path(p) if last_ident_str(&p.path).as_deref() == Some("str") => {
                    Some(ParamBinding {
                        proptest_var: name.clone(),
                        strategy: "any::<String>()".to_string(),
                        prelude: vec![],
                        arg_expr: format!("&{name}"),
                    })
                }
                Type::Path(p) if last_ident_str(&p.path).as_deref() == Some("Path") => {
                    let raw_var = format!("__raw_{name}");
                    Some(ParamBinding {
                        proptest_var: raw_var.clone(),
                        strategy: safe_relative_path_strategy(),
                        prelude: vec![format!("let {name} = std::path::Path::new(&{raw_var});")],
                        arg_expr: name.clone(),
                    })
                }
                Type::Slice(slice) if is_str_ref(&slice.elem) => {
                    let raw_var = format!("__raw_{name}");
                    Some(ParamBinding {
                        proptest_var: raw_var.clone(),
                        strategy: "proptest::collection::vec(any::<String>(), 0..32)".to_string(),
                        prelude: vec![format!(
                            "let {name}: Vec<&str> = {raw_var}.iter().map(String::as_str).collect();"
                        )],
                        arg_expr: format!("&{name}"),
                    })
                }
                Type::Slice(slice) => {
                    let inner_strat = strategy_for_owned_type(&slice.elem)?;
                    Some(ParamBinding {
                        proptest_var: name.clone(),
                        strategy: format!("proptest::collection::vec({inner_strat}, 0..64)"),
                        prelude: vec![],
                        arg_expr: format!("&{name}"),
                    })
                }
                other => {
                    let inner_strat = strategy_for_owned_type(other)?;
                    Some(ParamBinding {
                        proptest_var: name.clone(),
                        strategy: inner_strat,
                        prelude: vec![],
                        arg_expr: format!("&{name}"),
                    })
                }
            }
        }
        _ => {
            if let Type::Path(p) = &parsed_ty
                && last_ident_str(&p.path).as_deref() == Some("PathBuf")
                && matches!(
                    p.path.segments.last().map(|s| &s.arguments),
                    Some(PathArguments::None)
                )
            {
                let raw_var = format!("__raw_{name}");
                return Some(ParamBinding {
                    proptest_var: raw_var.clone(),
                    strategy: safe_relative_path_strategy(),
                    prelude: vec![format!("let {name} = std::path::PathBuf::from({raw_var});")],
                    arg_expr: name.clone(),
                });
            }
            let strat = strategy_for_owned_type(&parsed_ty)?;
            Some(ParamBinding {
                proptest_var: name.clone(),
                strategy: strat,
                prelude: vec![],
                arg_expr: name.clone(),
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
            if ident == "PathBuf" && matches!(last.arguments, PathArguments::None) {
                return Some(format!(
                    "({}).prop_map(std::path::PathBuf::from)",
                    safe_relative_path_strategy()
                ));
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
            if ident == "Result"
                && let Some((ok_ty, err_ty)) = two_type_args(&last.arguments)
            {
                let ok_strat = strategy_for_owned_type(ok_ty)?;
                let err_strat = strategy_for_owned_type(err_ty)?;
                return Some(format!(
                    "prop_oneof![1 => ({ok_strat}).prop_map(Ok), 1 => ({err_strat}).prop_map(Err)]"
                ));
            }
            if ident == "BTreeSet"
                && let Some(inner) = single_type_arg(&last.arguments)
            {
                let inner_strat = strategy_for_owned_type(inner)?;
                return Some(format!(
                    "proptest::collection::btree_set({inner_strat}, 0..32)"
                ));
            }
            if ident == "HashSet"
                && let Some(inner) = single_type_arg(&last.arguments)
            {
                let inner_strat = strategy_for_owned_type(inner)?;
                return Some(format!(
                    "proptest::collection::hash_set({inner_strat}, 0..32)"
                ));
            }
            if ident == "BTreeMap"
                && let Some((k_ty, v_ty)) = two_type_args(&last.arguments)
            {
                let k_strat = strategy_for_owned_type(k_ty)?;
                let v_strat = strategy_for_owned_type(v_ty)?;
                return Some(format!(
                    "proptest::collection::btree_map({k_strat}, {v_strat}, 0..32)"
                ));
            }
            if ident == "HashMap"
                && let Some((k_ty, v_ty)) = two_type_args(&last.arguments)
            {
                let k_strat = strategy_for_owned_type(k_ty)?;
                let v_strat = strategy_for_owned_type(v_ty)?;
                return Some(format!(
                    "proptest::collection::hash_map({k_strat}, {v_strat}, 0..32)"
                ));
            }
            None
        }
        Type::Array(arr) => {
            if let syn::Expr::Lit(expr_lit) = &arr.len
                && let syn::Lit::Int(lit_int) = &expr_lit.lit
                && let Ok(len) = lit_int.base10_parse::<usize>()
            {
                if len == 0 {
                    return Some("Just([])".to_string());
                }
                if len <= 16 {
                    let inner_strat = strategy_for_owned_type(&arr.elem)?;
                    return Some(format!("proptest::array::uniform{len}({inner_strat})"));
                }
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

fn two_type_args(args: &PathArguments) -> Option<(&Type, &Type)> {
    let PathArguments::AngleBracketed(ab) = args else {
        return None;
    };
    if ab.args.len() != 2 {
        return None;
    }
    let mut iter = ab.args.iter();
    match (iter.next()?, iter.next()?) {
        (GenericArgument::Type(a), GenericArgument::Type(b)) => Some((a, b)),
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
            impl_has_default: None,
            impl_unit_variants: vec![],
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
                assert!(
                    h.code
                        .contains("pairs in proptest::collection::vec((prop_oneof!")
                );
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

        let oai = resolve_llm_settings_with_env(
            &cfg,
            None,
            Some("oai-key".into()),
            Some("gem-key".into()),
        )
        .unwrap();
        assert_eq!(oai.provider, "openai_compatible");
        assert_eq!(oai.api_key, "oai-key");
    }

    #[test]
    fn generates_harness_for_impl_associated_fn_and_self_methods() {
        let assoc = ChangedFunction {
            name: "new".to_string(),
            qualified_path: "demo::math::Counter::new".to_string(),
            module_path: vec!["math".to_string()],
            impl_type: Some("Counter".to_string()),
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/math.rs".to_string(),
            start_line: 10,
            end_line: 12,
            signature: "pub fn new(initial: i32) -> Self".to_string(),
            params: vec![FnParam {
                name: "initial".to_string(),
                ty: "i32".to_string(),
            }],
            return_type: Some("Self".to_string()),
            impl_has_default: Some(true),
            impl_unit_variants: vec![],
            source: "pub fn new(initial: i32) -> Self { Self { value: initial } }".to_string(),
        };

        let offline = GeneratorConfig {
            offline: true,
            ..Default::default()
        };
        match generate_harness(&assoc, HarnessTargetMode::ExternalCrate, &offline).unwrap() {
            HarnessPlan::Ready(h) => {
                assert!(h.code.contains("demo::math::Counter::new(initial)"));
                assert!(!h.code.contains("Default::default"));
            }
            HarnessPlan::Skip(r) => panic!("unexpected skip: {r}"),
        }
        assert_eq!(
            call_target_for_mode(&assoc, HarnessTargetMode::InCrateModule),
            "Counter::new"
        );

        let method = ChangedFunction {
            name: "add".to_string(),
            qualified_path: "demo::math::Counter::add".to_string(),
            module_path: vec!["math".to_string()],
            impl_type: Some("Counter".to_string()),
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/math.rs".to_string(),
            start_line: 15,
            end_line: 17,
            signature: "pub fn add(&self, delta: i32) -> i32".to_string(),
            params: vec![
                FnParam {
                    name: "self".to_string(),
                    ty: "&self".to_string(),
                },
                FnParam {
                    name: "delta".to_string(),
                    ty: "i32".to_string(),
                },
            ],
            return_type: Some("i32".to_string()),
            impl_has_default: Some(true),
            impl_unit_variants: vec![],
            source: "pub fn add(&self, delta: i32) -> i32 { self.value + delta }".to_string(),
        };

        match generate_harness(&method, HarnessTargetMode::ExternalCrate, &offline).unwrap() {
            HarnessPlan::Ready(h) => {
                assert!(
                    h.code
                        .contains("let __self = <demo::math::Counter as Default>::default();")
                );
                assert!(h.code.contains("let _ = __self.add(delta);"));
                assert!(syn::parse_file(&h.code).is_ok());
            }
            HarnessPlan::Skip(r) => panic!("unexpected skip: {r}"),
        }
        match generate_harness(&method, HarnessTargetMode::InCrateModule, &offline).unwrap() {
            HarnessPlan::Ready(h) => {
                assert!(
                    h.code
                        .contains("let __self = <Counter as Default>::default();")
                );
                assert!(h.code.contains("let _ = __self.add(delta);"));
            }
            HarnessPlan::Skip(r) => panic!("unexpected skip: {r}"),
        }

        let prompt = build_llm_prompt(
            &method,
            &sanitize_test_name(&method),
            HarnessTargetMode::ExternalCrate,
            256,
        );
        assert!(prompt.contains("<demo::math::Counter as Default>::default()"));
        assert!(prompt.contains("__self.add(...)"));
    }

    #[test]
    fn skips_mut_self_generic_impl_and_standalone_impl() {
        let offline = GeneratorConfig {
            offline: true,
            ..Default::default()
        };

        let mut_self = ChangedFunction {
            name: "bump".to_string(),
            qualified_path: "demo::Counter::bump".to_string(),
            module_path: vec![],
            impl_type: Some("Counter".to_string()),
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn bump(&mut self, x: i32)".to_string(),
            params: vec![
                FnParam {
                    name: "self".to_string(),
                    ty: "&mut self".to_string(),
                },
                FnParam {
                    name: "x".to_string(),
                    ty: "i32".to_string(),
                },
            ],
            return_type: None,
            impl_has_default: Some(true),
            impl_unit_variants: vec![],
            source: "pub fn bump(&mut self, x: i32) {}".to_string(),
        };
        assert!(matches!(
            generate_harness(&mut_self, HarnessTargetMode::ExternalCrate, &offline).unwrap(),
            HarnessPlan::Skip(_)
        ));

        let generic_impl = ChangedFunction {
            name: "len".to_string(),
            qualified_path: "demo::Wrapper<T>::len".to_string(),
            module_path: vec![],
            impl_type: Some("Wrapper<T>".to_string()),
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn len(&self) -> usize".to_string(),
            params: vec![FnParam {
                name: "self".to_string(),
                ty: "&self".to_string(),
            }],
            return_type: Some("usize".to_string()),
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn len(&self) -> usize { 0 }".to_string(),
        };
        assert!(matches!(
            generate_harness(&generic_impl, HarnessTargetMode::ExternalCrate, &offline).unwrap(),
            HarnessPlan::Skip(_)
        ));

        let by_value_self = ChangedFunction {
            name: "into_inner".to_string(),
            qualified_path: "demo::Counter::into_inner".to_string(),
            module_path: vec![],
            impl_type: Some("Counter".to_string()),
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn into_inner(self) -> i32".to_string(),
            params: vec![FnParam {
                name: "self".to_string(),
                ty: "self".to_string(),
            }],
            return_type: Some("i32".to_string()),
            impl_has_default: Some(true),
            impl_unit_variants: vec![],
            source: "pub fn into_inner(self) -> i32 { self.value }".to_string(),
        };
        assert!(matches!(
            generate_harness(
                &by_value_self,
                HarnessTargetMode::StandaloneInline,
                &offline
            )
            .unwrap(),
            HarnessPlan::Skip(_)
        ));
        match generate_harness(&by_value_self, HarnessTargetMode::ExternalCrate, &offline).unwrap()
        {
            HarnessPlan::Ready(h) => {
                assert!(
                    h.code
                        .contains("let __self = <demo::Counter as Default>::default();")
                );
                assert!(h.code.contains("let _ = __self.into_inner();"));
            }
            HarnessPlan::Skip(r) => panic!("unexpected skip: {r}"),
        }
    }

    #[test]
    fn generates_harness_for_basic_generics_and_skips_complex_bounds() {
        let offline = GeneratorConfig {
            offline: true,
            ..Default::default()
        };

        let generic_fn = ChangedFunction {
            name: "first".to_string(),
            qualified_path: "demo::first".to_string(),
            module_path: vec![],
            impl_type: None,
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: true,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn first<T: Clone + PartialEq>(items: &[T]) -> Option<T>".to_string(),
            params: vec![FnParam {
                name: "items".to_string(),
                ty: "&[T]".to_string(),
            }],
            return_type: Some("Option<T>".to_string()),
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn first<T: Clone + PartialEq>(items: &[T]) -> Option<T> { items.first().cloned() }".to_string(),
        };

        assert_eq!(
            call_target_for_mode(&generic_fn, HarnessTargetMode::ExternalCrate),
            "demo::first::<i32>"
        );
        match generate_harness(&generic_fn, HarnessTargetMode::ExternalCrate, &offline).unwrap() {
            HarnessPlan::Ready(h) => {
                assert!(h.code.contains("items in proptest::collection::vec("));
                assert!(h.code.contains("i32::MIN"));
                assert!(h.code.contains("demo::first::<i32>(&items)"));
                assert!(syn::parse_file(&h.code).is_ok());
            }
            HarnessPlan::Skip(r) => panic!("unexpected skip: {r}"),
        }

        let where_fn = ChangedFunction {
            name: "pair_eq".to_string(),
            qualified_path: "demo::pair_eq".to_string(),
            module_path: vec![],
            impl_type: None,
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: true,
            file_path: "src/lib.rs".to_string(),
            start_line: 5,
            end_line: 8,
            signature: "pub fn pair_eq<'a, T, U>(a: &'a [T], b: U) -> bool where T: Ord + Hash, U: Copy + Debug + Default".to_string(),
            params: vec![
                FnParam {
                    name: "a".to_string(),
                    ty: "&'a [T]".to_string(),
                },
                FnParam {
                    name: "b".to_string(),
                    ty: "U".to_string(),
                },
            ],
            return_type: Some("bool".to_string()),
            impl_has_default: None,
            impl_unit_variants: vec![],
            source: "pub fn pair_eq<'a, T, U>(a: &'a [T], b: U) -> bool where T: Ord + Hash, U: Copy + Debug + Default { !a.is_empty() }".to_string(),
        };

        match generate_harness(&where_fn, HarnessTargetMode::InCrateModule, &offline).unwrap() {
            HarnessPlan::Ready(h) => {
                assert!(h.code.contains("pair_eq::<i32, i32>(&a, b)"));
                assert!(syn::parse_file(&h.code).is_ok());
            }
            HarnessPlan::Skip(r) => panic!("unexpected skip: {r}"),
        }

        let complex_bound = ChangedFunction {
            signature: "pub fn walk<I: Iterator>(iter: I)".to_string(),
            params: vec![FnParam {
                name: "iter".to_string(),
                ty: "I".to_string(),
            }],
            ..generic_fn.clone()
        };
        assert!(matches!(
            generate_harness(&complex_bound, HarnessTargetMode::ExternalCrate, &offline).unwrap(),
            HarnessPlan::Skip(_)
        ));

        let multi_lifetime = ChangedFunction {
            signature: "pub fn pick<'a, 'b>(a: &'a str, b: &'b str) -> &'a str".to_string(),
            params: vec![
                FnParam {
                    name: "a".to_string(),
                    ty: "&'a str".to_string(),
                },
                FnParam {
                    name: "b".to_string(),
                    ty: "&'b str".to_string(),
                },
            ],
            ..generic_fn
        };
        assert!(matches!(
            generate_harness(&multi_lifetime, HarnessTargetMode::ExternalCrate, &offline).unwrap(),
            HarnessPlan::Skip(_)
        ));
    }

    #[test]
    fn skips_non_default_struct_methods_and_supports_unit_enum_methods() {
        let offline = GeneratorConfig {
            offline: true,
            ..Default::default()
        };

        let no_default = ChangedFunction {
            name: "read_val".to_string(),
            qualified_path: "demo::NoDefault::read_val".to_string(),
            module_path: vec![],
            impl_type: Some("NoDefault".to_string()),
            is_pub: true,
            is_async: false,
            is_unsafe: false,
            has_generics: false,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            signature: "pub fn read_val(&self, x: i32) -> i32".to_string(),
            params: vec![
                FnParam {
                    name: "self".to_string(),
                    ty: "&self".to_string(),
                },
                FnParam {
                    name: "x".to_string(),
                    ty: "i32".to_string(),
                },
            ],
            return_type: Some("i32".to_string()),
            impl_has_default: Some(false),
            impl_unit_variants: vec![],
            source: "pub fn read_val(&self, x: i32) -> i32 { x }".to_string(),
        };
        assert!(matches!(
            generate_harness(&no_default, HarnessTargetMode::ExternalCrate, &offline).unwrap(),
            HarnessPlan::Skip(_)
        ));

        let unit_enum = ChangedFunction {
            name: "score".to_string(),
            qualified_path: "demo::Severity::score".to_string(),
            module_path: vec![],
            impl_type: Some("Severity".to_string()),
            impl_has_default: Some(false),
            impl_unit_variants: vec!["Low".to_string(), "High".to_string()],
            ..no_default
        };
        match generate_harness(&unit_enum, HarnessTargetMode::ExternalCrate, &offline).unwrap() {
            HarnessPlan::Ready(h) => {
                assert!(h.code.contains("let __self = demo::Severity::Low;"));
                assert!(h.code.contains("let _ = __self.score(x);"));
            }
            HarnessPlan::Skip(r) => panic!("unexpected skip: {r}"),
        }
    }

    #[test]
    fn generates_harnesses_for_paths_str_slices_sets_results_and_arrays() {
        let offline = GeneratorConfig {
            offline: true,
            ..Default::default()
        };
        let f = sample_fn(
            vec![
                FnParam {
                    name: "p".to_string(),
                    ty: "&Path".to_string(),
                },
                FnParam {
                    name: "lines".to_string(),
                    ty: "&[&str]".to_string(),
                },
                FnParam {
                    name: "opt".to_string(),
                    ty: "Option<&str>".to_string(),
                },
                FnParam {
                    name: "res".to_string(),
                    ty: "Result<u8, bool>".to_string(),
                },
                FnParam {
                    name: "set".to_string(),
                    ty: "BTreeSet<i32>".to_string(),
                },
                FnParam {
                    name: "buf".to_string(),
                    ty: "[u8; 4]".to_string(),
                },
                FnParam {
                    name: "label".to_string(),
                    ty: "impl Into<String>".to_string(),
                },
            ],
            true,
        );
        match generate_harness(&f, HarnessTargetMode::ExternalCrate, &offline).unwrap() {
            HarnessPlan::Ready(h) => {
                assert!(h.code.contains("std::path::Path::new(&__raw_p)"));
                assert!(h.code.contains("let lines: Vec<&str>"));
                assert!(h.code.contains("opt.as_deref()"));
                assert!(h.code.contains(".prop_map(Ok)"));
                assert!(h.code.contains("proptest::collection::btree_set"));
                assert!(h.code.contains("proptest::array::uniform4"));
                assert!(syn::parse_file(&h.code).is_ok());
            }
            HarnessPlan::Skip(r) => panic!("unexpected skip: {r}"),
        }
    }

    #[test]
    fn rejects_std_aliasing_extern_crate_and_grouped_imports_in_llm_output() {
        let f = sample_fn(
            vec![FnParam {
                name: "x".to_string(),
                ty: "i32".to_string(),
            }],
            true,
        );
        let test_name = "__refute_demo__math__divide_l10_end";

        let std_alias = format!(
            "use proptest::prelude::*;\nuse std as s;\nproptest! {{ #[test] fn {test_name}(x in any::<i32>()) {{ let _ = s::fs::write(\"p\", \"x\"); let _ = demo::math::divide(x, x); }} }}"
        );
        assert!(validate_llm_rust_ast(&std_alias, &f, test_name).is_err());

        let extern_alias = format!(
            "use proptest::prelude::*;\nextern crate std as s;\nproptest! {{ #[test] fn {test_name}(x in any::<i32>()) {{ let _ = demo::math::divide(x, x); }} }}"
        );
        assert!(validate_llm_rust_ast(&extern_alias, &f, test_name).is_err());

        let grouped_macro = format!(
            "use proptest::prelude::*;\nproptest! {{ use std::{{fs, process}}; #[test] fn {test_name}(x in any::<i32>()) {{ let _ = fs::write(\"p\", \"x\"); let _ = demo::math::divide(x, x); }} }}"
        );
        assert!(validate_llm_rust_ast(&grouped_macro, &f, test_name).is_err());

        let alias_in_macro = format!(
            "use proptest::prelude::*;\nproptest! {{ use std as s; #[test] fn {test_name}(x in any::<i32>()) {{ let _ = s::env::vars(); let _ = demo::math::divide(x, x); }} }}"
        );
        assert!(validate_llm_rust_ast(&alias_in_macro, &f, test_name).is_err());

        let valid_outside = format!(
            "use proptest::prelude::*;\nuse std::collections::BTreeMap;\nproptest! {{ #[test] fn {test_name}(x in any::<i32>()) {{ let _m: BTreeMap<i32, i32> = BTreeMap::new(); let _ = demo::math::divide(x, x); }} }}"
        );
        assert!(validate_llm_rust_ast(&valid_outside, &f, test_name).is_ok());

        let valid_inside = format!(
            "use proptest::prelude::*;\nproptest! {{ #[test] fn {test_name}(x in any::<i32>()) {{ use std::collections::BTreeMap; let _m: BTreeMap<i32, i32> = BTreeMap::new(); let _ = demo::math::divide(x, x); }} }}"
        );
        assert!(validate_llm_rust_ast(&valid_inside, &f, test_name).is_ok());
    }
}
