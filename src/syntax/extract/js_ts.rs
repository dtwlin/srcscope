use tree_sitter::Node;

use super::{
    Ctx, Flow, MAX_CHAIN, MAX_FILE_CALLS, MAX_FILE_IMPORTS, MAX_FILE_SYMBOLS, Walker, find_named_child, has_child,
    split_type_path,
};
use crate::model::{EdgeKind, RelationKind, SymbolKind, Visibility};

impl<'a, 't> Walker<'a, 't> {
    // ----- JavaScript / TypeScript / TSX ----------------------------------------------

    pub(super) fn visit_js_ts(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let ctx = self.scopes[scope].ctx;
        match node.kind() {
            "export_statement" => {
                let mut inner = self.scopes[scope].clone();
                inner.access = Visibility::Public;
                Flow::Enter(self.add_scope(inner))
            }
            "class_declaration" | "abstract_class_declaration" => self.js_class(node, scope),
            "interface_declaration" => self.ts_interface(node, scope),
            "enum_declaration" => self.ts_enum(node, scope),
            "type_alias_declaration" => {
                if let Some(sym) = self.named(scope, SymbolKind::TypeAlias, node) {
                    self.push(sym);
                }
                Flow::Skip
            }
            "internal_module" | "module" => self.ts_namespace(node, scope),
            "function_declaration" | "generator_function_declaration" | "function_signature" => {
                let Some(mut sym) = self.named(scope, SymbolKind::Function, node) else {
                    return Flow::Descend;
                };
                sym.is_declaration = node.kind() == "function_signature" || node.child_by_field_name("body").is_none();
                self.enter_function(scope, sym)
            }
            "method_definition" | "method_signature" | "abstract_method_signature" => self.js_method(node, scope),
            "public_field_definition" | "field_definition" | "property_signature" if ctx != Ctx::Code => {
                self.js_field(node, scope)
            }
            "enum_assignment" if ctx == Ctx::Enum => {
                if let Some(mut sym) = self.named(scope, SymbolKind::EnumMember, node) {
                    sym.visibility = Visibility::Public;
                    self.push(sym);
                }
                Flow::Skip
            }
            "property_identifier" if ctx == Ctx::Enum => {
                let name = self.name_text(node);
                let mut sym = self.symbol(scope, SymbolKind::EnumMember, name, node.start_position(), node);
                sym.visibility = Visibility::Public;
                self.push(sym);
                Flow::Skip
            }
            "lexical_declaration" | "variable_declaration" if ctx == Ctx::File => self.js_var_decl(node, scope),
            "import_statement" => {
                self.js_import(node);
                Flow::Skip
            }
            "call_expression" => {
                self.js_call(node, scope);
                Flow::Descend
            }
            "new_expression" => {
                self.js_new(node, scope);
                Flow::Descend
            }
            _ => Flow::Descend,
        }
    }

    fn js_class(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(sym) = self.named(scope, SymbolKind::Class, node) else {
            return Flow::Descend;
        };
        let class_name = sym.name.clone();
        let body = node.child_by_field_name("body");
        let Some(index) = self.push(sym) else {
            return Flow::Descend;
        };
        if let Some(heritage) = find_named_child(node, |c| c.kind() == "class_heritage") {
            let mut cursor = heritage.walk();
            for clause in heritage.named_children(&mut cursor) {
                match clause.kind() {
                    "extends_clause" => {
                        self.js_emit_heritage(clause, &class_name, index, RelationKind::Extends);
                    }
                    "implements_clause" => {
                        self.js_emit_heritage(clause, &class_name, index, RelationKind::Implements);
                    }
                    // JS `class B extends A`: `class_heritage` holds `identifier`/`member_expression` directly.
                    _ => {
                        if let Some((target, qual)) = self.js_type_name(clause) {
                            self.type_relation(
                                &class_name,
                                None,
                                &target,
                                qual,
                                None,
                                RelationKind::Extends,
                                Some(index),
                                clause,
                            );
                        }
                    }
                }
            }
        }
        match body {
            Some(body) => Flow::Only(body, self.type_scope(scope, index, &class_name, Ctx::Record, Visibility::Public)),
            None => Flow::Skip,
        }
    }

    fn ts_interface(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(sym) = self.named(scope, SymbolKind::Interface, node) else {
            return Flow::Descend;
        };
        let iface_name = sym.name.clone();
        let body = node.child_by_field_name("body");
        let Some(index) = self.push(sym) else {
            return Flow::Descend;
        };
        if let Some(clause) = find_named_child(node, |c| c.kind() == "extends_type_clause") {
            self.js_emit_heritage(clause, &iface_name, index, RelationKind::Extends);
        }
        match body {
            Some(body) => {
                Flow::Only(body, self.type_scope(scope, index, &iface_name, Ctx::Interface, Visibility::Public))
            }
            None => Flow::Skip,
        }
    }

    fn js_emit_heritage(&mut self, clause: Node<'t>, source: &str, index: u32, kind: RelationKind) {
        let mut cursor = clause.walk();
        for child in clause.named_children(&mut cursor) {
            if let Some((target, qual)) = self.js_type_name(child) {
                self.type_relation(source, None, &target, qual, None, kind, Some(index), child);
            }
        }
    }

    fn js_type_name(&self, node: Node<'t>) -> Option<(String, Option<String>)> {
        let mut n = node;
        for _ in 0..MAX_CHAIN {
            match n.kind() {
                "generic_type" => n = n.child_by_field_name("name")?,
                "expression_with_type_arguments" => n = find_named_child(n, |c| c.kind() != "type_arguments")?,
                "identifier" | "type_identifier" => {
                    let s = self.name_text(n);
                    return (!s.is_empty()).then_some((s, None));
                }
                "nested_type_identifier" | "member_expression" => {
                    let full = self.name_text(n);
                    let (leaf, qual) = split_type_path(&full);
                    return (!leaf.is_empty()).then_some((leaf, qual));
                }
                _ => return None,
            }
        }
        None
    }

    fn ts_enum(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(sym) = self.named(scope, SymbolKind::Enum, node) else {
            return Flow::Descend;
        };
        let body = node.child_by_field_name("body");
        self.enter_type(scope, sym, body, Ctx::Enum, Visibility::Public)
    }

    fn ts_namespace(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(sym) = self.named(scope, SymbolKind::Module, node) else {
            return Flow::Descend;
        };
        let name = sym.name.clone();
        let body = node.child_by_field_name("body");
        match (self.push(sym), body) {
            (Some(index), Some(body)) => Flow::Only(body, self.module_scope(scope, index, &name)),
            (Some(_), None) => Flow::Skip,
            (None, _) => Flow::Descend,
        }
    }

    fn js_method(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(mut sym) = self.named(scope, SymbolKind::Method, node) else {
            return Flow::Descend;
        };
        sym.visibility = self.js_member_visibility(node, &sym.name);
        sym.is_declaration = node.child_by_field_name("body").is_none();
        self.enter_function(scope, sym)
    }

    fn js_field(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(mut sym) = self.named(scope, SymbolKind::Field, node) else {
            return Flow::Skip;
        };
        sym.visibility = self.js_member_visibility(node, &sym.name);
        let field_name = sym.name.clone();
        self.push(sym);
        if let Some(ann) = find_named_child(node, |c| c.kind() == "type_annotation") {
            let raw = self.signature(ann.start_byte(), ann.end_byte());
            let type_text = raw.trim_start_matches(':').trim();
            self.field_type_relations(scope, &field_name, type_text, has_child(node, "?"), node);
        }
        Flow::Skip
    }

    fn js_member_visibility(&self, node: Node<'t>, name: &str) -> Visibility {
        if name.starts_with('#') {
            return Visibility::Private;
        }
        if let Some(m) = find_named_child(node, |c| c.kind() == "accessibility_modifier") {
            return match self.name_text(m).as_str() {
                "public" => Visibility::Public,
                "private" => Visibility::Private,
                "protected" => Visibility::Protected,
                _ => Visibility::Public,
            };
        }
        Visibility::Public
    }

    fn js_var_decl(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let is_const = node.kind() == "lexical_declaration" && has_child(node, "const");
        let mut cursor = node.walk();
        let declarators: Vec<Node<'t>> =
            node.named_children(&mut cursor).filter(|c| c.kind() == "variable_declarator").collect();
        let single = declarators.len() == 1;
        for decl in declarators {
            if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
                break;
            }
            let Some(name_node) = decl.child_by_field_name("name") else {
                continue;
            };
            if name_node.kind() != "identifier" {
                continue;
            }
            let name = self.name_text(name_node);
            if name.is_empty() {
                continue;
            }
            let value = decl.child_by_field_name("value");
            let is_fn = value
                .is_some_and(|v| matches!(v.kind(), "arrow_function" | "function_expression" | "generator_function"));
            let kind = if is_fn {
                SymbolKind::Function
            } else if is_const {
                SymbolKind::Constant
            } else {
                SymbolKind::Variable
            };
            let sig_end = value
                .filter(|_| is_fn)
                .and_then(|v| v.child_by_field_name("body"))
                .map_or(decl.end_byte(), |b| b.start_byte());
            let sig = self.signature(node.start_byte(), sig_end);
            let sym = self.symbol_with_sig(scope, kind, name, name_node.start_position(), decl, sig);
            let index = self.push(sym);
            if single
                && is_fn
                && let (Some(idx), Some(val)) = (index, value)
            {
                return Flow::Only(val, self.code_scope(scope, Some(idx)));
            }
        }
        Flow::Descend
    }

    fn js_import(&mut self, node: Node<'t>) {
        if self.out.imports.len() >= MAX_FILE_IMPORTS {
            return;
        }
        let Some(source) = node.child_by_field_name("source") else {
            return;
        };
        let raw = strip_js_quotes(&self.text(source));
        if raw.is_empty() {
            return;
        }
        self.import(raw, None, node, false);
    }

    fn js_call(&mut self, node: Node<'t>, scope: usize) {
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        match func.kind() {
            "identifier" => {
                let name = self.name_text(func);
                if name == "require"
                    && let Some(args) = node.child_by_field_name("arguments")
                    && let Some(arg) = find_named_child(args, |c| c.kind() == "string")
                {
                    let raw = strip_js_quotes(&self.text(arg));
                    if !raw.is_empty() {
                        self.import(raw, None, node, false);
                    }
                    return;
                }
                if self.out.calls.len() < MAX_FILE_CALLS {
                    self.call(scope, func, None, EdgeKind::Call);
                }
            }
            "member_expression" if self.out.calls.len() < MAX_FILE_CALLS => {
                if let Some(prop) = func.child_by_field_name("property") {
                    let obj = func.child_by_field_name("object").and_then(|o| self.qualifier(o));
                    self.call(scope, prop, obj, EdgeKind::Call);
                }
            }
            _ => {}
        }
    }

    fn js_new(&mut self, node: Node<'t>, scope: usize) {
        if self.out.calls.len() >= MAX_FILE_CALLS {
            return;
        }
        let Some(ctor) = node.child_by_field_name("constructor") else {
            return;
        };
        match ctor.kind() {
            "identifier" => self.call(scope, ctor, None, EdgeKind::TypeRef),
            "member_expression" => {
                if let Some(prop) = ctor.child_by_field_name("property") {
                    let obj = ctor.child_by_field_name("object").and_then(|o| self.qualifier(o));
                    self.call(scope, prop, obj, EdgeKind::TypeRef);
                }
            }
            _ => {}
        }
    }
}

fn strip_js_quotes(s: &str) -> String {
    s.trim().trim_matches(|c| c == '\'' || c == '"' || c == '`').to_string()
}
