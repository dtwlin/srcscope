use tree_sitter::Node;

use super::{
    Ctx, Flow, MAX_CHAIN, MAX_FILE_CALLS, MAX_FILE_SYMBOLS, MAX_SIGNATURE, Walker, clip, field_children, find_child,
    find_named_child, qualify, split_type_path,
};
use crate::model::{EdgeKind, RelationKind, SymbolKind, Visibility};

impl<'a, 't> Walker<'a, 't> {
    // ----- Go -------------------------------------------------------------------------

    pub(super) fn visit_go(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let ctx = self.scopes[scope].ctx;
        match node.kind() {
            "function_declaration" | "method_declaration" => self.go_function(node, scope),
            "type_spec" | "type_alias" => self.go_type(node, scope),
            "field_declaration" if ctx == Ctx::Record => self.go_field(node, scope),
            "method_elem" if ctx == Ctx::Interface => {
                if let Some(mut sym) = self.named(scope, SymbolKind::Method, node) {
                    sym.visibility = go_visibility(&sym.name);
                    sym.is_declaration = true;
                    self.push(sym);
                }
                Flow::Skip
            }
            "type_elem" if ctx == Ctx::Interface => {
                if let Some(owner) = self.scopes[scope].owner.as_deref().map(str::to_string) {
                    let source_sym = self.scopes[scope].parent;
                    let text = self.signature(node.start_byte(), node.end_byte());
                    let (target, qual) = split_type_path(text.trim_start_matches('~'));
                    self.type_relation(&owner, None, &target, qual, None, RelationKind::Extends, source_sym, node);
                }
                Flow::Skip
            }
            "const_spec" | "var_spec" if ctx == Ctx::File => self.go_value(node, scope),
            "import_spec" => {
                self.go_import(node);
                Flow::Skip
            }
            "call_expression" => {
                if self.out.calls.len() < MAX_FILE_CALLS {
                    match node.child_by_field_name("function") {
                        Some(f) if f.kind() == "identifier" => self.call(scope, f, None, EdgeKind::Call),
                        Some(f) if f.kind() == "selector_expression" => {
                            if let Some(field) = f.child_by_field_name("field") {
                                let operand = f.child_by_field_name("operand").and_then(|o| self.qualifier(o));
                                self.call(scope, field, operand, EdgeKind::Call);
                            }
                        }
                        _ => {}
                    }
                }
                Flow::Descend
            }
            // Package-level function literals hold locals, not package declarations.
            "func_literal" if ctx != Ctx::Code => Flow::Enter(self.code_scope(scope, None)),
            _ => Flow::Descend,
        }
    }

    fn go_function(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let receiver = node.child_by_field_name("receiver");
        let kind = if receiver.is_some() { SymbolKind::Method } else { SymbolKind::Function };
        let Some(mut sym) = self.named(scope, kind, node) else {
            return Flow::Descend;
        };
        sym.visibility = go_visibility(&sym.name);
        sym.is_declaration = node.child_by_field_name("body").is_none();
        // The receiver's base type owns the method: `(l *List[T])` -> `List`.
        let param = receiver.and_then(|r| find_named_child(r, |c| c.kind() == "parameter_declaration"));
        let owner = param.and_then(|p| go_type_name(p.child_by_field_name("type")?));
        if let Some(owner) = owner.map(|o| self.name_text(o)).filter(|o| !o.is_empty()) {
            let path = format!("{owner}.{}", sym.name);
            sym.qualified_name = qualify(&self.scopes[scope].prefix, &path, ".");
            sym.owner_type = Some(owner);
        }
        self.enter_function(scope, sym)
    }

    fn go_type(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let ty = node.child_by_field_name("type");
        // Struct and interface types have members; other types are aliases here.
        let (kind, members) = match ty.map(|t| t.kind()) {
            _ if node.kind() == "type_alias" => (SymbolKind::TypeAlias, None),
            Some("struct_type") => (SymbolKind::Struct, Some(Ctx::Record)),
            Some("interface_type") => (SymbolKind::Interface, Some(Ctx::Interface)),
            _ => (SymbolKind::TypeAlias, None),
        };
        let Some(mut sym) = self.named(scope, kind, node) else {
            return Flow::Descend;
        };
        let body = ty
            .filter(|_| members.is_some())
            .and_then(|t| find_child(t, |c| matches!(c.kind(), "{" | "field_declaration_list")));
        let text = self.signature(node.start_byte(), body.map_or(node.end_byte(), |b| b.start_byte()));
        sym.signature = clip(&format!("type {text}"), MAX_SIGNATURE);
        sym.visibility = go_visibility(&sym.name);
        match (members, ty) {
            (Some(ctx), Some(ty)) => self.enter_type(scope, sym, Some(ty), ctx, Visibility::Internal),
            _ => {
                self.push(sym);
                Flow::Skip
            }
        }
    }

    fn go_field(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(ty) = node.child_by_field_name("type") else {
            return Flow::Skip;
        };
        let mut names = field_children(node, "name");
        // An embedded field is named by its type.
        let embedded = names.is_empty();
        if embedded {
            names.extend(go_type_name(ty));
        }
        let type_text = self.signature(ty.start_byte(), ty.end_byte());
        for name_node in names {
            if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
                break;
            }
            let name = self.name_text(name_node);
            let sig = if embedded {
                self.signature(node.start_byte(), ty.end_byte())
            } else {
                clip(&format!("{name} {type_text}"), MAX_SIGNATURE)
            };
            let mut sym =
                self.symbol_with_sig(scope, SymbolKind::Field, name.clone(), name_node.start_position(), node, sig);
            sym.visibility = go_visibility(&name);
            self.push(sym);
            if embedded {
                if let Some(owner) = self.scopes[scope].owner.as_deref().map(str::to_string) {
                    let source_sym = self.scopes[scope].parent;
                    let (_, qual) = split_type_path(type_text.trim_start_matches('*'));
                    self.type_relation(&owner, None, &name, qual, None, RelationKind::Composes, source_sym, node);
                }
            } else {
                self.field_type_relations(scope, &name, &type_text, false, node);
            }
        }
        Flow::Skip
    }

    fn go_value(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let (kind, keyword) = match node.kind() {
            "const_spec" => (SymbolKind::Constant, "const"),
            _ => (SymbolKind::Variable, "var"),
        };
        let text = self.signature(node.start_byte(), node.end_byte());
        let signature = clip(&format!("{keyword} {text}"), MAX_SIGNATURE);
        for name_node in field_children(node, "name") {
            if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
                break;
            }
            let name = self.name_text(name_node);
            if name_node.kind() != "identifier" || name == "_" {
                continue;
            }
            let mut sym =
                self.symbol_with_sig(scope, kind, name.clone(), name_node.start_position(), node, signature.clone());
            sym.visibility = go_visibility(&name);
            self.push(sym);
        }
        Flow::Descend
    }

    fn go_import(&mut self, node: Node<'t>) {
        let Some(path) = node.child_by_field_name("path") else {
            return;
        };
        let raw = self.text(path).trim().trim_matches(|c| c == '"' || c == '`').to_string();
        let imported = match node.child_by_field_name("name") {
            Some(alias) if alias.kind() == "package_identifier" => Some(self.name_text(alias)),
            // `_` and `.` bind no package name.
            Some(_) => None,
            None => go_package_name(&raw),
        };
        self.import(raw, imported, node, false);
    }
}

/// The type name inside Go pointer, generic, and qualified types.
fn go_type_name(ty: Node) -> Option<Node> {
    let mut n = ty;
    for _ in 0..MAX_CHAIN {
        n = match n.kind() {
            "pointer_type" | "parenthesized_type" => find_named_child(n, |_| true)?,
            "generic_type" => n.child_by_field_name("type")?,
            "qualified_type" => n.child_by_field_name("name")?,
            _ => return Some(n),
        };
    }
    None
}

fn go_visibility(name: &str) -> Visibility {
    if name.chars().next().is_some_and(char::is_uppercase) { Visibility::Public } else { Visibility::Internal }
}

/// Default package name of a Go import path: its last element, skipping major-version
/// suffixes (`example.com/kit/v2` -> `kit`, `gopkg.in/yaml.v3` -> `yaml`).
pub(super) fn go_package_name(path: &str) -> Option<String> {
    let is_version =
        |s: &str| s.strip_prefix('v').is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
    let mut segments = path.rsplit('/');
    let last = segments.next()?;
    let name = if is_version(last) { segments.next().unwrap_or(last) } else { last };
    let name = match name.rsplit_once('.') {
        Some((base, version)) if is_version(version) => base,
        _ => name,
    };
    (!name.is_empty()).then(|| name.to_string())
}
