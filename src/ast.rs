use crate::model::{ChangedFunction, FnParam};
use anyhow::{Context, Result};
use quote::ToTokens;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Fields, FnArg, ImplItemFn, Item, ItemEnum, ItemFn, ItemImpl, ItemMod, ItemStruct,
    Meta, Pat, ReturnType, Signature, Type, Visibility,
};

/// Extracts all Rust functions in `source` whose line span intersects `changed_lines`.
pub fn extract_changed_functions(
    crate_name: Option<&str>,
    file_path: &str,
    source: &str,
    changed_lines: &BTreeSet<usize>,
) -> Result<Vec<ChangedFunction>> {
    let syntax = syn::parse_file(source)
        .with_context(|| format!("failed to parse Rust file `{file_path}` with `syn`"))?;

    let lines: Vec<&str> = source.lines().collect();
    let base_module_path = module_path_from_file(file_path);
    let type_info = collect_file_type_info(&syntax.items);

    let mut visitor = FnVisitor {
        crate_name: crate_name.map(ToOwned::to_owned),
        file_path: file_path.to_string(),
        lines: &lines,
        changed_lines,
        module_path: base_module_path,
        enclosing_mods_public: true,
        impl_type: None,
        type_info: &type_info,
        results: Vec::new(),
    };
    visitor.visit_file(&syntax);

    Ok(visitor.results)
}

#[derive(Debug, Default, Clone)]
struct TypeDefaultInfo {
    has_default: bool,
    unit_variants: Vec<String>,
}

fn collect_file_type_info(items: &[Item]) -> HashMap<String, TypeDefaultInfo> {
    let mut map: HashMap<String, TypeDefaultInfo> = HashMap::new();
    collect_items_type_info(items, &mut map);
    map
}

fn collect_items_type_info(items: &[Item], map: &mut HashMap<String, TypeDefaultInfo>) {
    for item in items {
        match item {
            Item::Struct(ItemStruct { attrs, ident, .. }) => {
                let entry = map.entry(ident.to_string()).or_default();
                if derives_default(attrs) {
                    entry.has_default = true;
                }
            }
            Item::Enum(ItemEnum {
                attrs,
                ident,
                variants,
                ..
            }) => {
                let entry = map.entry(ident.to_string()).or_default();
                if derives_default(attrs) {
                    entry.has_default = true;
                }
                for v in variants {
                    if matches!(v.fields, Fields::Unit) {
                        entry.unit_variants.push(v.ident.to_string());
                    }
                }
            }
            Item::Impl(ItemImpl {
                trait_: Some((_, trait_path, _)),
                self_ty,
                ..
            }) => {
                if trait_path
                    .segments
                    .last()
                    .is_some_and(|s| s.ident == "Default")
                    && let Type::Path(tp) = self_ty.as_ref()
                    && let Some(seg) = tp.path.segments.last()
                {
                    map.entry(seg.ident.to_string()).or_default().has_default = true;
                }
            }
            Item::Mod(ItemMod {
                content: Some((_, mod_items)),
                ..
            }) => {
                collect_items_type_info(mod_items, map);
            }
            _ => {}
        }
    }
}

fn derives_default(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("derive") {
            return false;
        }
        let mut found = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("Default") {
                found = true;
            }
            Ok(())
        });
        if !found && let Meta::List(list) = &attr.meta {
            return list
                .tokens
                .to_string()
                .split(',')
                .any(|p| p.trim() == "Default");
        }
        found
    })
}

/// Derives a crate-relative module path from a file path such as `src/net/codec.rs`.
pub fn module_path_from_file(file_path: &str) -> Vec<String> {
    let normalized = file_path.replace('\\', "/");
    let rel = if let Some((_, after_src)) = normalized.rsplit_once("/src/") {
        after_src
    } else if let Some(after_src) = normalized.strip_prefix("src/") {
        after_src
    } else {
        return Vec::new();
    };

    let path = Path::new(rel);
    let mut parts: Vec<String> = path
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| c.as_os_str().to_str().map(ToOwned::to_owned))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        && !matches!(stem, "lib" | "main" | "mod")
    {
        parts.push(stem.to_string());
    }

    parts
}

struct FnVisitor<'a> {
    crate_name: Option<String>,
    file_path: String,
    lines: &'a [&'a str],
    changed_lines: &'a BTreeSet<usize>,
    module_path: Vec<String>,
    enclosing_mods_public: bool,
    impl_type: Option<String>,
    type_info: &'a HashMap<String, TypeDefaultInfo>,
    results: Vec<ChangedFunction>,
}

impl<'a> FnVisitor<'a> {
    fn record_fn(
        &mut self,
        attrs: &[Attribute],
        vis: &Visibility,
        sig: &Signature,
        span: proc_macro2::Span,
    ) {
        if has_test_attr(attrs) || has_cfg_test_attr(attrs) {
            return;
        }

        let start_line = span.start().line;
        let end_line = span.end().line;
        let touches_fn = self
            .changed_lines
            .iter()
            .any(|&line| line >= start_line && line <= end_line);
        if !touches_fn {
            return;
        }

        let name = sig.ident.to_string();
        let mut path_segments = Vec::new();
        if let Some(crate_name) = &self.crate_name {
            path_segments.push(crate_name.replace('-', "_"));
        }
        path_segments.extend(self.module_path.iter().cloned());
        if let Some(ty) = &self.impl_type {
            path_segments.push(ty.clone());
        }
        path_segments.push(name.clone());

        let qualified_path = path_segments.join("::");
        let is_pub = self.enclosing_mods_public && matches!(vis, Visibility::Public(_));
        let params = extract_params(sig);
        let return_type = extract_return_type(&sig.output);
        let signature = format_signature(vis, sig);
        let source = slice_lines(self.lines, start_line, end_line);

        let (impl_has_default, impl_unit_variants) = self
            .impl_type
            .as_deref()
            .and_then(|ty| self.type_info.get(ty))
            .map(|info| (Some(info.has_default), info.unit_variants.clone()))
            .unwrap_or((None, Vec::new()));

        self.results.push(ChangedFunction {
            name,
            qualified_path,
            module_path: self.module_path.clone(),
            impl_type: self.impl_type.clone(),
            is_pub,
            is_async: sig.asyncness.is_some(),
            is_unsafe: sig.unsafety.is_some(),
            has_generics: !sig.generics.params.is_empty(),
            file_path: self.file_path.clone(),
            start_line,
            end_line,
            signature,
            params,
            return_type,
            impl_has_default,
            impl_unit_variants,
            source,
        });
    }
}

impl<'ast, 'a> Visit<'ast> for FnVisitor<'a> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if has_cfg_test_attr(&node.attrs) {
            return;
        }
        let prev_pub = self.enclosing_mods_public;
        self.enclosing_mods_public = prev_pub && matches!(node.vis, Visibility::Public(_));
        self.module_path.push(node.ident.to_string());
        visit::visit_item_mod(self, node);
        self.module_path.pop();
        self.enclosing_mods_public = prev_pub;
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if has_cfg_test_attr(&node.attrs) || node.trait_.is_some() {
            // Skip trait impls for direct call resolution in MVP; free fns & inherent impls only.
            return;
        }
        let prev = self.impl_type.take();
        self.impl_type = Some(compact_tokens(&node.self_ty));
        visit::visit_item_impl(self, node);
        self.impl_type = prev;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        self.record_fn(&node.attrs, &node.vis, &node.sig, node.span());
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        self.record_fn(&node.attrs, &node.vis, &node.sig, node.span());
    }
}

fn has_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || attr
                .path()
                .segments
                .last()
                .is_some_and(|seg| seg.ident == "test")
    })
}

fn has_cfg_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let mut is_test = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("test") {
                is_test = true;
            }
            Ok(())
        });
        is_test
    })
}

fn extract_params(sig: &Signature) -> Vec<FnParam> {
    sig.inputs
        .iter()
        .enumerate()
        .map(|(idx, arg)| match arg {
            FnArg::Receiver(recv) => FnParam {
                name: "self".to_string(),
                ty: compact_tokens(recv),
            },
            FnArg::Typed(pat_ty) => {
                let name = match pat_ty.pat.as_ref() {
                    Pat::Ident(ident) => ident.ident.to_string(),
                    _ => format!("arg{idx}"),
                };
                FnParam {
                    name,
                    ty: compact_tokens(&pat_ty.ty),
                }
            }
        })
        .collect()
}

fn extract_return_type(output: &ReturnType) -> Option<String> {
    match output {
        ReturnType::Default => None,
        ReturnType::Type(_, ty) => Some(compact_tokens(ty)),
    }
}

fn format_signature(vis: &Visibility, sig: &Signature) -> String {
    let vis_str = compact_tokens(vis);
    let sig_str = compact_tokens(sig);
    if vis_str.is_empty() {
        sig_str
    } else {
        format!("{vis_str} {sig_str}")
    }
}

pub(crate) fn compact_tokens<T: ToTokens>(node: &T) -> String {
    let raw = node.to_token_stream().to_string();
    // Clean up common token spacing artifacts for readable signatures/types.
    raw.replace(" :: ", "::")
        .replace(" ,", ",")
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(" < ", "<")
        .replace(" >", ">")
        .replace(" : ", ": ")
        .replace("& ", "&")
        .replace(" ;", ";")
        .trim()
        .to_string()
}

fn slice_lines(lines: &[&str], start_line: usize, end_line: usize) -> String {
    if start_line == 0 || lines.is_empty() {
        return String::new();
    }
    let start_idx = start_line.saturating_sub(1).min(lines.len());
    let end_idx = end_line.min(lines.len());
    if start_idx >= end_idx {
        return String::new();
    }
    lines[start_idx..end_idx].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_only_functions_overlapping_changed_lines() {
        let src = r#"
pub fn untouched(x: i32) -> i32 {
    x + 1
}

pub mod math {
    pub fn divide(a: i32, b: i32) -> i32 {
        a / b
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn it_works() {
        assert_eq!(1, 1);
    }
}
"#;
        let changed = BTreeSet::from([8usize, 15usize]);
        let funcs =
            extract_changed_functions(Some("demo-crate"), "src/lib.rs", src, &changed).unwrap();

        assert_eq!(funcs.len(), 1);
        let f = &funcs[0];
        assert_eq!(f.name, "divide");
        assert_eq!(f.qualified_path, "demo_crate::math::divide");
        assert_eq!(f.module_path, vec!["math"]);
        assert!(f.is_pub);
        assert_eq!(f.params.len(), 2);
        assert_eq!(f.params[0].name, "a");
        assert_eq!(f.params[0].ty, "i32");
        assert_eq!(f.return_type.as_deref(), Some("i32"));
    }

    #[test]
    fn derives_module_path_from_file_layout() {
        assert_eq!(module_path_from_file("src/lib.rs"), Vec::<String>::new());
        assert_eq!(module_path_from_file("src/main.rs"), Vec::<String>::new());
        assert_eq!(module_path_from_file("src/math.rs"), vec!["math"]);
        assert_eq!(
            module_path_from_file("crates/core/src/net/codec.rs"),
            vec!["net", "codec"]
        );
        assert_eq!(module_path_from_file("src/net/mod.rs"), vec!["net"]);
    }

    #[test]
    fn pub_fn_in_private_mod_is_not_marked_public() {
        let src = r#"
mod internal {
    pub fn helper(x: i32) -> i32 {
        x + 1
    }
}
"#;
        let changed = BTreeSet::from([4usize]);
        let funcs = extract_changed_functions(Some("demo"), "src/lib.rs", src, &changed).unwrap();
        assert_eq!(funcs.len(), 1);
        assert!(!funcs[0].is_pub);
    }

    #[test]
    fn extracts_inherent_impl_associated_fns_and_methods_and_skips_trait_impls() {
        let src = r#"
pub struct Counter {
    pub value: i32,
}

impl Counter {
    pub fn new(value: i32) -> Self {
        Self { value }
    }

    pub fn add(&self, delta: i32) -> i32 {
        self.value + delta
    }

    pub fn bump(&mut self, delta: i32) {
        self.value += delta;
    }
}

impl Default for Counter {
    fn default() -> Self {
        Self { value: 0 }
    }
}
"#;
        let changed = BTreeSet::from([7usize, 11usize, 15usize, 21usize]);
        let funcs = extract_changed_functions(Some("demo"), "src/lib.rs", src, &changed).unwrap();

        assert_eq!(funcs.len(), 3);
        assert_eq!(funcs[0].name, "new");
        assert_eq!(funcs[0].qualified_path, "demo::Counter::new");
        assert_eq!(funcs[0].impl_type.as_deref(), Some("Counter"));
        assert_eq!(funcs[0].params.len(), 1);
        assert_eq!(funcs[0].params[0].name, "value");

        assert_eq!(funcs[1].name, "add");
        assert_eq!(funcs[1].qualified_path, "demo::Counter::add");
        assert_eq!(funcs[1].impl_type.as_deref(), Some("Counter"));
        assert_eq!(funcs[1].params[0].name, "self");
        assert_eq!(funcs[1].params[0].ty, "&self");
        assert_eq!(funcs[1].params[1].name, "delta");
        assert_eq!(funcs[1].impl_has_default, Some(true));
        assert!(funcs[1].impl_unit_variants.is_empty());

        assert_eq!(funcs[2].name, "bump");
        assert_eq!(funcs[2].params[0].ty, "&mut self");
    }

    #[test]
    fn detects_default_derive_explicit_impl_and_unit_enum_variants() {
        let src = r#"
#[derive(Debug, Default)]
pub struct WithDefault;

impl WithDefault {
    pub fn f(&self) -> i32 { 1 }
}

pub enum Level {
    Low,
    High,
}

impl Level {
    pub fn code(&self) -> u8 { 0 }
}
"#;
        let changed = BTreeSet::from([6usize, 15usize]);
        let funcs = extract_changed_functions(Some("demo"), "src/lib.rs", src, &changed).unwrap();
        assert_eq!(funcs.len(), 2);
        assert_eq!(funcs[0].impl_has_default, Some(true));
        assert_eq!(funcs[1].impl_has_default, Some(false));
        assert_eq!(funcs[1].impl_unit_variants, vec!["Low", "High"]);
    }

    #[test]
    fn extracts_generic_functions_with_signature_and_params() {
        let src = r#"
pub fn first<T: Clone>(items: &[T]) -> Option<T> {
    items.first().cloned()
}
"#;
        let changed = BTreeSet::from([3usize]);
        let funcs = extract_changed_functions(Some("demo"), "src/lib.rs", src, &changed).unwrap();

        assert_eq!(funcs.len(), 1);
        let f = &funcs[0];
        assert!(f.has_generics);
        assert_eq!(f.qualified_path, "demo::first");
        assert_eq!(f.params.len(), 1);
        assert_eq!(f.params[0].name, "items");
        assert_eq!(f.params[0].ty, "&[T]");
        assert_eq!(f.return_type.as_deref(), Some("Option<T>"));
        assert!(f.signature.contains("<T: Clone>"));
    }
}
