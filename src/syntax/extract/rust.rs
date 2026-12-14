use tree_sitter::Node;

use super::{
    Ctx, Flow, MAX_CHAIN, MAX_FILE_CALLS, MAX_FILE_IMPORTS, MAX_OWNER, MAX_PREFIX, MAX_QUALIFIER, MAX_SIGNATURE,
    Walker, clip, clip_rc, compact_clipped, extend_prefix, find_named_child, is_comment, last_segment, strip_generics,
};
use crate::model::{EdgeKind, RelationKind, SymbolKind, Visibility};

impl<'a, 't> Walker<'a, 't> {
    // ----- Rust -----------------------------------------------------------------------

    pub(super) fn visit_rust(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let ctx = self.scopes[scope].ctx;
        match node.kind() {
            "function_item" | "function_signature_item" => {
                let kind = match ctx {
                    Ctx::Impl(_) | Ctx::Interface => SymbolKind::Method,
                    _ => SymbolKind::Function,
                };
                let Some(mut sym) = self.named(scope, kind, node) else {
                    return Flow::Descend;
                };
                sym.visibility = self.rust_visibility(node, scope);
                sym.is_declaration = node.kind() == "function_signature_item";
                self.enter_function(scope, sym)
            }
            "struct_item" | "union_item" | "enum_item" | "trait_item" => self.rust_type(node, scope),
            "impl_item" => self.rust_impl(node, scope),
            "mod_item" => self.rust_mod(node, scope),
            "const_item" | "static_item" | "type_item" | "associated_type" | "macro_definition" => {
                self.rust_item(node, scope)
            }
            "field_declaration" if ctx == Ctx::Record => {
                if let Some(mut sym) = self.named(scope, SymbolKind::Field, node) {
                    sym.visibility = self.rust_visibility(node, scope);
                    let field_name = sym.name.clone();
                    self.push(sym);
                    if let Some(ty) = node.child_by_field_name("type") {
                        let type_text = self.signature(ty.start_byte(), ty.end_byte());
                        self.field_type_relations(scope, &field_name, &type_text, false, node);
                    }
                }
                Flow::Skip
            }
            // Variants take the enum's visibility from the member scope.
            "enum_variant" if ctx == Ctx::Enum => {
                if let Some(sym) = self.named(scope, SymbolKind::EnumMember, node) {
                    self.push(sym);
                }
                Flow::Descend
            }
            "foreign_mod_item" => {
                let mut inner = self.scopes[scope].clone();
                inner.ctx = Ctx::Foreign;
                let inner = self.add_scope(inner);
                node.child_by_field_name("body").map_or(Flow::Skip, |body| Flow::Only(body, inner))
            }
            "use_declaration" => {
                self.rust_use(node);
                Flow::Skip
            }
            "extern_crate_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let name = self.name_text(name);
                    let alias = node.child_by_field_name("alias").map(|a| self.name_text(a));
                    self.import(name.clone(), Some(alias.unwrap_or(name)), node, false);
                }
                Flow::Skip
            }
            "call_expression" => {
                self.rust_call(node, scope);
                Flow::Descend
            }
            "macro_invocation" => {
                // Token trees are not parsed, so only the macro itself is a call.
                if let Some(mac) = node.child_by_field_name("macro") {
                    self.rust_path_call(scope, mac);
                }
                Flow::Skip
            }
            _ => Flow::Descend,
        }
    }

    fn rust_visibility(&self, node: Node, scope: usize) -> Visibility {
        if matches!(self.scopes[scope].ctx, Ctx::Interface | Ctx::Impl(true)) {
            return Visibility::Public;
        }
        match find_named_child(node, |c| c.kind() == "visibility_modifier") {
            None => Visibility::Private,
            Some(modifier) => match self.name_text(modifier).as_str() {
                "pub" => Visibility::Public,
                "pub(self)" => Visibility::Private,
                _ => Visibility::Internal,
            },
        }
    }

    fn rust_type(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let (kind, ctx) = match node.kind() {
            "struct_item" => (SymbolKind::Struct, Ctx::Record),
            "union_item" => (SymbolKind::Union, Ctx::Record),
            "enum_item" => (SymbolKind::Enum, Ctx::Enum),
            _ => (SymbolKind::Trait, Ctx::Interface),
        };
        let Some(mut sym) = self.named(scope, kind, node) else {
            return Flow::Descend;
        };
        sym.visibility = self.rust_visibility(node, scope);
        let access = sym.visibility;
        let type_name = sym.name.clone();
        let body = node.child_by_field_name("body");
        let Some(index) = self.push(sym) else {
            return Flow::Descend;
        };
        if kind == SymbolKind::Trait
            && let Some(bounds) = find_named_child(node, |c| c.kind() == "trait_bounds")
        {
            let mut cursor = bounds.walk();
            for bound in bounds.named_children(&mut cursor) {
                if bound.kind() == "lifetime" {
                    continue;
                }
                let target = self.rust_type_name(bound);
                if !target.is_empty() {
                    self.type_relation(
                        &type_name,
                        None,
                        &target,
                        None,
                        None,
                        RelationKind::Extends,
                        Some(index),
                        bound,
                    );
                }
            }
        }
        match body {
            Some(body) => Flow::Only(body, self.type_scope(scope, index, &type_name, ctx, access)),
            None => Flow::Skip,
        }
    }

    fn rust_impl(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(body) = node.child_by_field_name("body") else {
            return Flow::Skip;
        };
        let owner = node.child_by_field_name("type").map(|t| self.rust_type_name(t));
        let trait_node = node.child_by_field_name("trait");
        if let (Some(tr), Some(owner_name)) = (trait_node, owner.as_deref().filter(|o| !o.is_empty())) {
            let target = self.rust_type_name(tr);
            let qual = self.rust_path_qualifier(tr).and_then(|q| q.rsplit_once("::").map(|(p, _)| p.to_string()));
            self.type_relation(owner_name, None, &target, qual, None, RelationKind::Implements, None, node);
        }
        let mut inner = self.scopes[scope].clone();
        if let Some(owner) = owner.as_deref().filter(|o| !o.is_empty()) {
            inner.prefix = extend_prefix(&inner.prefix, owner, "::");
        }
        inner.owner = owner.as_deref().filter(|o| !o.is_empty()).map(|o| clip_rc(o, MAX_OWNER));
        inner.ctx = Ctx::Impl(trait_node.is_some());
        Flow::Only(body, self.add_scope(inner))
    }

    /// Bare name of a type: `&'a mut path::Foo<T>` -> `Foo`, `dyn Shape` -> `Shape`.
    fn rust_type_name(&self, node: Node) -> String {
        let mut n = node;
        for _ in 0..MAX_CHAIN {
            let next = match n.kind() {
                "generic_type" | "reference_type" | "pointer_type" => n.child_by_field_name("type"),
                "dynamic_type" => n.child_by_field_name("trait"),
                "scoped_type_identifier" => n.child_by_field_name("name"),
                _ => None,
            };
            match next {
                Some(next) => n = next,
                None => break,
            }
        }
        self.name_text(n)
    }

    fn rust_mod(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(mut sym) = self.named(scope, SymbolKind::Module, node) else {
            return Flow::Descend;
        };
        let body = node.child_by_field_name("body");
        sym.visibility = self.rust_visibility(node, scope);
        sym.is_declaration = body.is_none();
        let name = sym.name.clone();
        match (self.push(sym), body) {
            (Some(index), Some(body)) => Flow::Only(body, self.module_scope(scope, index, &name)),
            (None, Some(_)) => Flow::Descend,
            // `mod foo;` loads another file.
            (_, None) => {
                self.import(name.clone(), Some(name), node, false);
                Flow::Skip
            }
        }
    }

    /// Constants, statics, type aliases, and `macro_rules!` definitions.
    fn rust_item(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let (kind, declaration) = match node.kind() {
            "const_item" => (SymbolKind::Constant, node.child_by_field_name("value").is_none()),
            "static_item" => (SymbolKind::Variable, self.scopes[scope].ctx == Ctx::Foreign),
            "type_item" => (SymbolKind::TypeAlias, false),
            "associated_type" => (SymbolKind::TypeAlias, true),
            _ => (SymbolKind::Macro, false),
        };
        let Some(mut sym) = self.named(scope, kind, node) else {
            return Flow::Descend;
        };
        sym.is_declaration = declaration;
        if kind != SymbolKind::Macro {
            sym.visibility = self.rust_visibility(node, scope);
            self.push(sym);
            return Flow::Descend;
        }
        sym.signature = clip(&format!("macro_rules! {}", sym.name), MAX_SIGNATURE);
        sym.visibility = if self.rust_macro_exported(node) { Visibility::Public } else { Visibility::Private };
        self.push(sym);
        Flow::Skip
    }

    /// True when a `#[macro_export]` attribute line directly precedes the node. Scans a
    /// bounded window of source text, which stays linear where sibling lookups would not.
    fn rust_macro_exported(&self, node: Node) -> bool {
        let start = node.start_byte();
        let before = String::from_utf8_lossy(self.bytes(start.saturating_sub(512), start));
        for line in before.lines().rev().map(str::trim) {
            if line.starts_with("#[") && line.contains("macro_export") {
                return true;
            }
            if !(line.is_empty() || line.starts_with("#[") || line.starts_with("//")) {
                break;
            }
        }
        false
    }

    /// One import per leaf of a (possibly grouped) `use` tree.
    fn rust_use(&mut self, node: Node<'t>) {
        const MAX_USE_IMPORTS: usize = 4096;
        let Some(arg) = node.child_by_field_name("argument") else {
            return;
        };
        let mut emitted = 0usize;
        let mut work: Vec<(std::rc::Rc<str>, Node<'t>)> = vec![(std::rc::Rc::from(""), arg)];
        while let Some((prefix, item)) = work.pop() {
            if emitted >= MAX_USE_IMPORTS || self.out.imports.len() >= MAX_FILE_IMPORTS {
                break;
            }
            let field = |name: &str| item.child_by_field_name(name).map(|n| self.name_text(n));
            match item.kind() {
                "use_as_clause" => {
                    let Some(path) = join_path(&prefix, &field("path").unwrap_or_default()) else { continue };
                    self.import(path, field("alias"), node, false);
                    emitted += 1;
                }
                "use_wildcard" => {
                    let base = find_named_child(item, |c| !is_comment(c)).map(|b| self.name_text(b));
                    let Some(mid) = join_path(&prefix, &base.unwrap_or_default()) else { continue };
                    let Some(path) = join_path(&mid, "*") else { continue };
                    self.import(path, None, node, false);
                    emitted += 1;
                }
                "scoped_use_list" => {
                    let Some(inner) = join_path(&prefix, &field("path").unwrap_or_default()) else { continue };
                    if let Some(list) = item.child_by_field_name("list") {
                        push_items(&mut work, &std::rc::Rc::from(inner), list);
                    }
                }
                "use_list" => push_items(&mut work, &prefix, item),
                _ if is_comment(item) => {}
                _ => {
                    let Some(path) = join_path(&prefix, &self.name_text(item)) else { continue };
                    let name = last_segment(&path, "::").to_string();
                    self.import(path, Some(name), node, false);
                    emitted += 1;
                }
            }
        }
    }

    fn rust_call(&mut self, node: Node<'t>, scope: usize) {
        if self.out.calls.len() >= MAX_FILE_CALLS {
            return;
        }
        let Some(mut function) = node.child_by_field_name("function") else {
            return;
        };
        if function.kind() == "generic_function" {
            match function.child_by_field_name("function") {
                Some(inner) => function = inner,
                None => return,
            }
        }
        if function.kind() != "field_expression" {
            return self.rust_path_call(scope, function);
        }
        if let Some(field) = function.child_by_field_name("field") {
            let receiver = function.child_by_field_name("value").and_then(|v| self.qualifier(v));
            self.call(scope, field, receiver, EdgeKind::Call);
        }
    }

    /// Calls through `name` or `path::name` (functions and macros).
    fn rust_path_call(&mut self, scope: usize, path: Node<'t>) {
        if self.out.calls.len() >= MAX_FILE_CALLS {
            return;
        }
        match path.kind() {
            "identifier" => self.call(scope, path, None, EdgeKind::Call),
            "scoped_identifier" => {
                if let Some(name) = path.child_by_field_name("name") {
                    let qualifier = path.child_by_field_name("path").and_then(|p| self.rust_path_qualifier(p));
                    self.call(scope, name, qualifier, EdgeKind::Call);
                }
            }
            _ => {}
        }
    }

    /// Extracts a Rust path qualifier by walking AST nodes (unwrapping `generic_type` to skip
    /// arbitrarily large `type_arguments` in O(1)) instead of scanning raw bytes.
    fn rust_path_qualifier(&self, path: Node<'t>) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        let mut total = 0usize;
        let mut n = path;
        for _ in 0..MAX_CHAIN {
            match n.kind() {
                "generic_type" => {
                    n = n.child_by_field_name("type")?;
                }
                "scoped_identifier" | "scoped_type_identifier" => {
                    if let Some(name) = n.child_by_field_name("name") {
                        let s = compact_clipped(self.bytes(name.start_byte(), name.end_byte()), MAX_QUALIFIER);
                        if !s.is_empty() {
                            total += s.len() + 2;
                            parts.push(s);
                        }
                    }
                    if total >= MAX_QUALIFIER {
                        break;
                    }
                    match n.child_by_field_name("path") {
                        Some(parent) => n = parent,
                        None => break,
                    }
                }
                _ => {
                    let s = strip_generics(&compact_clipped(self.bytes(n.start_byte(), n.end_byte()), MAX_QUALIFIER));
                    if !s.is_empty() {
                        parts.push(s);
                    }
                    break;
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        parts.reverse();
        let joined = clip(&parts.join("::"), MAX_QUALIFIER);
        (!joined.is_empty()).then_some(joined)
    }
}

/// Pushes the items of a `use` list so that they pop in source order.
fn push_items<'t>(work: &mut Vec<(std::rc::Rc<str>, Node<'t>)>, prefix: &std::rc::Rc<str>, list: Node<'t>) {
    let first = work.len();
    work.extend(list.named_children(&mut list.walk()).map(|item| (std::rc::Rc::clone(prefix), item)));
    work[first..].reverse();
}

/// Joins Rust path parts, skipping empty ones; a trailing `self` names the prefix itself.
/// Returns `None` once the combined path exceeds `MAX_PREFIX` bytes.
fn join_path(prefix: &str, path: &str) -> Option<String> {
    match (prefix.is_empty(), path) {
        (true, _) => (path.len() <= MAX_PREFIX).then(|| path.to_string()),
        (false, "" | "self") => Some(prefix.to_string()),
        (false, _) => (prefix.len().saturating_add(2).saturating_add(path.len()) <= MAX_PREFIX)
            .then(|| format!("{prefix}::{path}")),
    }
}
