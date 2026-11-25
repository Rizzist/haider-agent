//! Typed account mutation policy and the scopes allowed to implement it.
#![allow(clippy::expect_used)]
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};
use syn::{Attribute, ItemImpl, ItemMod, Meta};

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
}

fn contains_lint(tokens: TokenStream) -> bool {
    tokens.into_iter().any(|token| match token {
        // Raw identifiers resolve to the same lint in Rust attributes.
        TokenTree::Ident(ident) => ident == "disallowed_methods" || ident == "r#disallowed_methods",
        TokenTree::Group(group) => contains_lint(group.stream()),
        _ => false,
    })
}

// Evaluate the cfg with `test` false. Unknown platform/feature predicates
// remain unknown; only a definitely false condition exempts production lint.
fn cfg_without_test(meta: &Meta) -> Option<bool> {
    match meta {
        Meta::Path(path) if path.is_ident("test") => Some(false),
        Meta::List(list) => {
            let nested = list
                .parse_args_with(
                    syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
                )
                .expect("cfg arguments");
            let values: Vec<_> = nested.iter().map(cfg_without_test).collect();
            if list.path.is_ident("all") {
                if values.contains(&Some(false)) {
                    Some(false)
                } else if values.iter().all(|v| *v == Some(true)) {
                    Some(true)
                } else {
                    None
                }
            } else if list.path.is_ident("any") {
                if values.contains(&Some(true)) {
                    Some(true)
                } else if values.iter().all(|v| *v == Some(false)) {
                    Some(false)
                } else {
                    None
                }
            } else if list.path.is_ident("not") && values.len() == 1 {
                values[0].map(|value| !value)
            } else {
                None
            }
        }
        _ => None,
    }
}
fn implies_test(meta: &Meta) -> bool {
    cfg_without_test(meta) == Some(false)
}

fn test_only(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .any(|attr| implies_test(&attr.parse_args::<Meta>().expect("cfg")))
}

fn test_conditional_allow(attr: &Attribute) -> bool {
    if !attr.path().is_ident("cfg_attr") {
        return false;
    }
    let args = attr
        .parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        .expect("cfg_attr");
    args.first().is_some_and(implies_test)
}

struct Policy<'a> {
    file: &'a Path,
    base: PathBuf,
    scope: Vec<String>,
    inline: usize,
    test: bool,
    allows: &'a mut BTreeSet<String>,
    modules: &'a mut Vec<(PathBuf, bool)>,
}
impl Policy<'_> {
    fn scoped(&mut self, name: String, test: bool, visit: impl FnOnce(&mut Self)) {
        let prior = self.test;
        self.test |= test;
        self.scope.push(name);
        visit(self);
        self.scope.pop();
        self.test = prior;
    }
}
impl<'ast> Visit<'ast> for Policy<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs: &[Attribute] = match item {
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
        };
        let prior = self.test;
        self.test |= test_only(attrs);
        visit::visit_item(self, item);
        self.test = prior;
    }

    fn visit_macro(&mut self, item: &'ast syn::Macro) {
        assert!(
            self.test || !contains_lint(item.tokens.clone()),
            "mutation lint suppression in production macro: {}|{}",
            self.file.display(),
            self.scope.join("::")
        );
        visit::visit_macro(self, item);
    }
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if contains_lint(attr.meta.to_token_stream()) && !self.test && !test_conditional_allow(attr)
        {
            // The approved list records the exact item, not a file-wide waiver.
            let key = format!(
                "{}|{}",
                self.file.to_string_lossy().replace('\\', "/"),
                self.scope.join("::")
            );
            assert!(
                attr.meta.to_token_stream().to_string().contains("reason"),
                "suppression needs a reason: {key}"
            );
            self.allows.insert(key);
        }
        visit::visit_attribute(self, attr);
    }
    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.scoped(item.sig.ident.to_string(), test_only(&item.attrs), |v| {
            visit::visit_item_fn(v, item)
        });
    }
    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.scoped(item.sig.ident.to_string(), test_only(&item.attrs), |v| {
            visit::visit_impl_item_fn(v, item)
        });
    }
    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.scoped(item.sig.ident.to_string(), test_only(&item.attrs), |v| {
            visit::visit_trait_item_fn(v, item)
        });
    }
    fn visit_item_impl(&mut self, item: &'ast ItemImpl) {
        let name = format!(
            "impl {} for {}",
            item.trait_
                .as_ref()
                .map(|(_, p, _)| p.to_token_stream().to_string())
                .unwrap_or_default(),
            item.self_ty.to_token_stream()
        );
        self.scoped(name, test_only(&item.attrs), |v| {
            visit::visit_item_impl(v, item)
        });
    }
    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        self.scoped(item.ident.to_string(), test_only(&item.attrs), |v| {
            visit::visit_item_trait(v, item)
        });
    }
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        let test = self.test || test_only(&item.attrs);
        if item.content.is_none() && !self.base.as_os_str().is_empty() {
            let explicit = item
                .attrs
                .iter()
                .find(|a| a.path().is_ident("path"))
                .map(|a| {
                    let Meta::NameValue(value) = &a.meta else {
                        panic!("path attribute");
                    };
                    let syn::Expr::Lit(value) = &value.value else {
                        panic!("literal path");
                    };
                    let syn::Lit::Str(value) = &value.lit else {
                        panic!("string path");
                    };
                    if self.inline > 0 {
                        self.base.join(value.value())
                    } else {
                        self.file.parent().expect("parent").join(value.value())
                    }
                });
            let path = explicit.unwrap_or_else(|| {
                let direct = self.base.join(format!("{}.rs", item.ident));
                if root().join(&direct).is_file() {
                    direct
                } else {
                    self.base.join(item.ident.to_string()).join("mod.rs")
                }
            });
            self.modules.push((path, test));
        }
        let prior = self.base.clone();
        if item.content.is_some() {
            self.base.push(item.ident.to_string());
            self.inline += 1;
        }
        self.scoped(item.ident.to_string(), test, |v| {
            visit::visit_item_mod(v, item)
        });
        self.base = prior;
        if item.content.is_some() {
            self.inline -= 1;
        }
    }
}

fn sources(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("source directory").flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path != root().join("target") && path.file_name().is_none_or(|n| n != ".git") {
                sources(&path, files);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path.strip_prefix(root()).expect("workspace file").into());
        }
    }
}

#[test]
fn mutation_lint_suppressions_are_confined_to_reviewed_scopes() {
    let mut files = Vec::new();
    // Include vendored members and future source modules anywhere in the repo.
    sources(&root(), &mut files);
    let mut test_files = BTreeSet::new();
    let mut edges = BTreeMap::new();
    // Discover cfg(test) external modules, including test directories whose
    // filenames do not end in _tests.rs. Propagate through their module graph.
    for path in &files {
        let ast = syn::parse_file(&fs::read_to_string(root().join(path)).expect("Rust source"))
            .expect("valid Rust syntax");
        let base = if matches!(
            path.file_stem().and_then(|s| s.to_str()),
            Some("lib" | "main" | "mod")
        ) {
            path.parent().expect("parent").into()
        } else {
            path.with_extension("")
        };
        let mut modules = Vec::new();
        Policy {
            file: path,
            base,
            scope: Vec::new(),
            inline: 0,
            test: false,
            allows: &mut BTreeSet::new(),
            modules: &mut modules,
        }
        .visit_file(&ast);
        for (child, test) in &modules {
            if *test {
                test_files.insert(child.clone());
            }
        }
        edges.insert(path.clone(), modules);
        if path.components().any(|p| p.as_os_str() == "tests") {
            test_files.insert(path.clone());
        }
    }
    loop {
        let prior = test_files.len();
        for (parent, children) in &edges {
            if test_files.contains(parent) {
                test_files.extend(children.iter().map(|(p, _)| p.clone()));
            }
        }
        if prior == test_files.len() {
            break;
        }
    }
    let mut actual = BTreeSet::new();
    for path in &files {
        let source = fs::read_to_string(root().join(path)).expect("Rust source");
        // An attribute must spell this Rust identifier, even with arbitrary
        // whitespace/comments around the path. Parse every candidate as Rust.
        if !source.contains("disallowed_methods") {
            continue;
        }
        let ast = syn::parse_file(&source).expect("valid Rust syntax");
        Policy {
            file: path,
            base: PathBuf::new(),
            scope: Vec::new(),
            inline: 0,
            test: test_files.contains(path),
            allows: &mut actual,
            modules: &mut Vec::new(),
        }
        .visit_file(&ast);
    }
    let approved: BTreeSet<_> = include_str!("fixtures/account_mutation_allows.txt")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        actual, approved,
        "unreviewed account mutation lint suppression; only lifecycle and documented internal/staging/non-account scopes may allow it"
    );
}

#[test]
fn suppression_parser_recognizes_attribute_forms_and_ignores_comments() {
    let ast =
        syn::parse_file("#[allow(clippy::disallowed_methods, reason = \"fixture\")] fn f() {}")
            .expect("Windows path fixture");
    let mut allows = BTreeSet::new();
    Policy {
        file: Path::new(r"vendor\crossterm\src\lib.rs"),
        base: PathBuf::new(),
        scope: Vec::new(),
        inline: 0,
        test: false,
        allows: &mut allows,
        modules: &mut Vec::new(),
    }
    .visit_file(&ast);
    assert_eq!(
        allows,
        BTreeSet::from(["vendor/crossterm/src/lib.rs|f".to_owned()]),
        "approval keys must be identical on Windows and Unix"
    );

    for source in [
        "#[allow(clippy::disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#[expect (clippy :: disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#[allow(clippy::r#disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#[expect(clippy::r#disallowed_methods, reason = \"fixture\")] fn f() {}",
        "#![allow(clippy::disallowed_methods, reason = \"fixture\")]",
        "#[cfg_attr(unix, allow(clippy::disallowed_methods, reason = \"fixture\"))] fn f() {}",
    ] {
        let ast = syn::parse_file(source).expect("fixture");
        let mut allows = BTreeSet::new();
        Policy {
            file: Path::new("fixture.rs"),
            base: PathBuf::new(),
            scope: Vec::new(),
            inline: 0,
            test: false,
            allows: &mut allows,
            modules: &mut Vec::new(),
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
        "#[cfg_attr(test, allow(clippy::disallowed_methods))] fn f() {}",
        "#[cfg_attr(not(not(test)), allow(clippy::disallowed_methods))] fn f() {}",
        "#[cfg(not(any(not(test), unix)))] #[allow(clippy::disallowed_methods)] fn f() {}",
        "#[cfg(all(unix, test))] #[expect(clippy::disallowed_methods)] fn f() {}",
    ] {
        let ast = syn::parse_file(source).expect("control");
        let mut allows = BTreeSet::new();
        Policy {
            file: Path::new("fixture.rs"),
            base: PathBuf::new(),
            scope: Vec::new(),
            inline: 0,
            test: false,
            allows: &mut allows,
            modules: &mut Vec::new(),
        }
        .visit_file(&ast);
        assert!(
            allows.is_empty(),
            "test-only suppression or comment is exempt: {source}"
        );
    }
    assert!(
        std::panic::catch_unwind(|| {
            let ast = syn::parse_file(
                "macro_rules! bypass { () => { #[allow(clippy::disallowed_methods)] fn f() {} }; }",
            )
            .expect("macro fixture");
            Policy {
                file: Path::new("fixture.rs"),
                base: PathBuf::new(),
                scope: Vec::new(),
                inline: 0,
                test: false,
                allows: &mut BTreeSet::new(),
                modules: &mut Vec::new(),
            }
            .visit_file(&ast);
        })
        .is_err(),
        "a macro cannot hide a production lint suppression"
    );
}
