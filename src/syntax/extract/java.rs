use tree_sitter::Node;

use super::{
    Ctx, Flow, MAX_CHAIN, MAX_FILE_CALLS, MAX_FILE_SYMBOLS, MAX_NAME, MAX_OWNER, MAX_PREFIX, MAX_QUALIFIER, Walker,
    body_start, clip, clip_rc, compact_clipped, end_row, field_children, find_named_child, has_child, is_comment,
    last_segment, to_u32,
};
use crate::model::{EdgeKind, ExtractedSymbol, RelationKind, SymbolKind, Visibility};

impl<'a, 't> Walker<'a, 't> {
    // ----- Java -----------------------------------------------------------------------

    pub(super) fn visit_java(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        match node.kind() {
            "class_declaration" | "record_declaration" => self.java_type(node, scope, SymbolKind::Class),
            "interface_declaration" | "annotation_type_declaration" => {
                self.java_type(node, scope, SymbolKind::Interface)
            }
            "enum_declaration" => self.java_type(node, scope, SymbolKind::Enum),
            "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration"
            | "annotation_type_element_declaration" => {
                let Some(mut sym) = self.java_symbol(scope, SymbolKind::Method, node) else {
                    return Flow::Descend;
                };
                sym.is_declaration = node.child_by_field_name("body").is_none();
                self.enter_function(scope, sym)
            }
            "field_declaration" | "constant_declaration" => self.java_field(node, scope),
            "enum_constant" => {
                let Some(mut sym) = self.java_symbol(scope, SymbolKind::EnumMember, node) else {
                    return Flow::Descend;
                };
                sym.visibility = Visibility::Public;
                let Some(index) = self.push(sym) else {
                    return Flow::Descend;
                };
                if node.child_by_field_name("body").is_none() {
                    return Flow::Descend;
                }
                // A constant with a body is an anonymous subclass of the enum.
                let mut inner = self.scopes[scope].clone();
                inner.parent = Some(index);
                inner.ctx = Ctx::Record;
                inner.access = Visibility::Internal;
                Flow::Enter(self.add_scope(inner))
            }
            "method_invocation" => {
                if self.out.calls.len() < MAX_FILE_CALLS
                    && let Some(name) = node.child_by_field_name("name")
                {
                    let receiver = node.child_by_field_name("object").and_then(|o| self.qualifier(o));
                    self.call(scope, name, receiver, EdgeKind::Call);
                }
                Flow::Descend
            }
            "object_creation_expression" => self.java_new(node, scope),
            "import_declaration" => {
                self.java_import(node);
                Flow::Skip
            }
            "package_declaration" => Flow::Skip,
            _ => Flow::Descend,
        }
    }

    /// A symbol named by `def`'s `name` field, with Java visibility and a signature that
    /// skips leading annotations.
    fn java_symbol(&self, scope: usize, kind: SymbolKind, def: Node<'t>) -> Option<ExtractedSymbol> {
        let mut sym = self.named(scope, kind, def)?;
        sym.visibility = self.java_visibility(def, scope);
        sym.signature = self.signature(java_sig_start(def), body_start(def).unwrap_or(def.end_byte()));
        Some(sym)
    }

    fn java_visibility(&self, node: Node<'t>, scope: usize) -> Visibility {
        if let Some(modifiers) = find_named_child(node, |c| c.kind() == "modifiers") {
            for (word, visibility) in
                [("public", Visibility::Public), ("private", Visibility::Private), ("protected", Visibility::Protected)]
            {
                if has_child(modifiers, word) {
                    return visibility;
                }
            }
        }
        self.scopes[scope].access
    }

    fn java_type(&mut self, node: Node<'t>, scope: usize, kind: SymbolKind) -> Flow<'t> {
        let Some(sym) = self.java_symbol(scope, kind, node) else {
            return Flow::Descend;
        };
        let type_name = sym.name.clone();
        let (ctx, access) = match kind {
            SymbolKind::Interface => (Ctx::Interface, Visibility::Public),
            SymbolKind::Enum => (Ctx::Enum, Visibility::Internal),
            _ => (Ctx::Record, Visibility::Internal),
        };
        let body = node.child_by_field_name("body");
        let Some(index) = self.push(sym) else {
            return Flow::Descend;
        };
        if let Some(sup) = find_named_child(node, |c| c.kind() == "superclass") {
            self.java_emit_type_clause(sup, &type_name, index, RelationKind::Extends);
        }
        if let Some(ifaces) = find_named_child(node, |c| c.kind() == "super_interfaces") {
            self.java_emit_type_clause(ifaces, &type_name, index, RelationKind::Implements);
        }
        if let Some(ext) = find_named_child(node, |c| c.kind() == "extends_interfaces") {
            self.java_emit_type_clause(ext, &type_name, index, RelationKind::Extends);
        }
        let inner_scope = self.type_scope(scope, index, &type_name, ctx, access);
        if node.kind() == "record_declaration"
            && let Some(params) = node.child_by_field_name("parameters")
        {
            let mut cursor = params.walk();
            for param in params.named_children(&mut cursor) {
                if param.kind() == "formal_parameter"
                    && let Some(mut field) = self.named(inner_scope, SymbolKind::Field, param)
                {
                    field.visibility = Visibility::Private;
                    let field_name = field.name.clone();
                    self.push(field);
                    if let Some(ty) = param.child_by_field_name("type") {
                        let ty_text = self.signature(ty.start_byte(), ty.end_byte());
                        self.field_type_relations(inner_scope, &field_name, &ty_text, false, param);
                    }
                }
            }
        }
        match body {
            Some(body) => Flow::Only(body, inner_scope),
            None => Flow::Skip,
        }
    }

    fn java_emit_type_clause(&mut self, clause: Node<'t>, source: &str, index: u32, kind: RelationKind) {
        let mut work = vec![clause];
        while let Some(n) = work.pop() {
            if matches!(n.kind(), "type_list" | "interface_type_list") || n.id() == clause.id() {
                let mut cursor = n.walk();
                let children: Vec<Node<'t>> = n.named_children(&mut cursor).collect();
                for ch in children.into_iter().rev() {
                    work.push(ch);
                }
                continue;
            }
            if let Some((name_node, qual)) = self.java_type_ref(n, true) {
                let target = compact_clipped(self.bytes(name_node.start_byte(), name_node.end_byte()), MAX_NAME);
                self.type_relation(source, None, &target, qual, None, kind, Some(index), n);
            }
        }
    }

    fn java_field(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let ctx = self.scopes[scope].ctx;
        if !matches!(ctx, Ctx::Record | Ctx::Interface | Ctx::Enum) {
            return Flow::Descend;
        }
        let modifiers = find_named_child(node, |c| c.kind() == "modifiers");
        let has = |word: &str| modifiers.is_some_and(|m| has_child(m, word));
        let constant =
            ctx == Ctx::Interface || node.kind() == "constant_declaration" || (has("static") && has("final"));
        let kind = if constant { SymbolKind::Constant } else { SymbolKind::Field };
        let visibility = self.java_visibility(node, scope);
        let start = java_sig_start(node);
        let type_prefix = self.decl_type_prefix(start, node);
        for declarator in field_children(node, "declarator") {
            if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
                break;
            }
            let sig = self.declarator_signature(start, type_prefix.as_ref(), declarator);
            let Some(mut sym) = self.named_with_sig(scope, kind, declarator, sig) else {
                continue;
            };
            sym.start_line = to_u32(node.start_position().row);
            sym.end_line = end_row(node);
            sym.visibility = visibility;
            let field_name = sym.name.clone();
            self.push(sym);
            if kind == SymbolKind::Field
                && let Some(ty) = node.child_by_field_name("type")
            {
                let ty_text = self.signature(ty.start_byte(), ty.end_byte());
                self.field_type_relations(scope, &field_name, &ty_text, false, node);
            }
        }
        Flow::Descend
    }

    fn java_new(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let has_body = find_named_child(node, |c| c.kind() == "class_body").is_some();
        let want_call = self.out.calls.len() < MAX_FILE_CALLS;
        if !has_body && !want_call {
            return Flow::Descend;
        }
        let created = node.child_by_field_name("type").and_then(|t| self.java_type_ref(t, want_call));
        let created = created.map(|(name, qualifier)| {
            let text = compact_clipped(self.bytes(name.start_byte(), name.end_byte()), MAX_NAME);
            if want_call {
                self.call_named(scope, text.clone(), qualifier, name.start_position(), EdgeKind::TypeRef);
            }
            text
        });
        match created {
            // Members of an anonymous class are qualified by the instantiated type.
            Some(name) if has_body => {
                let mut inner = self.scopes[scope].clone();
                inner.prefix = clip_rc(&name, MAX_PREFIX);
                inner.owner = Some(clip_rc(&name, MAX_OWNER));
                inner.ctx = Ctx::Record;
                inner.access = Visibility::Internal;
                Flow::Enter(self.add_scope(inner))
            }
            _ => Flow::Descend,
        }
    }

    /// Name token and qualifier of a type: `java.util.ArrayList<T>` -> (`ArrayList`, `java.util`).
    /// Walks AST children instead of scanning raw bytes so annotations and type arguments are
    /// skipped in O(1).
    fn java_type_ref(&self, ty: Node<'t>, want_qualifier: bool) -> Option<(Node<'t>, Option<String>)> {
        let mut n = ty;
        for _ in 0..MAX_CHAIN {
            match n.kind() {
                "type_identifier" => return Some((n, None)),
                "generic_type" | "annotated_type" => {
                    let inner = ["type_identifier", "scoped_type_identifier", "generic_type"];
                    n = find_named_child(n, |c| inner.contains(&c.kind()))?;
                }
                "scoped_type_identifier" => {
                    let mut cursor = n.walk();
                    let last = n.named_children(&mut cursor).filter(|c| c.kind() == "type_identifier").last()?;
                    if !want_qualifier {
                        return Some((last, None));
                    }
                    let mut parts: Vec<String> = Vec::new();
                    let mut total = 0usize;
                    let mut cur = n;
                    let mut skip_id = Some(last.id());
                    for _ in 0..MAX_CHAIN {
                        match cur.kind() {
                            "type_identifier" => {
                                let s = compact_clipped(self.bytes(cur.start_byte(), cur.end_byte()), MAX_QUALIFIER);
                                if !s.is_empty() {
                                    parts.push(s);
                                }
                                break;
                            }
                            "generic_type" | "annotated_type" => {
                                let inner = ["type_identifier", "scoped_type_identifier", "generic_type"];
                                match find_named_child(cur, |c| inner.contains(&c.kind())) {
                                    Some(next) => cur = next,
                                    None => break,
                                }
                            }
                            "scoped_type_identifier" => {
                                let mut c = cur.walk();
                                let mut first_prefix = None;
                                let mut seg_leaf = None;
                                for ch in cur.named_children(&mut c) {
                                    if skip_id == Some(ch.id()) {
                                        continue;
                                    }
                                    if matches!(
                                        ch.kind(),
                                        "scoped_type_identifier"
                                            | "generic_type"
                                            | "annotated_type"
                                            | "type_identifier"
                                    ) {
                                        if first_prefix.is_none()
                                            && (skip_id.is_some() || ch.kind() != "type_identifier")
                                        {
                                            first_prefix = Some(ch);
                                        } else if ch.kind() == "type_identifier" {
                                            if first_prefix.is_none() {
                                                first_prefix = Some(ch);
                                            } else {
                                                seg_leaf = Some(ch);
                                            }
                                        }
                                    }
                                }
                                skip_id = None;
                                if let Some(leaf) = seg_leaf {
                                    let s =
                                        compact_clipped(self.bytes(leaf.start_byte(), leaf.end_byte()), MAX_QUALIFIER);
                                    if !s.is_empty() {
                                        total += s.len() + 1;
                                        parts.push(s);
                                    }
                                    if total >= MAX_QUALIFIER {
                                        break;
                                    }
                                }
                                match first_prefix {
                                    Some(next) => cur = next,
                                    None => break,
                                }
                            }
                            _ => break,
                        }
                    }
                    parts.reverse();
                    let scope = clip(&parts.join("."), MAX_QUALIFIER);
                    return Some((last, (!scope.is_empty()).then_some(scope)));
                }
                _ => return None,
            }
        }
        None
    }

    fn java_import(&mut self, node: Node<'t>) {
        let path = find_named_child(node, |c| matches!(c.kind(), "scoped_identifier" | "identifier"));
        let Some(path) = path.map(|p| self.name_text(p)) else {
            return;
        };
        if find_named_child(node, |c| c.kind() == "asterisk").is_some() {
            self.import(format!("{path}.*"), None, node, false);
        } else {
            let name = last_segment(&path, ".").to_string();
            self.import(path, Some(name), node, false);
        }
    }
}

/// Start of a Java declaration's text after any leading annotations.
fn java_sig_start(node: Node) -> usize {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if is_comment(child) {
            continue;
        }
        if child.kind() != "modifiers" {
            return child.start_byte();
        }
        let mut inner = child.walk();
        let keyword = child
            .children(&mut inner)
            .find(|m| !matches!(m.kind(), "annotation" | "marker_annotation") && !is_comment(*m));
        if let Some(keyword) = keyword {
            return keyword.start_byte();
        }
    }
    node.start_byte()
}
