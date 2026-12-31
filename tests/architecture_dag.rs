//! `syn` 2 AST module-dependency DAG gate (`docs/60-structural-hardening-roadmap.md` §W1a).
//!
//! Checks production imports between top-level layers, from binary command
//! modules to library roots, and among MCP handlers. The UI cue formatter
//! must remain independent of DOM discovery. Follows direct qualified paths
//! in macros but does not expand them or resolve arbitrary type aliases.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, ImplItem, Item, ItemUse, Path as SynPath, Stmt, TraitItem, UseTree};

/// Canonical architectural layer index for every top-level module in `src/lib.rs`
/// (lower index = lower layer; allowed edges go strictly `src_layer >= dst_layer`).
fn module_layer(module: &str) -> Option<(u8, &'static str)> {
    Some(match module {
        // Layer 0: pure foundation (zero upward imports)
        "anchored_file" | "calendar" | "fs_private" | "http_evidence" | "json_fields" | "log"
        | "net_identity" | "politeness" | "surface" | "work" => (0, "foundation"),
        // Layer 1: auth
        "auth" => (1, "auth"),
        // Layer 2: policy
        "policy" => (2, "policy"),
        // Layer 3: extract (+ artifacts)
        "extract" | "artifacts" => (3, "extract"),
        // Layer 4: classify (DOM-backed response/challenge/shell classification)
        "classify" => (4, "classify"),
        // Layer 5: transport + history
        "transport" | "history" => (5, "transport"),
        // Layer 6: daemon + core runtime handle + write-side usage ledger
        "daemon" | "runtime" | "usage" => (6, "daemon"),
        // Layer 7: fetch + site-native docs index discovery
        "docs_index" | "fetch" => (7, "fetch"),
        // Layer 8: crawl
        "crawl" => (8, "crawl"),
        // Layer 9: evidence
        "evidence" => (9, "evidence"),
        // Layer 10: search
        "search" => (10, "search"),
        // Layer 11: stats + shared option contract
        "arguments" | "stats" => (11, "stats"),
        // Layer 12: context
        "context" => (12, "context"),
        // Layer 13: mcp
        "mcp" => (13, "mcp"),
        // Layer 14: cli / surface contracts (+ reference, setup)
        "cli" | "reference" | "schema" | "setup" => (14, "cli"),
        _ => return None,
    })
}

/// Zero residual reverse edges: all production edges go strictly `src_layer >= dst_layer`.
const ALLOWED_REVERSE_EDGES: &[(&str, &str)] = &[];

fn consume_cfg_meta(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<()> {
    if meta.input.peek(syn::token::Paren) {
        meta.parse_nested_meta(|nested| consume_cfg_meta(&nested))
    } else if meta.input.peek(syn::Token![=]) {
        let _ = meta.value()?.parse::<Expr>()?;
        Ok(())
    } else {
        Ok(())
    }
}

fn cfg_meta_is_test_only(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<bool> {
    if meta.path.is_ident("test") {
        return Ok(true);
    }
    if meta.path.is_ident("all") {
        let mut has_test = false;
        meta.parse_nested_meta(|nested| {
            if cfg_meta_is_test_only(&nested)? {
                has_test = true;
            }
            Ok(())
        })?;
        return Ok(has_test);
    }
    consume_cfg_meta(meta)?;
    Ok(false)
}

fn has_test_fn_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || attr
                .path()
                .segments
                .last()
                .is_some_and(|seg| seg.ident == "test")
                && attr.path().segments.len() == 2
                && attr.path().segments[0].ident == "tokio"
    })
}

fn has_cfg_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let mut is_test_only = false;
        let _ = attr.parse_nested_meta(|meta| {
            if cfg_meta_is_test_only(&meta)? {
                is_test_only = true;
            }
            Ok(())
        });
        is_test_only
    })
}

fn item_attrs(item: &Item) -> Option<&[Attribute]> {
    match item {
        Item::Const(i) => Some(&i.attrs),
        Item::Enum(i) => Some(&i.attrs),
        Item::ExternCrate(i) => Some(&i.attrs),
        Item::Fn(i) => Some(&i.attrs),
        Item::ForeignMod(i) => Some(&i.attrs),
        Item::Impl(i) => Some(&i.attrs),
        Item::Macro(i) => Some(&i.attrs),
        Item::Mod(i) => Some(&i.attrs),
        Item::Static(i) => Some(&i.attrs),
        Item::Struct(i) => Some(&i.attrs),
        Item::Trait(i) => Some(&i.attrs),
        Item::TraitAlias(i) => Some(&i.attrs),
        Item::Type(i) => Some(&i.attrs),
        Item::Union(i) => Some(&i.attrs),
        Item::Use(i) => Some(&i.attrs),
        _ => None,
    }
}

fn impl_item_attrs(item: &ImplItem) -> Option<&[Attribute]> {
    match item {
        ImplItem::Const(i) => Some(&i.attrs),
        ImplItem::Fn(i) => Some(&i.attrs),
        ImplItem::Type(i) => Some(&i.attrs),
        ImplItem::Macro(i) => Some(&i.attrs),
        _ => None,
    }
}

fn trait_item_attrs(item: &TraitItem) -> Option<&[Attribute]> {
    match item {
        TraitItem::Const(i) => Some(&i.attrs),
        TraitItem::Fn(i) => Some(&i.attrs),
        TraitItem::Type(i) => Some(&i.attrs),
        TraitItem::Macro(i) => Some(&i.attrs),
        _ => None,
    }
}

fn expr_attrs(expr: &Expr) -> Option<&[Attribute]> {
    match expr {
        Expr::Array(e) => Some(&e.attrs),
        Expr::Assign(e) => Some(&e.attrs),
        Expr::Async(e) => Some(&e.attrs),
        Expr::Await(e) => Some(&e.attrs),
        Expr::Binary(e) => Some(&e.attrs),
        Expr::Block(e) => Some(&e.attrs),
        Expr::Break(e) => Some(&e.attrs),
        Expr::Call(e) => Some(&e.attrs),
        Expr::Cast(e) => Some(&e.attrs),
        Expr::Closure(e) => Some(&e.attrs),
        Expr::Const(e) => Some(&e.attrs),
        Expr::Continue(e) => Some(&e.attrs),
        Expr::Field(e) => Some(&e.attrs),
        Expr::ForLoop(e) => Some(&e.attrs),
        Expr::Group(e) => Some(&e.attrs),
        Expr::If(e) => Some(&e.attrs),
        Expr::Index(e) => Some(&e.attrs),
        Expr::Infer(e) => Some(&e.attrs),
        Expr::Let(e) => Some(&e.attrs),
        Expr::Lit(e) => Some(&e.attrs),
        Expr::Loop(e) => Some(&e.attrs),
        Expr::Macro(e) => Some(&e.attrs),
        Expr::Match(e) => Some(&e.attrs),
        Expr::MethodCall(e) => Some(&e.attrs),
        Expr::Paren(e) => Some(&e.attrs),
        Expr::Path(e) => Some(&e.attrs),
        Expr::Range(e) => Some(&e.attrs),
        Expr::RawAddr(e) => Some(&e.attrs),
        Expr::Reference(e) => Some(&e.attrs),
        Expr::Repeat(e) => Some(&e.attrs),
        Expr::Return(e) => Some(&e.attrs),
        Expr::Struct(e) => Some(&e.attrs),
        Expr::Try(e) => Some(&e.attrs),
        Expr::TryBlock(e) => Some(&e.attrs),
        Expr::Tuple(e) => Some(&e.attrs),
        Expr::Unary(e) => Some(&e.attrs),
        Expr::Unsafe(e) => Some(&e.attrs),
        Expr::While(e) => Some(&e.attrs),
        Expr::Yield(e) => Some(&e.attrs),
        _ => None,
    }
}

/// Flatten grouped and renamed imports while retaining the defining module.
/// The local binding can differ from its target in a parent re-export.
fn use_paths(tree: &UseTree, mut path: Vec<String>, emit: &mut impl FnMut(Vec<String>, String)) {
    let (name, rename) = match tree {
        UseTree::Path(p) => {
            path.push(p.ident.to_string());
            return use_paths(&p.tree, path, emit);
        }
        UseTree::Group(group) => {
            for item in &group.items {
                use_paths(item, path.clone(), emit);
            }
            return;
        }
        UseTree::Glob(_) => ("*".into(), None),
        UseTree::Name(n) => (n.ident.to_string(), None),
        UseTree::Rename(r) => (r.ident.to_string(), Some(r.rename.to_string())),
    };
    if name != "self" {
        path.push(name);
    }
    let binding = rename.unwrap_or_else(|| path.last().cloned().unwrap_or_default());
    emit(path, binding);
}

#[derive(Default)]
struct CrateEdgeVisitor {
    targets: BTreeSet<String>,
    // A path's leading super segments are relative to its enclosing module,
    // including any inline modules between the file and its use site.
    paths: BTreeSet<(usize, Vec<String>)>,
    inline_depth: usize,
}

impl CrateEdgeVisitor {
    fn new() -> Self {
        Self::default()
    }

    fn record(&mut self, path: Vec<String>) {
        if path.first().is_some_and(|root| root == "crate") {
            if let Some(target) = path.get(1).filter(|s| module_layer(s).is_some()) {
                self.targets.insert(target.clone());
            }
        }
        if matches!(
            path.first().map(String::as_str),
            Some("crate" | "super" | "pleb")
        ) {
            self.paths.insert((self.inline_depth, path));
        }
    }

    // syn deliberately leaves macro bodies opaque. Keep direct qualified
    // paths inside json!, format!, matches!, etc. without treating string
    // literals and comments as imports or trying to expand user macros.
    fn macro_paths(&mut self, stream: proc_macro2::TokenStream) {
        use proc_macro2::TokenTree::{Group, Ident, Punct};
        let tokens: Vec<_> = stream.into_iter().collect();
        let colon =
            |token: &proc_macro2::TokenTree| matches!(token, Punct(p) if p.as_char() == ':');
        let mut rest = tokens.as_slice();
        while let Some((token, tail)) = rest.split_first() {
            rest = tail;
            match token {
                Group(g) => self.macro_paths(g.stream()),
                Ident(first) if first == "crate" || first == "super" || first == "pleb" => {
                    let mut path = vec![first.to_string()];
                    while let [a, b, Ident(next), tail @ ..] = rest {
                        if !(colon(a) && colon(b)) {
                            break;
                        }
                        path.push(next.to_string());
                        rest = tail;
                    }
                    if path.len() >= 2 {
                        self.record(path);
                    }
                }
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for CrateEdgeVisitor {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if has_cfg_test_attr(&file.attrs) {
            return;
        }
        visit::visit_file(self, file);
    }

    fn visit_item(&mut self, item: &'ast Item) {
        if item_attrs(item).is_some_and(has_cfg_test_attr) {
            return;
        }
        if let Item::Fn(f) = item {
            if has_test_fn_attr(&f.attrs) {
                return;
            }
        }
        visit::visit_item(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        use_paths(&item.tree, Vec::new(), &mut |path, _| self.record(path));
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        if impl_item_attrs(item).is_some_and(has_cfg_test_attr) {
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        if trait_item_attrs(item).is_some_and(has_cfg_test_attr) {
            return;
        }
        visit::visit_trait_item(self, item);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        let attrs = match stmt {
            Stmt::Local(l) => Some(l.attrs.as_slice()),
            Stmt::Item(i) => item_attrs(i),
            Stmt::Expr(e, _) => expr_attrs(e),
            Stmt::Macro(m) => Some(m.attrs.as_slice()),
        };
        if attrs.is_some_and(has_cfg_test_attr) {
            return;
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if has_cfg_test_attr(&arm.attrs) {
            return;
        }
        visit::visit_arm(self, arm);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if expr_attrs(expr).is_some_and(has_cfg_test_attr) {
            return;
        }
        visit::visit_expr(self, expr);
    }

    // pub(super) and pub(in crate::module) restrict visibility, not imports.
    fn visit_visibility(&mut self, _visibility: &'ast syn::Visibility) {}

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        self.inline_depth += 1;
        visit::visit_item_mod(self, item);
        self.inline_depth -= 1;
    }

    fn visit_macro(&mut self, item: &'ast syn::Macro) {
        self.macro_paths(item.tokens.clone());
        visit::visit_macro(self, item);
    }

    fn visit_path(&mut self, path: &'ast SynPath) {
        if path
            .segments
            .first()
            .is_some_and(|s| s.ident == "crate" || s.ident == "super" || s.ident == "pleb")
        {
            self.record(path.segments.iter().map(|s| s.ident.to_string()).collect());
        }
        visit::visit_path(self, path);
    }
}

fn collect_out_of_line_cfg_test_mods(
    file_path: &Path,
    items: &[Item],
    out_files: &mut HashSet<PathBuf>,
    out_dirs: &mut HashSet<PathBuf>,
) {
    let parent = file_path.parent().unwrap_or_else(|| Path::new(""));
    let stem = file_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let child_root = if matches!(stem, "mod" | "lib" | "main") {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    };
    for item in items {
        let Item::Mod(m) = item else {
            continue;
        };
        if let Some((_, inner)) = &m.content {
            if !has_cfg_test_attr(&m.attrs) {
                collect_out_of_line_cfg_test_mods(file_path, inner, out_files, out_dirs);
            }
        } else if has_cfg_test_attr(&m.attrs) {
            let mut explicit_path = None;
            for attr in &m.attrs {
                if attr.path().is_ident("path") {
                    if let Ok(syn::MetaNameValue {
                        value:
                            Expr::Lit(syn::ExprLit {
                                lit: syn::Lit::Str(lit),
                                ..
                            }),
                        ..
                    }) = attr.meta.require_name_value()
                    {
                        explicit_path = Some(parent.join(lit.value()));
                    }
                }
            }
            if let Some(p) = explicit_path {
                out_files.insert(p);
            } else {
                let mod_name = m.ident.to_string();
                out_files.insert(child_root.join(format!("{mod_name}.rs")));
                let mod_dir = child_root.join(&mod_name);
                out_files.insert(mod_dir.join("mod.rs"));
                out_dirs.insert(mod_dir);
            }
        }
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn find_new_reverse_edges(
    edges: &BTreeMap<String, BTreeSet<String>>,
    allowlist: &BTreeSet<(&str, &str)>,
) -> Vec<String> {
    let mut violations = Vec::new();
    for (src, targets) in edges {
        let Some((src_layer, src_group)) = module_layer(src) else {
            continue;
        };
        for dst in targets {
            if src == dst {
                continue;
            }
            let Some((dst_layer, dst_group)) = module_layer(dst) else {
                continue;
            };
            if dst_layer > src_layer && !allowlist.contains(&(src.as_str(), dst.as_str())) {
                violations.push(format!(
                    "{src} ({src_group}, L{src_layer}) -> {dst} ({dst_group}, L{dst_layer})"
                ));
            }
        }
    }
    violations
}

fn find_strongly_connected_cycles(edges: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
    struct Tarjan<'a> {
        edges: &'a BTreeMap<String, BTreeSet<String>>,
        next_index: usize,
        indices: BTreeMap<String, usize>,
        lowlink: BTreeMap<String, usize>,
        stack: Vec<String>,
        on_stack: BTreeSet<String>,
        cycles: Vec<Vec<String>>,
    }

    impl Tarjan<'_> {
        fn visit(&mut self, node: &str) {
            let idx = self.next_index;
            self.next_index += 1;
            self.indices.insert(node.to_string(), idx);
            self.lowlink.insert(node.to_string(), idx);
            self.stack.push(node.to_string());
            self.on_stack.insert(node.to_string());

            if let Some(targets) = self.edges.get(node) {
                for next in targets {
                    if !self.indices.contains_key(next) {
                        self.visit(next);
                        let next_low = self.lowlink[next];
                        let cur_low = self.lowlink.get_mut(node).unwrap();
                        if next_low < *cur_low {
                            *cur_low = next_low;
                        }
                    } else if self.on_stack.contains(next) {
                        let next_idx = self.indices[next];
                        let cur_low = self.lowlink.get_mut(node).unwrap();
                        if next_idx < *cur_low {
                            *cur_low = next_idx;
                        }
                    }
                }
            }

            if self.lowlink[node] == idx {
                let mut component = Vec::new();
                while let Some(member) = self.stack.pop() {
                    self.on_stack.remove(&member);
                    let done = member == node;
                    component.push(member);
                    if done {
                        break;
                    }
                }
                if component.len() > 1 {
                    component.sort();
                    self.cycles.push(component);
                }
            }
        }
    }

    let mut nodes = BTreeSet::new();
    for (src, targets) in edges {
        nodes.insert(src.clone());
        for dst in targets {
            nodes.insert(dst.clone());
        }
    }
    let mut tarjan = Tarjan {
        edges,
        next_index: 0,
        indices: BTreeMap::new(),
        lowlink: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        cycles: Vec::new(),
    };
    for node in nodes {
        if !tarjan.indices.contains_key(&node) {
            tarjan.visit(&node);
        }
    }
    tarjan.cycles.sort();
    tarjan.cycles
}

fn scan_source_edges(src: &str) -> BTreeSet<String> {
    visited_fixture(src).targets
}

/// Root imports of the binary and its command modules. This is a ceiling
/// on direct dependencies, not an assertion that a module must stay public.
fn binary_roots(owner: &str) -> Option<&'static [&'static str]> {
    Some(match owner {
        "main" => &[
            "arguments",
            "auth",
            "cli",
            "context",
            "crawl",
            "daemon",
            "evidence",
            "extract",
            "fetch",
            "log",
            "mcp",
            "policy",
            "search",
            "setup",
            "stats",
            "surface",
            "transport",
        ],
        "auth_command" => &["auth", "cli", "context", "search", "surface"],
        "cli_output" => &[
            "arguments",
            "auth",
            "cli",
            "context",
            "daemon",
            "evidence",
            "extract",
            "fetch",
            "policy",
            "schema",
            "search",
            "surface",
            "transport",
        ],
        "doctor_command" => &[
            "arguments",
            "auth",
            "context",
            "daemon",
            "evidence",
            "extract",
            "search",
            "setup",
            "transport",
        ],
        "evidence_command" => &[
            "arguments",
            "cli",
            "context",
            "evidence",
            "fetch",
            "stats",
            "surface",
        ],
        "history_command" => &["cli", "context", "evidence", "history", "surface"],
        "skill_setup_command" => &["fetch", "search", "setup", "surface", "transport"],
        "stdout_target" => &[],
        _ => return None,
    })
}

fn binary_violations(owner: &str, visitor: &CrateEdgeVisitor) -> BTreeSet<String> {
    let allowed =
        binary_roots(owner).unwrap_or_else(|| panic!("unclassified source owner: {owner}"));
    visitor
        .paths
        .iter()
        .filter_map(|(_, path)| {
            if path[0] != "pleb" {
                return None;
            }
            let target = path.get(1).map_or("*", String::as_str);
            (!allowed.contains(&target)).then(|| format!("{owner} -> pleb::{target}"))
        })
        .collect()
}

/// A child can import another child's item by its re-exported name on
/// the parent. Track the defining child so such aliases do not hide cycles.
struct Siblings {
    root: &'static str,
    names: BTreeMap<String, String>,
}

impl Siblings {
    fn new(root: &'static str, file: &syn::File) -> Self {
        let mut names = BTreeMap::new();
        for item in &file.items {
            if let Item::Mod(module) = item {
                if !has_cfg_test_attr(&module.attrs) {
                    let name = module.ident.to_string();
                    names.insert(name.clone(), name);
                }
            }
        }
        let declared = names.clone();
        for item in &file.items {
            let Item::Use(import) = item else { continue };
            if has_cfg_test_attr(&import.attrs) {
                continue;
            }
            use_paths(&import.tree, Vec::new(), &mut |path, binding| {
                let relative = match path.as_slice() {
                    [prefix, name, rest @ ..] if prefix == "crate" && name == root => rest,
                    [prefix, rest @ ..] if prefix == "self" => rest,
                    rest => rest,
                };
                if let Some(child) = relative.first().filter(|name| declared.contains_key(*name)) {
                    assert_ne!(binding, "*", "name imports from {root}::{child} explicitly");
                    names.insert(binding, child.clone());
                }
            });
        }
        Self { root, names }
    }

    fn targets(&self, depth: usize, visitor: &CrateEdgeVisitor) -> BTreeSet<String> {
        let mut targets = BTreeSet::new();
        for (inline, path) in &visitor.paths {
            let relative = match path.as_slice() {
                [prefix, name, rest @ ..] if prefix == "crate" && name == self.root => rest,
                [prefix, ..] if prefix == "super" => {
                    let up = path.iter().take_while(|part| *part == "super").count();
                    let parent = depth + inline;
                    if up == parent {
                        &path[up..]
                    } else if up == parent + 1 && path.get(up).is_some_and(|v| v == self.root) {
                        &path[up + 1..]
                    } else {
                        continue;
                    }
                }
                _ => continue,
            };
            let symbol = relative.first().map_or("*", String::as_str);
            assert_ne!(
                symbol, "*",
                "name the imported {} members explicitly",
                self.root
            );
            if let Some(child) = self.names.get(symbol) {
                targets.insert(child.clone());
            }
        }
        targets
    }
}

#[test]
fn architecture_module_dag_blocks_new_reverse_edges() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let lib_rs = std::fs::read_to_string(src_dir.join("lib.rs")).expect("read src/lib.rs");
    let lib_ast = syn::parse_file(&lib_rs).expect("parse src/lib.rs");

    // Verify every top-level module declared in src/lib.rs is explicitly assigned a layer.
    let mut unmapped = Vec::new();
    for item in &lib_ast.items {
        if let Item::Mod(m) = item {
            if !has_cfg_test_attr(&m.attrs) {
                let name = m.ident.to_string();
                if matches!(name.as_str(), "net_identity" | "runtime") {
                    assert!(
                        !matches!(m.vis, syn::Visibility::Public(_)),
                        "{name} must remain internal"
                    );
                }
                if module_layer(&name).is_none() {
                    unmapped.push(name);
                }
            }
        }
    }
    assert!(
        unmapped.is_empty(),
        "every top-level module in src/lib.rs must be assigned a layer in tests/architecture_dag.rs: {unmapped:?}"
    );

    let mut rs_files = Vec::new();
    collect_rs_files(&src_dir, &mut rs_files);

    let mut cfg_test_files = HashSet::new();
    let mut cfg_test_dirs = HashSet::new();
    let mut parsed_files = Vec::with_capacity(rs_files.len());
    for path in rs_files {
        let content = std::fs::read_to_string(&path).unwrap();
        let parsed = syn::parse_file(&content)
            .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()));
        collect_out_of_line_cfg_test_mods(
            &path,
            &parsed.items,
            &mut cfg_test_files,
            &mut cfg_test_dirs,
        );
        parsed_files.push((path, parsed));
    }

    let siblings = |root| {
        let owner = src_dir.join(root).join("mod.rs");
        let (_, parsed) = parsed_files
            .iter()
            .find(|(path, _)| path == &owner)
            .unwrap();
        Siblings::new(root, parsed)
    };
    let mcp = siblings("mcp");
    let extract = siblings("extract");
    let mut handlers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (path, parsed) in parsed_files {
        if cfg_test_files.contains(&path) || cfg_test_dirs.iter().any(|dir| path.starts_with(dir)) {
            continue;
        }
        let rel = path.strip_prefix(&src_dir).unwrap();
        let first = rel
            .components()
            .next()
            .unwrap()
            .as_os_str()
            .to_str()
            .unwrap();
        let owner = first.strip_suffix(".rs").unwrap_or(first);
        if owner == "lib" {
            continue;
        }
        let mut visitor = CrateEdgeVisitor::new();
        visitor.visit_file(&parsed);
        if module_layer(owner).is_none() {
            let violations = binary_violations(owner, &visitor);
            assert!(violations.is_empty(), "new binary imports: {violations:?}");
            continue;
        }
        if owner == "mcp" && rel != Path::new("mcp/mod.rs") {
            let child = rel
                .components()
                .nth(1)
                .unwrap()
                .as_os_str()
                .to_str()
                .unwrap();
            let child = child.strip_suffix(".rs").unwrap_or(child);
            let depth = rel.components().count() - 1 - usize::from(rel.ends_with("mod.rs"));
            let mut targets = mcp.targets(depth, &visitor);
            targets.remove(child);
            handlers
                .entry(child.to_string())
                .or_default()
                .extend(targets);
        }
        if rel == Path::new("extract/ui_gates.rs") {
            let imports = extract.targets(1, &visitor);
            assert!(
                !imports.contains("dom"),
                "UI gate output must not depend on DOM discovery"
            );
        }
        visitor.targets.remove(owner);
        edges
            .entry(owner.to_string())
            .or_default()
            .extend(visitor.targets);
    }

    let cycles = find_strongly_connected_cycles(&handlers);
    assert!(cycles.is_empty(), "MCP sibling cycles: {cycles:?}");
    for leaf in ["input", "response"] {
        assert!(
            handlers.get(leaf).is_some_and(BTreeSet::is_empty),
            "MCP {leaf} may not depend on other tool modules: {handlers:?}"
        );
    }

    let allowlist: BTreeSet<(&str, &str)> = ALLOWED_REVERSE_EDGES.iter().copied().collect();
    let violations = find_new_reverse_edges(&edges, &allowlist);
    let stale: Vec<String> = allowlist
        .iter()
        .filter(|&&(src, dst)| !edges.get(src).is_some_and(|targets| targets.contains(dst)))
        .map(|(src, dst)| format!("{src} -> {dst}"))
        .collect();
    assert!(
        stale.is_empty(),
        "stale allowlisted reverse edge(s) must be removed from ALLOWED_REVERSE_EDGES: {}",
        stale.join(", ")
    );
    assert!(
        violations.is_empty(),
        "new reverse module dependency edge(s) violate tests/architecture_dag.rs:\n{}\n(Observed allowlisted count: {})",
        violations.join("\n"),
        allowlist.len()
    );
    let cycles = find_strongly_connected_cycles(&edges);
    assert!(
        cycles.is_empty(),
        "strongly connected module cycle(s) violate tests/architecture_dag.rs: {cycles:?}"
    );
}

#[test]
fn architecture_dag_self_test_detects_same_layer_cycle() {
    let mut same_layer_cycle = BTreeMap::new();
    same_layer_cycle.insert(
        "daemon".to_string(),
        BTreeSet::from(["runtime".to_string()]),
    );
    same_layer_cycle.insert(
        "runtime".to_string(),
        BTreeSet::from(["daemon".to_string()]),
    );
    assert!(
        find_new_reverse_edges(&same_layer_cycle, &BTreeSet::new()).is_empty(),
        "layer-only check cannot see same-layer mutual edges"
    );
    assert_eq!(
        find_strongly_connected_cycles(&same_layer_cycle),
        vec![vec!["daemon".to_string(), "runtime".to_string()]]
    );

    let mut acyclic = BTreeMap::new();
    acyclic.insert(
        "daemon".to_string(),
        BTreeSet::from(["runtime".to_string(), "transport".to_string()]),
    );
    acyclic.insert(
        "runtime".to_string(),
        BTreeSet::from(["transport".to_string()]),
    );
    assert!(find_strongly_connected_cycles(&acyclic).is_empty());

    let mut three_cycle = BTreeMap::new();
    three_cycle.insert("a".to_string(), BTreeSet::from(["b".to_string()]));
    three_cycle.insert("b".to_string(), BTreeSet::from(["c".to_string()]));
    three_cycle.insert("c".to_string(), BTreeSet::from(["a".to_string()]));
    assert_eq!(
        find_strongly_connected_cycles(&three_cycle),
        vec![vec!["a".to_string(), "b".to_string(), "c".to_string()]]
    );
}

#[test]
fn architecture_dag_self_test_rejects_reverse_edges_after_inline_cfg_test() {
    // Positive fixture: both `use crate::...` and inline `crate::...::fn()` AFTER an inline
    // `#[cfg(test)]` module must be caught as reverse edges when attributed to `policy` (L2).
    let positive_src = r#"
        #[cfg(test)]
        mod inline_test_helper {
            use crate::mcp::ignored_in_test;
            fn helper() { let _ = crate::cli::also_ignored(); }
        }

        use crate::{daemon::leak, transport::ok_listed};

        fn prod_after_test() {
            crate::evidence::inline_leak();
        }
    "#;
    let targets = scan_source_edges(positive_src);
    assert!(targets.contains("daemon"));
    assert!(targets.contains("transport"));
    assert!(targets.contains("evidence"));
    assert!(
        !targets.contains("mcp"),
        "#[cfg(test)] import must be skipped"
    );
    assert!(
        !targets.contains("cli"),
        "#[cfg(test)] path must be skipped"
    );

    let mut edges = BTreeMap::new();
    edges.insert("policy".to_string(), targets);
    let allowlist = BTreeSet::new();
    let hits = find_new_reverse_edges(&edges, &allowlist);
    assert_eq!(
        hits.len(),
        3,
        "expected 3 reverse edges from policy, got: {hits:?}"
    );

    // Negative fixture: foundation module importing only foundation + comments/literals +
    // `#[cfg(all(unix, test))]` upward import must produce 0 violations.
    let negative_src = r#"
        use crate::calendar::now_unix_secs;
        #[cfg(all(unix, test))]
        use crate::context::RuntimeContext;

        fn clean() {
            // crate::mcp::fake_comment
            let _ = "crate::daemon::fake_literal";
            let _ = now_unix_secs();
        }
    "#;
    let neg_targets = scan_source_edges(negative_src);
    assert_eq!(
        neg_targets,
        BTreeSet::from(["calendar".to_string()]),
        "unexpected edges in negative fixture: {neg_targets:?}"
    );
    let mut neg_edges = BTreeMap::new();
    neg_edges.insert("fs_private".to_string(), neg_targets);
    assert!(find_new_reverse_edges(&neg_edges, &allowlist).is_empty());
}

fn visited_fixture(source: &str) -> CrateEdgeVisitor {
    let file = syn::parse_file(source).expect("parse dependency fixture");
    let mut visitor = CrateEdgeVisitor::new();
    visitor.visit_file(&file);
    visitor
}

#[test]
fn command_gate_checks_grouped_renames_and_macro_arguments() {
    let source = r#"
        use pleb::{context::RuntimeContext, cli::Cli, auth as any_name};
        fn call() { json!({ "note": "pleb::search", "item": pleb::transport::send() }); }
        #[cfg(test)]
        mod tests { use pleb::fetch; }
    "#;
    assert_eq!(
        binary_violations("history_command", &visited_fixture(source)),
        BTreeSet::from([
            "history_command -> pleb::auth".to_owned(),
            "history_command -> pleb::transport".to_owned(),
        ])
    );
    assert!(binary_violations("main", &visited_fixture(source)).is_empty());
    for import in ["use pleb::*;", "use pleb as app;", "use pleb::sha256_hex;"] {
        assert!(!binary_violations("main", &visited_fixture(import)).is_empty());
    }
}

#[test]
fn sibling_gate_detects_reexports_and_nested_super_edges_without_test_or_visibility_noise() {
    let parent = syn::parse_file(
        "mod fetch; mod evidence; mod input; mod plan; mod response;
         pub use evidence::report as describe;
         use input::{Request as Shape, Evidence};",
    )
    .unwrap();
    let family = Siblings::new("mcp", &parent);
    let root = visited_fixture(
        "fn outer() { report!(super::super::fetch::read(), super::super::mcp::plan::call()); }",
    );
    assert_eq!(family.targets(1, &root), BTreeSet::from(["plan".into()]));
    let plan = visited_fixture(
        r#"
        use super::{Shape as Input, describe};
        pub(super) fn plan() { let _ = crate::mcp::Evidence; }
        mod nested {
            pub(in crate::mcp) fn inner() { report!(super::super::response::size()); }
        }
        #[cfg(test)] mod tests { use super::super::fetch; }
    "#,
    );
    let edges = family.targets(1, &plan);
    assert_eq!(
        edges,
        BTreeSet::from(["evidence".into(), "input".into(), "response".into()])
    );
    let evidence = visited_fixture("use crate::mcp::{plan::ToolCall as Call, response::fits};");
    assert_eq!(
        find_strongly_connected_cycles(&BTreeMap::from([
            ("plan".into(), edges),
            ("evidence".into(), family.targets(1, &evidence)),
        ])),
        vec![vec!["evidence".to_string(), "plan".to_string()]]
    );
    let parent = syn::parse_file("mod dom; pub use dom::ParsedHtml;").unwrap();
    let family = Siblings::new("extract", &parent);
    for source in ["use super::ParsedHtml;", "use crate::extract::dom as d;"] {
        assert!(family.targets(1, &visited_fixture(source)).contains("dom"));
    }
}
