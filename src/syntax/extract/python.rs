use tree_sitter::Node;

use super::{
    Ctx, Flow, MAX_CHAIN, MAX_FILE_CALLS, MAX_FILE_IMPORTS, MAX_FILE_SYMBOLS, MAX_NAME, MAX_OWNER, Walker, clip,
    find_named_child, last_segment, split_type_path,
};
use crate::model::{EdgeKind, RelationKind, SymbolKind, Visibility};

impl<'a, 't> Walker<'a, 't> {
    // ----- Python ---------------------------------------------------------------------

    pub(super) fn visit_python(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let ctx = self.scopes[scope].ctx;
        match node.kind() {
            "class_definition" => self.py_class(node, scope),
            "function_definition" => {
                let kind = if ctx == Ctx::Record { SymbolKind::Method } else { SymbolKind::Function };
                let Some(mut sym) = self.named(scope, kind, node) else {
                    return Flow::Descend;
                };
                sym.visibility = py_visibility(&sym.name);
                self.enter_function(scope, sym)
            }
            "assignment" => {
                self.py_assignment(node, scope);
                Flow::Descend
            }
            "import_statement" => {
                self.py_import(node);
                Flow::Skip
            }
            "import_from_statement" => {
                self.py_import_from(node);
                Flow::Skip
            }
            "call" => {
                self.py_call(node, scope);
                Flow::Descend
            }
            _ => Flow::Descend,
        }
    }

    fn py_class(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(mut sym) = self.named(scope, SymbolKind::Class, node) else {
            return Flow::Descend;
        };
        sym.visibility = py_visibility(&sym.name);
        let class_name = sym.name.clone();
        let body = node.child_by_field_name("body");
        let Some(index) = self.push(sym) else {
            return Flow::Descend;
        };
        if let Some(bases) = node.child_by_field_name("superclasses") {
            let mut cursor = bases.walk();
            for base in bases.named_children(&mut cursor) {
                if base.kind() == "keyword_argument" {
                    continue;
                }
                if let Some((target, qual)) = self.py_base_type(base) {
                    if matches!(target.as_str(), "Generic" | "Protocol") {
                        continue;
                    }
                    self.type_relation(
                        &class_name,
                        None,
                        &target,
                        qual,
                        None,
                        RelationKind::Extends,
                        Some(index),
                        base,
                    );
                }
            }
        }
        match body {
            Some(body) => Flow::Only(body, self.type_scope(scope, index, &class_name, Ctx::Record, Visibility::Public)),
            None => Flow::Skip,
        }
    }

    fn py_base_type(&self, node: Node<'t>) -> Option<(String, Option<String>)> {
        let mut n = node;
        for _ in 0..MAX_CHAIN {
            match n.kind() {
                "subscript" => n = n.child_by_field_name("value")?,
                "identifier" => {
                    let s = self.name_text(n);
                    return (!s.is_empty()).then_some((s, None));
                }
                "attribute" => {
                    let full = self.name_text(n);
                    let (leaf, qual) = split_type_path(&full);
                    return (!leaf.is_empty()).then_some((leaf, qual));
                }
                _ => return None,
            }
        }
        None
    }

    fn py_assignment(&mut self, node: Node<'t>, scope: usize) {
        if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
            return;
        }
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        let ctx = self.scopes[scope].ctx;
        let ty = node.child_by_field_name("type");
        match ctx {
            Ctx::Record if left.kind() == "identifier" => {
                let name = self.name_text(left);
                if name.is_empty() {
                    return;
                }
                let sig = self.signature(node.start_byte(), node.end_byte());
                let mut sym =
                    self.symbol_with_sig(scope, SymbolKind::Field, name.clone(), left.start_position(), node, sig);
                sym.visibility = py_visibility(&name);
                self.push(sym);
                if let Some(ty) = ty {
                    let type_text = self.signature(ty.start_byte(), ty.end_byte());
                    self.field_type_relations(scope, &name, &type_text, false, node);
                }
            }
            Ctx::File if left.kind() == "identifier" => {
                let name = self.name_text(left);
                if name.is_empty() {
                    return;
                }
                let kind = if is_py_const(&name) { SymbolKind::Constant } else { SymbolKind::Variable };
                let sig = self.signature(node.start_byte(), node.end_byte());
                let mut sym = self.symbol_with_sig(scope, kind, name.clone(), left.start_position(), node, sig);
                sym.visibility = py_visibility(&name);
                self.push(sym);
            }
            Ctx::Code if left.kind() == "attribute" => {
                // `self.field = ...` inside `__init__` defines an instance field on the class.
                let Some(func_idx) = self.scopes[scope].func else { return };
                let (owner, class_sym) = match self.out.symbols.get(func_idx as usize) {
                    Some(f) if f.name == "__init__" && f.owner_type.is_some() => (f.owner_type.clone(), f.parent),
                    _ => return,
                };
                let Some(owner) = owner else { return };
                let Some(obj) = left.child_by_field_name("object") else { return };
                if self.name_text(obj) != "self" {
                    return;
                }
                let Some(attr) = left.child_by_field_name("attribute") else { return };
                let name = self.name_text(attr);
                if name.is_empty() {
                    return;
                }
                let dup = self
                    .out
                    .symbols
                    .iter()
                    .rev()
                    .take(128)
                    .any(|s| s.parent == class_sym && s.kind == SymbolKind::Field && s.name == name);
                if !dup {
                    let sig = self.signature(node.start_byte(), node.end_byte());
                    let mut sym =
                        self.symbol_with_sig(scope, SymbolKind::Field, name.clone(), attr.start_position(), node, sig);
                    sym.visibility = py_visibility(&name);
                    sym.owner_type = Some(clip(&owner, MAX_OWNER));
                    sym.parent = class_sym;
                    sym.qualified_name = format!("{owner}.{name}");
                    self.push(sym);
                }
                if let Some(ty) = ty {
                    let type_text = self.signature(ty.start_byte(), ty.end_byte());
                    for (target, qual, kind) in super::unwrap_type_targets(&type_text, false) {
                        self.type_relation(&owner, None, &target, qual, Some(name.clone()), kind, class_sym, node);
                    }
                }
            }
            _ => {}
        }
    }

    fn py_import(&mut self, node: Node<'t>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if self.out.imports.len() >= MAX_FILE_IMPORTS {
                break;
            }
            match child.kind() {
                "dotted_name" => {
                    let path = self.name_text(child);
                    let leaf = last_segment(&path, ".").to_string();
                    self.import(path, Some(leaf), node, false);
                }
                "aliased_import" => {
                    if let Some(name) = child.child_by_field_name("name") {
                        let path = self.name_text(name);
                        let alias = child
                            .child_by_field_name("alias")
                            .map(|a| self.name_text(a))
                            .unwrap_or_else(|| last_segment(&path, ".").to_string());
                        self.import(path, Some(alias), node, false);
                    }
                }
                _ => {}
            }
        }
    }

    fn py_import_from(&mut self, node: Node<'t>) {
        let module = node.child_by_field_name("module_name").map(|m| self.name_text(m)).unwrap_or_default();
        if module.is_empty() {
            return;
        }
        let mut cursor = node.walk();
        let mut emitted = false;
        for child in node.children_by_field_name("name", &mut cursor) {
            if self.out.imports.len() >= MAX_FILE_IMPORTS {
                break;
            }
            match child.kind() {
                "dotted_name" => {
                    let item = self.name_text(child);
                    self.import(module.clone(), Some(item), node, false);
                    emitted = true;
                }
                "aliased_import" => {
                    let alias = child
                        .child_by_field_name("alias")
                        .or_else(|| child.child_by_field_name("name"))
                        .map(|n| self.name_text(n));
                    self.import(module.clone(), alias, node, false);
                    emitted = true;
                }
                _ => {}
            }
        }
        if !emitted {
            let wildcard = find_named_child(node, |c| c.kind() == "wildcard_import").is_some();
            let raw = if wildcard { format!("{module}.*") } else { module };
            self.import(raw, None, node, false);
        }
    }

    fn py_call(&mut self, node: Node<'t>, scope: usize) {
        if self.out.calls.len() >= MAX_FILE_CALLS {
            return;
        }
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        match func.kind() {
            "identifier" => {
                let name = self.name_text(func);
                if !name.is_empty() && name.len() <= MAX_NAME {
                    self.call_named(scope, name, None, func.start_position(), EdgeKind::Call);
                }
            }
            "attribute" => {
                if let Some(attr) = func.child_by_field_name("attribute") {
                    let qual = func.child_by_field_name("object").and_then(|o| self.qualifier(o));
                    self.call(scope, attr, qual, EdgeKind::Call);
                }
            }
            _ => {}
        }
    }
}

fn py_visibility(name: &str) -> Visibility {
    if name.starts_with("__") && !name.ends_with("__") {
        Visibility::Private
    } else if name.starts_with('_') && !(name.starts_with("__") && name.ends_with("__")) {
        Visibility::Internal
    } else {
        Visibility::Public
    }
}

fn is_py_const(name: &str) -> bool {
    name.chars().any(|c| c.is_ascii_uppercase())
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}
