use std::ops::Range;

use tree_sitter::{Node, Point};

use super::{
    CName, Ctx, Flow, MAX_CHAIN, MAX_FILE_CALLS, MAX_FILE_SYMBOLS, MAX_NAME, MAX_OWNER, MAX_PREFIX, MAX_SCAN, Syntax,
    Walker, anonymous_body, body_start, clip_rc, compact_clipped, end_row, extend_prefix, field_children, find_child,
    find_named_child, has_child, is_container, qualify, strip_generics, to_u32,
};
use crate::model::{EdgeKind, ExtractedSymbol, RelationKind, SymbolKind, Visibility};

impl<'a, 't> Walker<'a, 't> {
    // ----- C and C++ ------------------------------------------------------------------

    pub(super) fn visit_c(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let kind = node.kind();
        let ctx = self.scopes[scope].ctx;
        if ctx == Ctx::File
            && !self.rules.is_empty()
            && matches!(
                kind,
                "function_definition" | "declaration" | "expression_statement" | "macro_type_specifier" | "ERROR"
            )
            && let Some(flow) = self.c_macro(node, scope)
        {
            return flow;
        }
        match kind {
            "function_definition" => self.c_function(node, scope),
            "declaration" | "field_declaration" if matches!(ctx, Ctx::File | Ctx::Record) => {
                self.c_declarators(node, scope)
            }
            "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier" => self.c_record(node, scope),
            "type_definition" => self.c_typedef(node, scope),
            "enumerator" | "alias_declaration" | "preproc_def" | "preproc_function_def" => self.c_named(node, scope),
            "preproc_include" => {
                self.c_include(node);
                Flow::Skip
            }
            "namespace_definition" => self.cpp_namespace(node, scope),
            "access_specifier" if ctx == Ctx::Record => {
                let text = self.text(node);
                let sections = [
                    ("public", Visibility::Public),
                    ("protected", Visibility::Protected),
                    ("private", Visibility::Private),
                ];
                if let Some(&(_, access)) = sections.iter().find(|(word, _)| text.contains(word)) {
                    self.scopes[scope].access = access;
                }
                Flow::Skip
            }
            "template_declaration" => Flow::Wrap,
            // Friend function definitions are free functions; friend declarations are skipped.
            "friend_declaration" => {
                let Some(def) = find_named_child(node, |c| c.kind() == "function_definition") else {
                    return Flow::Skip;
                };
                let mut inner = self.scopes[scope].clone();
                inner.ctx = Ctx::File;
                inner.owner = None;
                inner.access = Visibility::Public;
                Flow::Only(def, self.add_scope(inner))
            }
            // Blocks outside functions (such as a macro body the grammar split off) still
            // hold local declarations rather than file-scope ones.
            "compound_statement" if ctx != Ctx::Code => Flow::Enter(self.code_scope(scope, None)),
            "call_expression" => {
                self.c_call(node, scope);
                Flow::Descend
            }
            "new_expression" => {
                // `new Type(...)` references the constructed type.
                if self.out.calls.len() < MAX_FILE_CALLS
                    && let Some(ty) = node.child_by_field_name("type")
                    && matches!(ty.kind(), "type_identifier" | "qualified_identifier" | "template_type")
                    && let Some(name) = self.c_name(ty)
                {
                    let qualifier = name.qualifier();
                    self.call_named(scope, name.name, qualifier, name.at, EdgeKind::TypeRef);
                }
                Flow::Descend
            }
            _ => Flow::Descend,
        }
    }

    fn has_storage(&self, node: Node, word: &str) -> bool {
        let mut cursor = node.walk();
        node.named_children(&mut cursor).any(|c| c.kind() == "storage_class_specifier" && self.text(c) == word)
    }

    fn c_name(&self, node: Node<'t>) -> Option<CName> {
        // Walk the AST chain and validate the leaf name before formatting any scope segments,
        // so malformed `decltype(...)::()` nodes do zero byte scanning.
        let mut scope_nodes = Vec::new();
        let mut n = node;
        for _ in 0..MAX_CHAIN {
            if n.kind() != "qualified_identifier" {
                break;
            }
            if let Some(segment) = n.child_by_field_name("scope") {
                scope_nodes.push(segment);
            }
            n = n.child_by_field_name("name")?;
        }
        if n.kind() == "dependent_name" {
            n = find_named_child(n, |_| true)?;
        }
        let name = match n.kind() {
            "template_function" | "template_type" | "template_method" => {
                let inner = n.child_by_field_name("name")?;
                compact_clipped(self.bytes(inner.start_byte(), inner.end_byte()), MAX_NAME)
            }
            "operator_cast" => {
                let end = n.child_by_field_name("declarator").map_or(n.end_byte(), |d| d.start_byte());
                compact_clipped(self.bytes(n.start_byte(), end), MAX_NAME)
            }
            _ => compact_clipped(self.bytes(n.start_byte(), n.end_byte()), MAX_NAME),
        };
        if name.is_empty() {
            return None;
        }
        let mut scope = Vec::with_capacity(scope_nodes.len());
        let mut scope_bytes = 0usize;
        for mut segment in scope_nodes {
            if segment.kind() == "dependent_name" {
                segment = find_named_child(segment, |_| true)?;
            }
            let s = match segment.kind() {
                "template_type" | "template_function" | "template_method" => {
                    let inner = segment.child_by_field_name("name")?;
                    compact_clipped(self.bytes(inner.start_byte(), inner.end_byte()), MAX_OWNER)
                }
                _ => strip_generics(&compact_clipped(self.bytes(segment.start_byte(), segment.end_byte()), MAX_OWNER)),
            };
            scope_bytes += s.len() + 2;
            scope.push(s);
            if scope_bytes > MAX_PREFIX {
                break;
            }
        }
        Some(CName { name, at: n.start_position(), scope })
    }

    /// Symbol for a possibly qualified name: `ns::Type::name` is a member of `Type`.
    fn c_symbol_with_sig(
        &self,
        scope: usize,
        kind: SymbolKind,
        name: &CName,
        def: Node<'t>,
        signature: String,
    ) -> ExtractedSymbol {
        let mut sym = self.symbol_with_sig(scope, kind, name.name.clone(), name.at, def, signature);
        if let Some(owner) = name.scope.last() {
            let path = format!("{}::{}", name.scope.join("::"), name.name);
            sym.qualified_name = qualify(&self.scopes[scope].prefix, &path, "::");
            if !is_container(kind) {
                sym.owner_type = Some(owner.clone());
            }
        }
        sym
    }

    fn c_symbol(&self, scope: usize, kind: SymbolKind, name: &CName, def: Node<'t>) -> ExtractedSymbol {
        let head = self.head(def);
        let sig = self.signature(head.start_byte(), body_start(def).unwrap_or(def.end_byte()));
        self.c_symbol_with_sig(scope, kind, name, def, sig)
    }

    fn c_function(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let declarator = node.child_by_field_name("declarator").and_then(c_declarator);
        let Some(name) = declarator.and_then(|(n, _)| self.c_name(n)) else {
            return Flow::Descend;
        };
        let (ctx, access) = (self.scopes[scope].ctx, self.scopes[scope].access);
        let qualified = !name.scope.is_empty();
        let kind = if ctx == Ctx::Record || qualified { SymbolKind::Method } else { SymbolKind::Function };
        let mut sym = self.c_symbol(scope, kind, &name, node);
        sym.visibility = if ctx == Ctx::Record {
            access
        } else if qualified {
            // Declared in the class body, which may live in another file.
            Visibility::Unknown
        } else if self.has_storage(node, "static") {
            Visibility::Private
        } else {
            access
        };
        sym.is_declaration = node.child_by_field_name("body").is_none();
        if let Some(init) = find_child(node, |c| c.kind() == "field_initializer_list") {
            sym.signature = self.signature(self.head(node).start_byte(), init.start_byte());
        }
        self.enter_function(scope, sym)
    }

    /// File-scope variables and prototypes, and struct or class members.
    fn c_declarators(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let (ctx, access) = (self.scopes[scope].ctx, self.scopes[scope].access);
        let is_static = self.has_storage(node, "static");
        let is_extern = self.has_storage(node, "extern");
        let start = self.head(node).start_byte();
        let type_prefix = self.decl_type_prefix(start, node);
        let mut first: Option<(u32, String)> = None;
        for declarator in field_children(node, "declarator") {
            if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
                break;
            }
            let Some((name_node, is_function)) = c_declarator(declarator) else {
                continue;
            };
            let Some(name) = self.c_name(name_node) else {
                continue;
            };
            let (kind, declaration) = match (ctx, is_function) {
                (Ctx::Record, true) if self.syntax == Syntax::Cpp => (SymbolKind::Method, true),
                (Ctx::Record, _) => (SymbolKind::Field, false),
                (_, true) if name.scope.is_empty() => (SymbolKind::Function, true),
                (_, true) => (SymbolKind::Method, true),
                (_, false) => (SymbolKind::Variable, is_extern),
            };
            let sig = self.declarator_signature(start, type_prefix.as_ref(), declarator);
            let mut sym = self.c_symbol_with_sig(scope, kind, &name, node, sig);
            sym.visibility = if ctx != Ctx::Record && is_static { Visibility::Private } else { access };
            sym.is_declaration = declaration;
            let field_name = name.name.clone();
            if let Some(index) = self.push(sym) {
                first.get_or_insert((index, name.name));
            }
            if ctx == Ctx::Record
                && kind == SymbolKind::Field
                && let Some(ty) = node.child_by_field_name("type")
                && anonymous_body(ty).is_none()
            {
                let ty_text = self.signature(ty.start_byte(), body_start(ty).unwrap_or(ty.end_byte()));
                self.field_type_relations(scope, &field_name, &ty_text, c_declarator_indirect(declarator), node);
            }
        }
        // `struct { ... } member;`: the anonymous record's fields are reached through
        // `member`. (Fields of unnamed members stay in the enclosing record.)
        if let (Some(ty), Some((index, member))) = (node.child_by_field_name("type"), first)
            && ctx == Ctx::Record
            && ty.kind() != "enum_specifier"
            && let Some(body) = anonymous_body(ty)
        {
            let mut inner = self.scopes[scope].clone();
            inner.prefix = extend_prefix(&inner.prefix, &member, "::");
            inner.parent = Some(index);
            inner.access = record_access(ty);
            return Flow::Only(body, self.add_scope(inner));
        }
        Flow::Descend
    }

    fn c_record(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(body) = node.child_by_field_name("body") else {
            return Flow::Skip;
        };
        let Some(name) = node.child_by_field_name("name").and_then(|n| self.c_name(n)) else {
            // Anonymous records and enums: members belong to the enclosing scope.
            return Flow::Descend;
        };
        let (kind, ctx) = match node.kind() {
            "class_specifier" => (SymbolKind::Class, Ctx::Record),
            "union_specifier" => (SymbolKind::Union, Ctx::Record),
            "enum_specifier" => (SymbolKind::Enum, Ctx::Enum),
            _ => (SymbolKind::Struct, Ctx::Record),
        };
        let sym = self.c_symbol(scope, kind, &name, node);
        let Some(index) = self.push(sym) else {
            return Flow::Descend;
        };
        if let Some(clause) = find_named_child(node, |c| c.kind() == "base_class_clause") {
            let mut cursor = clause.walk();
            for child in clause.named_children(&mut cursor) {
                let target_node = match child.kind() {
                    "type_identifier" | "qualified_identifier" | "template_type" => Some(child),
                    "base_class_specifier" => find_named_child(child, |c| {
                        matches!(c.kind(), "type_identifier" | "qualified_identifier" | "template_type")
                    }),
                    _ => None,
                };
                if let Some(tn) = target_node
                    && let Some(base) = self.c_name(tn)
                {
                    let qual = base.qualifier();
                    self.type_relation(
                        &name.name,
                        name.qualifier(),
                        &base.name,
                        qual,
                        None,
                        RelationKind::Extends,
                        Some(index),
                        tn,
                    );
                }
            }
        }
        let mut inner = self.scopes[scope].clone();
        // Plain enumerators belong to the enclosing scope; `enum class` members and the
        // members of other types are qualified by the type.
        if kind != SymbolKind::Enum || has_child(node, "class") || has_child(node, "struct") {
            let mut path = name.scope.join("::");
            if !path.is_empty() {
                path.push_str("::");
            }
            path.push_str(&name.name);
            inner.prefix = extend_prefix(&inner.prefix, &path, "::");
        }
        inner.parent = Some(index);
        inner.owner = Some(clip_rc(&name.name, MAX_OWNER));
        inner.ctx = ctx;
        inner.access = record_access(node);
        Flow::Only(body, self.add_scope(inner))
    }

    fn c_typedef(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let start = self.head(node).start_byte();
        let type_prefix = self.decl_type_prefix(start, node);
        let mut first: Option<(u32, String)> = None;
        for declarator in field_children(node, "declarator") {
            if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
                break;
            }
            let Some(name) = c_declarator(declarator).and_then(|(n, _)| self.c_name(n)) else {
                continue;
            };
            let sig = self.declarator_signature(start, type_prefix.as_ref(), declarator);
            let sym = self.c_symbol_with_sig(scope, SymbolKind::TypeAlias, &name, node, sig);
            if let Some(index) = self.push(sym) {
                first.get_or_insert((index, name.name));
            }
        }
        // `typedef struct { ... } name_t;`: the anonymous type is known by its first alias.
        if let (Some(ty), Some((index, alias))) = (node.child_by_field_name("type"), first)
            && let Some(body) = anonymous_body(ty)
        {
            let is_enum = ty.kind() == "enum_specifier";
            let mut inner = self.scopes[scope].clone();
            if !is_enum {
                inner.prefix = extend_prefix(&inner.prefix, &alias, "::");
            }
            inner.parent = Some(index);
            inner.owner = Some(clip_rc(&alias, MAX_OWNER));
            inner.ctx = if is_enum { Ctx::Enum } else { Ctx::Record };
            inner.access = record_access(ty);
            return Flow::Only(body, self.add_scope(inner));
        }
        Flow::Descend
    }

    /// Enumerators, `using` aliases, and `#define`s.
    fn c_named(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let kind = match node.kind() {
            "enumerator" => SymbolKind::EnumMember,
            "alias_declaration" => SymbolKind::TypeAlias,
            _ => SymbolKind::Macro,
        };
        if let Some(mut sym) = self.named(scope, kind, node) {
            if kind == SymbolKind::Macro {
                // The preprocessor ignores namespaces and classes.
                sym.qualified_name = sym.name.clone();
                sym.owner_type = None;
                sym.visibility = Visibility::Public;
            }
            self.push(sym);
        }
        if kind == SymbolKind::EnumMember { Flow::Descend } else { Flow::Skip }
    }

    fn c_include(&mut self, node: Node<'t>) {
        let Some(path) = node.child_by_field_name("path") else {
            return;
        };
        let text = self.text(path);
        let text = text.trim();
        let (raw, system) = match path.kind() {
            "system_lib_string" => (text.trim_start_matches('<').trim_end_matches('>'), true),
            "string_literal" => (text.trim_matches('"'), false),
            _ => (text, false),
        };
        self.import(raw.trim().to_string(), None, node, system);
    }

    fn cpp_namespace(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(body) = node.child_by_field_name("body") else {
            return Flow::Skip;
        };
        let Some(name_node) = node.child_by_field_name("name") else {
            // Anonymous namespace: internal linkage.
            let mut inner = self.scopes[scope].clone();
            inner.access = Visibility::Private;
            return Flow::Only(body, self.add_scope(inner));
        };
        // `namespace a::b` contributes both parts; the symbol is named by the last one.
        let mut parts = Vec::new();
        let mut work = vec![name_node];
        while let Some(n) = work.pop() {
            if n.kind() == "namespace_identifier" {
                parts.push(n);
            } else {
                let first = work.len();
                work.extend(n.named_children(&mut n.walk()));
                work[first..].reverse();
            }
        }
        let Some(&leaf) = parts.last() else {
            return Flow::Descend;
        };
        let path = parts.iter().map(|&p| self.name_text(p)).collect::<Vec<_>>().join("::");
        let mut sym = self.symbol(scope, SymbolKind::Module, self.name_text(leaf), leaf.start_position(), node);
        sym.qualified_name = qualify(&self.scopes[scope].prefix, &path, "::");
        match self.push(sym) {
            Some(index) => Flow::Only(body, self.module_scope(scope, index, &path)),
            None => Flow::Descend,
        }
    }

    fn c_call(&mut self, node: Node<'t>, scope: usize) {
        if self.out.calls.len() >= MAX_FILE_CALLS {
            return;
        }
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        if self.expanded.contains(&function.start_byte()) {
            return;
        }
        match function.kind() {
            "identifier" => self.call(scope, function, None, EdgeKind::Call),
            "field_expression" => {
                let Some(field) = function.child_by_field_name("field") else {
                    return;
                };
                let Some(name) = self.c_name(field) else {
                    return;
                };
                let receiver = function.child_by_field_name("argument").and_then(|a| self.qualifier(a));
                self.call_named(scope, name.name, receiver, name.at, EdgeKind::Call);
            }
            "qualified_identifier" | "template_function" => {
                if let Some(name) = self.c_name(function) {
                    let qualifier = name.qualifier();
                    self.call_named(scope, name.name, qualifier, name.at, EdgeKind::Call);
                }
            }
            _ => {}
        }
    }

    /// Applies the definition-macro rules to a file-scope node starting with `NAME(`.
    ///
    /// Works on the source text because the grammar parses such invocations in many
    /// shapes: a function definition named by the macro, an expression statement followed
    /// by a separate block, a declaration with a parenthesized declarator, a macro type
    /// specifier, or an ERROR node.
    fn c_macro(&mut self, node: Node<'t>, scope: usize) -> Option<Flow<'t>> {
        if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
            return None;
        }
        let (name, open) = find_macro_call(self.src, node.start_byte(), node.end_byte())?;
        let macro_name = std::str::from_utf8(self.bytes(name.start, name.end)).ok()?;
        let rule = self.rules.iter().find(|r| r.matches(macro_name))?;
        let flow = if node.kind() == "ERROR" { Flow::Descend } else { Flow::Skip };
        if self.expanded.contains(&name.start) {
            return Some(flow); // Already expanded through an enclosing ERROR node.
        }
        let (args, close) = split_macro_args(self.src, open, node.end_byte())?;
        // `select_arg` picks by position; choosing among index labels reveals which one.
        let labels: Vec<String> = (0..args.len()).map(|i| i.to_string()).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let arg = args.get(rule.select_arg(&labels)?.parse::<usize>().ok()?)?;
        let ident = macro_arg_ident(self.src, arg.clone())?;
        let symbol_name = rule.render(&String::from_utf8_lossy(self.bytes(ident.start, ident.end)));
        let at = point_after(self.src, node.start_byte(), node.start_position(), ident.start);
        // A function-like body is the definition's own, or a block right after `)` that the
        // grammar parsed as a separate statement.
        let body = node.child_by_field_name("body").filter(|_| node.kind() == "function_definition");
        // Only register a detached brace when it lies outside `node` (not an internal C++
        // initializer list `{1}` inside a declaration).
        let brace = next_non_space(self.src, close + 1)
            .filter(|&b| body.is_none() && b >= node.end_byte() && self.src.get(b) == Some(&b'{'));
        let leading = String::from_utf8_lossy(self.bytes(node.start_byte(), name.start));
        let is_static = leading.split_whitespace().any(|w| w == "static");
        let sc = &self.scopes[scope];
        let sym = ExtractedSymbol {
            qualified_name: qualify(&sc.prefix, &symbol_name, "::"),
            name: symbol_name,
            kind: rule.kind,
            visibility: if is_static { Visibility::Private } else { Visibility::Public },
            is_declaration: rule.declaration,
            owner_type: None,
            line: to_u32(at.row),
            col: to_u32(at.column),
            start_line: to_u32(node.start_position().row),
            end_line: body.map_or_else(|| end_row(node), end_row),
            signature: self.signature(node.start_byte(), close + 1),
            parent: sc.parent,
        };
        let index = self.push(sym)?;
        self.expanded.insert(name.start);
        let func = rule.kind.is_callable().then_some(index);
        if let Some(body) = body {
            return Some(Flow::Only(body, self.code_scope(scope, func)));
        }
        if let Some(brace) = brace {
            let code = self.code_scope(scope, func);
            self.detached.insert(brace, (code, index));
        }
        Some(flow)
    }
}

/// Default member visibility of a C++ record (`class` members are private).
fn record_access(specifier: Node) -> Visibility {
    if specifier.kind() == "class_specifier" { Visibility::Private } else { Visibility::Public }
}

/// True when a C/C++ declarator introduces a pointer or reference (`*p`, `&r`).
fn c_declarator_indirect(node: Node) -> bool {
    let mut n = node;
    for _ in 0..MAX_CHAIN {
        match n.kind() {
            "pointer_declarator" | "reference_declarator" | "abstract_pointer_declarator" => return true,
            "init_declarator" | "parenthesized_declarator" | "array_declarator" => {
                match n.child_by_field_name("declarator").or_else(|| find_named_child(n, |_| true)) {
                    Some(next) => n = next,
                    None => break,
                }
            }
            _ => break,
        }
    }
    false
}

/// Follows a C/C++ declarator to the declared name. The flag is true when the name
/// declares a function: the innermost wrapper other than parentheses is a function
/// declarator (`int *f(void)` is a function, `int (*f)(void)` a pointer).
fn c_declarator(node: Node) -> Option<(Node, bool)> {
    let mut n = node;
    let mut is_function = false;
    for _ in 0..MAX_CHAIN {
        match n.kind() {
            "function_declarator" => {
                is_function = true;
                n = n.child_by_field_name("declarator")?;
            }
            "pointer_declarator" | "array_declarator" | "reference_declarator" => {
                is_function = false;
                n = inner_declarator(n)?;
            }
            "parenthesized_declarator" | "attributed_declarator" | "init_declarator" => n = inner_declarator(n)?,
            "operator_cast" => return Some((n, true)),
            "identifier"
            | "field_identifier"
            | "type_identifier"
            | "qualified_identifier"
            | "destructor_name"
            | "operator_name"
            | "template_function" => return Some((n, is_function)),
            _ => return None,
        }
    }
    None
}

fn inner_declarator(node: Node) -> Option<Node> {
    node.child_by_field_name("declarator").or_else(|| {
        find_named_child(node, |c| {
            let kind = c.kind();
            kind.ends_with("declarator")
                || kind.ends_with("identifier")
                || matches!(kind, "destructor_name" | "operator_name" | "operator_cast" | "template_function")
        })
    })
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// Finds `NAME (` at the start of `src[start..end]`, after at most three leading words
/// such as `static`. Returns the name range and the offset of `(`.
fn find_macro_call(src: &[u8], start: usize, end: usize) -> Option<(Range<usize>, usize)> {
    let end = end.min(src.len());
    let mut i = start;
    for _ in 0..4 {
        while i < end && src[i].is_ascii_whitespace() {
            i += 1;
        }
        let word = i;
        while i < end && is_ident_byte(src[i]) {
            i += 1;
        }
        let word_end = i;
        if word_end == word || src[word].is_ascii_digit() {
            return None;
        }
        while i < end && src[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < end && src[i] == b'(' {
            return Some((word..word_end, i));
        }
    }
    None
}

/// Splits the argument list opened at `open` on top-level commas; the list must close
/// before `end`. Returns the trimmed argument ranges and the offset of the closing
/// parenthesis.
fn split_macro_args(src: &[u8], open: usize, end: usize) -> Option<(Vec<Range<usize>>, usize)> {
    let limit = src.len().min(end).min(open.saturating_add(MAX_SCAN));
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut arg_start = open + 1;
    let mut i = open;
    while i < limit {
        match src[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let last = trim_range(src, arg_start..i);
                    if !(args.is_empty() && last.is_empty()) {
                        args.push(last);
                    }
                    return Some((args, i));
                }
            }
            b',' if depth == 1 => {
                args.push(trim_range(src, arg_start..i));
                arg_start = i + 1;
            }
            quote @ (b'"' | b'\'') => {
                // Skip the literal, honoring escapes.
                i += 1;
                while i < limit && src[i] != quote && src[i] != b'\n' {
                    i += if src[i] == b'\\' { 2 } else { 1 };
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn trim_range(src: &[u8], range: Range<usize>) -> Range<usize> {
    let (mut start, mut end) = (range.start, range.end.min(src.len()));
    while start < end && src[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && src[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    start..end
}

/// Words that never name a macro argument (`DEFINE_PER_CPU(unsigned long, x)`).
const C_TYPE_WORDS: &str =
    "void char short int long float double signed unsigned const volatile struct union enum static extern inline";

/// The identifier a macro argument names: its last identifier before any declarator
/// suffix or initializer (`struct rq runqueues` -> `runqueues`, `buf[N]` -> `buf`).
fn macro_arg_ident(src: &[u8], arg: Range<usize>) -> Option<Range<usize>> {
    let bytes = src.get(arg.clone())?;
    let cut = bytes.iter().position(|b| matches!(b, b'[' | b'=' | b'(')).unwrap_or(bytes.len());
    let mut best = None;
    let mut i = 0;
    while i < cut {
        if !is_ident_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < cut && is_ident_byte(bytes[i]) {
            i += 1;
        }
        let word = &bytes[start..i];
        if !word[0].is_ascii_digit() && !C_TYPE_WORDS.split(' ').any(|w| w.as_bytes() == word) {
            best = Some(arg.start + start..arg.start + i);
        }
    }
    best
}

/// Position of byte `target`, given that byte `base` is at `base_pos`.
fn point_after(src: &[u8], base: usize, base_pos: Point, target: usize) -> Point {
    let between = src.get(base..target).unwrap_or_default();
    match between.iter().rposition(|&b| b == b'\n') {
        None => Point { row: base_pos.row, column: base_pos.column + between.len() },
        Some(last) => Point {
            row: base_pos.row + between.iter().filter(|&&b| b == b'\n').count(),
            column: between.len() - last - 1,
        },
    }
}

fn next_non_space(src: &[u8], from: usize) -> Option<usize> {
    (from..src.len()).find(|&i| !src[i].is_ascii_whitespace())
}
