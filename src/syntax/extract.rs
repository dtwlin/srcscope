//! Extraction of definitions, calls, and imports from Tree-sitter syntax trees.
//!
//! `extract` walks a parsed file once with an explicit work stack, so deeply nested or
//! malformed input cannot overflow the call stack, and it never panics on syntax errors or
//! invalid UTF-8. Each indexed language has one visitor (`visit_rust`, `visit_c`, ...) that
//! recognizes the node kinds it cares about and tells the walker how to continue (`Flow`).
//! Scopes carry qualified-name prefixes, parents, owner types, and the enclosing function.
//! Supporting another language means adding a `Syntax` variant and its visitor;
//! `scope_kinds` already covers every grammar.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use tree_sitter::{Node, Point, Tree};

use crate::model::{
    EdgeKind, ExtractedCall, ExtractedImport, ExtractedSymbol, FileExtract, LanguageId, MacroRule, SymbolKind,
    Visibility,
};

/// Options for [`extract`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ExtractOptions<'a> {
    /// Definition-macro rules for C and C++; the first matching rule wins.
    pub macro_rules: &'a [MacroRule],
}

/// Longest signature kept, in bytes.
const MAX_SIGNATURE: usize = 240;
/// Longest call qualifier kept, in bytes.
const MAX_QUALIFIER: usize = 80;
/// Longest symbol name kept, in bytes.
const MAX_NAME: usize = 512;
/// Longest owner type name kept, in bytes.
const MAX_OWNER: usize = 128;
/// Most source bytes read for one signature, name, or macro argument list.
const MAX_SCAN: usize = 4096;
/// Qualified-name prefixes stop growing past this length (bounds pathological nesting).
const MAX_PREFIX: usize = 256;
/// Longest chain of wrapper nodes followed when looking for a name.
const MAX_CHAIN: usize = 64;
/// Maximum symbols recorded per file (bounds adversarial generated files).
const MAX_FILE_SYMBOLS: usize = 65_536;
/// Maximum call edges recorded per file.
const MAX_FILE_CALLS: usize = 65_536;
/// Maximum imports recorded per file (bounds adversarial nested Rust `use` trees).
const MAX_FILE_IMPORTS: usize = 16_384;

/// Extracts definitions, calls, and imports from a parsed file.
///
/// Returns an empty result for languages whose definitions are not indexed yet.
pub fn extract(lang: LanguageId, tree: &Tree, src: &[u8], opts: &ExtractOptions) -> FileExtract {
    let Some(syntax) = Syntax::of(lang) else {
        return FileExtract::default();
    };
    let mut walker = Walker::new(syntax, tree.root_node(), src, opts.macro_rules);
    walker.run();
    walker.out
}

/// Builds a node-kind list from bare identifiers.
macro_rules! kinds {
    ($($kind:ident)*) => {
        &[$(stringify!($kind)),*]
    };
}

/// Node kinds whose first line should be shown as a sticky scope header (definitions and
/// major control-flow blocks) for every Tree-sitter language in `LanguageId::ALL`.
pub fn scope_kinds(lang: LanguageId) -> &'static [&'static str] {
    match lang {
        LanguageId::Rust => kinds![
            function_item impl_item trait_item mod_item struct_item enum_item union_item
            macro_definition foreign_mod_item closure_expression if_expression else_clause
            match_expression match_arm for_expression while_expression loop_expression
            unsafe_block async_block
        ],
        LanguageId::C => kinds![
            function_definition struct_specifier union_specifier enum_specifier if_statement
            else_clause for_statement while_statement do_statement switch_statement case_statement
        ],
        LanguageId::Cpp => kinds![
            function_definition namespace_definition class_specifier struct_specifier
            union_specifier enum_specifier lambda_expression if_statement else_clause for_statement
            for_range_loop while_statement do_statement switch_statement case_statement
            try_statement catch_clause
        ],
        LanguageId::Java => kinds![
            class_declaration interface_declaration enum_declaration record_declaration
            annotation_type_declaration method_declaration constructor_declaration
            compact_constructor_declaration static_initializer lambda_expression if_statement
            for_statement enhanced_for_statement while_statement do_statement switch_expression
            switch_block_statement_group switch_rule try_statement try_with_resources_statement
            catch_clause finally_clause synchronized_statement
        ],
        LanguageId::Go => kinds![
            function_declaration method_declaration func_literal type_spec if_statement
            for_statement expression_switch_statement type_switch_statement select_statement
            expression_case type_case communication_case default_case
        ],
        LanguageId::Python => kinds![
            function_definition class_definition if_statement elif_clause else_clause
            for_statement while_statement try_statement except_clause finally_clause
            with_statement match_statement case_clause
        ],
        LanguageId::TypeScript | LanguageId::Tsx => kinds![
            function_declaration generator_function_declaration class_declaration
            abstract_class_declaration interface_declaration enum_declaration
            type_alias_declaration internal_module module method_definition function_expression
            arrow_function if_statement else_clause for_statement for_in_statement while_statement
            do_statement switch_statement switch_case switch_default try_statement catch_clause
            finally_clause
        ],
        LanguageId::JavaScript => kinds![
            function_declaration generator_function_declaration class_declaration
            method_definition function_expression arrow_function if_statement else_clause
            for_statement for_in_statement while_statement do_statement switch_statement
            switch_case switch_default try_statement catch_clause finally_clause
        ],
        LanguageId::Bash => kinds![
            function_definition if_statement elif_clause else_clause for_statement
            c_style_for_statement while_statement case_statement case_item
        ],
        LanguageId::PlainText | LanguageId::Assembly => &[],
    }
}

/// Languages with an extraction visitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Syntax {
    Rust,
    C,
    Cpp,
    Java,
    Go,
}

impl Syntax {
    fn of(lang: LanguageId) -> Option<Syntax> {
        match lang {
            LanguageId::Rust => Some(Syntax::Rust),
            LanguageId::C => Some(Syntax::C),
            LanguageId::Cpp => Some(Syntax::Cpp),
            LanguageId::Java => Some(Syntax::Java),
            LanguageId::Go => Some(Syntax::Go),
            LanguageId::Python
            | LanguageId::TypeScript
            | LanguageId::Tsx
            | LanguageId::JavaScript
            | LanguageId::Bash
            | LanguageId::PlainText
            | LanguageId::Assembly => None,
        }
    }

    /// Separator between the parts of a qualified name.
    fn separator(self) -> &'static str {
        match self {
            Syntax::Rust | Syntax::C | Syntax::Cpp => "::",
            Syntax::Java | Syntax::Go => ".",
        }
    }

    /// Visibility of file-level declarations without modifiers.
    fn file_access(self) -> Visibility {
        match self {
            Syntax::Rust => Visibility::Private,
            Syntax::C | Syntax::Cpp => Visibility::Public,
            Syntax::Java => Visibility::Internal,
            Syntax::Go => Visibility::Unknown,
        }
    }
}

/// What kind of construct directly encloses the nodes of a scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ctx {
    /// File, module, namespace, or linkage-block level.
    File,
    /// Function bodies and other executable code.
    Code,
    /// Struct, class, or union body.
    Record,
    /// Rust trait, Java interface or annotation, or Go interface body.
    Interface,
    /// Rust `impl` block; `true` for trait implementations.
    Impl(bool),
    /// Enum body.
    Enum,
    /// Rust `extern` block.
    Foreign,
}

#[derive(Clone, Debug)]
struct Scope {
    /// Qualified-name prefix for names declared here (shared across child scopes).
    prefix: Rc<str>,
    /// Nearest enclosing emitted symbol.
    parent: Option<u32>,
    /// Innermost enclosing function or method symbol.
    func: Option<u32>,
    /// Type owning the members declared directly here (clipped to `MAX_OWNER`).
    owner: Option<Rc<str>>,
    ctx: Ctx,
    /// Visibility of declarations without modifiers (updated by C++ access sections).
    access: Visibility,
}

struct Frame<'t> {
    node: Node<'t>,
    scope: usize,
    /// C++ template declaration whose header belongs to `node`.
    wrapper: Option<Node<'t>>,
}

/// How the walker continues after visiting a node.
enum Flow<'t> {
    /// Visit the children in the same scope.
    Descend,
    /// Visit the children in another scope.
    Enter(usize),
    /// Visit only this child, in the given scope.
    Only(Node<'t>, usize),
    /// Visit the children of a C++ template declaration.
    Wrap,
    /// Do not visit the children.
    Skip,
}

/// A C/C++ declarator name split from its qualifying scopes (`ns::Type::name`).
struct CName {
    name: String,
    at: Point,
    scope: Vec<String>,
}

struct Walker<'a, 't> {
    syntax: Syntax,
    root: Node<'t>,
    src: &'a [u8],
    rules: &'a [MacroRule],
    out: FileExtract,
    scopes: Vec<Scope>,
    /// Bodies of definition macros parsed apart from the invocation: maps the offset of the
    /// body's opening brace to `(scope for the body, symbol whose end line the body extends)`.
    detached: HashMap<usize, (usize, u32)>,
    /// Start offsets of macro names already turned into symbols.
    expanded: HashSet<usize>,
    /// Template declaration wrapping the node being visited.
    wrapper: Option<Node<'t>>,
    /// Id of the node being visited.
    visiting: usize,
}

impl<'a, 't> Walker<'a, 't> {
    fn new(syntax: Syntax, root: Node<'t>, src: &'a [u8], rules: &'a [MacroRule]) -> Self {
        let file = Scope {
            prefix: Rc::from(""),
            parent: None,
            func: None,
            owner: None,
            ctx: Ctx::File,
            access: syntax.file_access(),
        };
        Walker {
            syntax,
            root,
            src,
            rules,
            out: FileExtract::default(),
            scopes: vec![file],
            detached: HashMap::new(),
            expanded: HashSet::new(),
            wrapper: None,
            visiting: usize::MAX,
        }
    }

    /// Visits every node in document order (pre-order) with an explicit stack.
    fn run(&mut self) {
        let mut stack = vec![Frame { node: self.root, scope: 0, wrapper: None }];
        let mut cursor = self.root.walk();
        while let Some(frame) = stack.pop() {
            let node = frame.node;
            let mut scope = frame.scope;
            if !self.detached.is_empty()
                && node.kind() == "compound_statement"
                && let Some((body_scope, sym)) = self.detached.remove(&node.start_byte())
            {
                scope = body_scope;
                if let Some(sym) = self.out.symbols.get_mut(sym as usize) {
                    sym.end_line = sym.end_line.max(end_row(node));
                }
            }
            self.wrapper = frame.wrapper;
            self.visiting = node.id();
            let flow = match self.syntax {
                Syntax::Rust => self.visit_rust(node, scope),
                Syntax::C | Syntax::Cpp => self.visit_c(node, scope),
                Syntax::Java => self.visit_java(node, scope),
                Syntax::Go => self.visit_go(node, scope),
            };
            let (scope, wrapper) = match flow {
                Flow::Skip => continue,
                Flow::Descend => (scope, None),
                Flow::Enter(inner) => (inner, None),
                Flow::Wrap => (scope, Some(frame.wrapper.unwrap_or(node))),
                Flow::Only(child, inner) => {
                    stack.push(Frame { node: child, scope: inner, wrapper: None });
                    continue;
                }
            };
            let first = stack.len();
            let children = node.named_children(&mut cursor);
            stack.extend(children.map(|node| Frame { node, scope, wrapper }));
            stack[first..].reverse();
        }
    }

    // ----- Shared helpers -------------------------------------------------------------

    fn bytes(&self, start: usize, end: usize) -> &'a [u8] {
        self.src.get(start..end).unwrap_or_default()
    }

    fn text(&self, node: Node) -> Cow<'a, str> {
        String::from_utf8_lossy(self.bytes(node.start_byte(), node.end_byte()))
    }

    /// Node text with insignificant whitespace removed (`operator <<` -> `operator<<`).
    fn name_text(&self, node: Node) -> String {
        compact_clipped(self.bytes(node.start_byte(), node.end_byte()), MAX_NAME)
    }

    /// Source text in `start..end` with whitespace collapsed, clipped to `MAX_SIGNATURE`.
    fn signature(&self, start: usize, end: usize) -> String {
        if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
            return String::new();
        }
        collapse(self.bytes(start, end.min(start.saturating_add(MAX_SCAN))))
    }

    /// Where the definition text of `def` begins: its template header, if any.
    fn head(&self, def: Node<'t>) -> Node<'t> {
        match self.wrapper {
            Some(wrapper) if def.id() == self.visiting => wrapper,
            _ => def,
        }
    }

    /// A symbol for `def` named by the token at `at`, with defaults from the scope and a
    /// caller-supplied signature (avoids throwaway `MAX_SCAN` signature scans on multi-declarators).
    fn symbol_with_sig(
        &self,
        scope: usize,
        kind: SymbolKind,
        name: String,
        at: Point,
        def: Node<'t>,
        signature: String,
    ) -> ExtractedSymbol {
        let sc = &self.scopes[scope];
        let head = self.head(def);
        ExtractedSymbol {
            qualified_name: qualify(&sc.prefix, &name, self.syntax.separator()),
            name,
            kind,
            visibility: sc.access,
            is_declaration: false,
            owner_type: if is_container(kind) { None } else { sc.owner.as_deref().map(str::to_string) },
            line: to_u32(at.row),
            col: to_u32(at.column),
            start_line: to_u32(head.start_position().row),
            end_line: end_row(def),
            signature,
            parent: sc.parent,
        }
    }

    /// A symbol for `def` named by the token at `at`, with defaults from the scope:
    /// qualified name, parent, owner (members only), visibility, and the definition text
    /// up to its body as signature. Callers adjust fields before pushing.
    fn symbol(&self, scope: usize, kind: SymbolKind, name: String, at: Point, def: Node<'t>) -> ExtractedSymbol {
        let head = self.head(def);
        let sig = self.signature(head.start_byte(), body_start(def).unwrap_or(def.end_byte()));
        self.symbol_with_sig(scope, kind, name, at, def, sig)
    }

    /// A symbol for `def` named by its `name` field.
    fn named(&self, scope: usize, kind: SymbolKind, def: Node<'t>) -> Option<ExtractedSymbol> {
        let name = def.child_by_field_name("name")?;
        Some(self.symbol(scope, kind, self.name_text(name), name.start_position(), def))
    }

    fn named_with_sig(
        &self,
        scope: usize,
        kind: SymbolKind,
        def: Node<'t>,
        signature: String,
    ) -> Option<ExtractedSymbol> {
        let name = def.child_by_field_name("name")?;
        Some(self.symbol_with_sig(scope, kind, self.name_text(name), name.start_position(), def, signature))
    }

    fn push(&mut self, mut sym: ExtractedSymbol) -> Option<u32> {
        if sym.name.is_empty() || self.out.symbols.len() >= MAX_FILE_SYMBOLS {
            return None;
        }
        if sym.name.len() > MAX_NAME {
            sym.name = clip(&sym.name, MAX_NAME);
        }
        let max_q = MAX_PREFIX + MAX_NAME;
        if sym.qualified_name.len() > max_q {
            sym.qualified_name = clip(&sym.qualified_name, max_q);
        }
        if let Some(owner) = &mut sym.owner_type
            && owner.len() > MAX_OWNER
        {
            *owner = clip(owner, MAX_OWNER);
        }
        if sym.signature.len() > MAX_SIGNATURE {
            sym.signature = clip(&sym.signature, MAX_SIGNATURE);
        }
        let index = u32::try_from(self.out.symbols.len()).ok()?;
        self.out.symbols.push(sym);
        Some(index)
    }

    fn add_scope(&mut self, scope: Scope) -> usize {
        self.scopes.push(scope);
        self.scopes.len() - 1
    }

    /// Scope for the members of the type `name`, emitted as symbol `sym`.
    fn type_scope(&mut self, from: usize, sym: u32, name: &str, ctx: Ctx, access: Visibility) -> usize {
        let mut scope = self.scopes[from].clone();
        scope.prefix = extend_prefix(&scope.prefix, name, self.syntax.separator());
        scope.parent = Some(sym);
        scope.owner = Some(clip_rc(name, MAX_OWNER));
        scope.ctx = ctx;
        scope.access = access;
        self.add_scope(scope)
    }

    /// Scope for executable code; `func` is the function whose body it is, if any.
    fn code_scope(&mut self, from: usize, func: Option<u32>) -> usize {
        let mut scope = self.scopes[from].clone();
        if func.is_some() {
            scope.parent = func;
            scope.func = func;
        }
        scope.owner = None;
        scope.ctx = Ctx::Code;
        self.add_scope(scope)
    }

    /// Scope for the body of the module or namespace `sym` with relative path `path`.
    fn module_scope(&mut self, from: usize, sym: u32, path: &str) -> usize {
        let mut scope = self.scopes[from].clone();
        scope.prefix = extend_prefix(&scope.prefix, path, self.syntax.separator());
        scope.parent = Some(sym);
        scope.owner = None;
        scope.ctx = Ctx::File;
        self.add_scope(scope)
    }

    /// Pushes a function or method and continues into it as its body's scope.
    fn enter_function(&mut self, scope: usize, sym: ExtractedSymbol) -> Flow<'t> {
        match self.push(sym) {
            Some(index) => Flow::Enter(self.code_scope(scope, Some(index))),
            None => Flow::Descend,
        }
    }

    /// Pushes a type and continues into its body with a member scope.
    fn enter_type(
        &mut self,
        scope: usize,
        sym: ExtractedSymbol,
        body: Option<Node<'t>>,
        ctx: Ctx,
        access: Visibility,
    ) -> Flow<'t> {
        let name = sym.name.clone();
        match (self.push(sym), body) {
            (Some(index), Some(body)) => Flow::Only(body, self.type_scope(scope, index, &name, ctx, access)),
            (Some(_), None) => Flow::Skip,
            (None, _) => Flow::Descend,
        }
    }

    fn call(&mut self, scope: usize, name: Node, qualifier: Option<String>, kind: EdgeKind) {
        let callee = self.name_text(name);
        self.call_named(scope, callee, qualifier, name.start_position(), kind);
    }

    fn call_named(&mut self, scope: usize, mut callee: String, qualifier: Option<String>, at: Point, kind: EdgeKind) {
        if callee.is_empty() || self.out.calls.len() >= MAX_FILE_CALLS {
            return;
        }
        if callee.len() > MAX_NAME {
            callee = clip(&callee, MAX_NAME);
        }
        self.out.calls.push(ExtractedCall {
            callee,
            qualifier: qualifier
                .filter(|q| !q.is_empty())
                .map(|q| if q.len() > MAX_QUALIFIER { clip(&q, MAX_QUALIFIER) } else { q }),
            line: to_u32(at.row),
            col: to_u32(at.column),
            kind,
            enclosing: self.scopes[scope].func,
        });
    }

    /// Receiver or path text in front of a callee, compacted and clipped without scanning
    /// kilobytes of nested receiver chains.
    fn qualifier(&self, node: Node) -> Option<String> {
        let text = compact_clipped(self.bytes(node.start_byte(), node.end_byte()), MAX_QUALIFIER);
        (!text.is_empty()).then_some(text)
    }

    fn import(&mut self, raw_path: String, imported_name: Option<String>, node: Node, system: bool) {
        if raw_path.is_empty() || self.out.imports.len() >= MAX_FILE_IMPORTS {
            return;
        }
        self.out.imports.push(ExtractedImport {
            raw_path,
            imported_name: imported_name.filter(|n| !n.is_empty()),
            line: to_u32(node.start_position().row),
            system,
        });
    }

    /// Precomputes the shared type prefix of a multi-declarator declaration once:
    /// `(cut_byte, ty_end_byte, text)`.
    fn decl_type_prefix(&self, start: usize, node: Node) -> Option<(usize, usize, String)> {
        let ty = node.child_by_field_name("type")?;
        let cut = body_start(ty).unwrap_or(ty.end_byte());
        if start >= cut {
            return None;
        }
        let mut text = self.signature(start, cut);
        if anonymous_body(ty).is_some() {
            text.push_str(" {...}");
        }
        Some((cut, ty.end_byte(), text))
    }

    /// Signature for one declarator of a declaration that may declare several: the shared
    /// type part followed by the declarator, without brace initializers.
    fn declarator_signature(
        &self,
        start: usize,
        type_prefix: Option<&(usize, usize, String)>,
        declarator: Node,
    ) -> String {
        let mut end = declarator.end_byte();
        if let Some(value) = declarator.child_by_field_name("value")
            && matches!(value.kind(), "initializer_list" | "array_initializer")
        {
            end = value.start_byte();
        }
        let text = match type_prefix {
            Some((cut, ty_end, prefix)) if *cut <= declarator.start_byte() => {
                let mut out = prefix.clone();
                // `T* p` keeps its spacing; `int a, *b` gets a space before `*b`.
                if *ty_end != declarator.start_byte() {
                    out.push(' ');
                }
                out.push_str(&self.signature(declarator.start_byte(), end));
                out
            }
            _ if declarator.start_byte().saturating_sub(start) > MAX_SIGNATURE => {
                self.signature(declarator.start_byte(), end)
            }
            _ => self.signature(start, end),
        };
        clip(text.trim_end_matches(|c: char| c == '=' || c.is_whitespace()), MAX_SIGNATURE)
    }

    // ----- Rust -----------------------------------------------------------------------

    fn visit_rust(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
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
                    self.push(sym);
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
        self.enter_type(scope, sym, node.child_by_field_name("body"), ctx, access)
    }

    fn rust_impl(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let Some(body) = node.child_by_field_name("body") else {
            return Flow::Skip;
        };
        let owner = node.child_by_field_name("type").map(|t| self.rust_type_name(t));
        let mut inner = self.scopes[scope].clone();
        if let Some(owner) = owner.as_deref().filter(|o| !o.is_empty()) {
            inner.prefix = extend_prefix(&inner.prefix, owner, "::");
        }
        inner.owner = owner.as_deref().filter(|o| !o.is_empty()).map(|o| clip_rc(o, MAX_OWNER));
        inner.ctx = Ctx::Impl(node.child_by_field_name("trait").is_some());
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

    // ----- C and C++ ------------------------------------------------------------------

    fn visit_c(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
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
            if let Some(index) = self.push(sym) {
                first.get_or_insert((index, name.name));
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

    // ----- Java -----------------------------------------------------------------------

    fn visit_java(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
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
        let (ctx, access) = match kind {
            SymbolKind::Interface => (Ctx::Interface, Visibility::Public),
            SymbolKind::Enum => (Ctx::Enum, Visibility::Internal),
            _ => (Ctx::Record, Visibility::Internal),
        };
        self.enter_type(scope, sym, node.child_by_field_name("body"), ctx, access)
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
            self.push(sym);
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

    // ----- Go -------------------------------------------------------------------------

    fn visit_go(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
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

impl CName {
    /// The qualifying scopes as a call qualifier (`ns::Type`).
    fn qualifier(&self) -> Option<String> {
        (!self.scope.is_empty()).then(|| clip(&self.scope.join("::"), MAX_QUALIFIER))
    }
}

// ----- Free helpers -----------------------------------------------------------------------

fn find_child<'t>(node: Node<'t>, pred: impl Fn(Node<'t>) -> bool) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|&c| pred(c))
}

fn find_named_child<'t>(node: Node<'t>, pred: impl Fn(Node<'t>) -> bool) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).find(|&c| pred(c))
}

fn has_child(node: Node, kind: &str) -> bool {
    find_child(node, |c| c.kind() == kind).is_some()
}

fn field_children<'t>(node: Node<'t>, field: &str) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    node.children_by_field_name(field, &mut cursor).collect()
}

fn is_comment(node: Node) -> bool {
    node.kind().ends_with("comment")
}

/// Pushes the items of a `use` list so that they pop in source order.
fn push_items<'t>(work: &mut Vec<(std::rc::Rc<str>, Node<'t>)>, prefix: &std::rc::Rc<str>, list: Node<'t>) {
    let first = work.len();
    work.extend(list.named_children(&mut list.walk()).map(|item| (std::rc::Rc::clone(prefix), item)));
    work[first..].reverse();
}

/// Start of a definition's brace-delimited body (tuple-struct field lists are not bodies).
fn body_start(def: Node) -> Option<usize> {
    def.child_by_field_name("body").filter(|b| b.kind() != "ordered_field_declaration_list").map(|b| b.start_byte())
}

/// Body of an anonymous struct, union, class, or enum specifier.
fn anonymous_body(ty: Node) -> Option<Node> {
    let record = matches!(ty.kind(), "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier");
    if !record || ty.child_by_field_name("name").is_some() {
        return None;
    }
    ty.child_by_field_name("body")
}

/// Default member visibility of a C++ record (`class` members are private).
fn record_access(specifier: Node) -> Visibility {
    if specifier.kind() == "class_specifier" { Visibility::Private } else { Visibility::Public }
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
fn go_package_name(path: &str) -> Option<String> {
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

fn is_container(kind: SymbolKind) -> bool {
    use SymbolKind::*;
    matches!(kind, Struct | Class | Enum | Interface | Union | Trait | Module)
}

fn qualify(prefix: &str, name: &str, sep: &str) -> String {
    if prefix.is_empty() { name.to_string() } else { format!("{prefix}{sep}{name}") }
}

/// Like `qualify`, but stops growing once the prefix is very long.
fn extend_prefix(prefix: &Rc<str>, name: &str, sep: &str) -> Rc<str> {
    if prefix.len().saturating_add(name.len()) > MAX_PREFIX {
        Rc::clone(prefix)
    } else {
        Rc::from(qualify(prefix, name, sep))
    }
}

fn clip_rc(text: &str, max: usize) -> Rc<str> {
    if text.len() <= max { Rc::from(text) } else { Rc::from(clip(text, max)) }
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

fn last_segment<'s>(path: &'s str, sep: &str) -> &'s str {
    path.rsplit(sep).next().unwrap_or(path)
}

fn to_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Last row of a node; nodes that include their trailing newline end on the next row.
fn end_row(node: Node) -> u32 {
    let (start, end) = (node.start_position(), node.end_position());
    to_u32(if end.column == 0 && end.row > start.row { end.row - 1 } else { end.row })
}

/// Collapses whitespace (and backslash line continuations) to single spaces, drops a
/// trailing `{` or `;`, and clips the result to `MAX_SIGNATURE` bytes.
fn collapse(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut space = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() || (c == '\\' && matches!(chars.peek(), Some('\n' | '\r'))) {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(c);
        if out.len() > MAX_SIGNATURE + 8 {
            break;
        }
    }
    clip(out.trim_end_matches(|c: char| c == '{' || c == ';' || c.is_whitespace()), MAX_SIGNATURE)
}

/// Removes whitespace except single spaces between word characters, scanning at most a
/// bounded prefix of `bytes` and stopping once `out` reaches `max` bytes.
fn compact_clipped(bytes: &[u8], max: usize) -> String {
    let mut scan = bytes.len().min(max.saturating_mul(2).max(max.saturating_add(32)));
    while scan > 0 && scan < bytes.len() && (bytes[scan] & 0xC0) == 0x80 {
        scan -= 1;
    }
    let text = String::from_utf8_lossy(&bytes[..scan]);
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(max.min(scan));
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        let need_space = space && is_word(c) && out.chars().next_back().is_some_and(is_word);
        let add = usize::from(need_space) + c.len_utf8();
        if out.len() + add > max {
            break;
        }
        if need_space {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    out
}

/// Cuts `text` to at most `max` bytes on a char boundary.
fn clip(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Removes generic argument lists: `Vec::<u8>` -> `Vec`, `Map<K, V>` -> `Map`.
fn strip_generics(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '<' => {
                if depth == 0 && out.ends_with("::") {
                    out.truncate(out.len() - 2);
                }
                depth += 1;
            }
            '>' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    if out.is_empty() { text.to_string() } else { out }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::default_macro_rules;
    use crate::syntax::languages::{parse, ts_language};
    use std::fmt::Write as _;
    use std::time::{Duration, Instant};

    use SymbolKind::*;
    use Visibility::{Internal, Private, Protected, Public, Unknown};

    const INDEXED: [LanguageId; 5] =
        [LanguageId::Rust, LanguageId::C, LanguageId::Cpp, LanguageId::Java, LanguageId::Go];

    /// (qualified name, kind, visibility, is_declaration, owner type).
    type Expect<'a> = (&'a str, SymbolKind, Visibility, bool, Option<&'a str>);

    fn run(lang: LanguageId, src: &str) -> FileExtract {
        run_bytes(lang, src.as_bytes())
    }

    fn run_bytes(lang: LanguageId, src: &[u8]) -> FileExtract {
        let tree = parse(lang, src).expect("grammar available");
        let rules = default_macro_rules();
        let fx = extract(lang, &tree, src, &ExtractOptions { macro_rules: &rules });
        for (i, s) in fx.symbols.iter().enumerate() {
            assert!(!s.name.is_empty() && s.signature.len() <= MAX_SIGNATURE, "{s:?}");
            assert!(s.start_line <= s.line && s.line <= s.end_line, "{s:?}");
            assert!(s.parent.is_none_or(|p| (p as usize) < fx.symbols.len() && p as usize != i));
        }
        for c in &fx.calls {
            assert!(!c.callee.is_empty(), "{c:?}");
            assert!(c.qualifier.as_ref().is_none_or(|q| !q.is_empty() && q.len() <= MAX_QUALIFIER));
            if let Some(e) = c.enclosing {
                let enclosing = &fx.symbols[e as usize];
                assert!(matches!(enclosing.kind, Function | Method) && !enclosing.is_declaration);
            }
        }
        fx
    }

    /// The `nth` symbol with this qualified name, and its index.
    fn nth<'a>(fx: &'a FileExtract, qualified: &str, nth: usize) -> (u32, &'a ExtractedSymbol) {
        let mut found = fx.symbols.iter().enumerate().filter(|(_, s)| s.qualified_name == qualified);
        let Some((i, s)) = found.nth(nth) else {
            let all: Vec<_> = fx.symbols.iter().map(|s| s.qualified_name.as_str()).collect();
            panic!("no symbol {qualified} #{nth} in {all:?}");
        };
        (i as u32, s)
    }

    fn sym<'a>(fx: &'a FileExtract, qualified: &str) -> &'a ExtractedSymbol {
        nth(fx, qualified, 0).1
    }

    fn summary(s: &ExtractedSymbol) -> (SymbolKind, Visibility, bool, Option<&str>) {
        (s.kind, s.visibility, s.is_declaration, s.owner_type.as_deref())
    }

    fn expect_symbols(fx: &FileExtract, expected: &[Expect]) {
        for &(qualified, kind, visibility, declaration, owner) in expected {
            let found = summary(sym(fx, qualified));
            assert_eq!(found, (kind, visibility, declaration, owner), "{qualified}");
        }
    }

    /// Checks the parent of the first symbol with each qualified name.
    fn expect_parents(fx: &FileExtract, expected: &[(&str, Option<&str>)]) {
        for &(qualified, parent) in expected {
            let found = sym(fx, qualified).parent.map(|p| fx.symbols[p as usize].qualified_name.as_str());
            assert_eq!(found, parent, "parent of {qualified}");
        }
    }

    fn call<'a>(fx: &'a FileExtract, callee: &str, qualifier: Option<&str>) -> &'a ExtractedCall {
        let found = fx.calls.iter().find(|c| c.callee == callee && c.qualifier.as_deref() == qualifier);
        found.unwrap_or_else(|| panic!("no call {callee} {qualifier:?} in {:#?}", fx.calls))
    }

    /// Checks (callee, qualifier, kind, qualified name of the enclosing function).
    fn expect_calls(fx: &FileExtract, expected: &[(&str, Option<&str>, EdgeKind, Option<&str>)]) {
        for &(callee, qualifier, kind, enclosing) in expected {
            let c = call(fx, callee, qualifier);
            let found = c.enclosing.map(|e| fx.symbols[e as usize].qualified_name.as_str());
            assert_eq!((c.kind, found), (kind, enclosing), "call {callee}");
        }
    }

    fn imports(fx: &FileExtract) -> Vec<(&str, Option<&str>, u32, bool)> {
        let imports = fx.imports.iter();
        imports.map(|i| (i.raw_path.as_str(), i.imported_name.as_deref(), i.line, i.system)).collect()
    }

    /// (line, column) of the first occurrence of `needle` in `src`.
    fn pos(src: &str, needle: &str) -> (u32, u32) {
        let at = src.find(needle).unwrap_or_else(|| panic!("{needle:?} not in fixture"));
        let line_start = src[..at].rfind('\n').map_or(0, |i| i + 1);
        (src[..at].matches('\n').count() as u32, (at - line_start) as u32)
    }

    fn line(src: &str, needle: &str) -> u32 {
        pos(src, needle).0
    }

    fn at(s: &ExtractedSymbol) -> (u32, u32) {
        (s.line, s.col)
    }

    const CALL: EdgeKind = EdgeKind::Call;
    const TYPE: EdgeKind = EdgeKind::TypeRef;

    const RUST: &str = r#"use std::collections::{HashMap, hash_map::Entry as MapEntry, io::*};
use std::io::{self, Write};
extern crate alloc as heap;
mod store;

/// Shapes and points.
pub(crate) mod outer {
    pub struct Point<T> {
        pub x: T,
        y: i32,
    }

    pub enum Shape {
        Circle(f64),
        Square { side: f64 },
    }

    pub trait Area {
        fn area(&self) -> f64;
        fn describe(&self) -> String {
            format!("{}", self.area())
        }
    }

    impl<T: Clone> Point<T> {
        pub fn new(x: T) -> Self {
            let p = Self::make(x.clone());
            helper();
            p
        }
        fn make(x: T) -> Self {
            Point { x, y: 0 }
        }
    }

    impl<'a, T> std::fmt::Display for &'a Point<T> {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            self.x.render(f)
        }
    }

    pub(super) type Alias<T> = Vec<T>;
    const MAX: usize = 10;
    static mut COUNTER: u32 = 0;
    union Bits { i: u32, f: f32 }
    #[macro_export]
    macro_rules! square { ($x:expr) => { $x * $x }; }
}

fn helper() {
    let v = Vec::<u8>::new();
    outer::Point::new(1).describe();
    println!("{}", v.len());
}
"#;

    #[test]
    fn rust_definitions() {
        let fx = run(LanguageId::Rust, RUST);
        let expected = [
            ("store", Module, Private, true, None),
            ("outer", Module, Internal, false, None),
            ("outer::Point", Struct, Public, false, None),
            ("outer::Point::x", Field, Public, false, Some("Point")),
            ("outer::Point::y", Field, Private, false, Some("Point")),
            ("outer::Shape::Square", EnumMember, Public, false, Some("Shape")),
            ("outer::Area", Trait, Public, false, None),
            ("outer::Area::area", Method, Public, true, Some("Area")),
            ("outer::Area::describe", Method, Public, false, Some("Area")),
            ("outer::Point::new", Method, Public, false, Some("Point")),
            ("outer::Point::make", Method, Private, false, Some("Point")),
            // Trait implementation items are public; the owner is the implementing type.
            ("outer::Point::fmt", Method, Public, false, Some("Point")),
            ("outer::Alias", TypeAlias, Internal, false, None),
            ("outer::MAX", Constant, Private, false, None),
            ("outer::COUNTER", Variable, Private, false, None),
            ("outer::Bits::f", Field, Private, false, Some("Bits")),
            ("outer::square", Macro, Public, false, None),
            ("helper", Function, Private, false, None),
        ];
        expect_symbols(&fx, &expected);
        let parents = [
            ("outer", None),
            ("outer::Point", Some("outer")),
            ("outer::Point::x", Some("outer::Point")),
            ("outer::Shape::Square", Some("outer::Shape")),
            ("outer::Area::area", Some("outer::Area")),
            // `impl` blocks are not symbols.
            ("outer::Point::new", Some("outer")),
            ("helper", None),
        ];
        expect_parents(&fx, &parents);
        assert!(fx.symbols.iter().all(|s| s.name != "side"));

        let outer = sym(&fx, "outer");
        assert_eq!((outer.start_line, outer.signature.as_str()), (6, "pub(crate) mod outer"));
        let point = sym(&fx, "outer::Point");
        assert_eq!((at(point), point.signature.as_str()), (pos(RUST, "Point<T> {"), "pub struct Point<T>"));
        assert_eq!((point.start_line, point.end_line), (line(RUST, "pub struct"), line(RUST, "y: i32") + 1));
        let new = sym(&fx, "outer::Point::new");
        assert_eq!((at(new), new.signature.as_str()), (pos(RUST, "new(x: T)"), "pub fn new(x: T) -> Self"));
        assert_eq!(sym(&fx, "outer::MAX").signature, "const MAX: usize = 10");
        assert_eq!(sym(&fx, "outer::square").signature, "macro_rules! square");
    }

    #[test]
    fn rust_calls_and_imports() {
        let fx = run(LanguageId::Rust, RUST);
        let expected = [
            ("make", Some("Self"), CALL, Some("outer::Point::new")),
            ("clone", Some("x"), CALL, Some("outer::Point::new")),
            ("helper", None, CALL, Some("outer::Point::new")),
            ("format", None, CALL, Some("outer::Area::describe")),
            ("render", Some("self.x"), CALL, Some("outer::Point::fmt")),
            ("new", Some("Vec"), CALL, Some("helper")),
            ("new", Some("outer::Point"), CALL, Some("helper")),
            ("describe", Some("outer::Point::new(1)"), CALL, Some("helper")),
            ("println", None, CALL, Some("helper")),
        ];
        expect_calls(&fx, &expected);
        let helper = call(&fx, "helper", None);
        assert_eq!((helper.line, helper.col), pos(RUST, "helper();"));
        // Macro arguments are unparsed token trees.
        assert!(fx.calls.iter().all(|c| c.callee != "area" && c.callee != "len"));
        let expected = [
            ("std::collections::HashMap", Some("HashMap"), 0, false),
            ("std::collections::hash_map::Entry", Some("MapEntry"), 0, false),
            ("std::collections::io::*", None, 0, false),
            ("std::io", Some("io"), 1, false),
            ("std::io::Write", Some("Write"), 1, false),
            ("alloc", Some("heap"), 2, false),
            ("store", Some("store"), 3, false),
        ];
        assert_eq!(imports(&fx), expected);
    }

    #[test]
    fn rust_edge_cases() {
        let src = "use a::{b::{c, d as e}, self as g};\nimpl dyn Shape { fn boxed(&self) {} }\n\
                   extern \"C\" { fn malloc(n: usize) -> *mut u8; }\n\
                   fn outer() { struct Local; impl Local { fn get(&self) { inner(); } } }\n";
        let fx = run(LanguageId::Rust, src);
        let expected = [("a::b::c", Some("c"), 0, false), ("a::b::d", Some("e"), 0, false), ("a", Some("g"), 0, false)];
        assert_eq!(imports(&fx), expected);
        let expected = [
            ("Shape::boxed", Method, Private, false, Some("Shape")),
            ("malloc", Function, Private, true, None),
            ("Local::get", Method, Private, false, Some("Local")),
        ];
        expect_symbols(&fx, &expected);
        expect_parents(&fx, &[("Local", Some("outer")), ("Local::get", Some("outer"))]);
        expect_calls(&fx, &[("inner", None, CALL, Some("Local::get"))]);
    }

    const C: &str = r#"#include <stdio.h>
#include "util/list.h"

#define MAX_ITEMS 64
#define SQUARE(x) \
	((x) * (x))

struct ops {
	int (*open)(const char *path, int flags);
	void (*close)(int fd);
	const char *name;
	struct { int depth; } limits;
};

typedef struct node {
	struct node *next;
	int value;
} node_t;

typedef struct {
	int x, y;
} point_t;

enum color { RED, GREEN = 2, BLUE };

static int counter = 0;
extern int verbose;
int table[16], *cursor;

static int helper(int v);
int process(struct ops *o, const char *path);

static int helper(int v)
{
	return v * 2;
}

int process(struct ops *o, const char *path)
{
	int fd = o->open(path, 0);
	helper(fd);
	printf("%d\n", SQUARE(fd));
	o->close(fd);
	return fd;
}

SYSCALL_DEFINE3(open, const char __user *, filename, int, flags, umode_t, mode)
{
	return do_sys_open(AT_FDCWD, filename, flags, mode);
}

DEFINE_PER_CPU(int, irq_count);
static DEFINE_MUTEX(table_lock);
EXPORT_SYMBOL(process);
"#;

    #[test]
    fn c_definitions_and_calls() {
        let fx = run(LanguageId::C, C);
        assert_eq!(imports(&fx), [("stdio.h", None, 0, true), ("util/list.h", None, 1, false)]);
        let expected = [
            ("MAX_ITEMS", Macro, Public, false, None),
            ("ops", Struct, Public, false, None),
            // A function pointer member is a field.
            ("ops::open", Field, Public, false, Some("ops")),
            ("ops::limits::depth", Field, Public, false, Some("ops")),
            ("node_t", TypeAlias, Public, false, None),
            ("node::next", Field, Public, false, Some("node")),
            ("point_t::y", Field, Public, false, Some("point_t")),
            // C enumerators are not scoped by their enum.
            ("GREEN", EnumMember, Public, false, Some("color")),
            ("counter", Variable, Private, false, None),
            ("verbose", Variable, Public, true, None),
            ("cursor", Variable, Public, false, None),
        ];
        expect_symbols(&fx, &expected);
        let parents = [
            ("ops::open", Some("ops")),
            ("ops::limits::depth", Some("ops::limits")),
            ("node::next", Some("node")),
            ("point_t::y", Some("point_t")),
            ("GREEN", Some("color")),
        ];
        expect_parents(&fx, &parents);
        let signatures = [
            ("SQUARE", "#define SQUARE(x) ((x) * (x))"),
            ("ops::open", "int (*open)(const char *path, int flags)"),
            ("ops::name", "const char *name"),
            ("ops::limits", "struct {...} limits"),
            ("node_t", "typedef struct node node_t"),
            ("point_t", "typedef struct {...} point_t"),
            ("counter", "static int counter = 0"),
            ("table", "int table[16]"),
            ("cursor", "int *cursor"),
        ];
        for (qualified, signature) in signatures {
            assert_eq!(sym(&fx, qualified).signature, signature);
        }
        let square = sym(&fx, "SQUARE");
        assert_eq!((square.start_line, square.end_line), (4, 5));

        // Prototypes are declarations; definitions follow.
        let helper = [nth(&fx, "helper", 0).1, nth(&fx, "helper", 1).1];
        assert_eq!(helper.map(summary), [(Function, Private, true, None), (Function, Private, false, None)]);
        assert_eq!(
            helper.map(|s| s.line),
            [line(C, "static int helper(int v);"), line(C, "static int helper(int v)\n")]
        );
        assert_eq!(helper[1].end_line, line(C, "return v * 2") + 1);
        let process = [nth(&fx, "process", 0).1, nth(&fx, "process", 1).1];
        assert_eq!(process.map(|s| s.is_declaration), [true, false]);

        let expected = [
            ("open", Some("o"), CALL, Some("process")),
            ("close", Some("o"), CALL, Some("process")),
            ("helper", None, CALL, Some("process")),
            ("printf", None, CALL, Some("process")),
            ("SQUARE", None, CALL, Some("process")),
        ];
        expect_calls(&fx, &expected);
        let open = call(&fx, "open", Some("o"));
        assert_eq!((open.line, open.col), pos(C, "open(path"));
    }

    #[test]
    fn c_definition_macros() {
        let fx = run(LanguageId::C, C);
        let expected = [
            ("sys_open", Function, Public, false, None),
            ("irq_count", Variable, Public, false, None),
            ("table_lock", Variable, Private, false, None),
        ];
        expect_symbols(&fx, &expected);
        let open = sym(&fx, "sys_open");
        assert_eq!(at(open), pos(C, "open, const char"));
        assert_eq!((open.start_line, open.end_line), (line(C, "SYSCALL_DEFINE3"), line(C, "return do_sys_open") + 1));
        assert_eq!(open.signature, "SYSCALL_DEFINE3(open, const char __user *, filename, int, flags, umode_t, mode)");
        expect_calls(&fx, &[("do_sys_open", None, CALL, Some("sys_open"))]);
        assert_eq!(at(sym(&fx, "irq_count")), pos(C, "irq_count"));
        // Export markers rank below the definition.
        let (_, export) = nth(&fx, "process", 2);
        assert_eq!((summary(export), at(export)), ((Function, Public, true, None), pos(C, "process);")));
        assert_eq!(export.signature, "EXPORT_SYMBOL(process)");
        for name in ["SYSCALL_DEFINE3", "DEFINE_PER_CPU", "DEFINE_MUTEX", "EXPORT_SYMBOL"] {
            assert!(fx.calls.iter().all(|c| c.callee != name) && fx.symbols.iter().all(|s| s.name != name));
        }
    }

    #[test]
    fn c_macro_shapes() {
        // Zero-argument and typed-argument forms parse differently; both define functions.
        let src = "SYSCALL_DEFINE0(getpid)\n{\n\treturn task_tgid_vnr(current);\n}\n\
                   SYSCALL_DEFINE1(close, unsigned int, fd)\n{\n\tint err = close_fd(fd);\n\treturn err;\n}\n\
                   DEFINE_PER_CPU(struct rq, runqueues);\n\
                   static DEFINE_PER_CPU(unsigned long, cache_hits);\n\
                   DECLARE_BITMAP(bits, 64);\n";
        let fx = run(LanguageId::C, src);
        let expected = [
            ("sys_getpid", Function, Public, false, None),
            ("sys_close", Function, Public, false, None),
            ("runqueues", Variable, Public, false, None),
            ("cache_hits", Variable, Private, false, None),
            ("bits", Variable, Public, true, None),
        ];
        expect_symbols(&fx, &expected);
        let getpid = sym(&fx, "sys_getpid");
        assert_eq!((at(getpid), getpid.end_line), (pos(src, "getpid"), 3));
        let close = sym(&fx, "sys_close");
        assert_eq!((close.start_line, close.end_line), (4, 8));
        let calls = [("task_tgid_vnr", None, CALL, Some("sys_getpid")), ("close_fd", None, CALL, Some("sys_close"))];
        expect_calls(&fx, &calls);
        // The detached body holds locals, not file-scope variables.
        assert!(fx.symbols.iter().all(|s| s.name != "err"));

        // Without rules the invocation is an ordinary call and its block holds locals.
        let tree = parse(LanguageId::C, src.as_bytes()).unwrap();
        let plain = extract(LanguageId::C, &tree, src.as_bytes(), &ExtractOptions::default());
        assert!(plain.symbols.iter().all(|s| !s.name.starts_with("sys_") && s.name != "err"));
        assert!(plain.calls.iter().any(|c| c.callee == "SYSCALL_DEFINE1"));
    }

    const CPP: &str = r#"#include <memory>
#include "base/widget.h"

namespace app {
namespace detail {
int helper(int v);
}

class Widget : public Base {
 public:
  Widget();
  explicit Widget(int size) : size_(size) {}
  ~Widget();
  int Resize(int delta) const;
  int Size() const;
  Widget& operator=(const Widget& other);
  template <typename T>
  T As() const { return static_cast<T>(size_); }

 protected:
  virtual void OnResize() = 0;

 private:
  int size_ = 0;
  struct Cache { int hits; };
  enum class Mode { kFast, kSlow };
  using Ptr = std::unique_ptr<Widget>;
};

int Widget::Resize(int delta) const {
  detail::helper(delta);
  this->OnResize();
  auto* w = new Widget(delta);
  return std::max<int>(size_, w->Size());
}

std::ostream& operator<<(std::ostream& os, const Widget& w) { return os << w.Size(); }

template <typename T>
class Stack {
 public:
  void Push(const T& v);
 private:
  T* data_;
};

template <typename T>
void Stack<T>::Push(const T& v) { data_ = new T[4]; }

enum Plain { kOne, kTwo };
}  // namespace app

int app::Widget::Size() const { return size_; }
"#;

    #[test]
    fn cpp_definitions() {
        let fx = run(LanguageId::Cpp, CPP);
        assert_eq!(imports(&fx), [("memory", None, 0, true), ("base/widget.h", None, 1, false)]);
        let expected = [
            ("app", Module, Public, false, None),
            ("app::detail::helper", Function, Public, true, None),
            ("app::Widget", Class, Public, false, None),
            ("app::Widget::Widget", Method, Public, true, Some("Widget")),
            ("app::Widget::~Widget", Method, Public, true, Some("Widget")),
            ("app::Widget::Resize", Method, Public, true, Some("Widget")),
            ("app::Widget::operator=", Method, Public, true, Some("Widget")),
            ("app::Widget::As", Method, Public, false, Some("Widget")),
            ("app::Widget::OnResize", Method, Protected, true, Some("Widget")),
            ("app::Widget::size_", Field, Private, false, Some("Widget")),
            ("app::Widget::Cache", Struct, Private, false, None),
            ("app::Widget::Cache::hits", Field, Public, false, Some("Cache")),
            ("app::Widget::Mode::kSlow", EnumMember, Public, false, Some("Mode")),
            ("app::Widget::Ptr", TypeAlias, Private, false, Some("Widget")),
            ("app::operator<<", Function, Public, false, None),
            ("app::Stack::data_", Field, Private, false, Some("Stack")),
            // Plain enumerators live in the enclosing namespace.
            ("app::kTwo", EnumMember, Public, false, Some("Plain")),
        ];
        expect_symbols(&fx, &expected);
        let parents = [
            ("app::detail", Some("app")),
            ("app::Widget", Some("app")),
            ("app::Widget::Resize", Some("app::Widget")),
            ("app::Widget::Cache::hits", Some("app::Widget::Cache")),
        ];
        expect_parents(&fx, &parents);

        // Out-of-line definitions are methods of the qualifying type.
        let push = "template <typename T> void Stack<T>::Push(const T& v)";
        let definitions = [
            (nth(&fx, "app::Widget::Widget", 1).1, "explicit Widget(int size)", Public, Some(Class)),
            (nth(&fx, "app::Widget::Resize", 1).1, "int Widget::Resize(int delta) const", Unknown, Some(Module)),
            (nth(&fx, "app::Stack::Push", 1).1, push, Unknown, Some(Module)),
            (nth(&fx, "app::Widget::Size", 1).1, "int app::Widget::Size() const", Unknown, None),
        ];
        for (s, signature, visibility, parent) in definitions {
            assert_eq!((s.signature.as_str(), s.visibility, s.is_declaration), (signature, visibility, false));
            assert_eq!(s.parent.map(|p| fx.symbols[p as usize].kind), parent, "{}", s.qualified_name);
        }
        assert_eq!(at(nth(&fx, "app::Widget::Resize", 1).1), pos(CPP, "Resize(int delta) const {"));
        assert_eq!(nth(&fx, "app::Stack::Push", 1).1.owner_type.as_deref(), Some("Stack"));
        let as_ = sym(&fx, "app::Widget::As");
        assert_eq!((as_.start_line, as_.line), (line(CPP, "template <typename T>"), line(CPP, "T As()")));
        assert_eq!(as_.signature, "template <typename T> T As() const");
        let stack = sym(&fx, "app::Stack");
        assert_eq!((stack.start_line, stack.line), (line(CPP, "class Stack") - 1, line(CPP, "class Stack")));
        assert_eq!(sym(&fx, "app::Stack::data_").signature, "T* data_");

        let resize = Some("app::Widget::Resize");
        let expected = [
            ("helper", Some("detail"), CALL, resize),
            ("OnResize", Some("this"), CALL, resize),
            ("max", Some("std"), CALL, resize),
            ("Size", Some("w"), CALL, resize),
            ("Widget", None, TYPE, resize),
            ("T", None, TYPE, Some("app::Stack::Push")),
        ];
        expect_calls(&fx, &expected);
        assert_eq!(fx.calls.iter().filter(|c| c.callee == "Size").count(), 2);
        let new = call(&fx, "Widget", None);
        assert_eq!((new.line, new.col), pos(CPP, "Widget(delta)"));
    }

    const JAVA: &str = r#"package com.example.shop;

import java.util.List;
import java.util.concurrent.*;
import static java.lang.Math.max;

/** A cart. */
@Deprecated
public class Cart<T> extends Base implements Runnable {
    private static final int LIMIT = 10, FLOOR = 0;
    protected String owner;
    int count;

    public Cart(String owner) {
        super(owner);
        this.owner = owner;
    }

    @Override
    public void run() {
        helper(1);
        items.add(new Item("x"));
        List<String> names = new java.util.ArrayList<>();
        this.owner.trim().isEmpty();
        Runnable r = new Runnable() {
            public void run() { tick(); }
        };
    }

    abstract void checkout();

    static class Item {
        Item(String name) {}
        interface Visitor {
            void visit(Item item);
            int DEPTH = 2;
        }
    }

    enum State {
        OPEN, CLOSED;
        boolean isOpen() { return this == OPEN; }
    }

    record Line(int qty, int price) {
        int total() { return qty * price; }
    }
}

interface Store {
    void open();
    default void reopen() { open(); }
    private void log() {}
}
"#;

    #[test]
    fn java_definitions_and_calls() {
        let fx = run(LanguageId::Java, JAVA);
        let expected = [
            ("java.util.List", Some("List"), 2, false),
            ("java.util.concurrent.*", None, 3, false),
            ("java.lang.Math.max", Some("max"), 4, false),
        ];
        assert_eq!(imports(&fx), expected);
        let expected = [
            ("Cart", Class, Public, false, None),
            ("Cart.FLOOR", Constant, Private, false, Some("Cart")),
            ("Cart.owner", Field, Protected, false, Some("Cart")),
            ("Cart.count", Field, Internal, false, Some("Cart")),
            ("Cart.Cart", Method, Public, false, Some("Cart")),
            ("Cart.checkout", Method, Internal, true, Some("Cart")),
            ("Cart.Item", Class, Internal, false, None),
            ("Cart.Item.Item", Method, Internal, false, Some("Item")),
            ("Cart.Item.Visitor.visit", Method, Public, true, Some("Visitor")),
            ("Cart.Item.Visitor.DEPTH", Constant, Public, false, Some("Visitor")),
            ("Cart.State.CLOSED", EnumMember, Public, false, Some("State")),
            ("Cart.State.isOpen", Method, Internal, false, Some("State")),
            ("Cart.Line", Class, Internal, false, None),
            ("Cart.Line.total", Method, Internal, false, Some("Line")),
            ("Store", Interface, Internal, false, None),
            ("Store.open", Method, Public, true, Some("Store")),
            ("Store.reopen", Method, Public, false, Some("Store")),
            ("Store.log", Method, Private, false, Some("Store")),
            // Anonymous class members are qualified by the instantiated type.
            ("Runnable.run", Method, Public, false, Some("Runnable")),
        ];
        expect_symbols(&fx, &expected);
        let parents = [
            ("Cart", None),
            ("Cart.FLOOR", Some("Cart")),
            ("Cart.Item", Some("Cart")),
            ("Cart.Item.Visitor.visit", Some("Cart.Item.Visitor")),
            ("Runnable.run", Some("Cart.run")),
        ];
        expect_parents(&fx, &parents);
        let cart = sym(&fx, "Cart");
        assert_eq!((cart.start_line, cart.line), (line(JAVA, "@Deprecated"), line(JAVA, "public class")));
        assert_eq!(cart.signature, "public class Cart<T> extends Base implements Runnable");
        assert_eq!(at(sym(&fx, "Cart.FLOOR")), pos(JAVA, "FLOOR"));
        assert_eq!(sym(&fx, "Cart.FLOOR").signature, "private static final int FLOOR = 0");
        assert_eq!(sym(&fx, "Cart.Cart").signature, "public Cart(String owner)");
        let run_method = sym(&fx, "Cart.run");
        assert_eq!(
            (run_method.start_line, run_method.signature.as_str()),
            (line(JAVA, "@Override"), "public void run()")
        );

        let run = Some("Cart.run");
        let expected = [
            ("helper", None, CALL, run),
            ("add", Some("items"), CALL, run),
            ("Item", None, TYPE, run),
            ("ArrayList", Some("java.util"), TYPE, run),
            ("trim", Some("this.owner"), CALL, run),
            ("isEmpty", Some("this.owner.trim()"), CALL, run),
            ("Runnable", None, TYPE, run),
            ("tick", None, CALL, Some("Runnable.run")),
            ("open", None, CALL, Some("Store.reopen")),
        ];
        expect_calls(&fx, &expected);
        let helper = call(&fx, "helper", None);
        assert_eq!((helper.line, helper.col), pos(JAVA, "helper(1)"));
    }

    const GO: &str = r#"package server

import "fmt"
import (
	"os"
	str "strings"
	_ "embed"
	"example.com/kit/v2"
)

// Server serves.
type Server struct {
	Name       string
	addr, host string
	*Base
	io.Reader
	mu sync.Mutex
}

type Handler interface {
	Serve(w Writer) error
	io.Closer
	reset()
}

type ID int
type Name = string
type List[T any] struct{ items []T }

const (
	Version = "1.0"
	maxConn = 8
)

var defaultServer, Fallback *Server

func NewServer(name string) *Server {
	s := &Server{Name: name}
	s.init()
	fmt.Println(str.ToUpper(name))
	return s
}

func (s *Server) Start() error {
	go s.loop()
	return os.ErrClosed
}

func (l *List[T]) Push(v T) {
	l.items = append(l.items, v)
}

func helper() {
	const local = 1
	var tmp int
	_ = tmp
}
"#;

    #[test]
    fn go_definitions_and_calls() {
        let fx = run(LanguageId::Go, GO);
        let expected = [
            ("fmt", Some("fmt"), 2, false),
            ("os", Some("os"), 4, false),
            ("strings", Some("str"), 5, false),
            ("embed", None, 6, false),
            ("example.com/kit/v2", Some("kit"), 7, false),
        ];
        assert_eq!(imports(&fx), expected);
        let expected = [
            ("Server", Struct, Public, false, None),
            ("Server.Name", Field, Public, false, Some("Server")),
            ("Server.host", Field, Internal, false, Some("Server")),
            ("Server.Base", Field, Public, false, Some("Server")),
            ("Server.Reader", Field, Public, false, Some("Server")),
            ("Server.mu", Field, Internal, false, Some("Server")),
            ("Handler", Interface, Public, false, None),
            ("Handler.Serve", Method, Public, true, Some("Handler")),
            ("Handler.reset", Method, Internal, true, Some("Handler")),
            ("ID", TypeAlias, Public, false, None),
            ("Name", TypeAlias, Public, false, None),
            ("List.items", Field, Internal, false, Some("List")),
            ("Version", Constant, Public, false, None),
            ("maxConn", Constant, Internal, false, None),
            ("defaultServer", Variable, Internal, false, None),
            ("Fallback", Variable, Public, false, None),
            ("NewServer", Function, Public, false, None),
            ("Server.Start", Method, Public, false, Some("Server")),
            ("List.Push", Method, Public, false, Some("List")),
            ("helper", Function, Internal, false, None),
        ];
        expect_symbols(&fx, &expected);
        let parents = [("Server.Name", Some("Server")), ("Handler.Serve", Some("Handler")), ("Server.Start", None)];
        expect_parents(&fx, &parents);
        assert!(fx.symbols.iter().all(|s| !["Closer", "local", "tmp"].contains(&s.name.as_str())));
        let server = sym(&fx, "Server");
        assert_eq!((server.start_line, server.end_line), (line(GO, "type Server"), line(GO, "mu sync") + 1));
        let signatures = [
            ("Server", "type Server struct"),
            ("Server.host", "host string"),
            ("Server.Base", "*Base"),
            ("Server.Reader", "io.Reader"),
            ("ID", "type ID int"),
            ("Server.Start", "func (s *Server) Start() error"),
        ];
        for (qualified, signature) in signatures {
            assert_eq!(sym(&fx, qualified).signature, signature);
        }
        assert_eq!(at(sym(&fx, "Server.host")), pos(GO, "host string"));

        let expected = [
            ("init", Some("s"), CALL, Some("NewServer")),
            ("Println", Some("fmt"), CALL, Some("NewServer")),
            ("ToUpper", Some("str"), CALL, Some("NewServer")),
            ("loop", Some("s"), CALL, Some("Server.Start")),
            ("append", None, CALL, Some("List.Push")),
        ];
        expect_calls(&fx, &expected);
        let upper = call(&fx, "ToUpper", Some("str"));
        assert_eq!((upper.line, upper.col), pos(GO, "ToUpper"));
    }

    #[test]
    fn unindexed_languages_are_empty() {
        let samples = [
            (LanguageId::Python, "def f():\n    g()\n"),
            (LanguageId::TypeScript, "function f(): void { g(); }\n"),
            (LanguageId::Tsx, "const A = () => <div>{g()}</div>;\n"),
            (LanguageId::JavaScript, "function f() { g(); }\n"),
            (LanguageId::Bash, "f() { g; }\n"),
        ];
        for (lang, src) in samples {
            let tree = parse(lang, src.as_bytes()).unwrap();
            assert_eq!(extract(lang, &tree, src.as_bytes(), &ExtractOptions::default()), FileExtract::default());
        }
        let tree = parse(LanguageId::Rust, b"fn f() {}").unwrap();
        for lang in [LanguageId::PlainText, LanguageId::Assembly] {
            assert_eq!(extract(lang, &tree, b"fn f() {}", &ExtractOptions::default()), FileExtract::default());
        }
    }

    #[test]
    fn scope_kinds_exist_in_grammars() {
        for lang in LanguageId::ALL {
            let kinds = scope_kinds(lang);
            let Some(language) = ts_language(lang) else {
                assert!(kinds.is_empty(), "{}", lang.name());
                continue;
            };
            assert!(!kinds.is_empty(), "{}", lang.name());
            for kind in kinds {
                assert_ne!(language.id_for_node_kind(kind, true), 0, "{} has no {kind}", lang.name());
            }
        }
    }

    #[test]
    fn text_helpers() {
        assert_eq!(collapse(b"  int\n\tfoo(int a,\\\n  int b) {"), "int foo(int a, int b)");
        assert_eq!(collapse(format!("a{}", "\u{e9}".repeat(200)).as_bytes()).len(), 239);
        assert_eq!(compact_clipped(b"operator <<", MAX_NAME), "operator<<");
        assert_eq!(compact_clipped(b"a\n    .b()  .c()", MAX_NAME), "a.b().c()");
        assert_eq!(strip_generics("Vec::<u8>"), "Vec");
        assert_eq!(strip_generics("<T as Trait>"), "<T as Trait>");
        assert_eq!(go_package_name("gopkg.in/yaml.v3").as_deref(), Some("yaml"));
        assert_eq!(go_package_name("net/http").as_deref(), Some("http"));
    }

    #[test]
    fn empty_and_invalid_input() {
        for lang in INDEXED {
            assert_eq!(run(lang, ""), FileExtract::default());
        }
        // Invalid bytes become ERROR tokens that split identifiers.
        let fx = run_bytes(LanguageId::C, b"int caf\xe9 = 1;\nvoid g\xff(void) { h(); }\n");
        expect_symbols(&fx, &[("caf", Variable, Public, false, None)]);
        expect_calls(&fx, &[("h", None, CALL, Some("g"))]);
        run_bytes(LanguageId::Rust, b"fn \xff\xfe() { \x80(); }\nstruct \xc3 { a\xe2: u8 }");
    }

    #[test]
    fn syntax_errors_do_not_panic() {
        // Each snippet is broken in several ways; the trailing `ok` definition must survive.
        let broken = [
            (
                LanguageId::Rust,
                "fn broken( { struct } impl for {{{ }}}\nmod x { pub(crate fn y() -> { ) }\nuse a::{b, ;\n",
            ),
            (LanguageId::C, "int f( {\n}\nstruct s { int x } typedef ;\n#define\nSYSCALL_DEFINE3(open, int;\n"),
            (LanguageId::Cpp, "namespace { class A : public { void f() const = ; };\ntemplate <typename> struct ;\n"),
            (LanguageId::Java, "class A { void f( { int x = ; } interface { enum E { A, B( } record R( }\n"),
            (LanguageId::Go, "package p\nfunc (s *) M( {\n}\ntype T struct { a, b }\nimport ( \"x\" y )\nvar = 1\n"),
        ];
        let tails = [
            "fn ok() {}\n",
            "static DEFINE_PER_CPU(int);\nint ok(void) { return 0; }\n",
            "Foo::~ () {}\n}\nint ok() { return 0; }\n",
            "class Ok { void ok() {} }\n",
            "func ok() {}\n",
        ];
        for ((lang, head), tail) in broken.into_iter().zip(tails) {
            let fx = run(lang, &format!("{head}{tail}"));
            assert!(fx.symbols.iter().any(|s| s.name == "ok"), "{}: {:?}", lang.name(), fx.symbols);
        }
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        const DEPTH: usize = 2000;
        for lang in INDEXED {
            let (head, tail) = match lang {
                LanguageId::Rust => ("fn f() {", "}\nfn after() {}\n"),
                LanguageId::Java => ("class A { void f() {", "} void after() {} }\n"),
                LanguageId::Go => ("package p\nfunc f() {", "}\nfunc after() {}\n"),
                _ => ("void f(void) {", "}\nvoid after(void) {}\n"),
            };
            let fx = run(lang, &format!("{head}{}{}{tail}", "{ g(); ".repeat(DEPTH), "}".repeat(DEPTH)));
            assert!(fx.symbols.iter().any(|s| s.name == "after"), "{}", lang.name());
            assert_eq!(fx.calls.len(), DEPTH, "{}", lang.name());
        }
        for (lang, open) in
            [(LanguageId::Rust, "mod m { "), (LanguageId::Cpp, "namespace n { "), (LanguageId::Java, "class C { ")]
        {
            let fx = run(lang, &format!("{}{}", open.repeat(DEPTH), "}".repeat(DEPTH)));
            assert_eq!(fx.symbols.len(), DEPTH, "{}", lang.name());
            assert!(fx.symbols.iter().all(|s| s.qualified_name.len() <= MAX_PREFIX + 8));
        }
        let calls = format!("void f(void) {{ x = {}0{}; }}", "g(".repeat(DEPTH), ")".repeat(DEPTH));
        assert_eq!(run(LanguageId::C, &calls).calls.len(), DEPTH);
        let chain = format!("fn f() {{ a{}; }}", ".b()".repeat(DEPTH));
        assert_eq!(run(LanguageId::Rust, &chain).calls.len(), DEPTH);
    }

    #[test]
    fn random_input_does_not_panic() {
        const TOKENS: &[&str] = &[
            "{",
            "}",
            "(",
            ")",
            "[",
            "]",
            ";",
            ",",
            ".",
            "::",
            "->",
            "<",
            ">",
            "=",
            "*",
            "&",
            "\n",
            "#define X(a) a\n",
            "#include <a.h>\n",
            "fn",
            "struct",
            "enum",
            "union",
            "impl",
            "trait",
            "mod",
            "pub",
            "use",
            "class",
            "namespace",
            "template",
            "typedef",
            "static",
            "extern",
            "public:",
            "interface",
            "record",
            "import",
            "func",
            "type",
            "var",
            "const",
            "new",
            "SYSCALL_DEFINE3(",
            "DEFINE_PER_CPU(",
            "EXPORT_SYMBOL(",
            "foo",
            "Bar",
            "x",
            "1",
            "\"s\"",
            "'c'",
            "/*",
            "*/",
            "//",
            "\\\n",
            "operator",
            "~",
            "@Ann",
            "macro_rules!",
            "where",
        ];
        // xorshift64: deterministic and dependency-free.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for lang in INDEXED {
            for _ in 0..6 {
                let bytes: Vec<u8> = (0..2048).map(|_| next() as u8).collect();
                run_bytes(lang, &bytes);
                let soup: Vec<&str> = (0..1500).map(|_| TOKENS[next() as usize % TOKENS.len()]).collect();
                run(lang, &soup.join(" "));
            }
        }
    }

    #[test]
    fn large_c_file_is_fast() {
        let mut src = String::from("#include <linux/kernel.h>\n");
        for i in 0..1000 {
            let _ = write!(
                src,
                "\n/* Item {i}. */\n#define LIMIT_{i} {i}\n\
                 struct item_{i} {{\n\tint id;\n\tconst char *name;\n\tstruct item_{i} *next;\n}};\n\
                 enum mode_{i} {{ MODE_A_{i}, MODE_B_{i} }};\n\
                 static int count_{i} = 0;\n\
                 static int helper_{i}(struct item_{i} *it)\n{{\n\
                 \tif (it->id > LIMIT_{i}) {{\n\t\treturn process(it->next, count_{i});\n\t}}\n\
                 \tfor (int j = 0; j < 4; j++)\n\t\tcount_{i} += compute(j, it->name);\n\
                 \tlog_item(it);\n\treturn it->ops->run(it);\n}}\n\
                 EXPORT_SYMBOL(helper_{i});\n"
            );
        }
        assert!(src.lines().count() >= 20_000);
        let tree = parse(LanguageId::C, src.as_bytes()).unwrap();
        let rules = default_macro_rules();
        let started = Instant::now();
        let fx = extract(LanguageId::C, &tree, src.as_bytes(), &ExtractOptions { macro_rules: &rules });
        let elapsed = started.elapsed();
        assert_eq!((fx.symbols.len(), fx.calls.len()), (11_000, 4000));
        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
    }

    #[test]
    fn rust_use_extraction_bounds_import_path_memory() {
        let mut src = String::from("use ");
        let seg = "a".repeat(100);
        for _ in 0..500 {
            src.push_str(&seg);
            src.push_str("::{");
        }
        for i in 0..5000 {
            if i > 0 {
                src.push(',');
            }
            src.push('x');
        }
        for _ in 0..500 {
            src.push('}');
        }
        src.push_str(";\n");
        let tree = parse(LanguageId::Rust, src.as_bytes()).expect("rust tree");
        let fx = extract(LanguageId::Rust, &tree, src.as_bytes(), &ExtractOptions::default());
        let total_bytes: usize = fx.imports.iter().map(|i| i.raw_path.len()).sum();
        assert!(total_bytes <= 4 * 1024 * 1024, "rust_use produced {} bytes of imports", total_bytes);
    }

    #[test]
    fn extract_detached_macros_stay_linear_in_cpp() {
        let mut src = String::new();
        for i in 0..10_000 {
            let _ = writeln!(src, "DEFINE_X(v{i}){{1}};");
        }
        src.push_str("void f(){\n");
        for _ in 0..30_000 {
            src.push_str("{}\n");
        }
        src.push_str("}\n");
        let tree = crate::syntax::languages::parse_deadline(
            LanguageId::Cpp,
            src.as_bytes(),
            Instant::now() + Duration::from_secs(5),
            None,
        )
        .expect("C++ parses");
        let rules = default_macro_rules();
        let t0 = Instant::now();
        let fx = extract(LanguageId::Cpp, &tree, src.as_bytes(), &ExtractOptions { macro_rules: &rules });
        let dt = t0.elapsed();
        assert!(!fx.symbols.is_empty());
        assert!(dt < Duration::from_millis(500), "extract stalled for {dt:?}");
    }

    #[test]
    fn extract_bounds_owner_and_qualified_name_memory() {
        let mod_name = "m".repeat(1020);
        let enum_name = "E".repeat(4090);
        let mut src = format!("mod {mod_name} {{ enum {enum_name} {{\n");
        for _ in 0..80_000 {
            src.push_str("a,");
        }
        src.push_str("\n}}\n");
        let tree = crate::syntax::languages::parse_deadline(
            LanguageId::Rust,
            src.as_bytes(),
            Instant::now() + Duration::from_secs(5),
            None,
        )
        .expect("Rust parses");
        let fx = extract(LanguageId::Rust, &tree, src.as_bytes(), &ExtractOptions::default());
        let string_bytes: usize = fx
            .symbols
            .iter()
            .map(|s| {
                s.name.len() + s.qualified_name.len() + s.owner_type.as_ref().map_or(0, String::len) + s.signature.len()
            })
            .sum();
        assert!(
            string_bytes <= 32 * 1024 * 1024,
            "extracted symbol strings amplified to {} MiB ({} symbols)",
            string_bytes / (1024 * 1024),
            fx.symbols.len()
        );
    }

    #[test]
    fn extract_multi_declarator_stays_linear() {
        let mut src = format!("static {}int ", " ".repeat(4090));
        for i in 0..100_000 {
            if i > 0 {
                src.push(',');
            }
            src.push('a');
        }
        src.push_str(";\n");
        let tree = crate::syntax::languages::parse_deadline(
            LanguageId::C,
            src.as_bytes(),
            Instant::now() + Duration::from_secs(10),
            None,
        )
        .expect("C parses");
        let t0 = Instant::now();
        let fx = extract(LanguageId::C, &tree, src.as_bytes(), &ExtractOptions::default());
        let dt = t0.elapsed();
        assert_eq!(fx.symbols.len(), MAX_FILE_SYMBOLS);
        assert!(dt < Duration::from_secs(2), "c_declarators stalled for {dt:?}");
    }

    #[test]
    fn extract_chained_calls_stay_linear() {
        let src = format!("class A {{ void f() {{ a{}; }} }}\n", ".b()".repeat(120_000));
        let tree = crate::syntax::languages::parse_deadline(
            LanguageId::Java,
            src.as_bytes(),
            Instant::now() + Duration::from_secs(10),
            None,
        )
        .expect("Java parses");
        let t0 = Instant::now();
        let fx = extract(LanguageId::Java, &tree, src.as_bytes(), &ExtractOptions::default());
        let dt = t0.elapsed();
        assert_eq!(fx.calls.len(), MAX_FILE_CALLS);
        assert!(dt < Duration::from_secs(2), "chained call extraction stalled for {dt:?}");
    }

    #[test]
    fn extract_qualified_path_calls_stay_linear() {
        let rules = crate::model::default_macro_rules();
        let opts = ExtractOptions { macro_rules: &rules };
        let limit = if cfg!(debug_assertions) { Duration::from_secs(3) } else { Duration::from_millis(500) };

        // 1. C++ `c_name` (decltype scope + missing-name MAX_FILE_CALLS bypass)
        let n_cpp = 60_000;
        let cpp = format!("void f(){{{}1{};}}", "decltype(".repeat(n_cpp), ")::()".repeat(n_cpp));
        let tree = crate::syntax::languages::parse_deadline(
            LanguageId::Cpp,
            cpp.as_bytes(),
            Instant::now() + Duration::from_secs(10),
            None,
        )
        .expect("C++ parses");
        let t0 = Instant::now();
        let _ = extract(LanguageId::Cpp, &tree, cpp.as_bytes(), &opts);
        let dt_cpp = t0.elapsed();
        assert!(dt_cpp < limit, "C++ c_name extraction stalled for {dt_cpp:?}");

        // 2. Java `java_type_ref` + `java_new` (scoped_type_identifier + has_body MAX_FILE_CALLS bypass)
        let n_java = 50_000;
        let java = format!("class C{{void f(){{{}1{};}}}}", "new A.@X(".repeat(n_java), ").B(){}".repeat(n_java));
        let tree = crate::syntax::languages::parse_deadline(
            LanguageId::Java,
            java.as_bytes(),
            Instant::now() + Duration::from_secs(10),
            None,
        )
        .expect("Java parses");
        let t1 = Instant::now();
        let _ = extract(LanguageId::Java, &tree, java.as_bytes(), &opts);
        let dt_java = t1.elapsed();
        assert!(dt_java < limit, "Java java_type_ref extraction stalled for {dt_java:?}");

        // 3. Rust `rust_path_call` (generic_type path)
        let n_rs = 50_000;
        let rs = format!("fn f(){{{}1{}}}", "a::<{".repeat(n_rs), "}>::b()".repeat(n_rs));
        let tree = crate::syntax::languages::parse_deadline(
            LanguageId::Rust,
            rs.as_bytes(),
            Instant::now() + Duration::from_secs(10),
            None,
        )
        .expect("Rust parses");
        let t2 = Instant::now();
        let _ = extract(LanguageId::Rust, &tree, rs.as_bytes(), &opts);
        let dt_rs = t2.elapsed();
        assert!(dt_rs < limit, "Rust rust_path_call extraction stalled for {dt_rs:?}");
    }

    #[test]
    fn extract_cpp_field_expression_decltype_stays_linear() {
        let rules = crate::model::default_macro_rules();
        let opts = ExtractOptions { macro_rules: &rules };
        let limit = if cfg!(debug_assertions) { Duration::from_secs(3) } else { Duration::from_millis(500) };

        let n = 65_536;
        let cpp = format!("void f(){{{}1{};}}", "x.decltype(".repeat(n), ")::()".repeat(n));
        let tree = crate::syntax::languages::parse_deadline(
            LanguageId::Cpp,
            cpp.as_bytes(),
            Instant::now() + Duration::from_secs(10),
            None,
        )
        .expect("C++ parses");
        let t0 = Instant::now();
        let fx = extract(LanguageId::Cpp, &tree, cpp.as_bytes(), &opts);
        let dt = t0.elapsed();
        assert!(
            dt < limit && fx.calls.is_empty(),
            "C++ field_expression decltype fallback stalled for {dt:?} and emitted {} garbage calls",
            fx.calls.len(),
        );

        // `dependent_name` (`x.template foo<T>()`) extracts the clean method name `foo`.
        let dep = "void f() { x.template foo<int>(); }\n";
        let tree = crate::syntax::languages::parse(LanguageId::Cpp, dep.as_bytes()).expect("C++ parses");
        let fx_dep = extract(LanguageId::Cpp, &tree, dep.as_bytes(), &opts);
        assert!(fx_dep.calls.iter().any(|c| c.callee == "foo"), "{:?}", fx_dep.calls);
    }
}
