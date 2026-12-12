//! Typed account mutation policy and the scopes allowed to implement it.
//!
//! Compiler forbids protect production crates outside the defining/lifecycle tree.
//! The independent raw scan also checks unexpanded macros and included source of
//! any extension. Only literal, reviewed allowances and explicit test-only code
//! and non-lowering warnings attributes are omitted; failure to parse never
//! exempts text. Comments/strings can fail.
//! External procedural macros that emit allowances are an accepted residual in
//! defining/lifecycle scopes: their implementation is outside this workspace.
//! Production Clippy forbids protect the other crates. Identifier-pasting
//! dependencies require a separate review.
//! The source set is git-tracked workspace files, excluding target and .git.
//! Source-input tripwires walk every root exempt from compiler forbid: the three
//! defining libraries, daemon library and synthetic account fixture example.
//! Descendants without their own forbid receive the same checks. Other trees
//! inherit forbid through includes,
//! macros, paths and function-local modules; an allowance fails Clippy E0453.
//! Unprotected crate roots allow only modules, imports and cfg compile_error
//! literals. Daemon modules except account_changes carry the forbid marker.
//! Literal module/include inputs in scoped code must resolve into the source
//! set, including ordinary out-of-line modules and raw module names. Child
//! lookup follows each input's origin: ordinary modules own a subdirectory;
//! explicit paths and includes use their file's directory. Expression includes
//! are parsed as expressions. Opaque module declarations require review.
//! Opaque macro/statement
//! includes accept valid items or expressions without expansion; opaque module
//! path attributes require review because their owning directory is unknown.
//! Indirect module paths,
//! all local procedural macros and nonmember local dependencies fail.
//! Every workspace macro definition outside test-only code requires an exact
//! file/name/definition-hash review, regardless of its body or lint inheritance.
//! A reviewed macro still cannot bring another file into an allowance scope.
//! This guard stops ordinary account changes outside the lifecycle wrapper. It
//! is not a sandbox against deliberately constructed evasion beyond these
//! tripwires, such as source generated outside reviewed build scripts or by
//! external tooling.
#![cfg(test)]
#![allow(clippy::expect_used)]
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};
use syn::{Attribute, ItemMod, Meta, spanned::Spanned};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .into()
}

#[test]
fn every_account_mutation_is_disallowed() {
    let config = include_str!("../../../clippy.toml");
    let document: toml_edit::DocumentMut = config.parse().expect("valid Clippy TOML");
    let entries = document["disallowed-methods"]
        .as_array()
        .expect("disallowed methods array");
    let actual: BTreeSet<_> = entries
        .iter()
        .map(|entry| {
            let table = entry.as_inline_table().expect("method entry with reason");
            assert!(
                !table
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .expect("reason")
                    .trim()
                    .is_empty()
            );
            table
                .get("path")
                .and_then(|v| v.as_str())
                .expect("method path")
                .to_owned()
        })
        .collect();
    let required: BTreeSet<_> = include_str!("fixtures/account_mutation_methods.txt")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        actual, required,
        "account mutation policy changed; lifecycle participation review is required"
    );
    let paths: BTreeSet<_> = include_str!("fixtures/account_mutation_lint_paths.txt")
        .lines()
        .collect();
    assert_eq!(
        MUTATION_LINTS.iter().copied().collect::<BTreeSet<_>>(),
        paths,
        "compiler aliases of the mutation lint require lifecycle review"
    );
}

fn path_name(path: &syn::Path) -> Option<String> {
    if path.segments.len() != 1 {
        return None;
    }
    path.segments
        .first()
        .map(|part| part.ident.to_string().trim_start_matches("r#").to_owned())
}

const MUTATION_LINTS: &[&str] = &[
    "all",
    "clippy::all",
    "clippy::disallowed_method",
    "clippy::disallowed_methods",
    "clippy::style",
    "clippy_all",
    "clippy_style",
    "disallowed_methods",
    "style",
    "warnings",
];

fn is_mutation_lint(path: &syn::Path, level: &str) -> bool {
    let name = path
        .segments
        .iter()
        .map(|part| part.ident.to_string().trim_start_matches("r#").to_owned())
        .collect::<Vec<_>>()
        .join("::");
    match level {
        "allow" | "expect" => MUTATION_LINTS.contains(&name.as_str()),
        // This overrides the gate's -D warnings while retaining a warning.
        "warn" => name == "warnings",
        _ => false,
    }
}

// Parse cfg syntax without evaluating it. Only a single bare `test` flag
// grants an exemption; Boolean, compound and comma forms remain production.
struct CfgPredicate {
    exact_test: bool,
}

impl syn::parse::Parse for CfgPredicate {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        use syn::ext::IdentExt;
        let name = input.call(syn::Ident::parse_any)?;
        let mut exact_test = name == "test" || name == "r#test";
        if input.peek(syn::Token![=]) {
            input.parse::<syn::Token![=]>()?;
            input.parse::<syn::LitStr>()?;
            exact_test = false;
        } else if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            let nested = content.parse_terminated(Self::parse, syn::Token![,])?;
            let kind = name.to_string();
            match kind.trim_start_matches("r#") {
                "all" | "any" => {}
                "not" if nested.len() == 1 => {}
                _ => return Err(syn::Error::new(name.span(), "unsupported cfg predicate")),
            }
            exact_test = false;
        }
        Ok(Self { exact_test })
    }
}

struct CfgArguments {
    exact_test: bool,
}

impl syn::parse::Parse for CfgArguments {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let predicate: CfgPredicate = input.parse()?;
        let comma = input.parse::<Option<syn::Token![,]>>()?.is_some();
        Ok(Self {
            exact_test: predicate.exact_test && !comma,
        })
    }
}

struct ConditionalAttributes {
    predicate: proc_macro2::Span,
    exact_test: bool,
    attributes: syn::punctuated::Punctuated<Meta, syn::Token![,]>,
}

impl syn::parse::Parse for ConditionalAttributes {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let start = input.span();
        let predicate = input.parse::<CfgPredicate>()?;
        let comma = input.parse::<syn::Token![,]>()?;
        let attributes =
            input.parse_terminated(<Meta as syn::parse::Parse>::parse, syn::Token![,])?;
        if attributes.is_empty() {
            return Err(input.error("cfg_attr needs an attribute"));
        }
        Ok(Self {
            predicate: start.join(comma.span).unwrap_or(start),
            exact_test: predicate.exact_test,
            attributes,
        })
    }
}

fn conditional_error(meta: &Meta, error: syn::Error) -> String {
    format!(
        "line {}: {}: {error}; restructure as #[cfg(test)] for test-only code, or use a supported cfg predicate and add a review row for production code",
        meta.span().start().line,
        meta.path().to_token_stream(),
    )
}

fn conditional_attributes(meta: &Meta) -> Result<Option<ConditionalAttributes>, String> {
    match path_name(meta.path()).as_deref() {
        Some("cfg") => {
            if let Meta::List(list) = meta {
                list.parse_args::<CfgArguments>()
                    .map_err(|error| conditional_error(meta, error))?;
            } else {
                return Err(format!(
                    "line {}: cfg: expected a predicate; restructure as #[cfg(test)]",
                    meta.span().start().line
                ));
            }
            Ok(None)
        }
        Some("cfg_attr") => {
            let Meta::List(list) = meta else {
                return Err(format!(
                    "line {}: cfg_attr: expected a predicate and attribute; restructure as #[cfg(test)]",
                    meta.span().start().line
                ));
            };
            let args = list
                .parse_args::<ConditionalAttributes>()
                .map_err(|error| conditional_error(meta, error))?;
            for attribute in &args.attributes {
                conditional_attributes(attribute)?;
            }
            Ok(Some(args))
        }
        _ => Ok(None),
    }
}

struct Allowance {
    lint: proc_macro2::Span,
    has_reason: bool,
}

fn mutation_allowances(meta: &Meta, found: &mut Vec<Allowance>) -> syn::Result<()> {
    let Some(kind) = path_name(meta.path()) else {
        return Ok(());
    };
    if kind == "cfg_attr" {
        for nested in meta
            .require_list()?
            .parse_args::<ConditionalAttributes>()?
            .attributes
        {
            mutation_allowances(&nested, found)?;
        }
    } else if matches!(kind.as_str(), "allow" | "expect" | "warn") {
        let args = meta.require_list()?.parse_args_with(
            syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
        )?;
        let has_reason = args.iter().any(|arg| {
            matches!(arg, Meta::NameValue(value) if path_name(&value.path).as_deref() == Some("reason"))
        });
        for arg in args {
            if let Meta::Path(path) = arg
                && is_mutation_lint(&path, &kind)
            {
                found.push(Allowance {
                    lint: path.span(),
                    has_reason,
                });
            }
        }
    }
    Ok(())
}

fn suppresses_mutation(meta: &Meta) -> bool {
    let mut found = Vec::new();
    mutation_allowances(meta, &mut found).is_ok() && !found.is_empty()
}

fn contains_suppression(tokens: TokenStream) -> bool {
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        if matches!(&token, TokenTree::Punct(mark) if mark.as_char() == '#') {
            if matches!(tokens.peek(), Some(TokenTree::Punct(mark)) if mark.as_char() == '!') {
                tokens.next();
            }
            if matches!(tokens.peek(), Some(TokenTree::Group(group))
                if group.delimiter() == proc_macro2::Delimiter::Bracket
                    && syn::parse2::<Meta>(group.stream()).is_ok_and(|meta| suppresses_mutation(&meta)))
            {
                return true;
            }
        }
        if matches!(token, TokenTree::Group(group) if contains_suppression(group.stream())) {
            return true;
        }
    }
    false
}

fn test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        path_name(attr.path()).as_deref() == Some("cfg")
            && attr
                .parse_args::<CfgArguments>()
                .is_ok_and(|args| args.exact_test)
    })
}

fn macro_test_only(attrs: &[Attribute]) -> bool {
    test_only(attrs)
}

fn item_attributes(item: &syn::Item) -> &[Attribute] {
    match item {
        syn::Item::Const(i) => &i.attrs,
        syn::Item::Enum(i) => &i.attrs,
        syn::Item::ExternCrate(i) => &i.attrs,
        syn::Item::Fn(i) => &i.attrs,
        syn::Item::ForeignMod(i) => &i.attrs,
        syn::Item::Impl(i) => &i.attrs,
        syn::Item::Macro(i) => &i.attrs,
        syn::Item::Mod(i) => &i.attrs,
        syn::Item::Static(i) => &i.attrs,
        syn::Item::Struct(i) => &i.attrs,
        syn::Item::Trait(i) => &i.attrs,
        syn::Item::TraitAlias(i) => &i.attrs,
        syn::Item::Type(i) => &i.attrs,
        syn::Item::Union(i) => &i.attrs,
        syn::Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn source_hash(source: &str) -> String {
    format!("{:x}", Sha256::digest(source.as_bytes()))
}

struct Policy<'a> {
    file: &'a Path,
    source: &'a str,
    allows: &'a mut BTreeSet<String>,
    errors: &'a mut Vec<String>,
    approved: Option<&'a BTreeSet<String>>,
}

impl Policy<'_> {
    fn visit_file(&mut self, file: &syn::File) {
        let mut tests = MacroTestCode::default();
        tests.visit_file(file);
        if !tests.errors.is_empty() {
            self.errors.extend(
                tests
                    .errors
                    .into_iter()
                    .map(|error| format!("{}: {error}", self.file.display())),
            );
            return;
        }
        if test_only(&file.attrs) {
            return;
        }
        let mut visitor = AllowanceVisitor {
            policy: self,
            item: None,
            scope: None,
            used_test_root: false,
            tests: &tests.spans,
        };
        for attr in &file.attrs {
            visitor.visit_attribute(attr);
        }
        for item in &file.items {
            visitor.item = Some(item);
            visitor.visit_item(item);
        }
    }
}

struct AllowanceVisitor<'a, 'src> {
    policy: &'a mut Policy<'src>,
    // Hash the outermost item, but check file inputs in the item carrying
    // the allowance. An inline module's other items are siblings, not inputs.
    item: Option<&'a syn::Item>,
    scope: Option<proc_macro2::Span>,
    used_test_root: bool,
    tests: &'a [proc_macro2::Span],
}

// These five inner attributes still require exact review rows. Only the
// test build can inherit their allowance through a module declaration.
const TEST_ALLOWANCE_ROOTS: &[&str] = &[
    "crates/haider-accounts/src/lib.rs",
    "crates/haider-core/src/lib.rs",
    "crates/haider-daemon/src/lib.rs",
    "crates/haider-provider/src/lib.rs",
    "crates/haider-store/src/lib.rs",
];

fn test_root_allowance(file: &str, attr: &Attribute, lint: &str) -> bool {
    lint == "clippy::disallowed_methods"
        && TEST_ALLOWANCE_ROOTS.contains(&file)
        && matches!(attr.style, syn::AttrStyle::Inner(_))
        && attr.path().is_ident("cfg_attr")
        && attr
            .parse_args::<ConditionalAttributes>()
            .is_ok_and(|args| {
                args.exact_test
                    && args.attributes.len() == 1
                    && args.attributes[0].path().is_ident("allow")
            })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileScope {
    Allowance,
    Transcriber,
    MacroArgument,
}

fn inline_module(after_mod: &[TokenTree]) -> bool {
    let body = match after_mod {
        [TokenTree::Ident(_), body, ..] => body,
        [dollar, TokenTree::Ident(_), body, ..] if punct(Some(dollar), '$') => body,
        // A repeated name is safe only when the repetition cannot also
        // supply a semicolon. Keep the explicit inline body requirement.
        [
            dollar,
            TokenTree::Group(names),
            TokenTree::Punct(op),
            body,
            ..,
        ] if punct(Some(dollar), '$')
            && matches!(op.as_char(), '?' | '*' | '+')
            && matches!(&names.stream().into_iter().collect::<Vec<_>>()[..],
                    [var, TokenTree::Ident(_)] if punct(Some(var), '$')) =>
        {
            body
        }
        _ => return false,
    };
    matches!(body, TokenTree::Group(group) if group.delimiter() == proc_macro2::Delimiter::Brace)
}

// Inspect both sides of macro substitution. A name can be supplied separately
// from its bang or semicolon, including through repetition or another macro.
// Only an explicit inline module body proves that no child file is needed.
fn file_input(stream: TokenStream, scope: FileScope) -> Option<(usize, String, String)> {
    let mut module_path = None;
    let tokens: Vec<_> = stream.into_iter().collect();
    for (i, token) in tokens.iter().enumerate() {
        if let TokenTree::Group(group) = token {
            if scope != FileScope::Allowance
                && group.delimiter() == proc_macro2::Delimiter::Bracket
                && has_path_assignment(group.stream())
            {
                return Some((
                    group.span().start().line,
                    "#[path = …]".into(),
                    "the module file".into(),
                ));
            }
            // A macro can discard a brace group supplied as an argument.
            let nested = if i > 0 && punct(tokens.get(i - 1), '!') {
                FileScope::MacroArgument
            } else {
                scope
            };
            if let Some(input) = file_input(group.stream(), nested) {
                return Some(input);
            }
            if group.delimiter() == proc_macro2::Delimiter::Bracket
                && let Ok(meta) = syn::parse2::<syn::MetaNameValue>(group.stream())
                && path_name(&meta.path).as_deref() == Some("path")
                && let syn::Expr::Lit(literal) = meta.value
                && let syn::Lit::Str(path) = literal.lit
            {
                module_path = Some(path.value());
            }
        }
        let Some(name) = token_name(token) else {
            continue;
        };
        let line = token.span().start().line;
        if name == "mod" {
            let path = module_path.take();
            if scope != FileScope::MacroArgument && inline_module(&tokens[i + 1..]) {
                continue;
            }
            let variable = punct(tokens.get(i + 1), '$');
            let index = i + 1 + usize::from(variable);
            let Some(child) = tokens.get(index).and_then(token_name) else {
                return Some((line, "mod".into(), "the module file".into()));
            };
            let prefix = if variable { "$" } else { "" };
            return Some((
                line,
                format!("mod {prefix}{child};"),
                path.unwrap_or_else(|| format!("{child}.rs or {child}/mod.rs")),
            ));
        }
        if matches!(name.as_str(), "include" | "include_str") {
            let path = match tokens.get(i + 2) {
                Some(TokenTree::Group(args)) => syn::parse2::<syn::LitStr>(args.stream()).ok(),
                _ => None,
            };
            return Some((
                line,
                format!("{name}!"),
                path.map_or_else(|| "the included file".into(), |path| path.value()),
            ));
        }
    }
    None
}

impl AllowanceVisitor<'_, '_> {
    fn test_only(&self, span: proc_macro2::Span) -> bool {
        let start = span.byte_range().start;
        self.tests
            .iter()
            .any(|test| test.byte_range().contains(&start))
    }

    fn item_label(&self) -> String {
        match self.item {
            None => "crate".into(),
            Some(syn::Item::Fn(item)) => format!("fn {}", item.sig.ident),
            Some(syn::Item::Mod(item)) => format!("mod {}", item.ident),
            Some(syn::Item::Impl(item)) => {
                format!("impl at line {}", item.impl_token.span.start().line)
            }
            Some(syn::Item::Trait(item)) => format!("trait {}", item.ident),
            Some(syn::Item::Struct(item)) => format!("struct {}", item.ident),
            Some(syn::Item::Enum(item)) => format!("enum {}", item.ident),
            Some(syn::Item::Const(item)) => format!("const {}", item.ident),
            Some(syn::Item::Static(item)) => format!("static {}", item.ident),
            Some(item) => format!("item at line {}", item.span().start().line),
        }
    }

    fn check_scope(&mut self, file: &str, attr: &Attribute) -> Result<(), &'static str> {
        let source = self.policy.source;
        let scope = self.scope.map_or(0..source.len(), |span| span.byte_range());
        let attribute = attr.span().byte_range();
        let invalid = "invalid allowance scope; restructure inline in the same file";
        if scope.start > attribute.start || scope.end < attribute.end {
            return Err(invalid);
        }
        let text = source.get(scope).ok_or(invalid)?;
        let tokens = text.parse().map_err(|_| invalid)?;
        if let Some((line, input, target)) = file_input(tokens, FileScope::Allowance) {
            // The token stream starts on line one of the scope.
            let line = self
                .scope
                .map_or(line, |span| span.start().line.saturating_sub(1) + line);
            self.policy.errors.push(format!(
                "{file}:{line}: {input} in allowance scope at line {}: keep code in the same file; restructure inline, or move the allowance onto the items in {target}",
                attr.span().start().line
            ));
        }
        Ok(())
    }

    fn review(&mut self, attr: &Attribute, allowances: Vec<Allowance>) -> Result<(), &'static str> {
        let file = self
            .policy
            .file
            .to_str()
            .ok_or("rename the file using UTF-8")?;
        if file.contains(['|', '\r', '\n']) || self.policy.file.components().any(|component| {
            matches!(component, std::path::Component::Normal(name) if name.to_string_lossy().contains('\\'))
        }) {
            return Err("allowance review key separator in path; rename the file using native path separators");
        }
        let file = file.replace('\\', "/");
        let source = self.policy.source;
        let owner = self
            .item
            .map_or(0..source.len(), |item| item.span().byte_range());
        let attribute = attr.span().byte_range();
        let invalid = "invalid allowance source span; restructure the item and add a review row";
        if attribute.is_empty() || attribute.start < owner.start || attribute.end > owner.end {
            return Err(invalid);
        }
        let item_hash = source_hash(source.get(owner.clone()).ok_or(invalid)?);
        let attr_hash = source_hash(source.get(attribute.clone()).ok_or(invalid)?);
        let test_root = match allowances.as_slice() {
            [one] if self.item.is_none() && !self.used_test_root => {
                let lint = source.get(one.lint.byte_range()).ok_or(invalid)?;
                test_root_allowance(&file, attr, lint)
            }
            _ => false,
        };
        if test_root {
            self.used_test_root = true;
        } else {
            self.check_scope(&file, attr)?;
        }
        let attr_offset = attribute.start - owner.start;
        for allowance in allowances {
            let lint = allowance.lint.byte_range();
            if lint.is_empty() || lint.start < attribute.start || lint.end > attribute.end {
                return Err(invalid);
            }
            let offset = lint.start - owner.start;
            let key = format!("{file}|{item_hash}|{attr_offset}|{attr_hash}|{offset}");
            let line = allowance.lint.start().line;
            if !allowance.has_reason {
                self.policy.errors.push(format!(
                    "{file}:{line}: allowance: add a reason and a review row for {key}"
                ));
            }
            if self
                .policy
                .approved
                .is_some_and(|approved| !approved.contains(&key))
            {
                self.policy.errors.push(format!(
                    "re-review required: {file}:{line} {}: allowance {}: add a review row for {key}",
                    self.item_label(), attr.path().to_token_stream()
                ));
            }
            if !self.policy.allows.insert(key.clone()) {
                self.policy.errors.push(format!(
                    "{file}:{line}: ambiguous allowance review: one review row matches multiple allowances: {key}; make the enclosing items distinct"
                ));
            }
        }
        Ok(())
    }
}

impl<'ast> Visit<'ast> for AllowanceVisitor<'_, '_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let parent = self.scope.replace(item.span());
        visit::visit_item(self, item);
        self.scope = parent;
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let parent = self.scope.replace(item.span());
        visit::visit_impl_item(self, item);
        self.scope = parent;
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        let parent = self.scope.replace(item.span());
        visit::visit_trait_item(self, item);
        self.scope = parent;
    }

    fn visit_macro(&mut self, item: &'ast syn::Macro) {
        if !self.test_only(item.path.span()) && contains_suppression(item.tokens.clone()) {
            self.policy.errors.push(format!(
                "{}:{}: allowance in macro {}: add a review row after restructuring as an item attribute",
                self.policy.file.display(), item.span().start().line, item.path.to_token_stream()
            ));
        }
        visit::visit_macro(self, item);
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if self.test_only(attr.pound_token.span) {
            return;
        }
        let mut allowances = Vec::new();
        if let Err(error) = mutation_allowances(&attr.meta, &mut allowances) {
            self.policy.errors.push(format!(
                "{}:{}: invalid allowance {}: {error}; restructure and add a review row",
                self.policy.file.display(),
                attr.span().start().line,
                attr.path().to_token_stream()
            ));
        } else if !allowances.is_empty()
            && let Err(error) = self.review(attr, allowances)
        {
            self.policy.errors.push(format!(
                "{}:{}: {error}",
                self.policy.file.display(),
                attr.span().start().line
            ));
        }
        visit::visit_attribute(self, attr);
    }
}

fn allowance_review_rows(text: &str) -> Result<BTreeSet<String>, String> {
    let mut rows = BTreeSet::new();
    let digest = |hash: &str| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    for (index, row) in text.lines().enumerate() {
        let fields = row.split('|').collect::<Vec<_>>();
        if !matches!(fields.as_slice(), [file, item, attr_offset, attr, lint_offset]
            if !file.is_empty() && digest(item) && digest(attr) &&
            matches!((attr_offset.parse::<usize>(), lint_offset.parse::<usize>()), (Ok(start), Ok(lint)) if start < lint))
        {
            return Err(format!(
                "allowance review row {}: invalid source hash or byte offset; regenerate the review row",
                index + 1
            ));
        }
        if !rows.insert(row.to_owned()) {
            return Err(format!(
                "allowance review row {}: duplicate review row; keep exactly one review row per allowance",
                index + 1
            ));
        }
    }
    Ok(rows)
}

fn validate_allowance_reviews(
    actual: &BTreeSet<String>,
    approved: &BTreeSet<String>,
) -> Result<(), String> {
    if let Some(row) = actual.difference(approved).next() {
        return Err(format!("unmatched allowance: add a review row for {row}"));
    }
    if let Some(row) = approved.difference(actual).next() {
        return Err(format!(
            "stale allowance review row: {row}; remove it or re-review the enclosing item"
        ));
    }
    Ok(())
}

struct SourceSet {
    root: PathBuf,
    files: Vec<PathBuf>,
    canonical: BTreeSet<PathBuf>,
    macro_reviews: String,
}

impl SourceSet {
    fn tracked(root: &Path) -> Self {
        let root = root.canonicalize().expect("workspace root");
        let output = std::process::Command::new("git")
            .args(["ls-files", "-z", "--cached"])
            .current_dir(&root)
            .output()
            .expect("git source set");
        assert!(output.status.success(), "git source set failed");
        let mut files = Vec::new();
        let mut canonical = BTreeSet::new();
        for name in output.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let file = PathBuf::from(std::str::from_utf8(name).expect("UTF-8 source path"));
            if file
                .components()
                .any(|c| c.as_os_str() == ".git" || c.as_os_str() == "target")
            {
                continue;
            }
            let full = root.join(&file);
            let resolved = full.canonicalize().expect("tracked source exists");
            assert!(
                resolved.starts_with(&root) && resolved == full && full.is_file(),
                "tracked source symlink or external file requires review: {}",
                file.display()
            );
            canonical.insert(resolved);
            files.push(file);
        }
        Self {
            root,
            files,
            canonical,
            macro_reviews: include_str!("fixtures/account_mutation_macro_reviews.txt").into(),
        }
    }

    fn resolve(&self, directory: &Path, literal: &syn::LitStr) -> Option<PathBuf> {
        // Absolute spellings are unnecessary for portable workspace sources.
        let path = PathBuf::from(literal.value());
        if path.is_absolute() {
            return None;
        }
        let path = directory.join(path).canonicalize().ok()?;
        self.canonical.contains(&path).then_some(path)
    }
}

fn source_set() -> &'static SourceSet {
    static SOURCES: std::sync::OnceLock<SourceSet> = std::sync::OnceLock::new();
    SOURCES.get_or_init(|| SourceSet::tracked(&root()))
}

// Source text has the same policy on LF and Windows CRLF checkouts.
fn data_digest(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if line.ends_with(b"\r\n") {
            digest.update(&line[..line.len() - 2]);
            digest.update(b"\n");
        } else {
            digest.update(line);
        }
    }
    format!("{:x}", digest.finalize())
}

// This is data, never an allowance scope. Validate its grammar before omitting
// it from the raw walk: rows cannot contain Rust attributes or macro bodies.
fn reviewed_data_inputs() -> BTreeSet<&'static str> {
    let mut rows = BTreeSet::new();
    for line in include_str!("fixtures/account_mutation_benign_data.txt").lines() {
        let (path, hash) = line.split_once('|').expect("data path and digest");
        assert!(
            !path.is_empty()
                && path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b)),
            "invalid data path: {path}"
        );
        assert!(
            Path::new(path)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "data path must stay in the workspace"
        );
        assert!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid data digest"
        );
        assert!(root().join(path).is_file(), "data file missing: {path}");
        assert!(rows.insert(line), "duplicate data input: {path}");
    }
    rows
}

#[test]
fn mutation_lint_suppressions_are_confined_to_reviewed_scopes() -> Result<(), String> {
    let approved = allowance_review_rows(include_str!("fixtures/account_mutation_allows.txt"))?;
    let files = &source_set().files;
    let data_inputs = reviewed_data_inputs();
    let mut actual = BTreeSet::new();
    let mut unreviewed = Vec::new();
    for path in files {
        if path == Path::new("crates/haider-verify/tests/fixtures/account_mutation_benign_data.txt")
        {
            continue;
        }
        let bytes = fs::read(root().join(path)).map_err(|error| {
            format!(
                "{}: cannot read source for allowance review: {error}",
                path.display()
            )
        })?;
        let loaded = match load_source(&bytes) {
            Ok(source) => source,
            Err(error) if path.extension().is_some_and(|ext| ext == "rs") => {
                unreviewed.push(format!("{}: guard fails closed: {error}", path.display()));
                continue;
            }
            Err(_) => LoadedSource {
                text: String::from_utf8_lossy(&bytes).into_owned(),
                shebang: false,
            },
        };
        let source = loaded.text;
        let key = format!(
            "{}|{}",
            path.to_string_lossy().replace('\\', "/"),
            data_digest(&bytes)
        );
        // Exact source digests admit existing prose/field names. Any edit revokes
        // this exemption; all other policy tokens are still checked.
        let reviewed_data = data_inputs.contains(key.as_str());
        let raw = if reviewed_data {
            source.replace("warnings", "")
        } else {
            source.to_string()
        };
        let literal_suppression = source
            .parse::<TokenStream>()
            .is_ok_and(contains_suppression);
        if !literal_suppression
            && !raw_single_tokens(&raw)
            && (reviewed_data || !raw_group_alias(&raw))
        {
            continue;
        }
        let remaining = match production_text(&source, true) {
            Ok(remaining) => remaining,
            Err(error) if path.extension().is_some_and(|ext| ext == "rs") => {
                unreviewed.push(format!("{}: guard fails closed: {error}", path.display()));
                continue;
            }
            // Non-Rust tracked data gets the complete raw scan, with no syntax
            // exemptions. Code loaded from it is parsed by the input guard.
            Err(_) => source.to_string(),
        };
        let remaining = if reviewed_data {
            remaining.replace("warnings", "")
        } else {
            remaining
        };
        if path != Path::new("crates/haider-verify/tests/fixtures/account_mutation_lint_paths.txt")
            && (raw_single_tokens(&remaining) || (!reviewed_data && raw_group_alias(&remaining)))
        {
            let line = remaining
                .lines()
                .position(raw_policy_tokens)
                .map_or(1, |line| line + 1);
            unreviewed.push(format!(
                "{}:{line}: allowance policy text: add a review row or restructure as #[cfg(test)]",
                path.display()
            ));
        }
        // Every built-in lowering attribute has one of these literal heads,
        // including raw identifiers. Lint aliases need not contain "clippy".
        if !["allow", "expect", "warn"]
            .iter()
            .any(|head| source.contains(head))
        {
            continue;
        }
        let Ok(ast) = syn::parse_file(&source) else {
            continue;
        };
        // Only explicit cfg(test) can exempt an allowance. Test directories and
        // module reachability do not prevent production include/path imports.
        Policy {
            file: path,
            source: &source,
            allows: &mut actual,
            errors: &mut unreviewed,
            approved: Some(&approved),
        }
        .visit_file(&ast);
    }
    if !unreviewed.is_empty() {
        return Err(unreviewed.join("\n"));
    }
    validate_allowance_reviews(&actual, &approved)
}

#[test]
fn suppression_parser_recognizes_attribute_forms_and_ignores_comments() {
    let mut positive_rows = 0;
    for lint in include_str!("fixtures/account_mutation_lint_paths.txt").lines() {
        let raw = lint
            .split("::")
            .map(|part| format!("r#{part}"))
            .collect::<Vec<_>>()
            .join("::");
        for level in ["allow", "expect", "r#allow", "r#expect"] {
            for path in [lint, raw.as_str()] {
                let source = format!("#[{level}({path}, reason = \"fixture\")] fn f() {{}}");
                let ast = syn::parse_file(&source).expect("compiler alias fixture");
                let mut allows = BTreeSet::new();
                Policy {
                    file: Path::new("fixture.rs"),
                    source: &source,
                    allows: &mut allows,
                    errors: &mut Vec::new(),
                    approved: None,
                }
                .visit_file(&ast);
                assert_eq!(
                    allows.len(),
                    1,
                    "suppression spelling must require approval: {source}"
                );
                positive_rows += 1;
            }
        }
    }
    println!("SUPPRESSION-PATH-CONTROLS rows={positive_rows} wrong=0");
    let source = "#[allow(clippy::disallowed_methods, reason = \"fixture\")] fn f() {}";
    let ast = syn::parse_file(source).expect("Windows path fixture");
    let mut allows = BTreeSet::new();
    let native_path = if cfg!(windows) {
        Path::new(r"vendor\crossterm\src\lib.rs")
    } else {
        Path::new("vendor/crossterm/src/lib.rs")
    };
    Policy {
        file: native_path,
        source,
        allows: &mut allows,
        errors: &mut Vec::new(),
        approved: None,
    }
    .visit_file(&ast);
    assert_eq!(allows.len(), 1);
    assert!(
        allows
            .first()
            .expect("review row")
            .starts_with("vendor/crossterm/src/lib.rs|"),
        "approval keys must be identical on Windows and Unix"
    );

    let source = "#![allow(clippy::disallowed_methods, reason = \"fixture\")] fn f() {}";
    let ast = syn::parse_file(source).expect("production helper in a test directory");
    for path in [
        "crates/demo/tests/helper.rs",
        "crates/demo/src/tests/helper.rs",
    ] {
        let mut allows = BTreeSet::new();
        Policy {
            file: Path::new(path),
            source,
            allows: &mut allows,
            errors: &mut Vec::new(),
            approved: None,
        }
        .visit_file(&ast);
        assert_eq!(allows.len(), 1, "a test path does not make code test-only");
    }

    for source in [
        "#[allow(clippy::disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#[expect (clippy :: disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#[allow(clippy::r#disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#[expect(clippy::r#disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#![allow(clippy::disallowed_methods, reason = \"fixture\")]",
        "#[allow(warnings, reason = \"fixture\")] fn f() {}",
        "#[warn(warnings, reason = \"fixture\")] fn f() {}",
        "#[r#warn(r#warnings, reason = \"fixture\")] fn f() {}",
        "#[expect(warnings, reason = \"fixture\")] fn f() {}",
        "#![allow(clippy::all, reason = \"fixture\")]",
        "#[expect(clippy::all, reason = \"fixture\")] fn f() {}",
        "#[allow(clippy::style, reason = \"fixture\")] fn f() {}",
        "#[expect(clippy::style, reason = \"fixture\")] fn f() {}",
        "#[allow(clippy::r#all, reason = \"fixture\")] fn f() {}",
        "#[expect(clippy::r#style, reason = \"fixture\")] fn f() {}",
        "#[allow(r#warnings, reason = \"fixture\")] fn f() {}",
        "#[r#allow(clippy::disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#[r#expect(clippy::all, reason = \"fixture\")] fn f() {}",
        "#[allow(r#clippy::style, reason = \"fixture\")] fn f() {}",
    ] {
        let ast = syn::parse_file(source).expect("fixture");
        let mut allows = BTreeSet::new();
        Policy {
            file: Path::new("fixture.rs"),
            source,
            allows: &mut allows,
            errors: &mut Vec::new(),
            approved: None,
        }
        .visit_file(&ast);
        assert_eq!(
            allows.len(),
            1,
            "suppression spelling must require approval: {source}"
        );
    }
    for source in [
        "// #[allow(clippy::disallowed_methods)]\nfn f() { let _ = \"disallowed_methods\"; }",
        "#[cfg(test)] mod tests { #![allow(clippy::disallowed_methods)] } ",
        "#![cfg(test)]\n#![allow(clippy::disallowed_methods)]",
        "#[allow(clippy::pedantic)] fn f() {}",
        "#[allow(clippy::restriction)] fn f() {}",
        "#[warn(clippy::all)] fn f() {}",
        "#[warn(disallowed_methods)] fn f() {}",
        "#[warn(clippy::disallowed_method)] fn f() {}",
        "#[allow(clippy_pedantic)] fn f() {}",
        "#[allow(clippy_disallowed_methods)] fn f() {}",
        "#[allow(WARNINGS)] fn f() {}",
        "#[allow(clippy::ALL)] fn f() {}",
        "#[allow(CLIPPY_ALL)] fn f() {}",
        "#[deny(warnings)] fn f() {}",
        "#[r#cfg(r#test)] #[r#allow(clippy::all)] fn f() {}",
        "macro_rules! data { () => { [allow(warnings)] }; }",
    ] {
        let ast = syn::parse_file(source).expect("control");
        let mut allows = BTreeSet::new();
        Policy {
            file: Path::new("fixture.rs"),
            source,
            allows: &mut allows,
            errors: &mut Vec::new(),
            approved: None,
        }
        .visit_file(&ast);
        assert!(
            allows.is_empty(),
            "test-only suppression or comment is exempt: {source}"
        );
    }
    for source in [
        "macro_rules! bypass { () => { #[allow(clippy::disallowed_methods)] fn f() {} }; }",
        "macro_rules! bypass { () => { #[allow(warnings)] fn f() {} }; }",
        "macro_rules! bypass { () => { #[expect(clippy::all)] fn f() {} }; }",
        "macro_rules! bypass { () => { #[allow(clippy::style)] fn f() {} }; }",
        "macro_rules! bypass { () => { #[warn(warnings)] fn f() {} }; }",
        "macro_rules! bypass { () => { mod m { #![expect(clippy::all)] } }; }",
    ] {
        let ast = syn::parse_file(source).expect("macro fixture");
        let mut errors = Vec::new();
        Policy {
            file: Path::new("fixture.rs"),
            source,
            allows: &mut BTreeSet::new(),
            errors: &mut errors,
            approved: None,
        }
        .visit_file(&ast);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("fixture.rs:1: allowance in macro")
                    && error.contains("review row")),
            "a macro cannot hide an allowance: {errors:?}"
        );
    }
}

// Rust skips ordinary whitespace/comments after #! to distinguish an inner
// attribute from a shebang. Doc comments are tokens and are not skipped.
// This prefix check does not require the following body to be an item: code
// includes can also contain expressions. The body is parsed after normalization.
fn prefix_after_trivia(mut text: &str) -> &str {
    'trivia: loop {
        text = text.trim_start_matches(|ch: char| {
            matches!(
                ch,
                '\t' | '\n'
                    | '\u{000b}'
                    | '\u{000c}'
                    | '\r'
                    | ' '
                    | '\u{0085}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2028}'
                    | '\u{2029}'
            )
        });
        if text.starts_with("//")
            && (!text.starts_with("///") || text.starts_with("////"))
            && !text.starts_with("//!")
        {
            text = text.find('\n').map_or("", |index| &text[index + 1..]);
            continue;
        }
        if let Some(rest) = text.strip_prefix("/**/") {
            text = rest;
            continue;
        }
        if text.starts_with("/*")
            && (!text.starts_with("/**") || text.starts_with("/***"))
            && !text.starts_with("/*!")
        {
            let bytes = text.as_bytes();
            let mut depth = 1_usize;
            let mut index = 2;
            while index + 1 < bytes.len() {
                if bytes[index..].starts_with(b"/*") {
                    depth += 1;
                    index += 2;
                } else if bytes[index..].starts_with(b"*/") {
                    depth -= 1;
                    index += 2;
                    if depth == 0 {
                        text = &text[index..];
                        continue 'trivia;
                    }
                } else {
                    index += 1;
                }
            }
        }
        return text;
    }
}

// All parsers and token scanners consume this text. Removing the BOM and
// blanking the shebang keeps original line numbers; every position within the
// loaded text is a UTF-8 byte offset. CRLF normalization also preserves lines.
struct LoadedSource {
    text: String,
    shebang: bool,
}

fn load_source(bytes: &[u8]) -> Result<LoadedSource, String> {
    let source = std::str::from_utf8(bytes)
        .map_err(|error| format!("source loader: invalid UTF-8: {error}"))?;
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    // syn and proc_macro2 also accept a leading BOM. Do not let them consume
    // another one after rustc's single permitted prefix has been removed.
    if source.starts_with('\u{feff}') {
        return Err("source loader: repeated leading UTF-8 BOM at line 1".into());
    }
    let mut text = source.replace("\r\n", "\n");
    let shebang = text
        .strip_prefix("#!")
        .is_some_and(|after| !prefix_after_trivia(after).starts_with('['));
    if shebang {
        let end = text.find('\n').unwrap_or(text.len());
        text.replace_range(..end, &" ".repeat(end));
    }
    Ok(LoadedSource { text, shebang })
}

fn read_source(file: &Path) -> Result<LoadedSource, String> {
    let bytes = fs::read(file)
        .map_err(|error| format!("source loader: cannot read {}: {error}", file.display()))?;
    load_source(&bytes)
}

// proc_macro2 columns count characters; source slices use UTF-8 byte offsets.
fn source_byte_offset(source: &str, position: proc_macro2::LineColumn) -> Result<usize, String> {
    let line = position
        .line
        .checked_sub(1)
        .ok_or("span has no source line")?;
    let start = if line == 0 {
        0
    } else {
        source
            .match_indices('\n')
            .nth(line - 1)
            .map(|(index, _)| index + 1)
            .ok_or("span line is outside source")?
    };
    let text = source[start..]
        .split('\n')
        .next()
        .ok_or("missing source line")?;
    let column = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .nth(position.column)
        .ok_or("span column is outside source line")?;
    Ok(start + column)
}

fn remove_source_spans(source: &str, spans: Vec<proc_macro2::Span>) -> Result<String, String> {
    let mut bytes = source.as_bytes().to_vec();
    for span in spans {
        let start = source_byte_offset(source, span.start())?;
        let end = source_byte_offset(source, span.end())?;
        let region = bytes
            .get_mut(start..end)
            .ok_or("invalid source span range")?;
        for byte in region {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(bytes).map_err(|error| format!("source removal is not UTF-8: {error}"))
}

// Parsing identifies text safe to omit; detection still scans raw tokens.
fn production_text(source: &str, reviewed_allowances: bool) -> Result<String, String> {
    let loaded = load_source(source.as_bytes())?;
    let remaining = without_test_code_loaded(&loaded)?;
    let source = remaining.as_str();
    struct Exemptions {
        spans: Vec<proc_macro2::Span>,
        reviewed_allowances: bool,
    }
    impl<'ast> Visit<'ast> for Exemptions {
        fn visit_attribute(&mut self, attr: &'ast Attribute) {
            // These are real built-in attributes, not macro input. Their cfg
            // predicates cannot lower a lint; unexpanded cfg-shaped tokens
            // remain subject to the conservative raw scan.
            if path_name(attr.path()).as_deref() == Some("cfg") {
                self.spans.push(attr.span());
                return;
            }
            if let Ok(Some(args)) = conditional_attributes(&attr.meta) {
                self.spans.push(args.predicate);
            }
            // Built-in deny/forbid cannot lower warnings. This exemption only
            // visits real attributes, never attributes quoted in macro input.
            if matches!(path_name(attr.path()).as_deref(), Some("deny" | "forbid"))
                && let Meta::List(list) = &attr.meta
                && let Ok(args) = list.parse_args_with(
                    syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
                )
            {
                for arg in args {
                    if let Meta::Path(path) = arg
                        && is_mutation_lint(&path, "warn")
                    {
                        self.spans.push(path.span());
                    }
                }
            }
            let text = attr.meta.to_token_stream().to_string();
            if (self.reviewed_allowances && suppresses_mutation(&attr.meta))
                || text == "cfg_attr (not (test) , forbid (clippy :: disallowed_methods))"
            {
                self.spans.push(attr.span());
            }
        }
    }
    let ast = syn::parse_file(source)
        .map_err(|error| format!("production source parse failed: {error}"))?;
    // A crate explicitly disabled outside test has no production expansion.
    if test_only(&ast.attrs) {
        return Ok(String::new());
    }
    let mut exemptions = Exemptions {
        spans: Vec::new(),
        reviewed_allowances,
    };
    exemptions.visit_file(&ast);
    remove_source_spans(source, exemptions.spans)
}

fn raw_policy_tokens(source: &str) -> bool {
    raw_single_tokens(source) || raw_group_alias(source)
}

fn raw_single_tokens(source: &str) -> bool {
    let normalized = source.replace("r#", "");
    let words: Vec<_> = normalized
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .collect();
    words.iter().any(|w| {
        matches!(
            *w,
            "disallowed_methods"
                | "disallowed_method"
                | "clippy_all"
                | "clippy_style"
                | "warnings"
                | "concat_idents"
        )
    })
}

// Tokenization, never attribute parsing: macro metavariables, forwarded tokens
// and comments between path segments cannot hide a lint group. A macro can
// extract an identifier from call-like or path-like input, so punctuation never
// excuses a group name inside unexpanded macro tokens.
fn raw_group_alias(source: &str) -> bool {
    fn name(token: &TokenTree) -> Option<String> {
        if let TokenTree::Ident(id) = token {
            Some(id.to_string().trim_start_matches("r#").to_owned())
        } else {
            None
        }
    }
    fn walk(stream: TokenStream, in_macro: bool) -> bool {
        let tokens: Vec<_> = stream.into_iter().collect();
        for (i, token) in tokens.iter().enumerate() {
            if name(token).as_deref() == Some("clippy")
                && tokens
                    .get(i + 1)
                    .is_some_and(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ':'))
                && tokens
                    .get(i + 2)
                    .is_some_and(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ':'))
                && tokens
                    .get(i + 3)
                    .and_then(name)
                    .is_some_and(|s| matches!(s.as_str(), "all" | "style"))
            {
                return true;
            }
            if in_macro && name(token).is_some_and(|s| matches!(s.as_str(), "all" | "style")) {
                return true;
            }
            if let TokenTree::Group(g) = token {
                let invocation =
                    i > 0 && matches!(&tokens[i - 1], TokenTree::Punct(p) if p.as_char() == '!');
                let definition =
                    i > 1 && matches!(&tokens[i - 2], TokenTree::Punct(p) if p.as_char() == '!');
                let attribute =
                    i > 0 && matches!(&tokens[i - 1], TokenTree::Punct(p) if p.as_char() == '#');
                if walk(
                    g.stream(),
                    in_macro || invocation || definition || attribute,
                ) {
                    return true;
                }
            }
        }
        false
    }
    match source.parse::<TokenStream>() {
        Ok(stream) => {
            walk(stream, false)
                || source.contains("clippy::all")
                || source.contains("clippy::style")
        }
        Err(_) => source.contains("clippy") && (source.contains("all") || source.contains("style")),
    }
}

// Exercise source-input tripwires directly in this historical regression;
// production input checks run only in the unprotected module trees below.
fn unreviewed_includes(source: &str, file: &Path) -> bool {
    !inspect_source_inputs(source_set(), &root().join(file), source)
        .errors
        .is_empty()
}

#[test]
fn raw_scan_covers_generated_and_included_allowances() {
    let mut rows = 0;
    for lint in [
        "clippy::disallowed_methods",
        "clippy::r#disallowed_methods",
        "clippy::all",
        "r#clippy::r#style",
        "clippy /* trivia */ :: all",
        "clippy_all",
        "clippy_style",
        "clippy::disallowed_method",
        "warnings",
    ] {
        for level in ["allow", "expect", "r#allow", "r#expect", "warn"] {
            for source in [
                format!(
                    "macro_rules! m {{ ($level:ident) => {{ #[$level({lint})] fn f() {{}} }} }} m!({level});"
                ),
                format!(
                    "macro_rules! m {{ ($attr:meta) => {{ #[$attr] fn f() {{}} }} }} m!({level}({lint}));"
                ),
                format!(
                    "macro_rules! m {{ ($(#[$attrs:meta])*) => {{ $(#[$attrs])* fn f() {{}} }} }} m!(#[{level}({lint})]);"
                ),
                format!(
                    "macro_rules! a {{ ($($t:tt)*) => {{ b!($($t)*); }} }} a!({level}({lint}));"
                ),
                format!(
                    "macro_rules! m {{ ($level:ident) => {{ #[cfg_attr(unix, $level({lint}))] fn f() {{}} }} }} m!({level});"
                ),
                format!("#[{level}({lint})] fn included() {{}}"),
            ] {
                assert!(
                    raw_policy_tokens(
                        &production_text(&source, false).expect("valid policy fixture")
                    ),
                    "raw source escaped: {source}"
                );
                rows += 1;
            }
        }
    }
    for group in ["all", "style"] {
        for level in ["allow", "expect", "r#allow", "r#expect", "warn"] {
            for source in [
                format!(
                    "macro_rules! m {{ ($level:ident, $group:ident()) => {{ #[$level(clippy::$group)] fn f() {{}} }} }} m!({level}, {group}());"
                ),
                format!(
                    "macro_rules! m {{ ($level:ident, .$group:ident) => {{ #[$level(clippy::$group)] fn f() {{}} }} }} m!({level}, .{group});"
                ),
                format!(
                    "macro_rules! m {{ ($level:ident, ::$group:ident) => {{ #[$level(clippy::$group)] fn f() {{}} }} }} m!({level}, ::{group});"
                ),
                format!(
                    "macro_rules! m {{ ($level:ident, $cfg:ident($group:ident($($t:tt)*))) => {{ #[$level(clippy::$group)] fn f() {{}} }} }} m!({level}, cfg({group}(unix)));"
                ),
            ] {
                assert!(
                    raw_policy_tokens(
                        &production_text(&source, false).expect("valid policy fixture")
                    ),
                    "constructed lint group escaped: {source}"
                );
                rows += 1;
            }
        }
    }
    for source in [
        "macro_rules! m { ($attr:meta) => { #[$attr] fn f() {} } } m!(doc = \"forwarded\");",
        "macro_rules! m { ($(#[$a:meta])*) => { $(#[$a])* struct S; } } m!(#[derive(Clone)] #[cfg(unix)]);",
        "#[cfg(test)] mod t { #![allow(clippy::disallowed_methods)] }",
        "#[allow(clippy::pedantic)] fn f() {}",
        "#[warn(unused_variables)] fn f() {}",
        "#[deny(warnings)] fn f() {}",
        "#[forbid(warnings)] fn f() {}",
        "macro_rules! m { ($attr:meta) => { #[$attr] fn f() {} } } m!(cfg(any(unix, not(test))));",
        "#[cfg(all(unix, not(test)))] fn f() {}",
        "#[cfg_attr(all(unix, not(test)), allow(clippy::needless_return))] fn f() {}",
    ] {
        assert!(
            !raw_policy_tokens(&production_text(source, false).expect("valid policy fixture")),
            "negative control rejected: {source}"
        );
    }
    for source in [
        "include!(concat!(env!(\"OUT_DIR\"), \"/helper.rs\"));",
        "include!(\"/tmp/helper.inc\");",
        "include!(\"../../../../outside.inc\");",
        "use std::include as hidden;",
    ] {
        assert!(
            unreviewed_includes(source, Path::new("crates/haider-verify/tests/helper.rs")),
            "uncheckable include: {source}"
        );
    }
    assert!(!unreviewed_includes(
        "include!(\"../../../clippy.toml\");",
        Path::new("crates/haider-verify/tests/helper.rs")
    ));
    println!("RAW-POLICY rows={rows} controls=10 wrong=0");
    println!("RAW-INCLUDE controls=5 wrong=0");
    assert_eq!(
        data_digest(b"source\ntext\n"),
        data_digest(b"source\r\ntext\r\n")
    );
    assert_ne!(
        data_digest(b"source\ntext\n"),
        data_digest(b"changed\ntext\n")
    );
    println!("DATA-LF controls=2 wrong=0");
}

// Cargo discovers implicit members and custom crate roots; do not guess paths.
fn workspace_metadata(directory: &Path) -> serde_json::Value {
    let output = std::process::Command::new("cargo")
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--all-features",
            "--format-version=1",
        ])
        .current_dir(directory)
        .output()
        .expect("Cargo workspace metadata");
    assert!(
        output.status.success(),
        "Cargo metadata: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("metadata JSON")
}

fn workspace_packages() -> Vec<serde_json::Value> {
    let metadata = workspace_metadata(&root());
    let members: BTreeSet<_> = metadata["workspace_members"]
        .as_array()
        .expect("members")
        .iter()
        .map(|v| v.as_str().expect("member ID"))
        .collect();
    assert!(
        local_package_violations(&metadata).is_empty(),
        "unreviewed local crates: {:?}",
        local_package_violations(&metadata)
    );
    metadata["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .filter(|p| members.contains(p["id"].as_str().expect("package ID")))
        .cloned()
        .collect()
}

// Exempt exact reviewed roots, never whole Cargo packages. Every exemption is
// also a source-walk root, including the fixture's reviewed main allowance.
const EXEMPT_ROOTS: &[&str] = &[
    "crates/haider-accounts/src/lib.rs",
    "crates/haider-core/src/lib.rs",
    "crates/haider-store/src/lib.rs",
    "crates/haider-daemon/src/lib.rs",
    "crates/haider-daemon/examples/limit_wait_accounts.rs",
];

fn exempt_roots(directory: &Path) -> BTreeSet<PathBuf> {
    EXEMPT_ROOTS
        .iter()
        .map(|path| directory.join(path))
        .collect()
}

const FORBID_MARKER: &str = "cfg_attr (not (test) , forbid (clippy :: disallowed_methods))";

fn has_forbid(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| a.meta.to_token_stream().to_string() == FORBID_MARKER)
}

// Defining crates need allowances in their implementations. Their modules are
// checked by the source tripwires; the daemon permits only account_changes to
// lack an inherited forbid in production.
fn root_item_errors(ast: &syn::File, daemon: bool) -> Vec<String> {
    let mut errors = Vec::new();
    for item in &ast.items {
        match item {
            syn::Item::Mod(module) => {
                if daemon && module.ident != "account_changes" && !has_forbid(&module.attrs) {
                    errors.push(format!("daemon module lacks forbid: {}", module.ident));
                }
            }
            syn::Item::Use(_) => {}
            syn::Item::Macro(item)
                if item.mac.path.is_ident("compile_error")
                    && item.attrs.iter().any(|a| a.path().is_ident("cfg"))
                    && syn::parse2::<syn::LitStr>(item.mac.tokens.clone()).is_ok() => {}
            _ => errors.push(format!(
                "crate root item requires a module: {}",
                item.to_token_stream()
            )),
        }
    }
    errors
}

#[test]
fn compiler_forbids_cover_workspace_roots_and_daemon_modules() {
    let reviewed_roots = exempt_roots(&root());
    let mut targets = BTreeSet::new();
    for package in workspace_packages() {
        for target in package["targets"].as_array().expect("targets") {
            if target["kind"]
                .as_array()
                .expect("target kinds")
                .iter()
                .any(|kind| {
                    matches!(
                        kind.as_str(),
                        Some(
                            "bin"
                                | "lib"
                                | "rlib"
                                | "dylib"
                                | "staticlib"
                                | "cdylib"
                                | "proc-macro"
                                | "example"
                                | "custom-build"
                        )
                    )
                })
            {
                let path = PathBuf::from(target["src_path"].as_str().expect("crate root"));
                if !reviewed_roots.contains(&path) {
                    targets.insert(path);
                }
            }
        }
    }
    for path in &targets {
        assert!(
            path.starts_with(root()),
            "external workspace source needs review: {}",
            path.display()
        );
        let source = read_source(path).expect("source loader for crate root");
        let ast = syn::parse_file(&source.text).expect("Rust root");
        assert!(
            ast.attrs
                .iter()
                .any(|a| a.meta.to_token_stream().to_string() == FORBID_MARKER),
            "missing compiler forbid: {}",
            path.display()
        );
    }
    let roots = targets.len();
    for crate_name in ["accounts", "core", "store", "daemon"] {
        let path = root().join(format!("crates/haider-{crate_name}/src/lib.rs"));
        let ast = syn::parse_file(
            &read_source(&path)
                .expect("source loader for crate root")
                .text,
        )
        .expect("Rust root");
        let errors = root_item_errors(&ast, crate_name == "daemon");
        assert!(errors.is_empty(), "{}: {errors:?}", path.display());
    }
    println!("COMPILER-POLICY roots={roots} wrong=0");
}

#[test]
fn source_generators_and_identifier_pasting_require_review() {
    let mut actual = BTreeSet::new();
    for package in workspace_packages() {
        for target in package["targets"].as_array().expect("targets") {
            if !target["kind"]
                .as_array()
                .expect("target kinds")
                .iter()
                .any(|v| v == "custom-build")
            {
                continue;
            }
            let path = PathBuf::from(target["src_path"].as_str().expect("build script"));
            let key = path
                .strip_prefix(root())
                .expect("workspace build script")
                .to_string_lossy()
                .replace('\\', "/");
            let expected = match key.as_str() {
                "crates/haider-daemon/build.rs" => {
                    include_str!("../build-script-reviews/daemon.txt")
                }
                "crates/haider-android/build.rs" => {
                    include_str!("../build-script-reviews/android.txt")
                }
                _ => panic!("unreviewed source generator: {key}"),
            };
            assert_eq!(
                read_source(&path)
                    .expect("source loader for build script")
                    .text,
                load_source(expected.as_bytes())
                    .expect("source loader for reviewed build script")
                    .text,
                "build script changed; review included-source generation"
            );
            actual.insert(key);
        }
    }
    assert_eq!(actual.len(), 2, "build script inventory changed");
    let lock: toml_edit::DocumentMut = include_str!("../../../Cargo.lock")
        .parse()
        .expect("lockfile");
    for package in lock["package"].as_array_of_tables().expect("packages") {
        let name = package["name"].as_str().expect("package name");
        assert!(
            !["paste", "pastey", "paste-impl", "concat-idents"].contains(&name),
            "identifier-pasting dependency needs defining-crate review: {name}"
        );
    }
}

// Cargo package IDs identify renamed dependencies too. Registry and git crates
// retain the external procedural-macro residual; local crates do not.
fn local_package_violations(metadata: &serde_json::Value) -> Vec<String> {
    let members: BTreeSet<_> = metadata["workspace_members"]
        .as_array()
        .expect("members")
        .iter()
        .map(|v| v.as_str().expect("member ID"))
        .collect();
    let mut violations = Vec::new();
    for package in metadata["packages"].as_array().expect("packages") {
        if !package["source"].is_null() {
            continue;
        }
        let id = package["id"].as_str().expect("package ID");
        if !members.contains(id) {
            violations.push(format!("local dependency is not a workspace member: {id}"));
        }
        if package["targets"]
            .as_array()
            .expect("targets")
            .iter()
            .any(|t| {
                ["kind", "crate_types"].iter().any(|key| {
                    t[*key]
                        .as_array()
                        .is_some_and(|kinds| kinds.iter().any(|k| k == "proc-macro"))
                })
            })
        {
            violations.push(format!("local procedural macro requires review: {id}"));
        }
    }
    violations
}

fn token_name(token: &TokenTree) -> Option<String> {
    match token {
        TokenTree::Ident(id) => Some(id.to_string().trim_start_matches("r#").to_owned()),
        _ => None,
    }
}

fn has_path_assignment(tokens: TokenStream) -> bool {
    let tokens: Vec<_> = tokens.into_iter().collect();
    tokens.iter().enumerate().any(|(i, t)| {
        (token_name(t).as_deref() == Some("path")
            && matches!(tokens.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '='))
            || matches!(t, TokenTree::Group(g) if has_path_assignment(g.stream()))
    })
}

fn punct(token: Option<&TokenTree>, value: char) -> bool {
    matches!(token, Some(TokenTree::Punct(p)) if p.as_char() == value)
}

// Only parsed definitions may omit matcher tokens from input inspection.
// A macro argument can contain the same token spelling as a definition.
fn macro_definition_position(item: &syn::ItemMacro) -> Option<usize> {
    if item.ident.is_some() && path_name(&item.mac.path).as_deref() == Some("macro_rules") {
        Some(item.mac.path.span().byte_range().start)
    } else {
        None
    }
}

#[derive(Default)]
struct ParsedMacroDefinitions(BTreeSet<usize>);

impl<'ast> Visit<'ast> for ParsedMacroDefinitions {
    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if let Some(position) = macro_definition_position(item) {
            self.0.insert(position);
        }
    }
}

// Renaming an include in a use item can select another source input. A value
// cast with the same spelling is an expression, and selects no input.
fn include_import_aliases(
    stream: TokenStream,
    data: bool,
    definitions: &BTreeSet<usize>,
) -> Vec<proc_macro2::Span> {
    fn scan(
        stream: TokenStream,
        data: bool,
        inherited_import: bool,
        definitions: &BTreeSet<usize>,
        aliases: &mut Vec<proc_macro2::Span>,
    ) {
        let tokens: Vec<_> = stream.into_iter().collect();
        let mut importing = inherited_import;
        let mut index = 0;
        while index < tokens.len() {
            // A real definition's transcriber has a separate definition review.
            let position = tokens[index].span().byte_range().start;
            if definitions.contains(&position)
                && token_name(&tokens[index]).as_deref() == Some("macro_rules")
                && punct(tokens.get(index + 1), '!')
                && matches!(tokens.get(index + 3), Some(TokenTree::Group(_)))
            {
                index += 4;
                continue;
            }
            if punct(tokens.get(index), ';') {
                importing = false;
            }
            let starts_import = matches!(&tokens[index], TokenTree::Ident(name) if *name == "use")
                    // Precise opaque-type captures use `use<...>`, not a use item.
                    && !punct(tokens.get(index + 1), '<');
            importing |= starts_import;
            if importing
                && token_name(&tokens[index]).is_some_and(|name| {
                    matches!(name.as_str(), "include" | "include_str")
                        || (data && name == "include_bytes")
                })
                && tokens.get(index + 1).and_then(token_name).as_deref() == Some("as")
            {
                aliases.push(tokens[index].span());
            }
            if let TokenTree::Group(group) = &tokens[index] {
                scan(group.stream(), data, importing, definitions, aliases);
            }
            index += 1;
        }
    }
    let mut aliases = Vec::new();
    scan(stream, data, false, definitions, &mut aliases);
    aliases
}

fn reviewed_macro(set: &SourceSet, file: &Path, name: &str, hash: &str) -> bool {
    set.macro_reviews
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .any(|line| {
            let fields: Vec<_> = line.split('|').collect();
            fields.len() == 4
                && file == Path::new(fields[0])
                && name == fields[1]
                && hash == fields[2]
                && !fields[3].trim().is_empty()
        })
}

// Every definition needs review, independent of its body or lint inheritance.
// Scan tokens as well as parsed items so cfg and forwarded definitions are seen.
#[derive(Default)]
struct MacroDefinitions {
    errors: Vec<String>,
    reviewed: BTreeSet<String>,
    definitions: BTreeMap<(PathBuf, usize, usize), String>,
}

#[derive(Clone, Copy)]
struct MacroSource<'a> {
    file: &'a Path,
    text: &'a str,
}

// Check every arm of every definition, including unused and exported helpers.
// Thus every link in a chain of workspace calls is checked without resolving
// names or following cycles. Only the outer matcher is inert. Descend through
// all groups in the output, including any definitions it generates.
fn macro_file_input(body: &proc_macro2::Group) -> Option<(usize, String)> {
    use syn::parse::Parser;
    let parse = |input: syn::parse::ParseStream<'_>| {
        syn::punctuated::Punctuated::<_, syn::Token![;]>::parse_terminated_with(input, |arm| {
            arm.parse::<proc_macro2::Group>()?;
            arm.parse::<syn::Token![=>]>()?;
            arm.parse::<proc_macro2::Group>()
        })
    };
    match parse.parse2(body.stream()) {
        Ok(outputs) if !outputs.is_empty() => outputs.into_iter().find_map(|output| {
            file_input(output.stream(), FileScope::Transcriber)
                .map(|(line, input, _)| (line, input))
        }),
        _ => Some((body.span().start().line, "unsupported macro arm".into())),
    }
}

fn review_macro_definition(
    set: &SourceSet,
    source: MacroSource<'_>,
    tokens: &[TokenTree],
    index: usize,
    name: &str,
) -> MacroDefinitions {
    let mut review = MacroDefinitions::default();
    let file = source.file;
    let mut start = index;
    while start >= 2
        && matches!(&tokens[start - 1], TokenTree::Group(g)
            if g.delimiter() == proc_macro2::Delimiter::Bracket)
        && punct(tokens.get(start - 2), '#')
    {
        start -= 2;
    }
    let mut end = index + 3;
    let Some(TokenTree::Group(body)) = tokens.get(end) else {
        review.errors.push(format!(
            "{}:{}: missing body in macro definition {name}; restructure: write the code inline in a reviewed file",
            file.display(),
            tokens[index].span().start().line
        ));
        return review;
    };
    if let Some((line, input)) = macro_file_input(body) {
        review.errors.push(format!(
            "{}:{line}: {input} in macro definition {name} may bring a file in; restructure: write the code inline in a reviewed file",
            file.display()
        ));
    }
    if body.delimiter() != proc_macro2::Delimiter::Brace && punct(tokens.get(end + 1), ';') {
        end += 1;
    }
    let range = tokens[start].span().byte_range().start..tokens[end].span().byte_range().end;
    let Some(definition) = source.text.get(range).filter(|text| !text.is_empty()) else {
        review.errors.push(format!(
            "{}:{}: invalid source span for macro {name}; restructure and add an exact review row",
            file.display(),
            tokens[index].span().start().line
        ));
        return review;
    };
    let hash = source_hash(definition);
    let relative = file.strip_prefix(&set.root).unwrap_or(file);
    let key = format!(
        "{}|{name}|{hash}",
        relative.to_string_lossy().replace('\\', "/")
    );
    println!("MACRO-REVIEW {key}");
    let position = tokens[index].span().byte_range();
    review.definitions.insert(
        (file.to_path_buf(), position.start, position.end),
        key.clone(),
    );
    if !set.canonical.contains(file) || !reviewed_macro(set, relative, name, &hash) {
        review.errors.push(format!(
            "{}:{}: macro {name} requires review ({hash}); add an exact review row or restructure as #[cfg(test)]",
            file.display(),
            tokens[index].span().start().line
        ));
    } else {
        review.reviewed.insert(key);
    }
    review
}

impl MacroDefinitions {
    fn tokens(
        &mut self,
        set: &SourceSet,
        source: MacroSource<'_>,
        stream: TokenStream,
        inputs: &mut Vec<PathBuf>,
        input_directory: &Path,
        definitions: &BTreeSet<usize>,
    ) {
        if !include_import_aliases(stream.clone(), false, definitions).is_empty() {
            self.errors.push(format!(
                "{}: macro definition input include alias requires review",
                source.file.display()
            ));
        }
        self.tokens_inner(set, source, stream, inputs, input_directory, definitions);
    }

    fn tokens_inner(
        &mut self,
        set: &SourceSet,
        source: MacroSource<'_>,
        stream: TokenStream,
        inputs: &mut Vec<PathBuf>,
        input_directory: &Path,
        definitions: &BTreeSet<usize>,
    ) {
        let tokens: Vec<_> = stream.into_iter().collect();
        let mut i = 0;
        while i < tokens.len() {
            if token_name(&tokens[i]).as_deref() == Some("macro_rules")
                && punct(tokens.get(i + 1), '!')
                && let (Some(name), Some(TokenTree::Group(_))) =
                    (tokens.get(i + 2).and_then(token_name), tokens.get(i + 3))
            {
                let review = review_macro_definition(set, source, &tokens, i, &name);
                self.errors.extend(review.errors);
                self.reviewed.extend(review.reviewed);
                self.definitions.extend(review.definitions);
                // Only real definitions can omit their matcher tokens. Opaque
                // arguments may use the same spelling around forwarded code.
                let position = tokens[i].span().byte_range().start;
                if definitions.contains(&position) {
                    i += 4;
                    continue;
                }
            }
            if token_name(&tokens[i]).as_deref() == Some("include") && punct(tokens.get(i + 1), '!')
            {
                if let Some(TokenTree::Group(args)) = tokens.get(i + 2)
                    && let Ok(literal) = syn::parse2::<syn::LitStr>(args.stream())
                {
                    inputs.push(input_directory.join(literal.value()));
                } else {
                    self.errors.push(format!(
                        "{}: macro definition input requires a literal code include",
                        source.file.display()
                    ));
                }
            }
            if let TokenTree::Group(group) = &tokens[i] {
                self.tokens_inner(
                    set,
                    source,
                    group.stream(),
                    inputs,
                    input_directory,
                    definitions,
                );
            }
            i += 1;
        }
    }
}

// A source file's path attributes and its ordinary child modules have different
// origins. Cargo roots and explicit inputs own their directory; ordinary modules
// own the same-name child directory. Inline modules extend that known origin.
struct DefinitionInputs {
    file_directory: PathBuf,
    directory: PathBuf,
    inline: bool,
    opaque: bool,
    inputs: Vec<(PathBuf, PathBuf)>,
    test_inputs: Vec<(PathBuf, PathBuf)>,
    errors: Vec<String>,
}

impl DefinitionInputs {
    fn block_scope(&mut self, visit: impl FnOnce(&mut Self)) {
        let directory = self.directory.clone();
        if !self.inline {
            // A block consumes no deferred same-name source-file directory.
            self.directory = self.file_directory.clone();
        }
        visit(self);
        self.directory = directory;
    }
}

impl<'ast> Visit<'ast> for DefinitionInputs {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let start = self.inputs.len();
        visit::visit_item(self, item);
        if !self.opaque && macro_test_only(item_attributes(item)) {
            self.test_inputs.extend(self.inputs.drain(start..));
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        let start = self.inputs.len();
        visit::visit_impl_item_fn(self, item);
        if !self.opaque && macro_test_only(&item.attrs) {
            self.test_inputs.extend(self.inputs.drain(start..));
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.block_scope(|visitor| visit::visit_block(visitor, block));
    }

    fn visit_expr_macro(&mut self, expression: &'ast syn::ExprMacro) {
        self.block_scope(|visitor| visit::visit_expr_macro(visitor, expression));
    }
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if path_name(&mac.path).as_deref() == Some("macro_rules") {
            return;
        }
        if mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident.to_string().trim_start_matches("r#") == "include")
            && let Ok(literal) = syn::parse2::<syn::LitStr>(mac.tokens.clone())
        {
            let file = self.file_directory.join(literal.value());
            let directory = file.parent().expect("include parent").to_path_buf();
            self.inputs.push((file, directory));
        }
        // Forwarded arguments need not form a whole file or expression. Read
        // literal module items wherever they occur, including blocks with a
        // trailing expression. This reads syntax without expanding a macro.
        fn groups(visitor: &mut DefinitionInputs, stream: TokenStream) {
            use syn::parse::{Parser, discouraged::Speculative};
            let parser = |input: syn::parse::ParseStream<'_>| -> syn::Result<()> {
                while !input.is_empty() {
                    let item = input.fork();
                    if let Ok(parsed) = item.parse::<syn::Item>()
                        && !matches!(&parsed, syn::Item::Verbatim(_))
                    {
                        input.advance_to(&item);
                        let alternate = matches!(&parsed, syn::Item::Mod(_))
                            && !visitor.inline
                            && visitor.directory != visitor.file_directory;
                        if let syn::Item::Macro(item) = &parsed
                            && item.ident.is_some()
                            && path_name(&item.mac.path).as_deref() == Some("macro_rules")
                        {
                            groups(visitor, item.mac.tokens.clone());
                        } else {
                            visitor.visit_item(&parsed);
                        }
                        if alternate {
                            // An opaque module item may be forwarded as an
                            // item or inside a block; neither origin is guessed.
                            visitor.block_scope(|visitor| visitor.visit_item(&parsed));
                        }
                        continue;
                    }
                    let token: TokenTree = input.parse()?;
                    if let TokenTree::Group(group) = token {
                        groups(visitor, group.stream());
                    }
                }
                Ok(())
            };
            parser.parse2(stream).expect("token groups");
        }
        // Attributes inside macro arguments are tokens, not an item boundary.
        let opaque = self.opaque;
        self.opaque = true;
        groups(self, mac.tokens.clone());
        self.opaque = opaque;
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        fn paths(meta: &Meta, values: &mut Vec<String>, errors: &mut Vec<String>) {
            if path_name(meta.path()).as_deref() == Some("path") {
                if let Meta::NameValue(value) = meta
                    && let syn::Expr::Lit(value) = &value.value
                    && let syn::Lit::Str(literal) = &value.lit
                {
                    values.push(literal.value());
                } else {
                    errors.push("macro definition module input requires a literal path".into());
                }
            } else {
                match conditional_attributes(meta) {
                    Ok(Some(args)) => {
                        for attribute in &args.attributes {
                            paths(attribute, values, errors);
                        }
                    }
                    Err(error) => errors.push(error),
                    Ok(None) => {}
                }
            }
        }
        let mut selected = Vec::new();
        for attribute in &module.attrs {
            paths(&attribute.meta, &mut selected, &mut self.errors);
        }
        let direct = module
            .attrs
            .iter()
            .any(|attr| path_name(attr.path()).as_deref() == Some("path"));
        let path_directory = if self.inline {
            &self.directory
        } else {
            &self.file_directory
        };
        let selected: Vec<_> = selected
            .into_iter()
            .map(|value| path_directory.join(value))
            .collect();
        let name = module.ident.to_string();
        let name = name.trim_start_matches("r#");
        if let Some((_, items)) = &module.content {
            let directory = self.directory.clone();
            let inline = self.inline;
            let mut origins = selected;
            if !direct {
                // A conditional path also has the ordinary module alternative.
                origins.push(directory.join(name));
            }
            self.inline = true;
            for origin in origins {
                self.directory = origin;
                for item in items {
                    self.visit_item(item);
                }
            }
            self.directory = directory;
            self.inline = inline;
        } else {
            self.inputs.extend(selected.into_iter().map(|file| {
                let directory = file.parent().expect("path parent").to_path_buf();
                (file, directory)
            }));
            if !direct {
                self.inputs.extend(
                    [
                        self.directory.join(format!("{name}.rs")),
                        self.directory.join(name).join("mod.rs"),
                    ]
                    .into_iter()
                    .map(|file| {
                        let directory = ordinary_module_directory(&file);
                        (file, directory)
                    }),
                );
            }
        }
    }
}

#[derive(Default)]
struct MacroTestCode {
    spans: Vec<proc_macro2::Span>,
    errors: Vec<String>,
}

impl<'ast> Visit<'ast> for MacroTestCode {
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if let Err(error) = conditional_attributes(&attr.meta) {
            self.errors.push(error);
        }
    }

    fn visit_file(&mut self, file: &'ast syn::File) {
        if macro_test_only(&file.attrs) {
            self.spans.push(file.span());
        } else {
            visit::visit_file(self, file);
        }
    }
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if macro_test_only(item_attributes(item)) {
            self.spans.push(item.span());
        } else {
            visit::visit_item(self, item);
        }
    }
    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs = match item {
            syn::ImplItem::Const(i) => &i.attrs,
            syn::ImplItem::Fn(i) => &i.attrs,
            syn::ImplItem::Type(i) => &i.attrs,
            syn::ImplItem::Macro(i) => &i.attrs,
            _ => {
                visit::visit_impl_item(self, item);
                return;
            }
        };
        if macro_test_only(attrs) {
            self.spans.push(item.span());
        } else {
            visit::visit_impl_item(self, item);
        }
    }
    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        let attrs = match item {
            syn::TraitItem::Const(i) => &i.attrs,
            syn::TraitItem::Fn(i) => &i.attrs,
            syn::TraitItem::Type(i) => &i.attrs,
            syn::TraitItem::Macro(i) => &i.attrs,
            _ => {
                visit::visit_trait_item(self, item);
                return;
            }
        };
        if macro_test_only(attrs) {
            self.spans.push(item.span());
        } else {
            visit::visit_trait_item(self, item);
        }
    }
    fn visit_foreign_item(&mut self, item: &'ast syn::ForeignItem) {
        let attrs = match item {
            syn::ForeignItem::Fn(i) => &i.attrs,
            syn::ForeignItem::Static(i) => &i.attrs,
            syn::ForeignItem::Type(i) => &i.attrs,
            syn::ForeignItem::Macro(i) => &i.attrs,
            _ => {
                visit::visit_foreign_item(self, item);
                return;
            }
        };
        if macro_test_only(attrs) {
            self.spans.push(item.span());
        } else {
            visit::visit_foreign_item(self, item);
        }
    }
}

fn without_test_code(source: &str) -> Result<String, String> {
    let loaded = load_source(source.as_bytes())?;
    without_test_code_loaded(&loaded)
}

fn without_test_code_loaded(loaded: &LoadedSource) -> Result<String, String> {
    let source = loaded.text.as_str();
    let mut test = MacroTestCode::default();
    match syn::parse_file(source) {
        Ok(ast) => test.visit_file(&ast),
        Err(file_error) => match syn::parse_str::<syn::Expr>(source) {
            Ok(expression) => test.visit_expr(&expression),
            Err(expression_error) => {
                return Err(format!(
                    "source parse failed (items: {file_error}; expression: {expression_error})"
                ));
            }
        },
    }
    if !test.errors.is_empty() {
        return Err(test.errors.join("; "));
    }
    remove_source_spans(source, test.spans)
}

fn review_workspace_macro_definitions(set: &SourceSet) -> MacroDefinitions {
    let mut review = MacroDefinitions::default();
    let has_manifest = set.root.join("Cargo.toml").is_file();
    let mut configured_roots = BTreeSet::new();
    let mut production_roots = BTreeSet::new();
    let mut test_roots = BTreeSet::new();
    if has_manifest {
        let metadata = workspace_metadata(&set.root);
        let members: BTreeSet<_> = metadata["workspace_members"]
            .as_array()
            .expect("members")
            .iter()
            .map(|member| member.as_str().expect("member ID"))
            .collect();
        for package in metadata["packages"].as_array().expect("packages") {
            if members.contains(package["id"].as_str().expect("package ID")) {
                for target in package["targets"].as_array().expect("targets") {
                    let file = PathBuf::from(target["src_path"].as_str().expect("target root"));
                    configured_roots.insert(file.clone());
                    if target["kind"]
                        .as_array()
                        .expect("target kind")
                        .iter()
                        .any(|kind| matches!(kind.as_str(), Some("test" | "bench" | "example")))
                    {
                        test_roots.insert(file);
                    } else {
                        production_roots.insert(file);
                    }
                }
            }
        }
    }
    if !has_manifest {
        production_roots.extend(
            set.files
                .iter()
                .filter(|file| {
                    matches!(
                        file.file_name().and_then(|name| name.to_str()),
                        Some("lib.rs" | "main.rs")
                    )
                })
                .map(|file| set.root.join(file)),
        );
    }
    // Parsed cfg(test) module/include declarations establish a file boundary.
    // There is no macro invocation or alias analysis: production inputs below
    // always scan their definitions, irrespective of test declarations.
    let mut test_files = test_roots;
    for file in &set.files {
        if file
            .components()
            .any(|part| matches!(part.as_os_str().to_str(), Some("tests" | "benches")))
        {
            test_files.insert(set.root.join(file));
        }
        if file.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let file = set.root.join(file);
        let source = match read_source(&file) {
            Ok(source) => source,
            Err(error) => {
                review
                    .errors
                    .push(format!("{}: guard fails closed: {error}", file.display()));
                continue;
            }
        };
        let source = source.text;
        let ast = syn::parse_file(&source);
        let expression = if ast.is_err() {
            syn::parse_str::<syn::Expr>(&source).ok()
        } else {
            None
        };
        if ast.is_err() && expression.is_none() {
            review.errors.push(format!(
                "{}: guard fails closed: source parse failed: {}",
                file.display(),
                ast.err().expect("parse error")
            ));
            continue;
        }
        let mut inputs = DefinitionInputs {
            file_directory: file.parent().expect("source parent").into(),
            directory: if configured_roots.contains(&file)
                || (!has_manifest
                    && matches!(
                        file.file_name().and_then(|n| n.to_str()),
                        Some("lib.rs" | "main.rs")
                    )) {
                file.parent().expect("root parent").into()
            } else {
                ordinary_module_directory(&file)
            },
            inline: false,
            opaque: false,
            inputs: Vec::new(),
            test_inputs: Vec::new(),
            errors: Vec::new(),
        };
        if let Ok(ast) = &ast {
            inputs.visit_file(ast);
        } else if let Some(expression) = &expression {
            inputs.visit_expr(expression);
        }
        test_files.extend(
            inputs
                .test_inputs
                .into_iter()
                .filter_map(|(file, _)| file.canonicalize().ok()),
        );
    }
    let mut pending: Vec<_> = set
        .files
        .iter()
        .filter(|file| {
            file.extension().is_some_and(|ext| ext == "rs")
                && (!test_files.contains(&set.root.join(file))
                    || production_roots.contains(&set.root.join(file)))
        })
        .map(|file| {
            let file = set.root.join(file);
            let is_root = configured_roots.contains(&file)
                || (!has_manifest
                    && matches!(
                        file.file_name().and_then(|name| name.to_str()),
                        Some("lib.rs" | "main.rs")
                    ));
            let directory = is_root.then(|| file.parent().expect("root parent").to_path_buf());
            (file, directory)
        })
        .collect();
    // Cargo target roots can use any extension and always own their directory.
    pending.extend(
        configured_roots
            .into_iter()
            .filter(|file| !test_files.contains(file) || production_roots.contains(file))
            .map(|file| {
                let directory = file.parent().expect("target root parent").to_path_buf();
                (file, Some(directory))
            }),
    );
    let mut seen = BTreeSet::new();
    let mut scanned = BTreeSet::new();
    while let Some((file, directory)) = pending.pop() {
        let file_directory = file.parent().expect("source parent").to_path_buf();
        let file_directory = file_directory.canonicalize().unwrap_or(file_directory);
        let Ok(file) = file.canonicalize() else {
            continue;
        };
        let directory = directory.map(|path| path.canonicalize().unwrap_or(path));
        if !seen.insert((file.clone(), file_directory.clone(), directory.clone())) {
            continue;
        }
        let loaded = match read_source(&file) {
            Ok(source) => source,
            Err(error) => {
                review.errors.push(format!(
                    "{}: guard fails closed: source read failed: {error}",
                    file.display()
                ));
                continue;
            }
        };
        let source = match without_test_code_loaded(&loaded) {
            Ok(source) => source,
            Err(error) => {
                review
                    .errors
                    .push(format!("{}: guard fails closed: {error}", file.display()));
                continue;
            }
        };
        let source = source.as_str();
        let ast = syn::parse_file(source);
        let expression = if ast.is_err() {
            syn::parse_str::<syn::Expr>(source).ok()
        } else {
            None
        };
        let mut definitions = ParsedMacroDefinitions::default();
        if let Ok(ast) = &ast {
            definitions.visit_file(ast);
        } else if let Some(expression) = &expression {
            definitions.visit_expr(expression);
        }
        let tokens = match source.parse::<TokenStream>() {
            Ok(tokens) => tokens,
            Err(error) => {
                review.errors.push(format!(
                    "{}: guard fails closed: source tokenization failed: {error}",
                    file.display()
                ));
                continue;
            }
        };
        if ast.is_err() && expression.is_none() {
            review.errors.push(format!(
                "{}: guard fails closed: filtered source parse failed",
                file.display()
            ));
            continue;
        }
        if scanned.insert((file.clone(), file_directory.clone())) {
            let mut inputs = Vec::new();
            review.tokens(
                set,
                MacroSource {
                    file: &file,
                    text: &loaded.text,
                },
                tokens,
                &mut inputs,
                &file_directory,
                &definitions.0,
            );
            pending.extend(inputs.into_iter().map(|file| {
                let directory = file.parent().expect("include parent").to_path_buf();
                (file, Some(directory))
            }));
        }
        // All tracked production definitions are reviewed above. Follow child modules
        // only with a Cargo or reached-input origin, without guessing ownership
        // from the filename of an otherwise unconnected tracked source.
        let Some(directory) = directory else { continue };
        let mut visitor = DefinitionInputs {
            file_directory: file_directory.clone(),
            directory,
            inline: false,
            opaque: false,
            inputs: Vec::new(),
            test_inputs: Vec::new(),
            errors: Vec::new(),
        };
        if let Ok(ast) = ast {
            visitor.visit_file(&ast);
        } else if let Some(expression) = expression {
            visitor.visit_expr(&expression);
        }
        review.errors.extend(
            visitor
                .errors
                .into_iter()
                .map(|error| format!("{}: {error}", file.display())),
        );
        pending.extend(
            visitor
                .inputs
                .into_iter()
                .map(|(file, directory)| (file, Some(directory))),
        );
    }

    review
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum InputContext {
    Items,
    Expression,
    // Unexpanded macro arguments and statement includes can accept either.
    Opaque,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SourceInput {
    file: PathBuf,
    test_only: bool,
    context: InputContext,
    module_directory: PathBuf,
}

impl SourceInput {
    // Both #[path] and include! reset child-module lookup to the input's
    // directory. An ordinary foo.rs module instead looks below foo/.
    fn explicit(file: PathBuf, context: InputContext) -> Self {
        Self {
            module_directory: file.parent().expect("input parent").to_path_buf(),
            file,
            context,
            test_only: false,
        }
    }
}

fn ordinary_module_directory(file: &Path) -> PathBuf {
    let parent = file.parent().expect("module parent");
    if matches!(file.file_name().and_then(|n| n.to_str()), Some("mod.rs")) {
        parent.to_path_buf()
    } else {
        parent.join(file.file_stem().expect("module name"))
    }
}

fn include_position(mac: &syn::Macro) -> Option<usize> {
    let segment = mac.path.segments.last()?;
    if segment.ident.to_string().trim_start_matches("r#") != "include" {
        return None;
    }
    Some(segment.ident.span().byte_range().start)
}

struct SourceInputs<'a> {
    set: &'a SourceSet,
    file: &'a Path,
    module_directory: PathBuf,
    inline: bool,
    test_only_input: bool,
    testing: bool,
    inputs: Vec<SourceInput>,
    expression_includes: BTreeSet<usize>,
    item_includes: BTreeSet<usize>,
    definitions: BTreeSet<usize>,
    parsed_attributes: BTreeSet<usize>,
    parsed_modules: BTreeSet<usize>,
    protected: Vec<proc_macro2::Span>,
    test_code: Vec<proc_macro2::Span>,
    errors: Vec<String>,
    paths: usize,
    includes: usize,
    reviewed: BTreeSet<String>,
}

impl SourceInputs<'_> {
    fn input(&mut self, tokens: TokenStream, code: bool) {
        match syn::parse2::<syn::LitStr>(tokens).ok().and_then(|literal| {
            self.set
                .resolve(self.file.parent().expect("source parent"), &literal)
        }) {
            Some(path) if code => {
                let mut input = SourceInput::explicit(path, InputContext::Items);
                input.test_only = self.testing;
                self.inputs.push(input);
            }
            Some(_) => {}
            None => self
                .errors
                .push("input is not a literal tracked source path".into()),
        }
    }
    fn includes(&mut self, source: &str, stream: TokenStream) {
        for alias in include_import_aliases(stream.clone(), false, &self.definitions) {
            let position = alias.byte_range().start;
            if !self
                .protected
                .iter()
                .any(|span| span.byte_range().contains(&position))
            {
                self.errors.push("include alias requires review".into());
            }
        }
        let definitions = self.definitions.clone();
        self.includes_tokens(source, stream, &definitions);
    }

    fn includes_tokens(
        &mut self,
        source: &str,
        stream: TokenStream,
        definitions: &BTreeSet<usize>,
    ) {
        let tokens: Vec<_> = stream.into_iter().collect();
        let mut i = 0;
        while i < tokens.len() {
            let token = &tokens[i];
            let position = token.span().byte_range().start;
            if self
                .protected
                .iter()
                .any(|span| span.byte_range().contains(&position))
            {
                i += 1;
                continue;
            }
            if token_name(token).as_deref() == Some("macro_rules")
                && punct(tokens.get(i + 1), '!')
                && let (Some(name), Some(TokenTree::Group(_))) =
                    (tokens.get(i + 2).and_then(token_name), tokens.get(i + 3))
            {
                let test_only = self.test_only_input
                    || self
                        .test_code
                        .iter()
                        .any(|span| span.byte_range().contains(&position));
                if !test_only {
                    let review = review_macro_definition(
                        self.set,
                        MacroSource {
                            file: self.file,
                            text: source,
                        },
                        &tokens,
                        i,
                        &name,
                    );
                    self.errors.extend(review.errors);
                    self.reviewed.extend(review.reviewed);
                }
                // Parsed definitions have an exact review. The same text
                // in opaque arguments still needs its literal input checks.
                if definitions.contains(&position) {
                    i += 4;
                    continue;
                }
            }
            if punct(Some(token), '#')
                && let Some(TokenTree::Group(group)) = tokens.get(i + 1)
                && group.delimiter() == proc_macro2::Delimiter::Bracket
                && has_path_assignment(group.stream())
            {
                use syn::parse::Parser;
                let attribute: TokenStream = tokens[i..i + 2].iter().cloned().collect();
                match Attribute::parse_outer.parse2(attribute) {
                    Ok(attrs) => {
                        for attr in attrs {
                            let position = attr.span().byte_range().start;
                            if !self.parsed_attributes.contains(&position) {
                                // An opaque argument may place this attribute
                                // on an inline module with a different directory.
                                self.errors
                                    .push("path in opaque macro input requires review".into());
                                self.visit_attribute(&attr);
                            }
                        }
                    }
                    Err(_) => self.errors.push("module attribute requires review".into()),
                }
            }
            if token_name(token).as_deref() == Some("mod")
                && tokens.get(i + 1).and_then(token_name).is_some()
                && !self.parsed_modules.contains(&position)
            {
                self.errors
                    .push("module in opaque macro input requires review".into());
            }
            if let Some(name) = token_name(token)
                && matches!(name.as_str(), "include" | "include_str" | "include_bytes")
                && matches!(tokens.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
            {
                self.includes += 1;
                if let Some(TokenTree::Group(args)) = tokens.get(i + 2) {
                    let before = self.inputs.len();
                    let prior = self.testing;
                    self.testing = self.test_only_input
                        || self
                            .test_code
                            .iter()
                            .any(|span| span.byte_range().contains(&position));
                    self.input(args.stream(), name == "include");
                    self.testing = prior;
                    let position = token.span().byte_range().start;
                    if name == "include" && self.inputs.len() > before {
                        self.inputs.last_mut().expect("include input").context =
                            if self.item_includes.contains(&position) {
                                InputContext::Items
                            } else if self.expression_includes.contains(&position) {
                                InputContext::Expression
                            } else {
                                InputContext::Opaque
                            };
                    }
                } else {
                    self.errors.push("include arguments require review".into());
                }
            }
            if let TokenTree::Group(group) = token {
                self.includes_tokens(source, group.stream(), definitions);
            }
            i += 1;
        }
    }
}

impl<'ast> Visit<'ast> for SourceInputs<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        let prior = self.testing;
        self.testing |= macro_test_only(&file.attrs);
        visit::visit_file(self, file);
        self.testing = prior;
    }
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let prior = self.testing;
        self.testing |= macro_test_only(item_attributes(item));
        visit::visit_item(self, item);
        self.testing = prior;
    }
    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        let prior = self.testing;
        self.testing |= macro_test_only(&item.attrs);
        visit::visit_impl_item_fn(self, item);
        self.testing = prior;
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        let position = attr.span().byte_range().start;
        self.parsed_attributes.insert(position);
        match path_name(attr.path()).as_deref() {
            Some("path") => {
                self.paths += 1;
                // Inline module path resolution also depends on the owning
                // module's directory. None are reviewed today: reject rather
                // than accidentally validate a different sibling file.
                if self.inline {
                    self.errors
                        .push("path inside an inline module requires review".into());
                } else if let Meta::NameValue(value) = &attr.meta {
                    self.input(value.value.to_token_stream(), true);
                } else {
                    self.errors.push("module path must be literal".into());
                }
            }
            Some("cfg_attr") if has_path_assignment(attr.meta.to_token_stream()) => {
                // Exact reviewed list is empty, including nested cfg_attr.
                self.errors
                    .push("conditional module path requires review".into());
            }
            _ => {}
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_expr_macro(&mut self, expr: &'ast syn::ExprMacro) {
        if let Some(position) = include_position(&expr.mac) {
            self.expression_includes.insert(position);
        }
        visit::visit_expr_macro(self, expr);
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if let Some(position) = macro_definition_position(item) {
            self.definitions.insert(position);
        }
        if let Some(position) = include_position(&item.mac) {
            self.item_includes.insert(position);
        }
        visit::visit_item_macro(self, item);
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        if has_forbid(&module.attrs) {
            self.protected.push(module.span());
            return;
        }
        let position = module.mod_token.span.byte_range().start;
        self.parsed_modules.insert(position);
        let name = module.ident.to_string();
        let name = name.trim_start_matches("r#");
        if module.content.is_none()
            && !module.attrs.iter().any(|a| {
                path_name(a.path()).as_deref() == Some("path")
                    || (path_name(a.path()).as_deref() == Some("cfg_attr")
                        && has_path_assignment(a.meta.to_token_stream()))
            })
        {
            let candidates = [
                self.module_directory.join(format!("{name}.rs")),
                self.module_directory.join(name).join("mod.rs"),
            ];
            let tracked: Vec<_> = candidates
                .iter()
                .filter(|path| self.set.canonical.contains(*path))
                .cloned()
                .collect();
            if tracked.len() == 1 {
                let file = tracked.into_iter().next().expect("one module input");
                self.inputs.push(SourceInput {
                    test_only: self.testing,
                    module_directory: ordinary_module_directory(&file),
                    file,
                    context: InputContext::Items,
                });
            } else {
                self.errors.push(format!(
                    "module {name} must resolve to one tracked source input: {candidates:?}"
                ));
            }
        }
        let prior = self.inline;
        let directory = self.module_directory.clone();
        self.inline |= module.content.is_some();
        if module.content.is_some() {
            self.module_directory.push(name);
        }
        visit::visit_item_mod(self, module);
        self.inline = prior;
        self.module_directory = directory;
    }
}

fn inspect_source_inputs<'a>(set: &'a SourceSet, file: &'a Path, source: &str) -> SourceInputs<'a> {
    inspect_input(set, file, source, false)
}

fn inspect_context<'a>(
    set: &'a SourceSet,
    file: &'a Path,
    source: &str,
    context: InputContext,
) -> SourceInputs<'a> {
    inspect_context_at(set, file, source, context, ordinary_module_directory(file))
}

fn inspect_context_at<'a>(
    set: &'a SourceSet,
    file: &'a Path,
    source: &str,
    context: InputContext,
    module_directory: PathBuf,
) -> SourceInputs<'a> {
    inspect_context_at_with_test(set, file, source, context, module_directory, false)
}

fn inspect_context_at_with_test<'a>(
    set: &'a SourceSet,
    file: &'a Path,
    source: &str,
    context: InputContext,
    module_directory: PathBuf,
    test_only_input: bool,
) -> SourceInputs<'a> {
    inspect_loaded_input(
        set,
        file,
        load_source(source.as_bytes()),
        context,
        module_directory,
        test_only_input,
    )
}

fn inspect_input<'a>(
    set: &'a SourceSet,
    file: &'a Path,
    source: &str,
    expression: bool,
) -> SourceInputs<'a> {
    inspect_input_at(
        set,
        file,
        source,
        expression,
        ordinary_module_directory(file),
    )
}

fn inspect_input_at<'a>(
    set: &'a SourceSet,
    file: &'a Path,
    source: &str,
    expression: bool,
    module_directory: PathBuf,
) -> SourceInputs<'a> {
    inspect_input_at_with_test(set, file, source, expression, module_directory, false)
}

fn inspect_input_at_with_test<'a>(
    set: &'a SourceSet,
    file: &'a Path,
    source: &str,
    expression: bool,
    module_directory: PathBuf,
    test_only_input: bool,
) -> SourceInputs<'a> {
    inspect_loaded_input(
        set,
        file,
        load_source(source.as_bytes()),
        if expression {
            InputContext::Expression
        } else {
            InputContext::Items
        },
        module_directory,
        test_only_input,
    )
}

fn inspect_loaded_input<'a>(
    set: &'a SourceSet,
    file: &'a Path,
    loaded: Result<LoadedSource, String>,
    context: InputContext,
    module_directory: PathBuf,
    test_only_input: bool,
) -> SourceInputs<'a> {
    let mut review = SourceInputs {
        set,
        file,
        module_directory,
        inline: false,
        test_only_input,
        testing: test_only_input,
        inputs: Vec::new(),
        expression_includes: BTreeSet::new(),
        item_includes: BTreeSet::new(),
        definitions: BTreeSet::new(),
        parsed_attributes: BTreeSet::new(),
        parsed_modules: BTreeSet::new(),
        protected: Vec::new(),
        test_code: Vec::new(),
        errors: Vec::new(),
        paths: 0,
        includes: 0,
        reviewed: BTreeSet::new(),
    };
    let loaded = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            review.errors.push(format!("guard fails closed: {error}"));
            return review;
        }
    };
    let source = loaded.text.as_str();
    let expression = match context {
        InputContext::Items => false,
        InputContext::Expression => true,
        InputContext::Opaque => syn::parse_file(source).is_err(),
    };
    if expression && loaded.shebang {
        review
            .errors
            .push("cannot review Rust expression: shebang requires item source".into());
        return review;
    }
    let tokens = match source.parse::<TokenStream>() {
        Ok(tokens) => tokens,
        Err(error) => {
            review.errors.push(format!(
                "guard fails closed: source tokenization failed: {error}"
            ));
            return review;
        }
    };
    if expression {
        match syn::parse_str::<syn::Expr>(source) {
            Ok(expr) => {
                review.visit_expr(&expr);
                let mut tests = MacroTestCode::default();
                tests.visit_expr(&expr);
                review.errors.extend(
                    tests
                        .errors
                        .into_iter()
                        .map(|error| format!("{}: {error}", file.display())),
                );
                review.test_code = tests.spans;
                review.includes(source, tokens);
            }
            Err(error) => review
                .errors
                .push(format!("cannot review Rust expression: {error}")),
        }
        return review;
    }
    match syn::parse_file(source) {
        Ok(ast) => {
            review.visit_file(&ast);
            let mut tests = MacroTestCode::default();
            tests.visit_file(&ast);
            review.errors.extend(
                tests
                    .errors
                    .into_iter()
                    .map(|error| format!("{}: {error}", file.display())),
            );
            review.test_code = tests.spans;
            review.includes(source, tokens);
        }
        Err(error) => review
            .errors
            .push(format!("cannot review Rust source: {error}")),
    }
    review
}

struct SourceWalk {
    roots: BTreeSet<PathBuf>,
    seen: BTreeSet<SourceInput>,
    errors: Vec<String>,
    paths: usize,
    includes: usize,
}

impl SourceWalk {
    fn walked_roots(&self) -> BTreeSet<PathBuf> {
        let visited = self.seen.iter().map(|input| input.file.clone()).collect();
        self.roots.intersection(&visited).cloned().collect()
    }
}

fn walk_exempt_sources(set: &SourceSet) -> SourceWalk {
    let mut pending: Vec<_> = exempt_roots(&set.root)
        .into_iter()
        .map(|file| SourceInput::explicit(file, InputContext::Items))
        .collect();
    let mut walk = SourceWalk {
        roots: pending.iter().map(|input| input.file.clone()).collect(),
        seen: BTreeSet::new(),
        errors: Vec::new(),
        paths: 0,
        includes: 0,
    };
    while let Some(input) = pending.pop() {
        if !walk.seen.insert(input.clone()) {
            continue;
        }
        let file = input.file;
        let review = inspect_loaded_input(
            set,
            &file,
            read_source(&file),
            input.context,
            input.module_directory,
            input.test_only,
        );
        walk.paths += review.paths;
        walk.includes += review.includes;
        let prefix = format!("{}:", file.display());
        walk.errors.extend(review.errors.into_iter().map(|message| {
            if message.starts_with(&prefix) {
                message
            } else {
                format!("{prefix} {message}")
            }
        }));
        pending.extend(review.inputs);
    }
    walk
}

#[test]
fn module_and_include_inputs_stay_in_the_tracked_source_set() -> Result<(), String> {
    let set = source_set();
    let walk = walk_exempt_sources(set);
    assert_eq!(
        walk.walked_roots(),
        exempt_roots(&set.root),
        "walked roots must equal exempt roots"
    );
    let mut errors = walk.errors;
    let definitions = review_workspace_macro_definitions(set);
    errors.extend(definitions.errors.iter().cloned());
    if !errors.is_empty() {
        errors.sort();
        errors.dedup();
        return Err(errors.join("\n"));
    }
    validate_macro_review_table(&definitions, &set.macro_reviews);
    println!(
        "SOURCE-SET roots={} files={} modules={} includes={} wrong=0",
        EXEMPT_ROOTS.len(),
        walk.seen.len(),
        walk.paths,
        walk.includes
    );
    Ok(())
}

fn validate_macro_review_table(review: &MacroDefinitions, table: &str) {
    let expected = macro_review_keys(table);
    assert_unique_definitions(&review.definitions);
    assert_eq!(
        review.reviewed, expected,
        "macro reviewed list changed or contains stale entries"
    );
    assert!(
        review.errors.is_empty(),
        "unreviewed macro definitions: {:?}",
        review.errors
    );
}

fn macro_review_keys(table: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut names = BTreeSet::new();
    for line in table
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let fields: Vec<_> = line.split('|').collect();
        assert_eq!(
            fields.len(),
            4,
            "macro review requires file, name, hash, reason"
        );
        assert!(
            !fields[3].trim().is_empty(),
            "macro review requires a reason"
        );
        assert!(
            names.insert((fields[0], fields[1])),
            "duplicate macro review row: {line}"
        );
        assert!(
            keys.insert(fields[..3].join("|")),
            "duplicate macro review: {line}"
        );
    }
    keys
}

fn assert_unique_definitions(definitions: &BTreeMap<(PathBuf, usize, usize), String>) {
    let mut names = BTreeSet::new();
    for key in definitions.values() {
        let fields: Vec<_> = key.split('|').collect();
        assert!(
            names.insert((fields[0], fields[1])),
            "duplicate macro definition: {key}"
        );
    }
}

fn control_source_set() -> SourceSet {
    let mut set = SourceSet::tracked(&root());
    set.macro_reviews
        .push_str(include_str!("fixtures/account_mutation_macro_controls.txt"));
    set
}

struct TestSources(PathBuf);

impl TestSources {
    fn new(label: &str) -> Self {
        let path = root()
            .join("target")
            .join(format!("{label}-{}", std::process::id()));
        fs::create_dir_all(&path).expect("source fixture");
        Self(path)
    }
}

impl Drop for TestSources {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn every_exempt_root_and_descendant_receives_source_tripwires() {
    let fixture = TestSources::new("exempt-root-inputs");
    let directory = fixture.0.canonicalize().expect("fixture root");
    let write = |file: &Path, source: &str| {
        fs::create_dir_all(file.parent().expect("fixture parent")).expect("fixture directory");
        fs::write(file, source).expect("fixture source");
    };
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&directory)
            .status()
            .expect("fixture git")
            .success()
    );
    for file in exempt_roots(&directory) {
        write(&file, "");
        let parent = file.parent().expect("root parent");
        for (name, source) in [
            ("r32_parent.rs", ""),
            ("r32_items.inc", ""),
            ("r32_nested.inc", "include!(\"r32_items.inc\");"),
            ("r32_expr.inc", "32"),
            ("r32_data.txt", "fixture data"),
        ] {
            write(&parent.join(name), source);
        }
    }
    assert!(
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&directory)
            .status()
            .expect("track fixtures")
            .success()
    );
    // All omitted inputs exist; rejection must use the tracked source set.
    for file in exempt_roots(&directory) {
        let parent = file.parent().expect("root parent");
        for name in [
            "omitted.rs",
            "omitted/mod.rs",
            "r32_parent/omitted.rs",
            "omitted.inc",
            "omitted.txt",
        ] {
            write(&parent.join(name), "pub fn omitted() {}");
        }
    }
    for name in ["target/omitted.inc", ".git/omitted.inc"] {
        write(&directory.join(name), "pub fn omitted() {}");
    }
    let outside = TestSources::new("outside-exempt-root");
    write(&outside.0.join("omitted.inc"), "pub fn omitted() {}");
    let set = SourceSet::tracked(&directory);
    let check = || {
        let walk = walk_exempt_sources(&set);
        assert_eq!(
            walk.walked_roots(),
            exempt_roots(&directory),
            "walked roots must equal exempt roots"
        );
        walk
    };
    let (mut rejected, mut controls) = (0, 0);
    for file in exempt_roots(&directory) {
        let parent = file.parent().expect("root parent");
        let outside_path = format!(
            "../../../../{}/omitted.inc",
            outside
                .0
                .file_name()
                .expect("outside name")
                .to_string_lossy()
        );
        let cases = [
            "mod omitted;".to_owned(),
            "mod r#omitted;".into(),
            "mod omitted { mod child; }".into(),
            "#[path = \"../../../target/omitted.inc\"] mod hidden;".into(),
            "#[path = \"../../../.git/omitted.inc\"] mod hidden;".into(),
            format!("#[path = {outside_path:?}] mod hidden;"),
            format!("#[path = {:?}] mod hidden;", parent.join("omitted.rs")),
            "#[path = \"../../../crates/../target/omitted.inc\"] mod hidden;".into(),
            "mod hidden { include!(\"../../../target/omitted.inc\"); }".into(),
            "include!(\"omitted.inc\");".into(),
            "include!(\"omitted.txt\");".into(),
            "include!(\"omitted.rs\");".into(),
            "std::include!(\"omitted.inc\");".into(),
            "r#include!(\"omitted.inc\");".into(),
            "const VALUE: usize = include!(\"omitted.inc\");".into(),
            "fn f() { include!(\"omitted.inc\"); }".into(),
            "include_str!(\"omitted.txt\");".into(),
            "include_bytes!(\"omitted.txt\");".into(),
            "include!(concat!(\"omitted\", \".inc\"));".into(),
            "#[cfg_attr(unix, path = \"r32_parent.rs\")] mod hidden;".into(),
            "fn f() { mod omitted; }".into(),
            "fn f() { #[path = \"omitted.rs\"] mod hidden; }".into(),
            "forward! { mod hidden {} }".into(),
            "forward! { #[path = \"r32_parent.rs\"] mod hidden; }".into(),
            "macro_rules! m { () => { mod hidden {} }; } m!();".into(),
            "macro_rules! m { ($a:meta) => { #[$a] mod hidden; }; }".into(),
            "macro_rules! m { ($i:item) => { $i }; }".into(),
            "macro_rules! doc { ($s:literal) => { #[doc = $s] struct S; }; }".into(),
        ];
        // Use the real root selection and queue at every depth, not just the
        // single-file inspector: an omitted root or skipped child must fail.
        for (route, destination) in [
            ("", file.clone()),
            ("mod r32_parent;", parent.join("r32_parent.rs")),
            (
                "#[path = \"r32_parent.rs\"] mod alias;",
                parent.join("r32_parent.rs"),
            ),
            (
                "mod inline { include!(\"r32_parent.rs\"); }",
                parent.join("r32_parent.rs"),
            ),
            (
                "include!(\"r32_nested.inc\");",
                parent.join("r32_items.inc"),
            ),
        ] {
            for source in &cases {
                write(&file, route);
                write(&destination, source);
                assert!(
                    !check().errors.is_empty(),
                    "exempt root {} route {route:?} missed {source}",
                    file.display()
                );
                rejected += 1;
                write(&file, "");
                write(&destination, "");
            }
        }
        for source in [
            "mod r32_parent;",
            "#[path = \"r32_parent.rs\"] mod alias;",
            "include!(\"r32_nested.inc\");",
            "const VALUE: usize = include!(\"r32_expr.inc\");",
            "const VALUE: &str = include_str!(\"r32_data.txt\");",
            "#[cfg_attr(not(test), forbid(clippy::disallowed_methods))] mod omitted;",
        ] {
            write(&file, source);
            let walk = check();
            assert!(
                walk.errors.is_empty(),
                "control {source}: {:?}",
                walk.errors
            );
            controls += 1;
            write(&file, "");
        }
        write(&file, "const VALUE: usize = include!(\"r32_expr.inc\");");
        write(
            &parent.join("r32_expr.inc"),
            "{ #[path = \"omitted.rs\"] mod hidden; 32 }",
        );
        assert!(
            !check().errors.is_empty(),
            "expression descendant: {}",
            file.display()
        );
        rejected += 1;
        write(&parent.join("r32_expr.inc"), "32");
        write(&file, "");
        assert!(
            check().errors.is_empty(),
            "restored exempt root: {}",
            file.display()
        );
    }
    println!(
        "EXEMPT-ROOTS roots={} rejected={rejected} controls={controls} restored={} wrong=0",
        EXEMPT_ROOTS.len(),
        EXEMPT_ROOTS.len()
    );
}

#[test]
fn ordinary_module_inputs_require_tracked_files_and_preserve_input_origins() {
    let fixture = TestSources::new("ordinary-module-inputs");
    let directory = fixture.0.canonicalize().expect("fixture root");
    let tracked = [
        ("lib.rs", ""),
        ("plain.rs", "pub mod child;"),
        ("plain/child.rs", ""),
        ("folder/mod.rs", "pub mod child;"),
        ("folder/child.rs", ""),
        ("raw_name.rs", "pub mod child;"),
        ("raw_name/child.rs", ""),
        ("inline/child.rs", ""),
        ("custom/alias.rs", "pub mod child;"),
        ("custom/child.rs", ""),
        ("pieces/items.inc", "pub mod child;"),
        ("pieces/items.rs", "pub mod child;"),
        ("pieces/child.rs", ""),
        ("main.rs", "pub mod child;"),
        ("main/child.rs", ""),
    ];
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&directory)
            .status()
            .expect("fixture git")
            .success()
    );
    for (name, source) in tracked {
        let file = directory.join(name);
        fs::create_dir_all(file.parent().expect("fixture parent")).expect("fixture directory");
        fs::write(file, source).expect("fixture source");
    }
    assert!(
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&directory)
            .status()
            .expect("track fixtures")
            .success()
    );
    for name in [
        "omitted.rs",
        "omitted_folder/mod.rs",
        "inline/omitted.rs",
        "plain/omitted.rs",
        "custom/omitted.rs",
        "pieces/omitted.rs",
    ] {
        let file = directory.join(name);
        fs::create_dir_all(file.parent().expect("fixture parent")).expect("fixture directory");
        fs::write(file, "pub fn ordinary() {} ").expect("untracked source");
    }
    let set = SourceSet::tracked(&directory);
    let file = directory.join("lib.rs");
    let inspect = |source: &str| {
        inspect_context_at(&set, &file, source, InputContext::Items, directory.clone())
    };
    for source in [
        "mod omitted;",
        "pub mod omitted;",
        "pub(crate) mod r#omitted;",
        "#[cfg(unix)] mod omitted;",
        "#[cfg(any())] mod omitted;",
        "mod omitted_folder;",
        "mod missing;",
        "mod inline { mod omitted; }",
        "forward! { mod omitted; }",
        "forward! { mod hidden {} }",
    ] {
        assert!(
            !inspect(source).errors.is_empty(),
            "untracked module: {source}"
        );
    }
    for (source, expected) in [
        ("mod plain;", "plain/child.rs"),
        ("pub mod folder;", "folder/child.rs"),
        ("mod r#raw_name;", "raw_name/child.rs"),
        ("mod main;", "main/child.rs"),
        (
            "#[path = \"custom/alias.rs\"] mod named;",
            "custom/child.rs",
        ),
        (
            "#[r#path = \"custom/alias.rs\"] mod named;",
            "custom/child.rs",
        ),
        ("include!(\"pieces/items.inc\");", "pieces/child.rs"),
        ("include!(\"pieces/items.rs\");", "pieces/child.rs"),
        (
            "mod inline { include!(\"pieces/items.inc\"); }",
            "pieces/child.rs",
        ),
        (
            "fn f() { #[path = \"custom/alias.rs\"] mod named; }",
            "custom/child.rs",
        ),
    ] {
        let review = inspect(source);
        assert!(
            review.errors.is_empty(),
            "control {source}: {:?}",
            review.errors
        );
        assert_eq!(review.inputs.len(), 1, "control {source}");
        let input = &review.inputs[0];
        let child_source = fs::read_to_string(&input.file).expect("child source");
        let child = inspect_context_at(
            &set,
            &input.file,
            &child_source,
            input.context,
            input.module_directory.clone(),
        );
        assert!(
            child.errors.is_empty(),
            "child {source}: {:?}",
            child.errors
        );
        assert_eq!(child.inputs.len(), 1, "child {source}");
        assert_eq!(child.inputs[0].file, directory.join(expected), "{source}");
        let omitted = inspect_context_at(
            &set,
            &input.file,
            "mod omitted;",
            input.context,
            input.module_directory.clone(),
        );
        assert!(!omitted.errors.is_empty(), "untracked child: {source}");
    }
    let inline = inspect("mod inline { mod child; }");
    assert!(inline.errors.is_empty());
    assert_eq!(inline.inputs[0].file, directory.join("inline/child.rs"));
    let protected =
        inspect("#[cfg_attr(not(test), forbid(clippy::disallowed_methods))] mod omitted;");
    assert!(protected.errors.is_empty());
    assert!(protected.inputs.is_empty());
    println!(
        "ORDINARY-MODULES rejected=10 origin-controls=10 omitted-children=10 controls=2 wrong=0"
    );
}

#[test]
fn source_input_tripwires_reject_indirect_and_untracked_paths() {
    let set = source_set();
    let file = set
        .root
        .join("crates/haider-verify/tests/account_mutation_inventory_tests.rs");
    let absolute = set.root.join("clippy.toml");
    let bad = [
        "#[path = \"../../../target/review-input/helper.inc\"] mod hidden;".to_owned(),
        "#[path = \"../../../../outside-helper.inc\"] mod hidden;".into(),
        "#[path = \"../../../.git/helper.inc\"] mod hidden;".into(),
        "#[path = \"fixtures/.git/helper.inc\"] mod hidden;".into(),
        "#[path = \"../../../crates/../target/helper.inc\"] mod hidden;".into(),
        format!(
            "#[path = {:?}] mod hidden;",
            absolute.to_str().expect("path")
        ),
        "#[cfg_attr(unix, path = \"pin_reachability_tests.rs\")] mod hidden;".into(),
        "#[cfg_attr(test, cfg_attr(unix, r#path = \"pin_reachability_tests.rs\"))] mod hidden;"
            .into(),
        "macro_rules! m { () => { #[path = \"pin_reachability_tests.rs\"] mod hidden; }; } m!();"
            .into(),
        "macro_rules! m { () => { include!(\"pin_reachability_tests.rs\"); }; }".into(),
        "r#macro_rules! m { () => { #[r#path = \"pin_reachability_tests.rs\"] mod hidden; }; } m!();".into(),
        "mod inline { #[path = \"pin_reachability_tests.rs\"] mod hidden; }".into(),
        "include!(concat!(env!(\"OUT_DIR\"), \"/hidden.rs\"));".into(),
        "include_str!(\"../../../target/helper.inc\");".into(),
    ];
    for source in &bad {
        assert!(
            !inspect_source_inputs(set, &file, source).errors.is_empty(),
            "missed: {source}"
        );
    }
    for source in [
        "#[cfg(test)] #[path = \"pin_reachability_tests.rs\"] mod sibling;",
        "include_str!(\"fixtures/account_mutation_methods.txt\");",
        "include!(\"pin_reachability_tests.rs\");",
        "#[path = \"fixtures/../pin_reachability_tests.rs\"] mod sibling;",
        "#[cfg_attr(test, allow(unused))] fn ordinary() {}",
    ] {
        assert!(
            inspect_source_inputs(set, &file, source).errors.is_empty(),
            "control: {source}"
        );
    }
    // Existing untracked files must fail too, not merely missing paths. This
    // exercises the same git inventory used by the workspace guard.
    let scratch_directory = TestSources::new("source-set");
    let scratch = &scratch_directory.0;
    let status = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(scratch)
        .status()
        .expect("fixture git");
    assert!(status.success());
    fs::write(scratch.join("tracked.rs"), "fn ordinary() {}\n").expect("tracked fixture");
    let status = std::process::Command::new("git")
        .args(["add", "tracked.rs"])
        .current_dir(scratch)
        .status()
        .expect("track fixture");
    assert!(status.success());
    for path in [
        "untracked.inc",
        "target/helper.inc",
        ".git/helper.inc",
        "nested/.git/helper.inc",
    ] {
        let file = scratch.join(path);
        fs::create_dir_all(file.parent().expect("fixture parent")).expect("fixture directory");
        fs::write(&file, "fn hidden() {}\n").expect("existing omitted input");
    }
    let fixture = SourceSet::tracked(scratch);
    for path in [
        "untracked.inc",
        "target/helper.inc",
        ".git/helper.inc",
        "nested/.git/helper.inc",
        "nested/../target/helper.inc",
    ] {
        for source in [
            format!("#[path = {path:?}] mod hidden;"),
            format!("include!({path:?});"),
            format!("include_str!({path:?});"),
        ] {
            assert!(
                !inspect_source_inputs(&fixture, &scratch.join("tracked.rs"), &source)
                    .errors
                    .is_empty(),
                "existing omitted input: {source}"
            );
        }
    }
    assert!(
        inspect_source_inputs(
            &fixture,
            &scratch.join("tracked.rs"),
            "#[path = \"tracked.rs\"] mod ordinary;"
        )
        .errors
        .is_empty()
    );
    println!(
        "SOURCE-TRIPWIRES rejected={} existing-omitted=15 controls=7 wrong=0",
        bad.len()
    );
}

#[test]
fn local_crate_tripwires_use_package_ids_and_reject_procedural_macros() {
    use serde_json::json;
    let member = json!({"id":"path+file:///workspace/member#0.1.0", "source":null,
        "targets":[{"kind":["lib"],"crate_types":["lib"]}]});
    let dependency = json!({"id":"path+file:///excluded/renamed#0.1.0", "source":null,
        "targets":[{"kind":["lib"]},{"kind":["custom-build"]}]});
    for kind in ["lib", "proc-macro"] {
        let mut local = member.clone();
        local["targets"][0]["kind"] = json!([kind]);
        let metadata = json!({"workspace_members":[member["id"]], "packages":[local]});
        assert_eq!(
            local_package_violations(&metadata).is_empty(),
            kind == "lib"
        );
    }
    let metadata = json!({"workspace_members":[member["id"]], "packages":[member, dependency],
        "resolve":{"nodes":[{"deps":[{"name":"alias", "pkg":"path+file:///excluded/renamed#0.1.0"}]}]}});
    assert_eq!(local_package_violations(&metadata).len(), 1);
    let external = json!({"id":"registry+external#1", "source":"registry+https://example.invalid",
        "targets":[{"kind":["proc-macro"]}]});
    assert!(
        local_package_violations(&json!({"workspace_members":[], "packages":[external]}))
            .is_empty()
    );
    let fixture = TestSources::new("local-crates");
    let directory = &fixture.0;
    fs::create_dir_all(directory.join("app/src")).expect("app fixture");
    fs::create_dir_all(directory.join("optional/src")).expect("dependency fixture");
    let workspace = "[workspace]\nmembers=[\"app\"]\nexclude=[\"optional\"]\nresolver=\"2\"\n";
    let package = "[package]\nname=\"r28-optional\"\nversion=\"0.1.0\"\nedition=\"2024\"\n";
    fs::write(directory.join("Cargo.toml"), workspace).expect("workspace fixture");
    fs::write(directory.join("app/Cargo.toml"), "[package]\nname=\"r28-app\"\nversion=\"0.1.0\"\nedition=\"2024\"\n[dependencies]\nrenamed={package=\"r28-optional\",path=\"../optional\",optional=true}\n").expect("optional renamed path");
    fs::write(directory.join("app/src/lib.rs"), "pub fn ordinary() {}\n").expect("app source");
    fs::write(
        directory.join("optional/Cargo.toml"),
        format!("{package}[workspace]\n"),
    )
    .expect("local manifest");
    fs::write(
        directory.join("optional/src/lib.rs"),
        "pub fn ordinary() {}\n",
    )
    .expect("local source");
    let output = std::process::Command::new("cargo")
        .args([
            "metadata",
            "--offline",
            "--all-features",
            "--format-version=1",
        ])
        .current_dir(directory)
        .output()
        .expect("fixture lockfile");
    assert!(
        output.status.success(),
        "fixture metadata: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let violations = local_package_violations(&workspace_metadata(directory));
    assert_eq!(
        violations.len(),
        1,
        "optional renamed local dependency must be reviewed"
    );
    fs::write(
        directory.join("optional/Cargo.toml"),
        format!("{package}[lib]\nproc-macro=true\n[workspace]\n"),
    )
    .expect("optional macro manifest");
    fs::write(directory.join("optional/src/lib.rs"), "extern crate proc_macro; #[proc_macro] pub fn ordinary(input: proc_macro::TokenStream) -> proc_macro::TokenStream { input }\n").expect("macro source");
    assert!(
        local_package_violations(&workspace_metadata(directory))
            .iter()
            .any(|v| v.contains("local procedural macro")),
        "optional local procedural macro must be reviewed"
    );
    fs::write(
        directory.join("Cargo.toml"),
        "[workspace]\nmembers=[\"app\",\"optional\"]\nresolver=\"2\"\n",
    )
    .expect("member fixture");
    fs::write(directory.join("optional/Cargo.toml"), package).expect("member manifest");
    fs::write(
        directory.join("optional/src/lib.rs"),
        "pub fn ordinary() {}\n",
    )
    .expect("member source");
    assert!(
        local_package_violations(&workspace_metadata(directory)).is_empty(),
        "optional renamed workspace dependency is allowed"
    );
    println!("OPTIONAL-LOCAL rejected=2 controls=1 wrong=0");
    println!("LOCAL-CRATES rejected=2 controls=2 wrong=0");
}

#[test]
fn configured_macro_roots_keep_source_extensions_and_module_origins() {
    let scratch = TestSources::new("configured-macro-roots");
    let directory = scratch.0.canonicalize().expect("fixture root");
    fs::create_dir_all(directory.join("src")).expect("source directory");
    let manifest = |extension: &str| {
        format!(
            "[package]\nname = \"macro-root-fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[workspace]\n[lib]\npath = \"src/library.{extension}\"\n"
        )
    };
    fs::write(directory.join("Cargo.toml"), manifest("inc")).expect("manifest");
    fs::write(
        directory.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"macro-root-fixture\"\nversion = \"0.0.0\"\n",
    )
    .expect("lockfile");
    for extension in ["inc", "txt"] {
        fs::write(directory.join(format!("src/library.{extension}")), "").expect("source");
    }
    for args in [vec!["init", "--quiet"], vec!["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&directory)
                .status()
                .expect("fixture git")
                .success()
        );
    }
    let set = SourceSet::tracked(&directory);
    let definition = "#[macro_export] macro_rules! candidate { () => { mod hidden {} }; }";
    for extension in ["inc", "txt"] {
        fs::write(directory.join("Cargo.toml"), manifest(extension)).expect("manifest");
        let file = directory.join(format!("src/library.{extension}"));
        fs::write(
            &file,
            format!("#![forbid(clippy::disallowed_methods)]\n{definition}"),
        )
        .expect("root");
        assert!(
            review_workspace_macro_definitions(&set)
                .errors
                .iter()
                .any(|e| e.contains("macro candidate requires review")),
            "omitted configured root: {extension}"
        );
        fs::write(&file, "#![forbid(clippy::disallowed_methods)]\nmod child;").expect("root");
        fs::write(directory.join("src/child.rs"), definition).expect("untracked child");
        assert!(
            review_workspace_macro_definitions(&set)
                .errors
                .iter()
                .any(|e| e.contains("macro candidate requires review")),
            "wrong configured root module directory: {extension}"
        );
        fs::write(
            &file,
            "#![forbid(clippy::disallowed_methods)]\nfn ordinary() {}",
        )
        .expect("control");
        assert!(
            review_workspace_macro_definitions(&set).errors.is_empty(),
            "unused child must not be loaded: {extension}"
        );
        fs::write(&file, "").expect("restore root");
    }
    println!("MACRO-ROOTS rejected=4 controls=2 wrong=0");
}

#[test]
fn macro_definitions_require_review_in_every_scope() {
    let scratch = TestSources::new("macro-definitions");
    let directory = scratch.0.canonicalize().expect("fixture root");
    let file = directory.join("src/lib.rs");
    fs::create_dir_all(file.parent().expect("parent")).expect("source directory");
    fs::write(&file, "").expect("fixture source");
    for args in [vec!["init", "--quiet"], vec!["add", "src/lib.rs"]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&directory)
                .status()
                .expect("fixture git")
                .success()
        );
    }
    let set = SourceSet::tracked(&directory);
    let definitions = [
        "($p:literal) => { pub mod helper { include!($p); } };",
        "($p:literal) => { #[path = $p] pub mod helper; };",
        "() => { mod fixed {} };",
        "() => { #[path = \"helper.inc\"] mod helper; };",
        "() => { include!(\"helper.inc\"); };",
        "($p:literal) => { std::include!($p); };",
        "($p:literal) => { r#include!($p); };",
        "($p:literal) => { { include!($p) } };",
        "($p:literal) => { include_str!($p) };",
        "($p:literal) => { include_bytes!($p) };",
        "() => { use std::include as selected; selected!(\"helper.inc\"); };",
        "($source:path) => { use $source as selected; selected!(\"helper.inc\"); };",
        "($keyword:ident, $name:ident) => { $keyword $name; };",
        "($keyword:ident) => { $keyword fixed_module {} };",
        "($keyword:ident, $source:path) => { $keyword $source as selected; selected!(\"helper.inc\"); };",
        "($keyword:ident, $source:path) => { $keyword { $source as selected }; selected!(\"helper.inc\"); };",
        "($keyword:ident, $($name:ident)*) => { $keyword $($name)*; };",
        "() => { macro_rules! nested { () => { 1 }; } };",
        "() => { #[allow(dead_code)] fn f() {} };",
        "($a:meta) => { #[cfg_attr(unix, $a)] fn f() {} };",
        "($a:meta) => { #[$a] fn f() {} };",
        "($h:ident, $p:literal) => { $h!($p); };",
        "($h:ident, $p:literal) => { $h::include!($p); };",
        "($i:item) => { $i };",
        "($($t:tt)*) => { $($t)* };",
        "($a:expr) => { $a }; ($p:literal) => { include!($p); };",
        "($p:literal) => { #[cfg(unix)] mod helper { include!($p); } };",
    ];
    let scopes = [
        ("root", "#![forbid(clippy::disallowed_methods)]\n@"),
        (
            "shebang",
            "#!/usr/bin/env rust-script\n#![forbid(clippy::disallowed_methods)]\n@",
        ),
        ("bom", "\u{feff}#![forbid(clippy::disallowed_methods)]\n@"),
        (
            "protected-inline",
            "#[forbid(clippy::disallowed_methods)] mod protected { @ }",
        ),
        (
            "protected-nested",
            "#[cfg_attr(not(test), forbid(clippy::disallowed_methods))] mod protected { mod nested { @ } }",
        ),
        (
            "export",
            "#![forbid(clippy::disallowed_methods)]\n#[macro_export] @",
        ),
        (
            "reexport",
            "#![forbid(clippy::disallowed_methods)]\n@\npub(crate) use candidate as renamed;",
        ),
        (
            "conditional",
            "#![forbid(clippy::disallowed_methods)]\n#[cfg(any())] @",
        ),
        (
            "forwarded",
            "#![forbid(clippy::disallowed_methods)]\ncfg_if::cfg_if! { if #[cfg(unix)] { @ } }",
        ),
        (
            "block",
            "#![forbid(clippy::disallowed_methods)]\nfn f() { @ }",
        ),
    ];
    let mut rejected = 0;
    for body in definitions {
        for (label, scope) in scopes {
            let definition = format!("macro_rules! candidate {{ {body} }}");
            // Every exempt destination and call spelling is irrelevant to the
            // definition review: even an unused definition needs it.
            for call in [
                "",
                "candidate!(\"helper.inc\");",
                "crate::candidate!(\"helper.txt\");",
                "renamed!(\"helper.rs\");",
                "r#candidate!(\"helper.inc\");",
            ] {
                fs::write(
                    &file,
                    format!("{}\n{call}", scope.replace('@', &definition)),
                )
                .expect("source");
                let review = review_workspace_macro_definitions(&set);
                assert!(
                    review
                        .errors
                        .iter()
                        .any(|e| e.contains("macro candidate requires review")),
                    "missed {label}: {body}, {call}"
                );
                rejected += 1;
            }
        }
    }
    // Definitions loaded from code inputs are inspected even when the input is
    // untracked, has another extension or contains an expression/block.
    for (input, content) in [
        (
            "helper.inc",
            "macro_rules! candidate { ($p:literal) => { include!($p); }; }",
        ),
        (
            "helper.txt",
            "{ macro_rules! candidate { ($p:literal) => { include!($p); }; } 1 }",
        ),
        (
            "helper.rs",
            "macro_rules! candidate { ($p:literal) => { include!($p); }; }",
        ),
        (
            "bom.inc",
            "\u{feff}{ macro_rules! candidate { ($p:literal) => { include!($p); }; } 1 }",
        ),
        (
            "shebang.txt",
            "#!/usr/bin/env rust-script\n{ macro_rules! candidate { ($p:literal) => { include!($p); }; } 1 }",
        ),
    ] {
        fs::write(directory.join("src").join(input), content).expect("definition input");
        for declaration in [
            format!("include!({input:?});"),
            format!("#[path = {input:?}] mod protected;"),
            format!("#[r#path = {input:?}] mod protected;"),
            format!("#[r#cfg_attr(unix, r#path = {input:?})] mod protected;"),
            format!("#[cfg_attr(unix, path = {input:?})] mod protected;"),
        ] {
            fs::write(
                &file,
                format!("#![forbid(clippy::disallowed_methods)]\n{declaration}"),
            )
            .expect("source");
            assert!(
                review_workspace_macro_definitions(&set)
                    .errors
                    .iter()
                    .any(|e| e.contains("macro candidate requires review")),
                "missed input: {declaration}"
            );
            rejected += 1;
        }
    }
    for name in ["expression_child.rs", "expression-child.inc"] {
        fs::write(
            directory.join("src").join(name),
            "#[macro_export] macro_rules! candidate { () => { mod hidden {} }; }",
        )
        .expect("expression child");
    }
    for prefix in ["", "\u{feff}", "#!/usr/bin/env rust-script\n"] {
        for declaration in [
            "mod expression_child;",
            "#[path = \"expression-child.inc\"] mod expression_child;",
        ] {
            fs::write(
                directory.join("src/expression.inc"),
                format!("{prefix}{{ {declaration} 1 }}"),
            )
            .expect("expression input");
            fs::write(&file, "#![forbid(clippy::disallowed_methods)]\nconst VALUE: usize = include!(\"expression.inc\");").expect("expression caller");
            assert!(
                review_workspace_macro_definitions(&set)
                    .errors
                    .iter()
                    .any(|e| e.contains("macro candidate requires review")),
                "missed expression child: {prefix:?} {declaration}"
            );
            rejected += 1;
        }
    }
    for input in [
        "include!(concat!(\"helper\", \".inc\"));",
        "std::include!(env!(\"DEFINITION_SOURCE\"));",
        "use std::include as forwarded; forwarded!(\"helper.inc\");",
    ] {
        fs::write(
            &file,
            format!("#![forbid(clippy::disallowed_methods)]\n{input}"),
        )
        .expect("indirect definition input");
        assert!(
            review_workspace_macro_definitions(&set)
                .errors
                .iter()
                .any(|e| e.contains("macro definition input")),
            "missed indirect definition input: {input}"
        );
        rejected += 1;
    }
    let also_reviewed = [
        "($i:item) => { fn fixed() {} };",
        "($($t:tt)*) => { fn fixed() {} };",
        "($e:expr) => { $e };",
        "($b:block) => { $b };",
        "($s:literal) => { #[doc = $s] struct S; };",
        "($s:meta) => { #[cfg($s)] struct S; };",
        "($s:path) => { #[derive($s)] struct S; };",
        "() => { \"mod x; include!(foo); macro_rules! x {}\" };",
        "($v:ident) => { $v };",
        "($v:ident) => { $v as u64 };",
        "($v:expr) => { r#use($v) };",
        "($f:ident, $e:expr) => { $f($e) };",
        "($head:ident, $body:block) => { $head $body };",
    ];
    // Remove untracked definition inputs before testing an ordinary module input.
    for input in [
        "helper.inc",
        "helper.txt",
        "helper.rs",
        "bom.inc",
        "shebang.txt",
    ] {
        fs::remove_file(directory.join("src").join(input)).expect("remove input");
    }
    for body in also_reviewed {
        fs::write(
            &file,
            format!("#![forbid(clippy::disallowed_methods)]\nmacro_rules! candidate {{ {body} }}"),
        )
        .expect("control");
        assert!(
            review_workspace_macro_definitions(&set)
                .errors
                .iter()
                .any(|e| e.contains("macro candidate requires review")),
            "now requires review: {body}"
        );
    }
    fs::write(
        &file,
        "#![forbid(clippy::disallowed_methods)]\n#[path = \"helper.inc\"] mod protected;",
    )
    .expect("control");
    fs::write(directory.join("src/helper.inc"), "pub fn harmless() {}").expect("control input");
    fs::write(
        directory.join("src/protected.rs"),
        "macro_rules! unused { () => { mod hidden {} }; }",
    )
    .expect("unused ordinary sibling");
    assert!(review_workspace_macro_definitions(&set).errors.is_empty());
    println!(
        "MACRO-DEFINITIONS rejected={rejected} now-requires-review={} ordinary-controls=1 wrong=0",
        also_reviewed.len()
    );
}

#[test]
fn macro_forwarding_tripwires_cover_modules_attributes_and_includes() {
    let set = source_set();
    let file = set.root.join("crates/haider-daemon/src/accounts.rs");
    let rejected = [
        "macro_rules! m { ($n:ident) => { mod $n; }; }",
        "macro_rules! m { () => { mod hidden {} }; }",
        "r#macro_rules! m { ($n:ident) => { mod $n {} }; }",
        "macro_rules! m { ($a:meta) => { #[$a] struct S; }; }",
        "macro_rules! m { ($a:meta) => { #![$a] }; }",
        "macro_rules! m { ($(#[$a:meta])*) => { $(#[$a])* mod hidden; }; }",
        "macro_rules! m { ($a:meta) => { #[cfg_attr(unix, $a)] struct S; }; }",
        "macro_rules! m { ($h:ident, $p:literal) => { #[$h = $p] struct S; }; }",
        "macro_rules! m { ($h:ident) => { #[doc::$h] struct S; }; }",
        "macro_rules! m { ($h:ident) => { #[cfg::$h] struct S; }; }",
        "macro_rules! m { ($h:ident) => { #[derive::$h] struct S; }; }",
        "macro_rules! m { ($h:ident, $p:literal) => { $h!($p); }; }",
        "macro_rules! m { ($h:path, $p:literal) => { $h!($p); }; }",
        "macro_rules! m { ($h:ident, $p:literal) => { $h::include!($p); }; }",
        "macro_rules! m { ($p:literal) => { std::include_str!($p); }; }",
        "macro_rules! m { ($p:literal) => { r#include_bytes!($p); }; }",
        "macro_rules! m { ($i:item) => { $i }; }",
        "macro_rules! m { ($($i:item)*) => { $($i)* }; }",
        "macro_rules! m { ($($t:tt)*) => { $($t)* }; }",
        "macro_rules! m { ($($t:tt),+) => { $( $t )+ }; }",
        "macro_rules! m { ($($t:tt)?) => { $( $t )? }; }",
        "macro_rules! m { ($($t:tt)*) => { mod nested { $($t)* } }; }",
        "macro_rules! m { ($a:meta) => { inner!($a); }; } macro_rules! inner { ($a:meta) => { #[$a] mod hidden; }; }",
        "macro_rules! outer { () => { macro_rules! inner { () => { mod hidden {} }; } }; }",
        "include!(concat!(\"hidden\", \".rs\"));",
        "std::include_str!(env!(\"OUT_DIR\"));",
        "r#include_bytes!(concat!(\"hidden\", \".rs\"));",
    ];
    for source in rejected {
        assert!(
            !inspect_source_inputs(set, &file, source).errors.is_empty(),
            "missed: {source}"
        );
    }
    let controls = [
        "macro_rules! m { ($s:literal) => { #[doc = $s] struct S; }; }",
        "macro_rules! m { ($s:meta) => { #[cfg($s)] struct S; }; }",
        "macro_rules! m { ($s:path) => { #[derive($s)] struct S; }; }",
        "macro_rules! m { ($i:item) => { fn fixed() {} }; }",
        "macro_rules! m { ($($t:tt)*) => { fn fixed() {} }; }",
        "macro_rules! m { ($a:expr) => { $a + 1 }; }",
        "macro_rules! m { ($a:expr) => { $crate::ordinary($a) }; }",
        "macro_rules! m { () => { \"mod hidden; #[$a] include!($p)\" }; }",
    ];
    for source in controls {
        assert!(
            !inspect_source_inputs(set, &file, source).errors.is_empty(),
            "now requires review: {source}"
        );
    }
    println!(
        "MACRO-TRIPWIRES rejected={} now-requires-review={} wrong=0",
        rejected.len(),
        controls.len()
    );
}

#[test]
fn macro_reviews_require_the_exact_file_name_and_definition() {
    let set = control_source_set();
    for source in [
        include_str!("fixtures/account_mutation_doc_macro_control.txt"),
        include_str!("fixtures/account_mutation_forwarding_controls.txt"),
    ] {
        let file = set.root.join("crates/haider-daemon/src/accounts.rs");
        assert!(inspect_source_inputs(&set, &file, source).errors.is_empty());
        assert!(
            inspect_source_inputs(&set, &file, &source.replace('\n', "\r\n"))
                .errors
                .is_empty()
        );
        for (file, source) in [
            (
                set.root.join("crates/haider-daemon/src/lib.rs"),
                source.to_owned(),
            ),
            (
                file.clone(),
                source
                    .replace("review_module", "renamed")
                    .replace("r27_", "renamed_"),
            ),
            (file.clone(), source.replace("{}", "{ hidden(); }")),
            (file.clone(), format!("#[macro_export]\n{source}")),
        ] {
            assert!(
                !inspect_source_inputs(&set, &file, &source)
                    .errors
                    .is_empty(),
                "review drift: {source}"
            );
        }
    }
}

#[test]
fn unprotected_crate_roots_accept_only_modules_imports_and_cfg_errors() {
    let rejected = [
        "include!(\"r24-input.inc\");",
        "include!(\"r24-input.rs\");",
        "std::include!(\"r24-input.inc\");",
        "r#include!(\"r24-input.inc\");",
        "include!(\"r24-outer.inc\");",
        "cfg_if::cfg_if! { if #[cfg(unix)] { pub mod hidden {} } }",
        "macro_rules! hidden { () => { pub mod hidden {} }; } hidden!();",
        "fn hidden() {}",
        "const HIDDEN: usize = 24;",
        "static HIDDEN: usize = 24;",
        "type Hidden = usize;",
        "struct Hidden;",
        "impl Hidden {}",
        "compile_error!(\"unconditional\");",
        "#[cfg(unix)] compile_error!(concat!(\"dynamic\"));",
    ];
    for daemon in [false, true] {
        for source in rejected {
            let ast = syn::parse_file(source).expect("root fixture");
            assert!(
                !root_item_errors(&ast, daemon).is_empty(),
                "missed root: {source}"
            );
        }
        let ast = syn::parse_file("use crate::ordinary; pub use crate::ordinary as public; #[cfg(any())] compile_error!(\"unsupported\");").expect("root control");
        assert!(root_item_errors(&ast, daemon).is_empty());
    }
    for module in [
        "mod ordinary;",
        "pub mod ordinary {}",
        "#[cfg(unix)] mod ordinary;",
    ] {
        assert!(!root_item_errors(&syn::parse_file(module).expect("module"), true).is_empty());
    }
    for module in ["mod ordinary;", "pub mod ordinary {}"] {
        let source = format!("#[cfg_attr(not(test), forbid(clippy::disallowed_methods))] {module}");
        assert!(
            root_item_errors(&syn::parse_file(&source).expect("marked module"), true).is_empty()
        );
    }
    assert!(
        root_item_errors(
            &syn::parse_file("#[cfg(not(test))] mod account_changes;").expect("account tree"),
            true
        )
        .is_empty()
    );
}

#[test]
fn expression_includes_are_expressions_and_keep_the_tracked_path_rule() {
    let set = source_set();
    let file = set.root.join("crates/haider-daemon/src/accounts.rs");
    for head in ["include", "std::include", "r#include"] {
        let source = format!("pub const VALUE: usize = {head}!(\"accounts.rs\");");
        let review = inspect_source_inputs(set, &file, &source);
        assert!(
            review.errors.is_empty(),
            "expression include: {:?}",
            review.errors
        );
        assert_eq!(
            review.inputs,
            vec![SourceInput::explicit(
                file.clone(),
                InputContext::Expression
            )]
        );
        assert!(
            inspect_context(set, &file, "24", review.inputs[0].context)
                .errors
                .is_empty()
        );
        assert!(!inspect_input(set, &file, "24", false).errors.is_empty());
    }
    assert!(
        !inspect_source_inputs(
            set,
            &file,
            "const X: usize = include!(\"../../../target/local.inc\");"
        )
        .errors
        .is_empty()
    );
    for source in [
        "fn f() { #[path = \"../../../target/local.inc\"] mod local; }",
        "forward!({ #[path = \"../../../target/local.inc\"] mod local; });",
        "Attribute! { Value = { #[path = \"../../../target/local.inc\"] mod local; 24 } }",
        "forward!({ mod nested { #[path = \"accounts.rs\"] mod local; } });",
    ] {
        assert!(
            !inspect_source_inputs(set, &file, source).errors.is_empty(),
            "scoped local path: {source}"
        );
    }
    for body in [
        "assert_eq!(include!(\"accounts.rs\"), 24);",
        "let _ = vec![include!(\"accounts.rs\"); 2];",
        "opaque! { key => include!(\"accounts.rs\") }",
    ] {
        let source = format!("fn ordinary() {{ {body} }}");
        let control = inspect_source_inputs(set, &file, &source);
        assert!(control.errors.is_empty(), "macro include: {source}");
        assert_eq!(control.inputs.len(), 1);
        assert_eq!(control.inputs[0].context, InputContext::Opaque);
        assert!(
            inspect_context(set, &file, "24", control.inputs[0].context)
                .errors
                .is_empty(),
            "expression include in macro arguments rejected: {source}"
        );
    }

    for source in [
        "include!(\"accounts.rs\");",
        "include! { \"accounts.rs\" }",
        "std::include! { \"accounts.rs\" }",
    ] {
        let control = inspect_source_inputs(set, &file, source);
        assert!(control.errors.is_empty());
        assert_eq!(
            control.inputs,
            vec![SourceInput::explicit(file.clone(), InputContext::Items)]
        );
    }
    assert!(
        inspect_context(set, &file, "fn ordinary() {}", InputContext::Opaque)
            .errors
            .is_empty()
    );
    assert!(
        !inspect_context(set, &file, "not valid Rust @@", InputContext::Opaque)
            .errors
            .is_empty()
    );
}

#[test]
fn definition_inputs_preserve_module_origins_and_opaque_blocks() {
    let scratch = TestSources::new("definition-input-origins");
    let cases = [
        (
            r###"ordinary-file-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
#[path="definitions.inc"] mod definitions;
"###,
                    true,
                ),
                (
                    r###"src/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"mod-rs-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected/mod.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
#[path="definitions.inc"] mod definitions;
"###,
                    true,
                ),
                (
                    r###"src/protected/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"explicit-extension-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
#[path="selected.inc"] pub mod protected;
"###,
            vec![
                (
                    r###"src/selected.inc"###,
                    r###"#![forbid(clippy::disallowed_methods)]
#[path="definitions.inc"] mod definitions;
"###,
                    true,
                ),
                (
                    r###"src/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"inline-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
mod inline { #[path="definitions.inc"] mod definitions; }
"###,
                    true,
                ),
                (
                    r###"src/protected/inline/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"inline-directory-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
#[path="chosen"] mod inline { mod definitions; }
"###,
                    true,
                ),
                (
                    r###"src/chosen/definitions.rs"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"conditional-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
#[cfg_attr(unix, cfg_attr(unix, path="definitions.inc"))] mod definitions;
"###,
                    true,
                ),
                (
                    r###"src/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"ordinary-descendant-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
mod nested;
"###,
                    true,
                ),
                (
                    r###"src/protected/nested.rs"###,
                    r###"#[path="definitions.inc"] mod definitions;
"###,
                    true,
                ),
                (
                    r###"src/protected/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"opaque-expression-block"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
pub fn value() { let _ = vec![{ #[path="definitions.inc"] mod definitions; 0 }]; }
"###,
                    true,
                ),
                (
                    r###"src/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"opaque-mixed-items"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
macro_rules! forward { ($title:ident, $item:item, $value:expr) => {{ $item $value }}; }
pub fn value() { let _ = forward!(title, #[path="definitions.inc"] mod definitions;, 0); }
"###,
                    true,
                ),
                (
                    r###"src/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"opaque-inline-block"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
pub fn value() { let _ = vec![{ mod inline { #[path="definitions.inc"] mod definitions; } 0 }]; }
"###,
                    true,
                ),
                (
                    r###"src/inline/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"raw-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
#[r#path="definitions.inc"] mod definitions;
"###,
                    true,
                ),
                (
                    r###"src/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"included-expression-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
pub fn value() { let _ = include!("fragment.inc"); }
"###,
                    true,
                ),
                (
                    r###"src/fragment.inc"###,
                    r###"{ #[path="definitions.inc"] mod definitions; 0 }
"###,
                    false,
                ),
                (
                    r###"src/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"explicit-rs-unused-sibling"###,
            r###"#![forbid(clippy::disallowed_methods)]
#[path="selected.rs"] pub mod selected;
"###,
            vec![
                (
                    r###"src/selected.rs"###,
                    r###"mod child;
"###,
                    true,
                ),
                (
                    r###"src/child.rs"###,
                    r###"macro_rules! benign { ($value:expr) => { $value }; }
"###,
                    true,
                ),
                (
                    r###"src/selected/child.rs"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            false,
        ),
        (
            r###"unconnected-tracked-definition"###,
            r###"#![forbid(clippy::disallowed_methods)]
"###,
            vec![(
                r###"src/unconnected.rs"###,
                r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                true,
            )],
            true,
        ),
        (
            r###"benign-protected-path"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
#[path="definitions.inc"] mod definitions;
"###,
                    true,
                ),
                (
                    r###"src/definitions.inc"###,
                    r###"macro_rules! benign { ($value:expr) => { $value }; }
"###,
                    false,
                ),
            ],
            false,
        ),
        (
            r###"function-block-inline"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
pub fn value() { mod inline { #[path="definitions.inc"] mod definitions; } }
"###,
                    true,
                ),
                (
                    r###"src/inline/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"function-inside-inline"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
mod outer { pub fn value() { mod inner { #[path="definitions.inc"] mod definitions; } } }
"###,
                    true,
                ),
                (
                    r###"src/protected/outer/inner/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"opaque-expression-at-item"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
macro_rules! identity { ($value:expr) => { $value }; }
pub const VALUE: () = identity!({ mod inline { #[path="definitions.inc"] mod definitions; } });
"###,
                    true,
                ),
                (
                    r###"src/inline/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"opaque-item-block"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
macro_rules! make_const { ($value:expr) => { pub const VALUE: () = $value; }; }
make_const!({ mod inline { #[path="definitions.inc"] mod definitions; } });
"###,
                    true,
                ),
                (
                    r###"src/inline/definitions.inc"###,
                    r###"#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }
"###,
                    false,
                ),
            ],
            true,
        ),
        (
            r###"benign-opaque-origins"###,
            r###"#![forbid(clippy::disallowed_methods)]
pub mod protected;
"###,
            vec![
                (
                    r###"src/protected.rs"###,
                    r###"#![forbid(clippy::disallowed_methods)]
macro_rules! make_const { ($value:expr) => { pub const VALUE: () = $value; }; }
make_const!({ mod inline { #[path="definitions.inc"] mod definitions; } });
"###,
                    true,
                ),
                (
                    r###"src/inline/definitions.inc"###,
                    r###"macro_rules! benign { ($value:expr) => { $value }; }
"###,
                    false,
                ),
                (
                    r###"src/protected/inline/definitions.inc"###,
                    r###"macro_rules! benign { ($value:expr) => { $value }; }
"###,
                    false,
                ),
            ],
            false,
        ),
    ];
    let mut rejected = 0;
    let mut controls = 0;
    for (name, root_source, files, needs_review) in cases {
        let directory = scratch.0.join(name);
        fs::create_dir_all(directory.join("src")).expect("fixture source directory");
        fs::write(directory.join("src/lib.rs"), root_source).expect("fixture root");
        let mut tracked = vec!["src/lib.rs"];
        for (file, source, is_tracked) in files {
            let path = directory.join(file);
            fs::create_dir_all(path.parent().expect("source parent")).expect("source directory");
            fs::write(path, source).expect("fixture source");
            if is_tracked {
                tracked.push(file);
            }
        }
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&directory)
                .status()
                .expect("fixture git")
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .arg("add")
                .args(tracked)
                .current_dir(&directory)
                .status()
                .expect("track source")
                .success()
        );
        let set = SourceSet::tracked(&directory);
        let review = review_workspace_macro_definitions(&set);
        if needs_review {
            assert!(
                review
                    .errors
                    .iter()
                    .any(|e| e.contains("macro origin_candidate requires review")),
                "omitted definition input {name}: {:?}",
                review.errors
            );
            rejected += 1;
        } else {
            assert!(
                !review
                    .errors
                    .iter()
                    .any(|e| e.contains("macro origin_candidate requires review")),
                "unused input {name}: {:?}",
                review.errors
            );
            controls += 1;
        }
    }
    #[cfg(unix)]
    let mut tracked_aliases = 0;
    #[cfg(not(unix))]
    let tracked_aliases = 0;
    #[cfg(unix)]
    for (name, module_source) in [
        (
            "file-alias-path",
            "#[path=\"definitions.inc\"] mod definitions;\n",
        ),
        ("file-alias-include", "include!(\"definitions.inc\");\n"),
    ] {
        let directory = scratch.0.join(name);
        fs::create_dir_all(directory.join("src/real")).expect("alias source directory");
        fs::write(directory.join("src/lib.rs"), "pub mod protected;\n").expect("alias root");
        fs::write(directory.join("src/real/implementation.inc"), module_source)
            .expect("alias target");
        std::os::unix::fs::symlink(
            "real/implementation.inc",
            directory.join("src/protected.rs"),
        )
        .expect("source alias");
        fs::write(
            directory.join("src/definitions.inc"),
            "#[macro_export] macro_rules! origin_candidate { () => { mod selected {} }; }\n",
        )
        .expect("alias definition");
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&directory)
                .status()
                .expect("alias git")
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["add", "src/lib.rs", "src/protected.rs"])
                .current_dir(&directory)
                .status()
                .expect("track alias")
                .success()
        );
        let rejection = std::panic::catch_unwind(|| SourceSet::tracked(&directory))
            .err()
            .expect("tracked aliases require source-set review");
        let message = rejection
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| rejection.downcast_ref::<&str>().copied())
            .expect("source-set diagnostic");
        assert!(message.contains("tracked source symlink or external file requires review"));
        tracked_aliases += 1;

        // Untracked inputs can use a file alias. Rust resolves child inputs
        // relative to the spelling used to load that file, not its target.
        assert!(
            std::process::Command::new("git")
                .args(["rm", "--cached", "--quiet", "src/protected.rs"])
                .current_dir(&directory)
                .status()
                .expect("untrack file alias")
                .success()
        );
        fs::remove_file(directory.join("src/protected.rs")).expect("remove tracked alias");
        std::os::unix::fs::symlink(
            "real/implementation.inc",
            directory.join("src/selected.inc"),
        )
        .expect("untracked source alias");
        fs::write(
            directory.join("src/protected.rs"),
            "#[path=\"selected.inc\"] mod selected;\n",
        )
        .expect("alias loading module");
        assert!(
            std::process::Command::new("git")
                .args(["add", "src/protected.rs"])
                .current_dir(&directory)
                .status()
                .expect("track loading module")
                .success()
        );
        let set = SourceSet::tracked(&directory);
        let review = review_workspace_macro_definitions(&set);
        assert!(
            review
                .errors
                .iter()
                .any(|e| e.contains("macro origin_candidate requires review")),
            "omitted untracked alias input {name}: {:?}",
            review.errors
        );
        rejected += 1;
    }
    println!(
        "DEFINITION-ORIGINS rejected={rejected} controls={controls} tracked_aliases={tracked_aliases} wrong=0"
    );
}

#[test]
fn cast_value_macro_names_are_not_include_imports() {
    for name in [
        "include",
        "include_str",
        "include_bytes",
        "r#include",
        "r#include_str",
        "r#include_bytes",
    ] {
        for body in [
            format!("{name} as fn()"),
            format!("crate::{name} as fn()"),
            format!("r#use({name} as fn())"),
        ] {
            assert!(
                include_import_aliases(body.parse().expect("cast tokens"), true, &BTreeSet::new())
                    .is_empty()
            );
        }
        for import in [
            format!("use std::{name} as selected;"),
            format!("pub use std::{{{name} as selected}};"),
        ] {
            assert!(
                !include_import_aliases(
                    import.parse().expect("import tokens"),
                    true,
                    &BTreeSet::new()
                )
                .is_empty()
            );
        }
    }
}

#[test]
fn cast_value_source_names_are_not_include_imports() {
    let fixture = TestSources::new("cast-value-source");
    let dir = fixture.0.canonicalize().expect("cast source root");
    fs::create_dir_all(dir.join("src")).expect("cast source directory");
    let file = dir.join("src/lib.rs");
    let source = "fn include() {} fn include_str() {} fn include_bytes() {} fn r#use<T>(value: T) -> T { value } fn value<'a>() -> impl Sized + use<'a> { let _pointers = (include as fn(), include_str as fn(), include_bytes as fn(), r#use(r#include as fn())); let include = 1u8; let _number = include as usize; include as usize }\n";
    fs::write(&file, source).expect("cast source");
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&dir)
            .status()
            .expect("cast git")
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args(["add", "src/lib.rs"])
            .current_dir(&dir)
            .status()
            .expect("track casts")
            .success()
    );
    let set = SourceSet::tracked(&dir);
    let review = review_workspace_macro_definitions(&set);
    assert!(
        review.errors.is_empty(),
        "benign source casts require review: {:?}",
        review.errors
    );
    let scoped = inspect_source_inputs(&set, &file, source);
    assert!(
        scoped.errors.is_empty(),
        "scoped casts require review: {:?}",
        scoped.errors
    );
    for import in [
        "use std::include as selected;",
        "use std::{r#include as selected};",
        "pub use std::{nested::{include as selected}};",
        "use std::{r#include_str as contents};",
    ] {
        fs::write(&file, import).expect("include import source");
        let review = review_workspace_macro_definitions(&set);
        assert!(
            !review.errors.is_empty(),
            "definition input import lost review: {import}"
        );
        assert!(
            !inspect_source_inputs(&set, &file, import).errors.is_empty(),
            "scoped input import lost review: {import}"
        );
    }
    let protected = "#[cfg_attr(not(test), forbid(clippy::disallowed_methods))] mod protected { use std::{include as selected}; }";
    assert!(
        inspect_source_inputs(&set, &file, protected)
            .errors
            .is_empty()
    );
    println!("CAST-SOURCE controls=2 imports=4 protected=1 wrong=0");
}

#[test]
fn opaque_argument_markers_keep_source_inputs_reviewed() {
    let mut missing = Vec::new();
    for (name, source) in [
        (
            "alias-parentheses",
            "macro_rules! forward { (macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! () { { use std::include as selected; selected!(\"value.inc\") } } } }\n",
        ),
        (
            "include-parentheses",
            "macro_rules! forward { (macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! () { { include!(\"expression.inc\") } } } }\n",
        ),
        (
            "module-parentheses",
            "macro_rules! forward { (macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! () { { #[path=\"definition.inc\"] mod child; 1usize } } } }\n",
        ),
        (
            "alias-brackets",
            "macro_rules! forward { (macro_rules! [] { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! [] { { use std::include as selected; selected!(\"value.inc\") } } } }\n",
        ),
        (
            "include-brackets",
            "macro_rules! forward { (macro_rules! [] { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! [] { { include!(\"expression.inc\") } } } }\n",
        ),
        (
            "module-brackets",
            "macro_rules! forward { (macro_rules! [] { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! [] { { #[path=\"definition.inc\"] mod child; 1usize } } } }\n",
        ),
        (
            "alias-braces",
            "macro_rules! forward { (macro_rules! {} { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! {} { { use std::include as selected; selected!(\"value.inc\") } } } }\n",
        ),
        (
            "include-braces",
            "macro_rules! forward { (macro_rules! {} { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! {} { { include!(\"expression.inc\") } } } }\n",
        ),
        (
            "module-braces",
            "macro_rules! forward { (macro_rules! {} { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! {} { { #[path=\"definition.inc\"] mod child; 1usize } } } }\n",
        ),
        (
            "alias-number",
            "macro_rules! forward { (macro_rules! 0 { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! 0 { { use std::include as selected; selected!(\"value.inc\") } } } }\n",
        ),
        (
            "include-number",
            "macro_rules! forward { (macro_rules! 0 { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! 0 { { include!(\"expression.inc\") } } } }\n",
        ),
        (
            "module-number",
            "macro_rules! forward { (macro_rules! 0 { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! 0 { { #[path=\"definition.inc\"] mod child; 1usize } } } }\n",
        ),
        (
            "alias-punctuation",
            "macro_rules! forward { (macro_rules! @ { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! @ { { use std::include as selected; selected!(\"value.inc\") } } } }\n",
        ),
        (
            "include-punctuation",
            "macro_rules! forward { (macro_rules! @ { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! @ { { include!(\"expression.inc\") } } } }\n",
        ),
        (
            "module-punctuation",
            "macro_rules! forward { (macro_rules! @ { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! @ { { #[path=\"definition.inc\"] mod child; 1usize } } } }\n",
        ),
        (
            "alias-raw",
            "macro_rules! forward { (r#macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { r#macro_rules! () { { use std::include as selected; selected!(\"value.inc\") } } } }\n",
        ),
        (
            "include-raw",
            "macro_rules! forward { (r#macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { r#macro_rules! () { { include!(\"expression.inc\") } } } }\n",
        ),
        (
            "module-raw",
            "macro_rules! forward { (r#macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { r#macro_rules! () { { #[path=\"definition.inc\"] mod child; 1usize } } } }\n",
        ),
        (
            "alias-qualified",
            "macro_rules! forward { (crate::macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { crate::macro_rules! () { { use std::include as selected; selected!(\"value.inc\") } } } }\n",
        ),
        (
            "include-qualified",
            "macro_rules! forward { (crate::macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { crate::macro_rules! () { { include!(\"expression.inc\") } } } }\n",
        ),
        (
            "module-qualified",
            "macro_rules! forward { (crate::macro_rules! () { $body:block }) => { $body }; }\npub fn value() -> usize { forward! { crate::macro_rules! () { { #[path=\"definition.inc\"] mod child; 1usize } } } }\n",
        ),
        (
            "alias-definition-shaped",
            "macro_rules! forward { (macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! marker { ({ use std::include as selected; selected!(\"value.inc\") }) => {1}; } } }\n",
        ),
        (
            "include-definition-shaped",
            "macro_rules! forward { (macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! marker { ({ include!(\"expression.inc\") }) => {1}; } } }\n",
        ),
        (
            "module-definition-shaped",
            "macro_rules! forward { (macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { macro_rules! marker { ({ #[path=\"definition.inc\"] mod child; 1usize }) => {1}; } } }\n",
        ),
        (
            "alias-raw-definition-shaped",
            "macro_rules! forward { (r#macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { r#macro_rules! marker { ({ use std::include as selected; selected!(\"value.inc\") }) => {1}; } } }\n",
        ),
        (
            "include-raw-definition-shaped",
            "macro_rules! forward { (r#macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { r#macro_rules! marker { ({ include!(\"expression.inc\") }) => {1}; } } }\n",
        ),
        (
            "module-raw-definition-shaped",
            "macro_rules! forward { (r#macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { r#macro_rules! marker { ({ #[path=\"definition.inc\"] mod child; 1usize }) => {1}; } } }\n",
        ),
        (
            "alias-qualified-definition-shaped",
            "macro_rules! forward { (crate::macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { crate::macro_rules! marker { ({ use std::include as selected; selected!(\"value.inc\") }) => {1}; } } }\n",
        ),
        (
            "include-qualified-definition-shaped",
            "macro_rules! forward { (crate::macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { crate::macro_rules! marker { ({ include!(\"expression.inc\") }) => {1}; } } }\n",
        ),
        (
            "module-qualified-definition-shaped",
            "macro_rules! forward { (crate::macro_rules! marker { ($body:block) => {1}; }) => { $body }; }\npub fn value() -> usize { forward! { crate::macro_rules! marker { ({ #[path=\"definition.inc\"] mod child; 1usize }) => {1}; } } }\n",
        ),
    ] {
        let fixture = TestSources::new(name);
        let root = fixture.0.canonicalize().expect("opaque source root");
        fs::create_dir_all(root.join("src")).expect("opaque source directory");
        let file = root.join("src/lib.rs");
        fs::write(&file, source).expect("opaque source");
        fs::write(root.join("src/value.inc"), "1usize\n").expect("opaque input");
        fs::write(
            root.join("src/definition.inc"),
            "#[macro_export] macro_rules! generated { () => { mod selected {} }; }\n",
        )
        .expect("opaque definition input");
        fs::write(
            root.join("src/expression.inc"),
            "{ macro_rules! generated { () => { mod selected {} }; } generated!(); 1usize }\n",
        )
        .expect("opaque expression input");
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&root)
                .status()
                .expect("opaque git")
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["add", "src/lib.rs"])
                .current_dir(&root)
                .status()
                .expect("opaque source tracking")
                .success()
        );
        let set = SourceSet::tracked(&root);
        let global = review_workspace_macro_definitions(&set);
        let scoped = inspect_source_inputs(&set, &file, source);
        println!(
            "OPAQUE-CONTROL {name} global={:?} scoped={:?}",
            global.errors, scoped.errors
        );
        if global.errors.is_empty() || scoped.errors.is_empty() {
            missing.push(name);
        }
    }
    println!("OPAQUE-CONTROL-MISSING={missing:?}");
    assert!(
        missing.is_empty(),
        "opaque include imports need review: {missing:?}"
    );
}

#[test]
fn actual_macro_matchers_keep_source_tokens_opaque() {
    let fixture = TestSources::new("actual-macro-matchers");
    let root = fixture.0.canonicalize().expect("matcher source root");
    fs::create_dir_all(root.join("src")).expect("matcher directory");
    let file = root.join("src/lib.rs");
    fs::write(&file, "").expect("matcher source");
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&root)
            .status()
            .expect("matcher git")
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args(["add", "src/lib.rs"])
            .current_dir(&root)
            .status()
            .expect("matcher tracking")
            .success()
    );
    let set = SourceSet::tracked(&root);
    for matcher in [
        "use std::include as selected;",
        "{ use std::{include as selected}; }",
        "macro_rules! marker { (use std::include as selected;) => { 1 }; }",
        "include!(\"absent.inc\")",
        "{ include!(\"absent.inc\"); 1usize }",
        "{ #[path=\"absent.inc\"] mod child; 1usize }",
    ] {
        let source = format!("macro_rules! matcher_only {{ ({matcher}) => {{ 1 }}; }}");
        fs::write(&file, &source).expect("matcher control source");
        let global = review_workspace_macro_definitions(&set);
        assert_eq!(global.errors.len(), 1, "{source}: {:?}", global.errors);
        assert!(global.errors[0].contains("macro matcher_only requires review"));
        let scoped = inspect_source_inputs(&set, &file, &source);
        assert_eq!(scoped.errors.len(), 1, "{source}: {:?}", scoped.errors);
        assert!(scoped.errors[0].contains("macro matcher_only requires review"));
    }
}

fn check_macro_output(definition: &str, expected: Option<&str>) {
    let fixture = TestSources::new(&format!("macro-output-{:?}", std::thread::current().id()));
    let root = fixture.0.canonicalize().expect("fixture root");
    let file = root.join("lib.rs");
    let source = format!("// café 🦀\n{definition}");
    fs::write(&file, &source).expect("macro fixture");
    let key = format!("lib.rs|bring|{}", source_hash(definition));
    let set = SourceSet {
        root,
        files: vec!["lib.rs".into()],
        canonical: [file.clone()].into(),
        macro_reviews: format!("{key}|Synthetic exact review.\n"),
    };
    let global = review_workspace_macro_definitions(&set);
    let scoped = inspect_source_inputs(&set, &file, &source);
    assert_eq!(global.reviewed, [key].into(), "{source}");
    assert_eq!(global.errors, scoped.errors, "{source}");
    if let Some(construct) = expected {
        assert!(
            matches!(&global.errors[..], [error] if
                error.contains(&format!("lib.rs:3: {construct} in macro definition bring"))
                && error.contains("restructure: write the code inline in a reviewed file")),
            "file-bringing macro accepted or unclear: {source} {:?}",
            global.errors
        );
    } else {
        validate_macro_review_table(&global, &set.macro_reviews);
    }
}

#[test]
fn macro_output_refuses_includes() {
    for (definition, construct) in [
        (
            "macro_rules! bring { () => {\ninclude!(\"expr.inc\") } }",
            "include!",
        ),
        (
            "macro_rules! bring { () => {\ninclude!(\"items.inc\"); }; }",
            "include!",
        ),
        (
            "#[macro_export] macro_rules! bring { () => {\n::core::r#include /* gap */ ![\"shared.inc\"] } }",
            "include!",
        ),
        (
            "macro_rules! bring { ($file:literal) => {\ninclude!($file) } }",
            "include!",
        ),
        (
            "macro_rules! bring [ () => (1); ($f:expr) => [\nstd::include_str!{$f}] ];",
            "include_str!",
        ),
        (
            "macro_rules! bring ( () => {\nuse core::include_str as text; text!(\"x\") } );",
            "include_str!",
        ),
        (
            "macro_rules! bring { ($bang:tt) => {\ninclude $bang (\"file.inc\") } }",
            "include!",
        ),
    ] {
        check_macro_output(definition, Some(construct));
    }
}

#[test]
fn macro_output_refuses_module_files() {
    for (output, construct) in [
        ("pub mod child;", "mod child;"),
        ("pub(crate) mod /* gap */ r#type;", "mod type;"),
        ("pub mod $name;", "mod $name;"),
        ("#[path = \"custom.rs\"] pub mod child;", "#[path = …]"),
        ("#[r#path = $name] mod inline {}", "#[path = …]"),
        (
            "#[cfg_attr(false, path = \"dir\")] mod inline {}",
            "#[path = …]",
        ),
        ("mod $($name)?;", "mod"),
    ] {
        let matcher = if output.contains("$(") {
            "$($name:ident)?"
        } else {
            "$name:ident"
        };
        let definition = format!("macro_rules! bring {{ ({matcher}) => {{\n{output} }} }}");
        check_macro_output(&definition, Some(construct));
    }
}

#[test]
fn macro_output_checks_nested_definitions_and_calls() {
    for (output, construct) in [
        (
            "macro_rules! nested { () => { include!(\"x\") }; }",
            "include!",
        ),
        (
            "macro_rules! middle { () => { macro_rules! leaf { () => { mod child; } } } }",
            "mod child;",
        ),
        ("other!({ include_str!(\"file\") })", "include_str!"),
        ("other!(mod child {})", "mod child;"),
        ("$(mod $name;)*", "mod $name;"),
        (
            "#[doc = core::include_str!(\"x\")] struct S;",
            "include_str!",
        ),
    ] {
        let definition = format!("macro_rules! bring {{ ($($name:ident)*) => {{\n{output} }} }}");
        check_macro_output(&definition, Some(construct));
    }
    // A caller can supply the keyword even when the helper only supplies
    // punctuation. Check the arguments before any substitution takes place.
    for (call, construct) in [
        ("forward!(core::include)", "include!"),
        ("forward!(r#include_str, \"x\")", "include_str!"),
        ("forward!(mod, child)", "mod"),
    ] {
        let source = format!("{IDENTITY_ALLOWANCE} fn save() {{ {call}; }}");
        assert_cross_file_refused("fixture.rs", &source, construct);
    }
}

#[test]
fn macro_output_checks_each_helper_across_files() {
    let fixture = TestSources::new("macro-chain");
    let root = fixture.0.canonicalize().expect("fixture root");
    let caller = "macro_rules! outer { () => { crate::middle!() } }";
    let middle = "#[macro_export] macro_rules! middle { () => { $crate::leaf!() } }";
    let leaf = "#[macro_export] macro_rules! leaf { () => { include!(\"x.inc\") } }";
    let mut set = SourceSet {
        root: root.clone(),
        files: Vec::new(),
        canonical: BTreeSet::new(),
        macro_reviews: String::new(),
    };
    for (file, name, definition, suffix) in [
        (
            "lib.rs",
            "outer",
            caller,
            "mod helpers; mod data; outer!();",
        ),
        ("helpers.rs", "middle", middle, ""),
        ("data.rs", "leaf", leaf, ""),
    ] {
        let path = root.join(file);
        fs::write(&path, format!("{definition}\n{suffix}")).expect("macro source");
        set.files.push(file.into());
        set.canonical.insert(path);
        set.macro_reviews.push_str(&format!(
            "{file}|{name}|{}|Synthetic helper.\n",
            source_hash(definition)
        ));
    }
    let review = review_workspace_macro_definitions(&set);
    assert_eq!(review.reviewed.len(), 3);
    assert!(matches!(&review.errors[..], [e] if
        e.contains("data.rs:1: include! in macro definition leaf")));

    fs::write(root.join("data.rs"), format!("#[cfg(test)] {leaf}")).expect("test helper");
    let test_only = review_workspace_macro_definitions(&set);
    assert!(test_only.errors.is_empty());
    assert_eq!(test_only.definitions.len(), 2);
}

#[test]
fn macro_output_keeps_matchers_inline_modules_and_data() {
    for definition in [
        r#"macro_rules! bring { (include!("x") mod child; #[path = "x"]) => { 1 } }"#,
        r#"macro_rules! bring { () => { /* mod child; */ "include!(\"x\")" } }"#,
        r#"macro_rules! bring { ($name:ident) => { pub mod $name { mod inner {} } } }"#,
        r#"macro_rules! bring { ($path:literal) => { ::std::include_bytes!($path) } }"#,
        r#"macro_rules! bring { () => { macro_rules! data { () => { include_bytes!("x") } } } }"#,
        r#"macro_rules! bring { () => { $crate::ordinary!() }; () => { bring!() } }"#,
    ] {
        check_macro_output(definition, None);
    }
    check_macro_output(
        "macro_rules! bring\n{ () => }",
        Some("unsupported macro arm"),
    );
}

#[test]
fn every_repetition_form_requires_review_in_every_scope() {
    let fixture = TestSources::new("macro-repetition-forms");
    let directory = fixture.0.canonicalize().expect("fixture root");
    fs::create_dir_all(directory.join("src")).expect("source directory");
    let file = directory.join("src/lib.rs");
    fs::write(&file, "").expect("source");
    for args in [vec!["init", "--quiet"], vec!["add", "src/lib.rs"]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&directory)
                .status()
                .expect("git")
                .success()
        );
    }
    let mut set = SourceSet::tracked(&directory);
    let cases: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/account_mutation_macro_forms.json"))
            .expect("reviewer forms");
    let scopes = [
        ("root", "@"),
        ("forbid-root", "#![forbid(clippy::disallowed_methods)]\n@"),
        ("inline", "mod holder { @ }"),
        (
            "protected-inline",
            "#[forbid(clippy::disallowed_methods)] mod holder { @ }",
        ),
        ("nested", "mod outer { mod inner { @ } }"),
        ("function", "fn holder() { @ }"),
        ("block", "const _: () = { @ };"),
        ("export", "#[macro_export] @"),
        ("reexport", "@ pub(crate) use candidate as renamed;"),
        ("conditional", "#[cfg(any())] @"),
    ];
    let mut rows = 0;
    for case in cases.as_array().expect("cases") {
        for (scope_name, scope) in scopes {
            let source = scope.replace(
                '@',
                &format!(
                    "macro_rules! candidate {{ {} }}",
                    case["body"].as_str().expect("body")
                ),
            );
            fs::write(&file, &source).expect("source");
            set.macro_reviews.clear();
            let global = review_workspace_macro_definitions(&set);
            assert!(
                global
                    .errors
                    .iter()
                    .any(|e| e.contains("macro candidate requires review")),
                "{} {scope_name}",
                case["label"]
            );
            let scoped = inspect_source_inputs(&set, &file, &source);
            assert!(
                scoped
                    .errors
                    .iter()
                    .any(|e| e.contains("macro candidate requires review")),
                "scoped {} {scope_name}",
                case["label"]
            );
            set.macro_reviews = global
                .definitions
                .values()
                .map(|key| format!("{key}|Synthetic scanner control.\n"))
                .collect();
            let reviewed = review_workspace_macro_definitions(&set);
            let scoped = inspect_source_inputs(&set, &file, &source);
            let label = case["label"].as_str().expect("label");
            let result = match label {
                "include-path-argument" | "import-keyword-optional" => {
                    assert_eq!(reviewed.errors, scoped.errors);
                    assert_eq!(reviewed.errors.len(), 1);
                    assert!(reviewed.errors[0].contains("include! in macro definition candidate"));
                    "file-refused"
                }
                _ => {
                    validate_macro_review_table(&reviewed, &set.macro_reviews);
                    assert!(scoped.errors.is_empty(), "reviewed {label} {scope_name}");
                    "reviewed"
                }
            };
            println!("MACRO-FORM|{label}|{scope_name}|requires-review|{result}");
            rows += 1;
        }
    }
    assert_eq!(rows, 300);
}

#[test]
fn macro_review_table_rejects_hash_path_duplicates_and_stale_rows() {
    let fixture = TestSources::new("macro-review-table");
    let directory = fixture.0.canonicalize().expect("fixture root");
    fs::create_dir_all(directory.join("src")).expect("source directory");
    let file = directory.join("src/lib.rs");
    let sibling = directory.join("src/sibling.rs");
    let source = "macro_rules! reviewed { ($value:expr) => { $value }; }";
    fs::write(&file, source).expect("source");
    fs::write(&sibling, "").expect("sibling");
    for args in [vec!["init", "--quiet"], vec!["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&directory)
                .status()
                .expect("git")
                .success()
        );
    }
    let mut set = SourceSet::tracked(&directory);
    set.macro_reviews.clear();
    let unreviewed = review_workspace_macro_definitions(&set);
    assert_eq!(unreviewed.errors.len(), 1);
    let key = unreviewed.definitions.values().next().expect("definition");
    assert_eq!(
        key,
        &format!(
            "src/lib.rs|reviewed|{:x}",
            Sha256::digest(source.as_bytes())
        )
    );
    let row = format!("{key}|Synthetic expression macro.\n");
    set.macro_reviews = row.clone();
    validate_macro_review_table(
        &review_workspace_macro_definitions(&set),
        &set.macro_reviews,
    );
    for edited in [
        source.replace("{ $value }", "{ $value + 1 }"),
        source.replace("{ $value }", "{  $value }"),
        source.replace("{ $value }", "{ /* note */ $value }"),
        format!("#[macro_export]\n{source}"),
    ] {
        fs::write(&file, &edited).expect("changed hash");
        assert!(
            !review_workspace_macro_definitions(&set).errors.is_empty(),
            "changed definition needs review: {edited}"
        );
        assert!(
            !inspect_source_inputs(&set, &file, &edited)
                .errors
                .is_empty()
        );
    }
    fs::write(&file, "").expect("removed definition");
    assert!(
        std::panic::catch_unwind(|| validate_macro_review_table(
            &review_workspace_macro_definitions(&set),
            &set.macro_reviews
        ))
        .is_err(),
        "stale review row must fail"
    );
    fs::write(&file, source).expect("restore");
    fs::write(&sibling, source).expect("same name and hash in another file");
    assert!(
        !review_workspace_macro_definitions(&set).errors.is_empty(),
        "another file needs its own review"
    );
    fs::write(&sibling, "").expect("restore sibling");
    assert!(
        std::panic::catch_unwind(|| macro_review_keys(&(row.clone() + &row))).is_err(),
        "duplicate table row must fail"
    );
    fs::write(&file, format!("{source}\n{source}")).expect("duplicate definition");
    assert!(
        std::panic::catch_unwind(|| assert_unique_definitions(
            &review_workspace_macro_definitions(&set).definitions
        ))
        .is_err(),
        "duplicate definition must fail"
    );
}

#[test]
fn test_only_macro_boundary_uses_exact_cfg_and_cargo_targets() {
    let fixture = TestSources::new("macro-test-boundary");
    let directory = fixture.0.canonicalize().expect("fixture root");
    fs::create_dir_all(directory.join("src")).expect("source directory");
    fs::create_dir_all(directory.join("tests")).expect("test directory");
    let file = directory.join("src/lib.rs");
    let definition = "macro_rules! only_test { () => { 1 }; }";
    for name in [
        "src/lib.rs",
        "src/helper_tests.rs",
        "src/helper.inc",
        "tests/helper.rs",
    ] {
        fs::write(directory.join(name), "").expect("source");
    }
    for args in [vec!["init", "--quiet"], vec!["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&directory)
                .status()
                .expect("git")
                .success()
        );
    }
    let set = SourceSet::tracked(&directory);
    for (name, root_source, helper, needs_review) in [
        (
            "cfg module",
            format!("#[cfg(test)] mod checks {{ {definition} }}"),
            "",
            false,
        ),
        (
            "test-only use",
            format!("#[cfg(test)] mod checks {{ {definition} fn value() {{ only_test!(); }} }}"),
            "",
            false,
        ),
        (
            "production use",
            format!(
                "#[cfg(test)] mod checks {{ #[macro_export] {definition} }} fn value() {{ crate::only_test!(); }}"
            ),
            "",
            false,
        ),
        (
            "production alias",
            format!(
                "#[cfg(test)] mod checks {{ #[macro_export] {definition} }} use crate::only_test as selected; fn value() {{ selected!(); }}"
            ),
            "",
            false,
        ),
        (
            "production raw alias",
            format!(
                "#[cfg(test)] mod checks {{ #[macro_export] {definition} }} use crate::r#only_test as r#selected; fn value() {{ r#selected!(); }}"
            ),
            "",
            false,
        ),
        (
            "production transcriber",
            format!(
                "#[cfg(test)] mod checks {{ #[macro_export] {definition} }} macro_rules! relay {{ () => {{ only_test!() }}; }} fn value() {{ relay!(); }}"
            ),
            "",
            false,
        ),
        (
            "test method",
            format!(
                "struct S; impl S {{ #[cfg(test)] fn check() {{ {definition} only_test!(); }} }}"
            ),
            "",
            false,
        ),
        (
            "test cfg file",
            "#[cfg(test)] mod helper_tests;".into(),
            definition,
            false,
        ),
        (
            "test include",
            "#[cfg(test)] include!(\"helper.inc\");".into(),
            "",
            false,
        ),
        ("filename alone", "".into(), definition, true),
        (
            "production module",
            "mod helper_tests;".into(),
            definition,
            true,
        ),
        (
            "mixed paths",
            "#[cfg(test)] mod helper_tests; #[path=\"helper_tests.rs\"] mod production;".into(),
            definition,
            true,
        ),
        (
            "production include",
            "include!(\"helper_tests.rs\");".into(),
            definition,
            true,
        ),
        ("test directory", "".into(), "", false),
        (
            "production test directory",
            "include!(\"../tests/helper.rs\");".into(),
            "",
            true,
        ),
        (
            "ordinary cfg",
            format!("#[cfg(any())] {definition}"),
            "",
            true,
        ),
    ] {
        fs::write(&file, root_source).expect("root");
        fs::write(directory.join("src/helper_tests.rs"), helper).expect("helper");
        fs::write(
            directory.join("src/helper.inc"),
            if name == "test include" {
                definition
            } else {
                ""
            },
        )
        .expect("include");
        fs::write(directory.join("tests/helper.rs"), definition).expect("test directory macro");
        let review = review_workspace_macro_definitions(&set);
        assert_eq!(
            review
                .errors
                .iter()
                .any(|e| e.contains("macro only_test requires review")),
            needs_review,
            "{name}: {:?}",
            review.errors
        );
        println!("TEST-MACRO|{name}|{needs_review}");
    }
    fs::write(
        &file,
        format!("{definition} #[cfg(test)] include!(\"../tests/helper.rs\");"),
    )
    .expect("production root");
    fs::write(directory.join("src/helper_tests.rs"), "").expect("restore helper");
    fs::write(
        directory.join("tests/helper.rs"),
        "include!(\"../src/lib.rs\");",
    )
    .expect("test reference to root");
    assert!(
        review_workspace_macro_definitions(&set)
            .errors
            .iter()
            .any(|e| e.contains("macro only_test requires review")),
        "test references must not hide production roots"
    );
    for path in EXEMPT_ROOTS {
        let file = directory.join(path);
        fs::create_dir_all(file.parent().expect("root parent")).expect("root directory");
        fs::write(file, "").expect("root source");
    }
    let account_root = directory.join("crates/haider-accounts/src/lib.rs");
    let helper = directory.join("crates/haider-accounts/src/helper_tests.rs");
    fs::write(&account_root, "#[cfg(test)] mod helper_tests;").expect("test-only declaration");
    fs::write(&helper, definition).expect("test helper");
    assert!(
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&directory)
            .status()
            .expect("track source")
            .success()
    );
    let walk_set = SourceSet::tracked(&directory);
    assert!(
        walk_exempt_sources(&walk_set).errors.is_empty(),
        "test-only helper must not need review in the scoped walk"
    );
    fs::write(
        &account_root,
        "#[cfg(test)] mod helper_tests; include!(\"helper_tests.rs\");",
    )
    .expect("production include");
    assert!(
        walk_exempt_sources(&walk_set)
            .errors
            .iter()
            .any(|e| e.contains("macro only_test requires review")),
        "production include must revoke the test-only exemption in the scoped walk"
    );

    for callee in [
        "include",
        "std::include",
        "::std::include",
        "core::include",
        "::core::include",
        "r#include",
        "std::r#include",
    ] {
        fs::write(
            &file,
            format!("#[cfg(test)] {callee}!(\"helper_tests.rs\");"),
        )
        .expect("test-only include");
        fs::write(directory.join("src/helper_tests.rs"), definition).expect("test-only helper");
        let review = review_workspace_macro_definitions(&set);
        assert!(
            review.errors.is_empty(),
            "test-only include spelling {callee}: {:?}",
            review.errors
        );
    }
}

#[test]
fn cargo_test_bench_and_example_files_have_no_macro_call_analysis() {
    let fixture = TestSources::new("cargo-macro-test-boundary");
    let directory = fixture.0.canonicalize().expect("fixture root");
    fs::create_dir_all(directory.join("src")).expect("source directory");
    let definition = "macro_rules! candidate { () => { 35 }; }";
    fs::write(directory.join("Cargo.toml"), "[package]\nname='macro-boundary'\nversion='0.1.0'\nedition='2024'\nautotests=false\nautobenches=false\nautoexamples=false\n[workspace]\n[[test]]\nname='check'\npath='check.inc'\n[[bench]]\nname='bench'\npath='bench.inc'\n[[example]]\nname='sample'\npath='sample.inc'\n").expect("manifest");
    fs::write(
        directory.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"macro-boundary\"\nversion = \"0.1.0\"\n",
    )
    .expect("lockfile");
    fs::write(directory.join("src/lib.rs"), "").expect("library");
    for file in ["check.inc", "bench.inc", "sample.inc"] {
        fs::write(directory.join(file), definition).expect("test target");
    }
    for file in ["tests/check.rs", "benches/check.rs"] {
        fs::create_dir_all(directory.join(file).parent().expect("parent")).expect("test directory");
        fs::write(directory.join(file), definition).expect("test source");
    }
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&directory)
                .status()
                .expect("git")
                .success()
        );
    }
    let set = SourceSet::tracked(&directory);
    let review = review_workspace_macro_definitions(&set);
    assert!(
        review.errors.is_empty(),
        "test/bench/example targets: {:?}",
        review.errors
    );
    for file in [
        "check.inc",
        "bench.inc",
        "sample.inc",
        "tests/check.rs",
        "benches/check.rs",
    ] {
        fs::write(
            directory.join("src/lib.rs"),
            format!("include!(\"../{file}\");"),
        )
        .expect("production include");
        assert!(
            review_workspace_macro_definitions(&set)
                .errors
                .iter()
                .any(|e| e.contains("macro candidate requires review")),
            "production include must be reviewed: {file}"
        );
    }
    for source in [
        "#[cfg(test)] fn check() { macro_rules! format { () => { 35 }; } let _ = format!(); } pub fn value() -> String { format!(\"ok\") }",
        "#[cfg(test)] mod checks { #[macro_export] macro_rules! candidate { () => { 35 }; } } #[cfg(test)] use candidate as selected; #[cfg(not(test))] use std::line as selected; pub fn value() -> u32 { selected!() }",
    ] {
        fs::write(directory.join("src/lib.rs"), source).expect("test code");
        assert!(
            review_workspace_macro_definitions(&set).errors.is_empty(),
            "calls and aliases cannot revoke an exact test boundary"
        );
        fs::write(
            directory.join("src/lib.rs"),
            source.replace("#[cfg(test)]", "#[cfg(any(test, feature=\"fixture\"))]"),
        )
        .expect("compound gate");
        assert!(
            !review_workspace_macro_definitions(&set).errors.is_empty(),
            "compound test cfg does not grant exemption"
        );
    }
}

#[test]
fn unicode_test_regions_preserve_production_definitions_and_review_rows() {
    let fixture = TestSources::new("unicode-test-regions");
    let directory = fixture.0.canonicalize().expect("fixture root");
    fs::create_dir_all(directory.join("src")).expect("source directory");
    let file = directory.join("src/lib.rs");
    fs::write(&file, "").expect("source");
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&directory)
                .status()
                .expect("git")
                .success()
        );
    }
    let mut set = SourceSet::tracked(&directory);
    let definition = "macro_rules! candidate { () => { 35 }; }";
    for text in ["été", "漢字", "فارسی", "😀", "ascii", "e\\u{e9}"] {
        for (prefix, suffix) in [
            ("", ""),
            ("#![forbid(clippy::disallowed_methods)]", ""),
            ("mod inner {", "}"),
            ("mod outer { mod inner {", "}}"),
            ("fn value() {", "}"),
            ("const _: () = {", "};"),
            ("struct S; impl S { fn value() {", "}}"),
            ("#[cfg(feature=\"fixture\")] mod inner {", "}"),
            ("", "pub(crate) use candidate;"),
            ("mod inner {", "pub(crate) use candidate; }"),
        ] {
            let source =
                format!("{prefix} #[cfg(test)] const _: &str = \"{text}\"; {definition} {suffix}");
            fs::write(&file, &source).expect("source");
            let review = review_workspace_macro_definitions(&set);
            assert_eq!(
                review.definitions.len(),
                1,
                "definition lost: {source}: {:?}",
                review.errors
            );
            assert_eq!(
                review.errors.len(),
                1,
                "unreviewed definition must fail: {source}"
            );
            set.macro_reviews = review
                .definitions
                .values()
                .map(|key| format!("{key}|Synthetic exact review.\n"))
                .collect();
            let reviewed = review_workspace_macro_definitions(&set);
            assert!(
                reviewed.errors.is_empty(),
                "Unicode must preserve review: {:?}",
                reviewed.errors
            );
            validate_macro_review_table(&reviewed, &set.macro_reviews);
            set.macro_reviews.clear();
        }
        for prefix in [
            format!("const _: &str = \"{text}\"; "),
            format!("/* {text} */ "),
            format!("\u{feff}#!/usr/bin/env rust-script {text}\n"),
        ] {
            let source = format!(
                "{prefix} #[cfg(test)] fn check() {{ let _ = \"{text}\"; }} #[cfg(test)] mod nested {{ #[cfg(test)] fn check() {{}} }} {definition}"
            );
            fs::write(&file, &source).expect("source");
            assert_eq!(
                review_workspace_macro_definitions(&set).definitions.len(),
                1,
                "prefix and multiple test spans: {source}"
            );
        }
        // Sibling policy filtering shares the same checked byte conversion.
        for source in [
            format!(
                "#[cfg(test)] const _: &str = \"{text}\"; #[allow(clippy::all)] fn value() {{}}"
            ),
            format!(
                "// {text}\n#[cfg(test)] fn check() {{ let _ = \"{text}\"; }} #[allow(clippy::all)] fn value() {{}}"
            ),
        ] {
            assert!(raw_policy_tokens(
                &production_text(&source, false).expect("valid Unicode source")
            ));
        }
    }
}

#[test]
fn macro_test_boundary_requires_exact_cfg_test() {
    let definition = "macro_rules! candidate { () => { 35 }; }";
    for gate in [
        "any(test, feature=\"fixture\")",
        "all(test, feature=\"fixture\")",
        "all(test)",
        "any(test)",
        "feature=\"fixture\"",
        "any()",
        "not(not(test))",
    ] {
        let source = format!("#[cfg({gate})] {definition}");
        assert!(
            without_test_code(&source)
                .expect("valid cfg source")
                .contains("macro_rules"),
            "only exact cfg(test) is test-only: {gate}"
        );
    }
    for source in [
        format!("#[cfg(test)] {definition}"),
        format!("#[cfg(test)] mod checks {{ {definition} }}"),
        format!("struct S; impl S {{ #[cfg(test)] fn check() {{ {definition} }} }}"),
        format!("trait S {{ #[cfg(test)] fn check() {{ {definition} }} }}"),
        "unsafe extern \"C\" { #[cfg(test)] fn check(value: [u8; { @ 1 }]); }"
            .replace('@', definition),
    ] {
        assert!(
            !without_test_code(&source)
                .expect("valid test source")
                .contains("macro_rules")
        );
    }
    for comment in ["/* été */", "/* 漢字 /* nested */ فارسی */", "// 😀\n"] {
        let source = format!("#! {comment} [cfg(any())] {definition}");
        assert!(
            without_test_code(&source)
                .expect("commented crate attribute")
                .contains("macro_rules"),
            "an attribute must not be removed as a shebang: {source}"
        );
        let source = format!("#! {comment} [cfg(test)] {definition}");
        assert!(
            !without_test_code(&source)
                .expect("commented test attribute")
                .contains("macro_rules"),
            "a parsed exact test attribute still establishes a boundary: {source}"
        );
    }
    for trivia in [
        " ",
        "\u{200e}\u{200f}",
        "/**/",
        "/*** ordinary */",
        "//// ordinary\n",
        "/* outer /* nested */ outer */",
    ] {
        assert_eq!(prefix_after_trivia(&format!("{trivia}[")), "[");
    }
    for token in [
        "/// doc",
        "//! doc",
        "/** doc */",
        "/*! doc */",
        "/* unfinished",
    ] {
        assert_eq!(prefix_after_trivia(token), token);
    }
    for prefix in ["#!/usr/bin/env rust-script\n", "#! arbitrary '(' \" 😀\n"] {
        for body in [definition.to_owned(), format!("{{ {definition} 1 }}")] {
            assert!(
                without_test_code(&format!("{prefix}{body}"))
                    .expect("shebang code input")
                    .contains("macro_rules")
            );
        }
    }
    let fixture = TestSources::new("production-tests-filename");
    let directory = fixture.0.canonicalize().expect("fixture root");
    fs::write(directory.join("lib.rs"), "mod helper_tests;").expect("production module");
    fs::write(directory.join("helper_tests.rs"), definition).expect("ordinary source");
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&directory)
                .status()
                .expect("git")
                .success()
        );
    }
    let set = SourceSet::tracked(&directory);
    for source in [
        "mod helper_tests;",
        "include!(\"helper_tests.rs\");",
        "external_macro! { #[cfg(test)] mod helper_tests; }",
    ] {
        fs::write(directory.join("lib.rs"), source).expect("production input");
        assert!(
            review_workspace_macro_definitions(&set)
                .errors
                .iter()
                .any(|e| e.contains("macro candidate requires review")),
            "non-test input needs review regardless of its filename: {source}"
        );
    }
}

#[test]
fn invalid_macro_source_and_spans_fail_closed() {
    for source in [
        "fn incomplete(",
        "fn incomplete() { let = 35; }",
        "macro_rules! candidate {",
        "#[cfg(test)] fn incomplete(",
    ] {
        assert!(
            without_test_code(source).is_err(),
            "guard must reject parse failure: {source}"
        );
        assert!(
            production_text(source, false).is_err(),
            "policy guard must reject parse failure: {source}"
        );
    }
    for position in [
        proc_macro2::LineColumn { line: 0, column: 0 },
        proc_macro2::LineColumn { line: 2, column: 0 },
        proc_macro2::LineColumn { line: 1, column: 2 },
    ] {
        assert!(source_byte_offset("😀", position).is_err());
    }
    assert_eq!(
        source_byte_offset("😀", proc_macro2::LineColumn { line: 1, column: 1 }),
        Ok(4)
    );
    assert_eq!(
        source_byte_offset("漢\nفارسی", proc_macro2::LineColumn { line: 2, column: 5 }),
        Ok("漢\nفارسی".len())
    );
    let span = syn::parse_file("fn longer() {} ").expect("source").span();
    assert!(remove_source_spans("", vec![span]).is_err());

    let fixture = TestSources::new("invalid-macro-source");
    fs::write(fixture.0.join("lib.rs"), "fn incomplete(").expect("invalid source");
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&fixture.0)
                .status()
                .expect("git")
                .success()
        );
    }
    let review = review_workspace_macro_definitions(&SourceSet::tracked(&fixture.0));
    assert!(
        review
            .errors
            .iter()
            .any(|error| error.contains("guard fails closed")
                && error.contains("source parse failed")),
        "parse failure was swallowed: {:?}",
        review.errors
    );
}

#[test]
fn source_prefix_acceptance_matches_rustc() {
    let fixture = TestSources::new("source-prefix-acceptance");
    let dir = fixture.0.canonicalize().expect("root");
    fs::create_dir_all(dir.join("src")).expect("src");
    for name in ["src/lib.rs", "src/value.inc"] {
        fs::write(dir.join(name), "").expect("source");
    }
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .expect("git")
                .success()
        );
    }
    let mut cases = Vec::new();
    for (name, prefix) in [
        ("plain", ""),
        ("bom", "\u{feff}"),
        ("shebang", "#!/usr/bin/env rust-script\n"),
        ("bom-shebang", "\u{feff}#!/usr/bin/env rust-script\n"),
        ("shebang-crlf", "#!/usr/bin/env rust-script\r\n"),
        (
            "single-quoted-shebang",
            "#!/usr/bin/env -S rust-script 'two words'\n",
        ),
        (
            "double-quoted-shebang",
            "#!/usr/bin/env -S rust-script \"two words\"\n",
        ),
    ] {
        for (form, body, parent, context) in [
            (
                "item",
                "pub const VALUE:u32 = 29;",
                "include!(\"value.inc\");",
                InputContext::Items,
            ),
            (
                "expression",
                "29u32",
                "pub const VALUE:u32 = include!(\"value.inc\");",
                InputContext::Expression,
            ),
            (
                "block",
                "{ 29u32 }",
                "pub const VALUE:u32 = include!(\"value.inc\");",
                InputContext::Expression,
            ),
            (
                "opaque",
                "29u32",
                "pub fn value() { assert_eq!(include!(\"value.inc\"), 29u32); }",
                InputContext::Opaque,
            ),
        ] {
            cases.push((
                format!("{name}/{form}"),
                format!("{prefix}{body}\n"),
                parent,
                context,
                false,
            ));
        }
    }
    for (name, prefix) in [
        ("plain-cfg", "#![cfg(test)]\n"),
        ("comment-cfg", "#! /* ordinary */ [cfg(test)]\n"),
        ("newline-cfg", "#!\n[cfg(test)]\n"),
        ("line-comment-cfg", "#! // ordinary\n[cfg(test)]\n"),
    ] {
        cases.push((
            name.into(),
            format!("{prefix}macro_rules! candidate {{ () => {{ 29u32 }}; }}\n"),
            "#[path=\"value.inc\"] mod fixture;",
            InputContext::Items,
            false,
        ));
    }
    for (name, prefix) in [
        ("plain", ""),
        ("bom", "\u{feff}"),
        ("shebang", "#!/usr/bin/env rust-script\n"),
        ("bom-shebang", "\u{feff}#!/usr/bin/env rust-script\n"),
    ] {
        for (form, body, review) in [
            (
                "matcher",
                "macro_rules! candidate { (include!(\"unused.inc\")) => {29u32}; () => {29u32}; } const _:u32 = candidate!();",
                true,
            ),
            (
                "module",
                "mod child { pub const VALUE:u32 = 29; } pub const VALUE:u32 = child::VALUE;",
                false,
            ),
        ] {
            cases.push((
                format!("{name}/{form}"),
                format!("{prefix}{body}\n"),
                "include!(\"value.inc\");",
                InputContext::Items,
                review,
            ));
        }
    }
    assert_eq!(cases.len(), 40);
    let mut valid = 0;
    for (name, source, parent, context, review) in cases {
        let file = dir.join("src/value.inc");
        fs::write(&file, &source).expect("value");
        fs::write(dir.join("src/lib.rs"), parent).expect("parent");
        let mut set = SourceSet::tracked(&dir);
        if review {
            set.macro_reviews = review_workspace_macro_definitions(&set)
                .definitions
                .values()
                .map(|key| format!("{key}|Synthetic fixed-value control.\n"))
                .collect();
        }
        let global = review_workspace_macro_definitions(&set);
        let scoped = inspect_context(&set, &file, &source, context);
        let compiler = std::process::Command::new("rustc")
            .args([
                "--edition=2024",
                "--crate-type=lib",
                "--emit=metadata",
                "-o",
            ])
            .arg(dir.join("syntax.rmeta"))
            .arg(dir.join("src/lib.rs"))
            .output()
            .expect("compiler");
        let accepted = compiler.status.success();
        assert_eq!(
            scoped.errors.is_empty(),
            accepted,
            "prefix acceptance: {name}: {:?}",
            scoped.errors
        );
        if accepted {
            valid += 1;
            assert!(
                global.errors.is_empty(),
                "valid global source: {name}: {:?}",
                global.errors
            );
        }
        println!(
            "SOURCE-PREFIX {name} compiler={} scoped={:?} global={:?}",
            compiler.status.code().unwrap_or(-1),
            scoped.errors,
            global.errors
        );
    }
    assert_eq!(
        valid, 25,
        "25 valid prefixes and 15 refused expression prefixes"
    );
}

#[test]
fn source_loader_preserves_lines_and_fails_closed() {
    for prefix in [
        "",
        "\u{feff}",
        "#!/usr/bin/env -S rust-script 'two words'\n",
        "\u{feff}#! 😀 ' \" (\r\n",
    ] {
        let source =
            format!("{prefix}/* 漢字 */ mod child {{}}\r\n#[cfg(test)] fn check() {{}}\r\n");
        let loaded = load_source(source.as_bytes()).expect("valid source loader");
        assert!(
            !loaded.text.starts_with('\u{feff}'),
            "source loader must strip BOM"
        );
        assert!(
            !loaded.text.contains("\r\n"),
            "source loader must normalize CRLF"
        );
        assert_eq!(
            loaded.text.matches('\n').count(),
            source.matches('\n').count(),
            "diagnostic lines must match original source"
        );
        assert!(
            !loaded.text.contains("rust-script"),
            "interpreter text must not reach token scanner"
        );
        let ast = syn::parse_file(&loaded.text).expect("loaded Rust source");
        let span = ast.items[0].span();
        assert_eq!(
            span.byte_range().start,
            source_byte_offset(&loaded.text, span.start()).expect("UTF-8 byte offset")
        );
        assert_eq!(
            span.start().line,
            if prefix.contains('\n') { 2 } else { 1 },
            "original diagnostic line"
        );
    }
    for source in [b"\xff".as_slice(), b"\xef\xbb\xbf\xff".as_slice()] {
        assert!(
            load_source(source)
                .err()
                .is_some_and(|error| error.contains("source loader: invalid UTF-8")),
            "loader errors must be returned without panic"
        );
    }
    let fixture = TestSources::new("source-loader-error");
    let file = fixture.0.join("lib.rs");
    fs::write(&file, [0xff]).expect("invalid source");
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&fixture.0)
                .status()
                .expect("git")
                .success()
        );
    }
    let set = SourceSet::tracked(&fixture.0);
    let global = review_workspace_macro_definitions(&set);
    assert!(
        global
            .errors
            .iter()
            .any(|error| error.contains("guard fails closed")
                && error.contains("source loader: invalid UTF-8")),
        "global loader failure: {:?}",
        global.errors
    );
    for file in [file, fixture.0.join("missing.rs")] {
        let scoped = inspect_loaded_input(
            &set,
            &file,
            read_source(&file),
            InputContext::Items,
            fixture.0.clone(),
            false,
        );
        assert!(
            scoped.errors.iter().any(
                |error| error.contains("guard fails closed") && error.contains("source loader")
            ),
            "scoped loader failure: {:?}",
            scoped.errors
        );
    }
}

#[test]
fn every_scanner_uses_the_shared_source_loader() {
    let ast =
        syn::parse_file(include_str!("account_mutation_inventory_tests.rs")).expect("guard source");
    let functions: BTreeMap<_, _> = ast
        .items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Fn(function)
                if !function
                    .attrs
                    .iter()
                    .any(|attr| attr.path().is_ident("test"))
                    || matches!(
                        function.sig.ident.to_string().as_str(),
                        "mutation_lint_suppressions_are_confined_to_reviewed_scopes"
                            | "compiler_forbids_cover_workspace_roots_and_daemon_modules"
                            | "source_generators_and_identifier_pasting_require_review"
                    ) =>
            {
                Some((
                    function.sig.ident.to_string(),
                    function.block.to_token_stream().to_string(),
                ))
            }
            _ => None,
        })
        .collect();
    for (name, body) in &functions {
        if body.contains("strip_prefix ('\\u{feff}')") || body.contains("replace (\"\\r\\n\"") {
            assert_eq!(name, "load_source", "a second source loader is forbidden");
        }
    }
    for (name, required) in [
        (
            "mutation_lint_suppressions_are_confined_to_reviewed_scopes",
            "load_source",
        ),
        (
            "compiler_forbids_cover_workspace_roots_and_daemon_modules",
            "read_source",
        ),
        (
            "source_generators_and_identifier_pasting_require_review",
            "read_source",
        ),
        ("read_source", "load_source"),
        ("production_text", "load_source"),
        ("without_test_code", "load_source"),
        ("review_workspace_macro_definitions", "read_source"),
        ("inspect_context_at_with_test", "load_source"),
        ("inspect_input_at_with_test", "load_source"),
        ("walk_exempt_sources", "read_source"),
    ] {
        assert!(
            functions
                .get(name)
                .is_some_and(|body| body.contains(required)),
            "{name} must use the shared source loader"
        );
    }
}

#[test]
fn source_prefix_repetition_matches_rustc() {
    let fixture = TestSources::new("r36-prefix-edges");
    let dir = fixture.0.canonicalize().expect("root");
    for file in ["lib.rs", "value.inc"] {
        fs::write(dir.join(file), "").expect("source");
    }
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .expect("git")
                .success()
        );
    }
    let set = SourceSet::tracked(&dir);
    let mut valid = 0;
    let mut rows = 0;
    for (name, prefix) in [
        ("plain", ""),
        ("one-bom", "\u{feff}"),
        ("comment-bom", "/* \u{feff} */"),
        ("bom-comment-bom", "\u{feff}/* \u{feff} */"),
        ("two-boms", "\u{feff}\u{feff}"),
        ("three-boms", "\u{feff}\u{feff}\u{feff}"),
        ("space-bom", " \u{feff}"),
        ("later-bom", "\n\u{feff}"),
        (
            "two-boms-shebang",
            "\u{feff}\u{feff}#!/usr/bin/env rust-script\n",
        ),
        (
            "two-shebangs",
            "#!/usr/bin/env rust-script\n#!/usr/bin/env rust-script\n",
        ),
    ] {
        for (form, body, parent, context) in [
            ("root", "const _: u32 = 36;", "", InputContext::Items),
            (
                "item",
                "const _: u32 = 36;",
                "include!(\"value.inc\");",
                InputContext::Items,
            ),
            (
                "module",
                "mod child { pub const VALUE:u32 = 36; } const _:u32 = child::VALUE;",
                "include!(\"value.inc\");",
                InputContext::Items,
            ),
            (
                "expression",
                "36u32",
                "const _:u32 = include!(\"value.inc\");",
                InputContext::Expression,
            ),
        ] {
            let source = format!("{prefix}{body}\n");
            let file = if form == "root" {
                dir.join("lib.rs")
            } else {
                dir.join("value.inc")
            };
            fs::write(dir.join("lib.rs"), parent).expect("parent");
            fs::write(&file, &source).expect("source");
            let scoped = inspect_context(&set, &file, &source, context);
            let global = review_workspace_macro_definitions(&set);
            let compiler = std::process::Command::new("rustc")
                .args([
                    "--edition=2024",
                    "--crate-type=lib",
                    "--emit=metadata",
                    "-o",
                ])
                .arg(dir.join("syntax.rmeta"))
                .arg(dir.join("lib.rs"))
                .output()
                .expect("rustc");
            let accepted = compiler.status.success();
            assert_eq!(
                scoped.errors.is_empty(),
                accepted,
                "prefix repetition acceptance: {name}/{form}: {:?}",
                scoped.errors
            );
            assert_eq!(
                global.errors.is_empty(),
                accepted,
                "global prefix repetition acceptance: {name}/{form}: {:?}",
                global.errors
            );
            valid += usize::from(accepted);
            rows += 1;
            println!(
                "R36-EDGE|{name}|{form}|scoped={:?}|global={:?}|compiler={}|{}",
                scoped.errors,
                global.errors,
                compiler.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&compiler.stderr).replace('\n', " ")
            );
        }
    }
    assert_eq!(rows, 40);
    assert_eq!(
        valid, 16,
        "valid ordinary and comment-contained BOM controls"
    );
}

#[test]
fn cfg_predicate_matrix_has_no_panics() {
    let fixture = TestSources::new("r30-cfg-parse");
    let dir = fixture.0.canonicalize().expect("synthetic fixture");
    let file = dir.join("lib.rs");
    fs::write(&file, "").expect("fixture source");
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .expect("fixture git")
                .success()
        );
    }
    let mut set = SourceSet::tracked(&dir);
    let mut valid = 0;
    let mut invalid = 0;
    for (name, gate) in [
        ("test", "test"),
        ("test-comma", "test,"),
        ("any", "any()"),
        ("any-comma", "any(),"),
        ("all", "all(test)"),
        ("all-comma", "all(test),"),
        ("any-inner-comma", "any(test,)"),
        ("any-both-comma", "any(test,),"),
        ("not", "not(test)"),
        ("not-comma", "not(test),"),
        ("true", "true"),
        ("false", "false"),
        ("true-comma", "true,"),
        ("false-comma", "false,"),
        ("raw-test", "r#test"),
        ("raw-test-comma", "r#test,"),
        ("empty-invalid", ""),
        ("two-invalid", "test,test"),
        ("all-boolean", "all(true,test)"),
        ("any-boolean", "any(false,test)"),
        ("not-true", "not(true)"),
        ("not-false", "not(false)"),
        ("string-predicate", "target_os=\"macos\""),
    ] {
        for (scope, body) in [
            ("item", format!("#[cfg({gate})] const _:u32 = 30;")),
            (
                "module",
                format!("#[cfg({gate})] mod inner {{ pub const VALUE:u32 = 30; }}"),
            ),
            (
                "root",
                format!("#![cfg({gate})]\npub const VALUE:u32 = 30;"),
            ),
        ] {
            fs::write(&file, &body).expect("synthetic fixture");
            let result = std::panic::catch_unwind(|| production_text(&body, false));
            assert!(result.is_ok(), "predicate parser panicked: {name}/{scope}");
            let classified = result.as_ref().expect("synthetic fixture");
            if name.ends_with("invalid") {
                let error = classified.as_ref().expect_err("invalid cfg fails closed");
                assert!(
                    error.contains("line 1:")
                        && error.contains("cfg")
                        && error.contains("restructure"),
                    "{error}"
                );
            } else {
                assert!(
                    classified.is_ok(),
                    "valid predicate: {name}/{scope}: {classified:?}"
                );
            }
            let compiler = std::process::Command::new("rustc")
                .args([
                    "--edition=2024",
                    "--crate-type=lib",
                    "--emit=metadata",
                    "-o",
                ])
                .arg(dir.join("syntax.rmeta"))
                .arg(&file)
                .output()
                .expect("synthetic fixture");
            assert_eq!(
                compiler.status.success(),
                !name.ends_with("invalid"),
                "rustc control: {name}/{scope}"
            );
            if compiler.status.success() {
                valid += 1;
                let definition = "macro_rules! candidate { () => { 37 }; }";
                let definition_source = match scope {
                    "item" => format!("#[cfg({gate})] {definition}"),
                    "module" => format!("#[cfg({gate})] mod inner {{ {definition} }}"),
                    _ => format!("#![cfg({gate})] {definition}"),
                };
                fs::write(&file, &definition_source).expect("definition source");
                set.macro_reviews.clear();
                let review = review_workspace_macro_definitions(&set);
                let test_only = matches!(name, "test" | "raw-test");
                assert_eq!(
                    review.definitions.len(),
                    usize::from(!test_only),
                    "definition classification: {name}/{scope}: {:?}",
                    review.errors
                );
                assert_eq!(
                    review.errors.is_empty(),
                    test_only,
                    "unreviewed definition must fail closed: {name}/{scope}"
                );
                set.macro_reviews = review
                    .definitions
                    .values()
                    .map(|key| format!("{key}|Synthetic fixed-value fixture.\n"))
                    .collect();
                assert!(
                    review_workspace_macro_definitions(&set).errors.is_empty(),
                    "reviewed definition: {name}/{scope}"
                );
            } else {
                invalid += 1;
            }
            println!(
                "R37-CFG|{name}|{scope}|compiler={}|policy={result:?}|{}",
                compiler.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&compiler.stderr).replace('\n', " ")
            );
        }
    }
    assert_eq!((valid, invalid), (63, 6));
    println!("CFG-PREDICATES valid={valid} invalid={invalid} panics=0");
}

#[test]
fn cfg_declaration_matrix_has_no_panics() {
    let fixture = TestSources::new("r30-cfg-scopes");
    let dir = fixture.0.canonicalize().expect("synthetic fixture");
    let file = dir.join("lib.rs");
    for (gate_name, gate) in [("comma", "#[cfg(test,)]"), ("control", "#[cfg(test)]")] {
        for (name, template) in [
            ("root", "#![cfg(TEST)] pub const VALUE:u32=30;"),
            ("constant", "@ pub const VALUE:u32=30;"),
            ("function", "@ pub fn value() {}"),
            ("module", "@ pub mod checks {}"),
            (
                "nested-module",
                "pub mod outer { @ pub const VALUE:u32=30; }",
            ),
            ("struct", "@ pub struct S;"),
            ("enum", "@ pub enum E {}"),
            ("impl", "pub struct S; @ impl S {}"),
            (
                "impl-method",
                "pub struct S; impl S { @ pub fn value() {} }",
            ),
            ("trait", "@ pub trait T {}"),
            ("trait-method", "pub trait T { @ fn value() {} }"),
            ("type", "@ pub type X=u32;"),
            ("static", "@ pub static VALUE:u32=30;"),
            ("import", "@ use std::fmt as r30_fmt;"),
            ("extern-crate", "@ extern crate std as r30_std;"),
            ("foreign-module", "@ unsafe extern \"C\" {}"),
            ("union", "@ pub union U { pub a:u32 }"),
            ("const-block", "const _:() = { @ const _:u32=30; };"),
        ] {
            let source = template.replace('@', gate).replace(
                "TEST",
                if gate_name == "comma" {
                    "test,"
                } else {
                    "test"
                },
            );
            fs::write(&file, &source).expect("synthetic fixture");
            let production = std::panic::catch_unwind(|| production_text(&source, false));
            let policy = std::panic::catch_unwind(|| {
                let ast = syn::parse_file(&source).expect("synthetic fixture");
                let mut allows = BTreeSet::new();
                let mut errors = Vec::new();
                Policy {
                    file: Path::new("lib.rs"),
                    source: &source,
                    allows: &mut allows,
                    errors: &mut errors,
                    approved: None,
                }
                .visit_file(&ast);
                errors
            });
            let compiler = std::process::Command::new("rustc")
                .args([
                    "--edition=2024",
                    "--crate-type=lib",
                    "--emit=metadata",
                    "-o",
                ])
                .arg(dir.join("syntax.rmeta"))
                .arg(&file)
                .output()
                .expect("synthetic fixture");
            assert!(
                compiler.status.success(),
                "rustc declaration control: {gate_name}/{name}"
            );
            assert!(
                production.is_ok() && production.as_ref().expect("synthetic fixture").is_ok(),
                "declaration parser: {gate_name}/{name}: {production:?}"
            );
            assert!(policy.is_ok(), "Policy parser panicked: {gate_name}/{name}");
            println!(
                "R37-CFG-SCOPE|{gate_name}|{name}|compiler={}|production={production:?}|policy={policy:?}|{}",
                compiler.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&compiler.stderr).replace('\n', " ")
            );
        }
    }
}

#[test]
fn cfg_allowances_count_as_production_and_report_errors() {
    for predicate in [
        "test",
        "any()",
        "true",
        "false",
        "all(true,test)",
        "any(false,test)",
        "not(true)",
        "not(false)",
        "any(test, x)",
    ] {
        for attribute in [
            format!(
                "#[cfg_attr({predicate}, allow(clippy::disallowed_methods, reason = \"synthetic\"))]"
            ),
            format!(
                "#[cfg_attr({predicate}, cfg_attr(false, allow(clippy::disallowed_methods, reason = \"synthetic\")))]"
            ),
            format!(
                "#[cfg({predicate})] #[allow(clippy::disallowed_methods, reason = \"synthetic\")]"
            ),
        ] {
            let source = format!("{attribute} fn write() {{}}");
            let ast = syn::parse_file(&source).expect("allowance fixture");
            let mut allows = BTreeSet::new();
            let mut errors = Vec::new();
            Policy {
                file: Path::new("allowance.rs"),
                source: &source,
                allows: &mut allows,
                errors: &mut errors,
                approved: None,
            }
            .visit_file(&ast);
            let exact_test = attribute.starts_with("#[cfg(test)]");
            assert!(errors.is_empty(), "{source}: {errors:?}");
            assert_eq!(
                allows.iter().any(|key| key.starts_with("allowance.rs|")),
                !exact_test,
                "conditional allowance must count: {source}"
            );
            assert_eq!(
                raw_policy_tokens(&production_text(&source, false).expect("valid allowance")),
                !exact_test,
                "raw allowance must count: {source}"
            );
        }
        let source = format!("#[cfg({predicate})] macro_rules! candidate {{ () => {{ 37 }}; }}");
        let remaining = without_test_code(&source).expect("valid macro predicate");
        assert_eq!(
            remaining.contains("macro_rules"),
            predicate != "test",
            "only exact cfg(test) is exempt: {predicate}"
        );
    }
    for predicate in ["true", "false", "any(test, x)"] {
        let source = format!(
            "// synthetic\n#[cfg_attr({predicate}, allow(clippy::disallowed_methods, reason = \"synthetic\"))] fn write() {{}}"
        );
        let ast = syn::parse_file(&source).expect("conditional allowance");
        let mut errors = Vec::new();
        Policy {
            file: Path::new("unreviewed.rs"),
            source: &source,
            allows: &mut BTreeSet::new(),
            errors: &mut errors,
            approved: Some(&BTreeSet::new()),
        }
        .visit_file(&ast);
        assert!(
            errors.iter().any(|error| error
                .contains("re-review required: unreviewed.rs:2 fn write: allowance cfg_attr")
                && error.contains("add a review row")),
            "{errors:?}"
        );
    }
    for attribute in [
        "cfg()",
        "cfg(test,test)",
        "cfg(not())",
        "cfg_attr()",
        "cfg_attr(false)",
        "cfg_attr(false, cfg())",
        "cfg_attr(all(true,), cfg_attr(test))",
    ] {
        let source = format!("// synthetic\n#[{attribute}] fn write() {{}}");
        let error = production_text(&source, false)
            .expect_err("invalid conditional attribute fails closed");
        assert!(
            error.contains("line 2:") && error.contains("cfg") && error.contains("restructure"),
            "{error}"
        );
        let ast = syn::parse_file(&source).expect("attribute token syntax");
        let mut errors = Vec::new();
        Policy {
            file: Path::new("invalid.rs"),
            source: &source,
            allows: &mut BTreeSet::new(),
            errors: &mut errors,
            approved: None,
        }
        .visit_file(&ast);
        assert!(errors.iter().all(|error| error.contains("invalid.rs: line 2:") && error.contains("restructure")), "{errors:?}");
        assert!(!errors.is_empty());
    }
    println!("CFG-ALLOWANCES rows=27 invalid=7 panics=0");
}

#[test]
fn conditional_attributes_keep_review_rows_and_source_inputs() {
    let source = "#[cfg_attr(test, allow(clippy::disallowed_methods, reason = \"synthetic\"))] fn write() {}";
    let mut approved = BTreeSet::new();
    Policy {
        file: Path::new("reviewed.rs"),
        source,
        allows: &mut approved,
        errors: &mut Vec::new(),
        approved: None,
    }
    .visit_file(&syn::parse_file(source).expect("conditional allowance"));
    assert_eq!(approved.len(), 1);
    for (predicate, accepted) in [
        ("test", true),
        ("true", false),
        ("false", false),
        ("any(test, x)", false),
    ] {
        let source = source.replace("cfg_attr(test,", &format!("cfg_attr({predicate},"));
        let ast = syn::parse_file(&source).expect("changed allowance");
        let mut errors = Vec::new();
        Policy {
            file: Path::new("reviewed.rs"),
            source: &source,
            allows: &mut BTreeSet::new(),
            errors: &mut errors,
            approved: Some(&approved),
        }
        .visit_file(&ast);
        assert_eq!(
            errors.is_empty(),
            accepted,
            "changed conditional allowance needs a review row: {predicate}"
        );
    }
}

#[test]
fn conditional_module_paths_keep_production_definitions() {
    let fixture = TestSources::new("cfg-module-paths");
    let dir = fixture.0.canonicalize().expect("fixture root");
    for (name, source) in [
        ("lib.rs", ""),
        ("ordinary.rs", ""),
        ("value.inc", "macro_rules! candidate { () => { 37 }; }"),
    ] {
        fs::write(dir.join(name), source).expect("source input");
    }
    for args in [["init", "--quiet"], ["add", "."]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .expect("fixture git")
                .success()
        );
    }
    let mut set = SourceSet::tracked(&dir);
    for predicate in [
        "true",
        "false",
        "all(true, test)",
        "any(false, test)",
        "not(false)",
    ] {
        for attribute in [
            format!("cfg_attr({predicate}, path = \"value.inc\")"),
            format!("cfg_attr({predicate}, cfg_attr(false, path = \"value.inc\"))"),
        ] {
            fs::write(dir.join("lib.rs"), format!("#[{attribute}] mod ordinary;"))
                .expect("conditional module");
            set.macro_reviews.clear();
            let review = review_workspace_macro_definitions(&set);
            assert_eq!(
                review.definitions.len(),
                1,
                "conditional module input must be reviewed: {attribute}: {:?}",
                review.errors
            );
            assert!(
                review.errors.iter().any(|error| error
                    .contains("value.inc:1: macro candidate requires review")
                    && error.contains("add an exact review row")),
                "{attribute}: {:?}",
                review.errors
            );
            set.macro_reviews = review
                .definitions
                .values()
                .map(|key| format!("{key}|Synthetic fixed-value fixture.\n"))
                .collect();
            assert!(
                review_workspace_macro_definitions(&set).errors.is_empty(),
                "reviewed input: {attribute}"
            );
        }
    }
}

#[test]
fn allowance_review_keys_reject_separator_collisions() {
    let file = "crates/haider-accounts/src/lib.rs";
    let key = include_str!("fixtures/account_mutation_allows.txt")
        .lines()
        .find(|row| row.starts_with(&format!("{file}|")))
        .expect("conditional root review");
    let source = IDENTITY_ALLOWANCE.to_owned() + " fn save() {}";
    let ast = syn::parse_file(&source).expect("colliding allowance fixture");
    let approved = BTreeSet::from([key.to_owned()]);
    let mut allows = BTreeSet::new();
    let mut errors = Vec::new();
    let collision = format!("{file}|");
    Policy {
        file: Path::new(&collision),
        source: &source,
        allows: &mut allows,
        errors: &mut errors,
        approved: Some(&approved),
    }
    .visit_file(&ast);
    assert!(
        allows.is_empty()
            && errors
                .iter()
                .any(|error| error.contains("allowance review key separator")
                    && error.contains(":1:")
                    && error.contains("rename")),
        "review key separator must fail closed: {allows:?} {errors:?}"
    );
    #[cfg(not(windows))]
    {
        let approved = BTreeSet::from(["reviewed/file.rs|f".to_owned()]);
        let mut allows = BTreeSet::new();
        let mut errors = Vec::new();
        Policy {
            file: Path::new(r"reviewed\file.rs"),
            source: &source,
            allows: &mut allows,
            errors: &mut errors,
            approved: Some(&approved),
        }
        .visit_file(&ast);
        assert!(
            allows.is_empty()
                && errors
                    .iter()
                    .any(|error| error.contains("native path separators")),
            "literal backslash source path must fail closed: {allows:?} {errors:?}"
        );
    }
    let source = read_source(&root().join(file)).expect("reviewed source");
    let ast = syn::parse_file(&source.text).expect("reviewed attributes");
    let mut allows = BTreeSet::new();
    let mut errors = Vec::new();
    Policy {
        file: Path::new(file),
        source: &source.text,
        allows: &mut allows,
        errors: &mut errors,
        approved: Some(&approved),
    }
    .visit_file(&ast);
    assert!(
        errors.is_empty(),
        "ordinary reviewed path stays accepted: {errors:?}"
    );
    assert_eq!(allows, approved);
}

fn allowance_fixture(
    source: &str,
    approved: Option<&BTreeSet<String>>,
) -> (BTreeSet<String>, Vec<String>) {
    allowance_fixture_at("fixture.rs", source, approved)
}

fn allowance_fixture_at(
    file: &str,
    source: &str,
    approved: Option<&BTreeSet<String>>,
) -> (BTreeSet<String>, Vec<String>) {
    let ast = syn::parse_file(source).expect("allowance fixture syntax");
    let mut allows = BTreeSet::new();
    let mut errors = Vec::new();
    Policy {
        file: Path::new(file),
        source,
        allows: &mut allows,
        errors: &mut errors,
        approved,
    }
    .visit_file(&ast);
    (allows, errors)
}

const IDENTITY_ALLOWANCE: &str =
    "#[allow(clippy::disallowed_methods, reason = \"Synthetic declaration identity check.\")]";

fn assert_cross_file_refused(file: &str, source: &str, input: &str) {
    // Even the exact review row for this declaration must not authorize it.
    let (review, _) = allowance_fixture_at(file, source, None);
    assert!(!review.is_empty(), "missing fixture allowance: {source}");
    let (rows, errors) = allowance_fixture_at(file, source, Some(&review));
    assert_eq!(rows, review);
    assert!(
        errors.iter().any(|message| {
            message.starts_with(&format!("{file}:"))
                && message.contains(&format!("{input} in allowance scope"))
                && message.contains("same file")
                && message.contains("restructure inline, or move the allowance onto the items in ")
        }),
        "cross-file allowance accepted or unclear: {source} {errors:?}"
    );
}

#[test]
fn allowance_scope_refuses_module_files() {
    for (name, body) in [
        ("ordinary", "mod ordinary;"),
        ("directory", "pub mod directory;"),
        ("path", "#[path = \"custom.rs\"] mod path;"),
        ("child", "mod inline { pub mod child; }"),
        ("transitive", "#[path = \"first.rs\"] mod transitive;"),
        (
            "type",
            "fn save() { #[path = \"raw.rs\"] mod /* child */ r#type; }",
        ),
        ("nested", "mod inline { wrap! { pub(crate) mod nested; } }"),
        ("gated", "mod inline { #[cfg(false)] mod gated; }"),
    ] {
        let source = format!("{IDENTITY_ALLOWANCE}\n{body}");
        assert_cross_file_refused("fixture.rs", &source, &format!("mod {name};"));
    }
    let inner = IDENTITY_ALLOWANCE.replace("#[", "#![");
    for source in [
        format!("{inner}\npub mod leaf;"),
        format!("mod inline {{ {inner} pub mod leaf; }}"),
        format!("mod inline {{ {IDENTITY_ALLOWANCE} pub mod leaf; }}"),
    ] {
        assert_cross_file_refused("child/mod.rs", &source, "mod leaf;");
    }
}

#[test]
fn allowance_scope_refuses_includes() {
    for body in [
        r#"mod items { include!("items.inc"); }"#,
        r#"fn expression() { include!("expr.inc") }"#,
        r#"impl S { include!("methods.inc"); }"#,
        r#"trait T { ::std::r#include! { "methods.inc" } }"#,
        r#"fn nested() { wrap!(inner!(core::include /* gap */ !["body.inc"])); }"#,
        r#"const N: u8 = include!(concat!("value", ".inc"));"#,
        r#"type Value = include!("ty.inc");"#,
        r#"include!("items.inc");"#,
    ] {
        assert_cross_file_refused(
            "fixture.rs",
            &format!("{IDENTITY_ALLOWANCE}\n{body}"),
            "include!",
        );
    }
    for body in [
        r#"#[doc = include_str!("source.rs")] struct S;"#,
        r#"fn source() { sink!(std::r#include_str!("source.rs")); }"#,
    ] {
        assert_cross_file_refused(
            "fixture.rs",
            &format!("{IDENTITY_ALLOWANCE}\n{body}"),
            "include_str!",
        );
    }
    let source = "#![warn(warnings, reason = \"fixture\")]\ninclude!(\"items.inc\");";
    assert_cross_file_refused("fixture.rs", source, "include!");
}

#[test]
fn allowance_scope_only_exempts_exact_test_roots() {
    let root = "crates/haider-accounts/src/lib.rs";
    let allow = r#"allow(clippy::disallowed_methods, reason = "fixture")"#;
    let test = format!("#![cfg_attr(test, {allow})]");
    for predicate in [
        "true",
        "false",
        "any(test, unix)",
        "all(test)",
        "not(test)",
        "test = \"yes\"",
    ] {
        let source = format!("#![cfg_attr({predicate}, {allow})]\nmod child;");
        assert_cross_file_refused(root, &source, "mod child;");
    }
    for source in [
        format!("#![{allow}] mod child;"),
        format!("{test}\n#![{allow}] mod child;"),
        format!("{test}\n{test} mod child;"),
        format!("#![cfg_attr(test, {allow}, {allow})] mod child;"),
        "#![cfg_attr(test, allow(warnings, reason = \"fixture\"))] mod child;".to_owned(),
        format!("#![cfg_attr(true, cfg_attr(test, {allow}))] mod child;"),
        format!("#[cfg_attr(test, {allow})] mod child;"),
        format!("mod inline {{ {test} mod child; }}"),
    ] {
        assert_cross_file_refused(root, &source, "mod child;");
    }
    for path in ["child/mod.rs", "crates/demo/src/lib.rs"] {
        assert_cross_file_refused(path, &format!("{test} mod child;"), "mod child;");
    }
}

#[test]
fn allowance_scope_keeps_inline_code_and_siblings() {
    for body in [
        r#"mod sibling; @ mod inline { pub fn save() {} }"#,
        r#"impl S { @ fn save() {} include!("other.inc"); }"#,
        r#"trait T { include!("other.inc"); @ fn save(); }"#,
        r#"mod inline { @ fn save() {} pub mod sibling; }"#,
        r#"@ fn save() { /* mod child; */ let _ = "include!(...)"; } include!("outside.inc");"#,
        r#"mod inline { @ fn save() {} include!("outside.inc"); }"#,
        r#"@ fn save() { mod child { pub fn inline() {} } }"#,
    ] {
        let source = body.replace('@', IDENTITY_ALLOWANCE);
        let (review, errors) = allowance_fixture(&source, None);
        assert!(errors.is_empty(), "{source}: {errors:?}");
        assert_eq!(review.len(), 1);
        assert_eq!(allowance_fixture(&source, Some(&review)), (review, vec![]));
    }
}

fn assert_review_revoked(before: &str, after: &str, label: &str) {
    let (review, errors) = allowance_fixture(before, None);
    assert!(
        errors.is_empty() && review.len() == 1,
        "{before}: {errors:?}"
    );
    let (changed, errors) = allowance_fixture(after, Some(&review));
    assert_ne!(review, changed, "edit retained its review: {after}");
    assert!(
        errors
            .iter()
            .any(|error| error.contains(label) && error.contains("add a review row")),
        "{errors:?}"
    );
    assert!(allowance_fixture(after, Some(&changed)).1.is_empty());
    assert!(allowance_fixture(before, Some(&review)).1.is_empty());
}

#[test]
fn allowance_review_binds_the_outermost_item() {
    let callbacks = format!(
        "mod selection {{ fn callbacks() -> Callbacks {{ Callbacks {{ active: Some({{\n{IDENTITY_ALLOWANCE} fn save() {{}} save }}), ..Callbacks::default() }} }} }}"
    );
    for changed in [
        callbacks.replace("active:", "next_turn:"),
        callbacks.replace("active:", "backup:"),
        callbacks.replace("callbacks()", "defaults()"),
        callbacks.replace("default()", "other()"),
        callbacks.replace(
            "mod selection {",
            "mod selection { #[cfg(test)] fn check() {}",
        ),
    ] {
        assert_review_revoked(
            &callbacks,
            &changed,
            "re-review required: fixture.rs:2 mod selection",
        );
    }
    assert_review_revoked(
        &callbacks,
        &callbacks.replace("selection", "fallback"),
        "re-review required: fixture.rs:2 mod fallback",
    );
    let (review, _) = allowance_fixture(&callbacks, None);
    let outside = format!("// تغییر 😀\nfn other() {{}} {callbacks} fn later() {{}}");
    assert_eq!(allowance_fixture(&outside, Some(&review)), (review, vec![]));
}

#[test]
fn allowance_review_uses_exact_source_bytes() {
    let original = format!("{IDENTITY_ALLOWANCE} fn save() {{}}");
    for edited in [
        "fn save() where {}",
        "fn save<>() {}",
        "fn save() { let _ = 1; }",
        "fn save() /* note */ {}",
        "fn  save() {}",
    ] {
        assert_review_revoked(
            &original,
            &format!("{IDENTITY_ALLOWANCE} {edited}"),
            "re-review required: fixture.rs:1 fn save",
        );
    }
    let implementation = format!("struct Store; impl Store {{ {original} }}");
    for header in ["impl<> Store", "impl Store where"] {
        assert_review_revoked(
            &implementation,
            &implementation.replace("impl Store", header),
            "re-review required: fixture.rs:1 impl",
        );
    }
    let attr = IDENTITY_ALLOWANCE.replace("allow(", "allow( /* 漢 */ ");
    let item = format!("/// 😀\nmod store {{ /* فارسی */ {attr} fn save() {{}} }}");
    let source = format!("// prefix\n{item} // suffix");
    let expected = format!(
        "fixture.rs|{:x}|{}|{:x}|{}",
        Sha256::digest(item.as_bytes()),
        item.find(&attr).expect("attribute"),
        Sha256::digest(attr.as_bytes()),
        item.find("clippy").expect("lint")
    );
    let rows = BTreeSet::from([expected]);
    assert_eq!(allowance_fixture(&source, Some(&rows)), (rows, vec![]));
    let file = format!("{} fn save() {{}}", IDENTITY_ALLOWANCE.replace("#[", "#!["));
    assert_review_revoked(
        &file,
        &format!("{file}\n"),
        "re-review required: fixture.rs:1 crate",
    );
}

#[test]
fn allowance_review_counts_each_grouped_lint() {
    let first = r#"allow(clippy::disallowed_methods, reason="Synthetic first")"#;
    let second = r#"allow(clippy::style, reason="Synthetic second")"#;
    for attrs in [
        format!("#[cfg_attr(true, {first}, {first})]"),
        format!("#[cfg_attr(true, {first}, {second})]"),
        format!("#[cfg_attr(true, {first}, cfg_attr(true, {second}))]"),
        format!("#[cfg_attr(false, {first}, {second})]"),
        format!("#[cfg_attr(true, cfg_attr(true, {first}), cfg_attr(false, {second}))]"),
        format!("#![cfg_attr(true, {first}, {second})]"),
        format!("#[{first}] #[{first}]"),
        r#"#[allow(clippy::style, clippy::style, reason="repeat")]"#.into(),
        r#"#[cfg_attr(false, allow(clippy::all, warnings, reason="both"))]"#.into(),
        r#"#[cfg_attr(true, inline, expect(clippy::style, reason="first"), warn(warnings, reason="second"))]"#.into(),
    ] {
        let source = format!("{attrs} pub fn save() {{}}");
        let (rows, errors) = allowance_fixture(&source, None);
        assert_eq!(rows.len(), 2, "two allowances require two review rows: {source}");
        assert!(errors.is_empty(), "{errors:?}");
        for row in &rows {
            let single = BTreeSet::from([row.clone()]);
            let (_, errors) = allowance_fixture(&source, Some(&single));
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains("re-review required"));
        }
        assert_eq!(allowance_fixture(&source, Some(&BTreeSet::new())).1.len(), 2);
        assert!(allowance_fixture(&source, Some(&rows)).1.is_empty());
    }
    let missing = format!("#[cfg_attr(true, {first}, allow(warnings))] fn save() {{}}");
    assert!(
        allowance_fixture(&missing, None)
            .1
            .iter()
            .any(|error| error.contains("add a reason"))
    );
    let plain = format!("#[cfg_attr(true, inline, {first})] fn save() {{}}");
    assert_eq!(allowance_fixture(&plain, None).0.len(), 1);
}

#[test]
fn allowance_review_fails_closed_on_invalid_spans_and_lint_syntax() {
    let source = format!("{IDENTITY_ALLOWANCE} fn save() {{}}");
    let mut errors = Vec::new();
    let mut allows = BTreeSet::new();
    Policy {
        file: Path::new("invalid.rs"),
        source: "",
        allows: &mut allows,
        errors: &mut errors,
        approved: None,
    }
    .visit_file(&syn::parse_file(&source).expect("fixture"));
    assert!(allows.is_empty());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("invalid.rs:1: invalid allowance source span"))
    );
    for source in [
        "#[allow(warnings, ,)] fn f() {}",
        "#[cfg_attr(false, allow(warnings, ,))] fn f() {}",
    ] {
        let (_, errors) = allowance_fixture(source, None);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("fixture.rs:1: invalid allowance")
                    && error.contains("restructure")),
            "{errors:?}"
        );
    }
}

#[test]
fn allowance_declaration_identity_matrix() {
    let function = format!("{IDENTITY_ALLOWANCE} pub fn import_env() {{}}");
    let (approved, errors) = allowance_fixture(&function, None);
    assert!(errors.is_empty());
    let mut cases = Vec::new();
    for (name, predicate) in [
        ("plain", ""),
        ("unix", "#[cfg(unix)]"),
        ("true", "#[cfg(true)]"),
        ("any-unix", "#[cfg(any(unix, windows))]"),
        ("all-unix", "#[cfg(all(unix, not(test)))]"),
        ("cfg-attr", "#[cfg_attr(unix, cfg(unix))]"),
        ("exact-test", "#[cfg(test)]"),
    ] {
        cases.push((format!("module-{name}"), format!("pub fn import_env() {{}} {predicate} {IDENTITY_ALLOWANCE} pub mod import_env {{ pub fn save() {{}} }}"), name == "exact-test"));
        cases.push((format!("trait-{name}"), format!("pub fn import_env() {{}} {predicate} {IDENTITY_ALLOWANCE} pub trait import_env {{ fn save() {{}} }}"), name == "exact-test"));
    }
    for (name, source) in [
        ("disjoint-functions", format!("#[cfg(windows)] {function} #[cfg(unix)] {function}")),
        ("disjoint-impl-methods", format!("struct S; #[cfg(windows)] impl S {{ {IDENTITY_ALLOWANCE} pub fn save() {{}} }} #[cfg(unix)] impl S {{ {IDENTITY_ALLOWANCE} pub fn save() {{}} }}")),
        ("raw-module", format!("pub fn import_env() {{}} {IDENTITY_ALLOWANCE} pub mod r#import_env {{ pub fn save() {{}} }}")),
        ("different-module", format!("pub fn import_env() {{}} {IDENTITY_ALLOWANCE} pub mod other {{ pub fn save() {{}} }}")),
        ("const-block", format!("pub fn import_env() {{}} pub const HANDLER: fn() = {{ {function} import_env }};")),
        ("static-block", format!("pub fn import_env() {{}} pub static HANDLER: fn() = {{ {function} import_env }};")),
        ("nested-block", format!("pub fn import_env() {{}} pub const HANDLER: fn() = {{ {{ {function} import_env }} }};")),
        ("two-blocks", format!("pub fn import_env() {{}} pub const A: fn() = {{ {function} import_env }}; pub const B: fn() = {{ {function} import_env }};")),
        ("different-const-function", format!("pub fn import_env() {{}} pub const HANDLER: fn() = {{ {IDENTITY_ALLOWANCE} fn other() {{}} other }};")),
        ("alias", format!("pub fn import_env() {{}} {IDENTITY_ALLOWANCE} pub use import_env as other;")),
        ("conditional-allowance", "pub fn import_env() {} #[cfg_attr(unix, allow(clippy::disallowed_methods, reason = \"Synthetic declaration identity check.\"))] pub mod import_env { pub fn save() {} }".into()),
        ("function-inside-function", format!("pub fn import_env() {{}} pub fn outer() {{ {function} import_env(); }}")),
    ] { cases.push((name.into(), source, false)); }
    cases.push(("exact-reviewed-function".into(), function, true));
    assert_eq!(cases.len(), 27);
    for (name, source, accepted) in cases {
        let (_, errors) = allowance_fixture(&source, Some(&approved));
        assert_eq!(errors.is_empty(), accepted, "{name}: {errors:?}");
        if !accepted {
            assert!(
                errors.iter().any(|e| e.contains("add a review row")),
                "{name}: {errors:?}"
            );
        }
        println!(
            "DECLARATION|{name}|{}",
            if accepted {
                "control"
            } else {
                "requires-review"
            }
        );
    }
}

#[test]
fn allowance_identity_binds_kind_item_and_attribute_tokens() {
    let function = format!("{IDENTITY_ALLOWANCE} fn same() {{}}");
    let module = format!("{IDENTITY_ALLOWANCE} mod same {{}}");
    let (fn_rows, _) = allowance_fixture(&function, None);
    let (mod_rows, _) = allowance_fixture(&module, None);
    assert_ne!(fn_rows, mod_rows);
    for changed in [
        function.replace("{}", "{ let _ = 1; }"),
        function
            .replace("pub fn", "fn")
            .replace("fn same", "unsafe fn same"),
        function.replace("Synthetic declaration identity check.", "A changed reason."),
        function.replace("allow(", "expect("),
    ] {
        assert!(
            !allowance_fixture(&changed, Some(&fn_rows)).1.is_empty(),
            "changed tokens revoke review: {changed}"
        );
    }
    assert_eq!(
        allowance_fixture(&function, Some(&fn_rows)).1,
        Vec::<String>::new()
    );
    assert_ne!(
        allowance_fixture(&function.replace("fn same", "fn   same"), Some(&fn_rows)).0,
        fn_rows
    );
}

#[test]
fn allowance_identity_covers_initializers_blocks_and_sibling_contexts() {
    let function = format!("{IDENTITY_ALLOWANCE} fn save() {{}}");
    let (approved, _) = allowance_fixture(&function, None);
    for (name, source) in [
        ("const", format!("const X: () = {{ {function} }};")),
        ("static", format!("static X: () = {{ {function} }};")),
        (
            "associated-const",
            format!("struct S; impl S {{ const X: () = {{ {function} }}; }}"),
        ),
        (
            "trait-const",
            format!("trait S {{ const X: () = {{ {function} }}; }}"),
        ),
        (
            "enum-discriminant",
            format!("enum E {{ A = {{ {function} 0 }} }}"),
        ),
        (
            "array-length",
            format!("type A = [u8; {{ {function} 0 }}];"),
        ),
        (
            "const-generic",
            format!("struct S<const N: usize>; type A = S<{{ {function} 0 }}>;"),
        ),
        (
            "inline-const",
            format!("fn outer() {{ const {{ {function} }}; }}"),
        ),
        (
            "closure",
            format!("fn outer() {{ let _ = || {{ {function} }}; }}"),
        ),
        (
            "nested-block",
            format!("fn outer() {{ {{ {{ {function} }} }} }}"),
        ),
    ] {
        let (rows, errors) = allowance_fixture(&source, Some(&approved));
        assert!(!errors.is_empty(), "{name} requires its own review row");
        assert_eq!(rows.len(), 1, "{name} nested allowance");
        assert!(
            allowance_fixture(&source, Some(&rows)).1.is_empty(),
            "{name} exact review control"
        );
        println!("IDENTITY-CONTEXT|{name}|requires-review|reviewed");
    }
    let source = format!("fn outer() {{ {{ {function} }} {{ {function} }} }}");
    let (rows, errors) = allowance_fixture(&source, None);
    assert!(errors.is_empty());
    assert_eq!(
        rows.len(),
        2,
        "identical helpers in different blocks have distinct byte offsets"
    );
    let one = BTreeSet::from([rows.first().expect("first block").clone()]);
    assert!(!allowance_fixture(&source, Some(&one)).1.is_empty());
}

#[test]
fn allowance_review_rows_match_one_to_one() {
    let source = format!("{IDENTITY_ALLOWANCE} fn f() {{}}");
    let (rows, errors) = allowance_fixture(&source, None);
    assert!(errors.is_empty());
    let row = rows.first().expect("row");
    assert!(
        allowance_review_rows(&format!("{row}\n{row}\n"))
            .expect_err("duplicate row")
            .contains("duplicate review row")
    );
    assert!(
        allowance_review_rows("fixture.rs|f")
            .expect_err("old key")
            .contains("invalid source hash or byte offset")
    );
    assert!(
        validate_allowance_reviews(&BTreeSet::new(), &rows)
            .expect_err("stale row")
            .contains("stale allowance review row")
    );
    assert!(
        validate_allowance_reviews(&rows, &BTreeSet::new())
            .expect_err("missing row")
            .contains("unmatched allowance")
    );
    let ast = syn::parse_file(&source).expect("fixture");
    let mut actual = rows.clone();
    let mut errors = Vec::new();
    Policy {
        file: Path::new("fixture.rs"),
        source: &source,
        allows: &mut actual,
        errors: &mut errors,
        approved: Some(&rows),
    }
    .visit_file(&ast);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("one review row matches multiple allowances")),
        "a repeated allowance must fail even when set membership agrees: {errors:?}"
    );
    let duplicate = format!("{source} {source}");
    assert!(
        allowance_fixture(&duplicate, Some(&rows))
            .1
            .iter()
            .any(|error| error.contains("one review row matches multiple allowances"))
    );
}

#[test]
fn allowance_identity_keeps_module_input_forms_separate() {
    let (approved, _) =
        allowance_fixture(&format!("{IDENTITY_ALLOWANCE} fn import_env() {{}}"), None);
    for (name, child) in [
        ("ordinary", "mod child;"),
        ("path", "#[path = \"child.rs\"] mod child;"),
        ("include", "include!(\"child.inc\");"),
    ] {
        let source = format!("{IDENTITY_ALLOWANCE} mod import_env {{ {child} }}");
        assert!(
            !allowance_fixture(&source, Some(&approved)).1.is_empty(),
            "{name} child cannot inherit a function's allowance review"
        );
        println!("IDENTITY-INPUT|{name}|requires-review");
    }
}

#[test]
fn allowance_identity_covers_direct_contexts_and_impl_headers() {
    for (kind, source) in [
        (
            "closure",
            format!("fn f() {{ let _ = {IDENTITY_ALLOWANCE} || {{}}; }}"),
        ),
        (
            "block",
            format!("fn f() {{ let _ = {IDENTITY_ALLOWANCE} {{ 0 }}; }}"),
        ),
        ("const", format!("{IDENTITY_ALLOWANCE} const X: () = ();")),
        ("static", format!("{IDENTITY_ALLOWANCE} static X: () = ();")),
        (
            "impl",
            format!("struct S; {IDENTITY_ALLOWANCE} impl S {{}}"),
        ),
        ("trait", format!("{IDENTITY_ALLOWANCE} trait S {{}}")),
        (
            "method",
            format!("struct S; impl S {{ {IDENTITY_ALLOWANCE} fn save() {{}} }}"),
        ),
    ] {
        let (rows, errors) = allowance_fixture(&source, None);
        assert!(errors.is_empty(), "{kind}: {errors:?}");
        assert_eq!(rows.len(), 1);
        assert!(allowance_fixture(&source, Some(&rows)).1.is_empty());
    }
    let source = format!(
        "struct S<T>(T); trait A {{}} impl<T: A> S<T> {{ {IDENTITY_ALLOWANCE} fn save() {{}} }}"
    );
    let (rows, errors) = allowance_fixture(&source, None);
    assert!(errors.is_empty());
    assert!(
        !allowance_fixture(&source.replace("T: A", "T: Send"), Some(&rows))
            .1
            .is_empty(),
        "changed impl bounds revoke a method's declaration identity"
    );
    let parameter = format!("fn f({IDENTITY_ALLOWANCE} value: u8) {{}}");
    let outer = format!("{IDENTITY_ALLOWANCE} fn f(value: u8) {{}}");
    let (approved, _) = allowance_fixture(&outer, None);
    let (rows, errors) = allowance_fixture(&parameter, Some(&approved));
    assert!(!errors.is_empty());
    assert_eq!(rows.len(), 1);
    assert!(allowance_fixture(&parameter, Some(&rows)).1.is_empty());
}
