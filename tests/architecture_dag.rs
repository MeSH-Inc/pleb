//! `syn` 2 AST module-dependency DAG gate (`docs/60-structural-hardening-roadmap.md` §W1a).
//!
//! Parses all production Rust items under `src/` (skipping only `#[cfg(test)]` /
//! `#[cfg(all(..., test))]` items and out-of-line `#[cfg(test)]` modules), extracts
//! every `crate::<module>` edge, and fails hard on any new reverse edge against the
//! explicit top-level layer DAG. Residual pre-existing reverse edges are frozen in a
//! documented allowlist that can only shrink as W1/W2 refactors proceed.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, ImplItem, Item, ItemUse, Path as SynPath, Stmt, TraitItem, UseTree};

/// Canonical architectural layer index for every top-level module in `src/lib.rs`
/// (lower index = lower layer; allowed edges go strictly `src_layer >= dst_layer`).
fn module_layer(module: &str) -> Option<(u8, &'static str)> {
    Some(match module {
        // Layer 0: pure foundation (zero upward imports)
        "anchored_file" | "calendar" | "fs_private" | "http_evidence" | "log" | "net_identity"
        | "politeness" | "surface" | "work" => (0, "foundation"),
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
        // Layer 7: fetch
        "fetch" => (7, "fetch"),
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

fn collect_use_tree_crate_targets(tree: &UseTree, after_crate: bool, out: &mut BTreeSet<String>) {
    match tree {
        UseTree::Path(p) => {
            if after_crate {
                let target = p.ident.to_string();
                if module_layer(&target).is_some() {
                    out.insert(target);
                }
            } else if p.ident == "crate" {
                collect_use_tree_crate_targets(&p.tree, true, out);
            }
        }
        UseTree::Name(n) => {
            if after_crate {
                let target = n.ident.to_string();
                if module_layer(&target).is_some() {
                    out.insert(target);
                }
            }
        }
        UseTree::Rename(r) => {
            if after_crate {
                let target = r.ident.to_string();
                if module_layer(&target).is_some() {
                    out.insert(target);
                }
            }
        }
        UseTree::Group(g) => {
            for item in &g.items {
                collect_use_tree_crate_targets(item, after_crate, out);
            }
        }
        UseTree::Glob(_) => {}
    }
}

struct CrateEdgeVisitor {
    targets: BTreeSet<String>,
}

impl CrateEdgeVisitor {
    fn new() -> Self {
        Self {
            targets: BTreeSet::new(),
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
        collect_use_tree_crate_targets(&item.tree, false, &mut self.targets);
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

    fn visit_path(&mut self, path: &'ast SynPath) {
        if path.segments.len() >= 2 && path.segments[0].ident == "crate" {
            let target = path.segments[1].ident.to_string();
            if module_layer(&target).is_some() {
                self.targets.insert(target);
            }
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
    let parsed = syn::parse_file(src).expect("synthetic Rust source must parse");
    let mut visitor = CrateEdgeVisitor::new();
    visitor.visit_file(&parsed);
    visitor.targets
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
        if module_layer(owner).is_none() {
            continue;
        }
        let mut visitor = CrateEdgeVisitor::new();
        visitor.visit_file(&parsed);
        visitor.targets.remove(owner);
        edges
            .entry(owner.to_string())
            .or_default()
            .extend(visitor.targets);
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
