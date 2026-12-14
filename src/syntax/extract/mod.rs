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
use std::rc::Rc;

use tree_sitter::{Node, Point, Tree};

use crate::model::{
    EdgeKind, ExtractedCall, ExtractedImport, ExtractedSymbol, ExtractedTypeRelation, FileExtract, LanguageId,
    MacroRule, RelationKind, SymbolKind, Visibility,
};

mod bash;
mod c_cpp;
mod go;
mod java;
mod js_ts;
mod python;
mod rust;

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
/// Maximum type relationships recorded per file.
const MAX_FILE_TYPE_RELATIONS: usize = 16_384;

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
    Python,
    TypeScript,
    Tsx,
    JavaScript,
    Bash,
}

impl Syntax {
    fn of(lang: LanguageId) -> Option<Syntax> {
        match lang {
            LanguageId::Rust => Some(Syntax::Rust),
            LanguageId::C => Some(Syntax::C),
            LanguageId::Cpp => Some(Syntax::Cpp),
            LanguageId::Java => Some(Syntax::Java),
            LanguageId::Go => Some(Syntax::Go),
            LanguageId::Python => Some(Syntax::Python),
            LanguageId::TypeScript => Some(Syntax::TypeScript),
            LanguageId::Tsx => Some(Syntax::Tsx),
            LanguageId::JavaScript => Some(Syntax::JavaScript),
            LanguageId::Bash => Some(Syntax::Bash),
            LanguageId::PlainText | LanguageId::Assembly => None,
        }
    }

    /// Separator between the parts of a qualified name.
    fn separator(self) -> &'static str {
        match self {
            Syntax::Rust | Syntax::C | Syntax::Cpp => "::",
            Syntax::Java
            | Syntax::Go
            | Syntax::Python
            | Syntax::TypeScript
            | Syntax::Tsx
            | Syntax::JavaScript
            | Syntax::Bash => ".",
        }
    }

    /// Visibility of file-level declarations without modifiers.
    fn file_access(self) -> Visibility {
        match self {
            Syntax::Rust => Visibility::Private,
            Syntax::C | Syntax::Cpp | Syntax::Python | Syntax::Bash => Visibility::Public,
            Syntax::Java | Syntax::TypeScript | Syntax::Tsx | Syntax::JavaScript => Visibility::Internal,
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
                Syntax::Python => self.visit_python(node, scope),
                Syntax::TypeScript | Syntax::Tsx | Syntax::JavaScript => self.visit_js_ts(node, scope),
                Syntax::Bash => self.visit_bash(node, scope),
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
        let raw_path = clip(&raw_path, MAX_NAME);
        if raw_path.is_empty() {
            return;
        }
        self.out.imports.push(ExtractedImport {
            raw_path,
            imported_name: imported_name.map(|n| clip(&n, MAX_NAME)).filter(|n| !n.is_empty()),
            line: to_u32(node.start_position().row),
            system,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn type_relation(
        &mut self,
        source_type: &str,
        source_qualifier: Option<String>,
        target_type: &str,
        target_qualifier: Option<String>,
        field_name: Option<String>,
        kind: RelationKind,
        source_sym: Option<u32>,
        node: Node,
    ) {
        if self.out.type_relations.len() >= MAX_FILE_TYPE_RELATIONS {
            return;
        }
        let src = source_type.trim();
        let tgt = target_type.trim();
        if src.is_empty() || tgt.is_empty() || src == tgt || is_noise_type(tgt) {
            return;
        }
        let source_type = if src.len() > MAX_OWNER { clip(src, MAX_OWNER) } else { src.to_string() };
        let target_type = if tgt.len() > MAX_OWNER { clip(tgt, MAX_OWNER) } else { tgt.to_string() };
        let source_qualifier = source_qualifier
            .filter(|q| !q.is_empty())
            .map(|q| if q.len() > MAX_QUALIFIER { clip(&q, MAX_QUALIFIER) } else { q });
        let target_qualifier = target_qualifier
            .filter(|q| !q.is_empty())
            .map(|q| if q.len() > MAX_QUALIFIER { clip(&q, MAX_QUALIFIER) } else { q });
        let field_name =
            field_name.filter(|f| !f.is_empty()).map(|f| if f.len() > MAX_NAME { clip(&f, MAX_NAME) } else { f });
        self.out.type_relations.push(ExtractedTypeRelation {
            source_type,
            source_qualifier,
            target_type,
            target_qualifier,
            field_name,
            kind,
            source_sym,
            line: to_u32(node.start_position().row),
        });
    }

    /// Emits `Composes` / `Aggregates` relations from a field's type expression for the
    /// enclosing record scope.
    fn field_type_relations(
        &mut self,
        scope: usize,
        field_name: &str,
        type_text: &str,
        indirect_declarator: bool,
        node: Node,
    ) {
        if self.out.type_relations.len() >= MAX_FILE_TYPE_RELATIONS {
            return;
        }
        let Some(owner) = self.scopes[scope].owner.as_deref().map(str::to_string) else {
            return;
        };
        let source_sym = self.scopes[scope].parent;
        for (target, qualifier, kind) in unwrap_type_targets(type_text, indirect_declarator) {
            self.type_relation(&owner, None, &target, qualifier, Some(field_name.to_string()), kind, source_sym, node);
        }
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

/// True for language primitives, stdlib value types, and single-letter generic parameters
/// that would clutter UML diagrams if recorded as target types.
pub(super) fn is_noise_type(name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    matches!(
        name,
        "bool"
            | "boolean"
            | "byte"
            | "bytes"
            | "char"
            | "str"
            | "string"
            | "String"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "int8_t"
            | "int16_t"
            | "int32_t"
            | "int64_t"
            | "uint8_t"
            | "uint16_t"
            | "uint32_t"
            | "uint64_t"
            | "size_t"
            | "ssize_t"
            | "ptrdiff_t"
            | "intptr_t"
            | "uintptr_t"
            | "short"
            | "long"
            | "signed"
            | "unsigned"
            | "float"
            | "float32"
            | "float64"
            | "double"
            | "complex64"
            | "complex128"
            | "rune"
            | "void"
            | "Void"
            | "number"
            | "Number"
            | "bigint"
            | "symbol"
            | "any"
            | "Any"
            | "unknown"
            | "never"
            | "null"
            | "undefined"
            | "None"
            | "object"
            | "Object"
            | "auto"
            | "Self"
            | "self"
            | "error"
            | "Error"
            | "Integer"
            | "Long"
            | "Short"
            | "Byte"
            | "Double"
            | "Float"
            | "Boolean"
            | "Character"
            | "Class"
            | "Exception"
            | "RuntimeException"
            | "Throwable"
            | "dict"
            | "list"
            | "set"
            | "tuple"
            | "frozenset"
            | "type"
            | "Duration"
            | "Instant"
            | "Path"
            | "PathBuf"
            | "OsStr"
            | "OsString"
            | "AtomicBool"
            | "AtomicU8"
            | "AtomicU16"
            | "AtomicU32"
            | "AtomicU64"
            | "AtomicUsize"
            | "AtomicI32"
            | "AtomicI64"
            | "AtomicIsize"
            | "Function"
            | "RegExp"
            | "Date"
            | "wchar_t"
            | "char8_t"
            | "char16_t"
            | "char32_t"
    )
}

/// Ownership wrappers whose inner type stays a `Composes` relation unless otherwise indirect.
fn is_owning_wrapper(name: &str) -> bool {
    matches!(name, "Box" | "unique_ptr" | "Pin" | "ManuallyDrop" | "NonNull" | "Cell" | "RefCell" | "Mutex" | "RwLock")
}

/// Shared, optional, or collection wrappers whose inner type becomes `Aggregates`.
fn is_aggregating_wrapper(name: &str) -> bool {
    matches!(
        name,
        "Arc"
            | "Rc"
            | "Weak"
            | "Option"
            | "Result"
            | "Cow"
            | "Vec"
            | "VecDeque"
            | "LinkedList"
            | "HashSet"
            | "BTreeSet"
            | "HashMap"
            | "BTreeMap"
            | "shared_ptr"
            | "weak_ptr"
            | "optional"
            | "vector"
            | "list"
            | "deque"
            | "set"
            | "unordered_set"
            | "map"
            | "unordered_map"
            | "span"
            | "array"
            | "pair"
            | "tuple"
            | "variant"
            | "List"
            | "ArrayList"
            | "Set"
            | "Map"
            | "Optional"
            | "Collection"
            | "Iterable"
            | "Stream"
            | "Future"
            | "CompletableFuture"
            | "Supplier"
            | "Array"
            | "ReadonlyArray"
            | "Promise"
            | "Record"
            | "Partial"
            | "Required"
            | "Readonly"
            | "Pick"
            | "Omit"
            | "Sequence"
            | "Mapping"
            | "MutableMapping"
            | "MutableSequence"
            | "Dict"
            | "dict"
            | "Tuple"
            | "Union"
            | "Annotated"
            | "Final"
            | "ClassVar"
            | "Iterator"
            | "Callable"
    )
}

/// Splits `s` on any separator char in `seps` at nesting depth 0 across `<>`, `[]`, `()`, `{}`.
fn split_top_level<'s>(s: &'s str, seps: &[char]) -> Vec<&'s str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '<' | '[' | '(' | '{' => depth += 1,
            '>' | ']' | ')' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 && seps.contains(&c) => {
                let part = s[start..i].trim();
                if !part.is_empty() {
                    out.push(part);
                }
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Splits a qualified type path (`std::sync::Arc` or `pkg.Foo`) into `(leaf, qualifier)`.
pub(super) fn split_type_path(path: &str) -> (String, Option<String>) {
    let path = path.trim();
    for sep in ["::", "."] {
        if let Some((q, leaf)) = path.rsplit_once(sep) {
            let leaf = leaf.trim();
            let q = q.trim();
            if !leaf.is_empty() {
                return (leaf.to_string(), (!q.is_empty()).then(|| q.to_string()));
            }
        }
    }
    (path.to_string(), None)
}

/// Extracts non-primitive referenced type targets and whether they are `Composes` or
/// `Aggregates` from a field type expression. Bounded in depth and size.
pub(super) fn unwrap_type_targets(raw: &str, indirect_declarator: bool) -> Vec<(String, Option<String>, RelationKind)> {
    let bounded = if raw.len() > MAX_SCAN {
        let mut end = MAX_SCAN;
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        &raw[..end]
    } else {
        raw
    };
    let mut out: Vec<(String, Option<String>, RelationKind)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut work: Vec<(&str, bool, usize)> = vec![(bounded.trim(), indirect_declarator, 0)];
    while let Some((mut s, mut indirect, depth)) = work.pop() {
        if depth >= 12 || out.len() >= 8 {
            continue;
        }
        s = s.trim();
        if s.is_empty() {
            continue;
        }
        // Strip outer parentheses or tuple wrappers.
        if (s.starts_with('(') && s.ends_with(')')) || (s.starts_with('[') && s.ends_with(']')) {
            if s.starts_with('[') {
                indirect = true;
            }
            let inner = &s[1..s.len() - 1];
            for part in split_top_level(inner, &[',', ';']) {
                work.push((part, indirect, depth + 1));
            }
            continue;
        }
        // Top-level union/intersection (`A | B`, `A & B` in TS/Python) or `+` trait bounds.
        let parts = split_top_level(s, &['|']);
        if parts.len() > 1 {
            for part in parts {
                work.push((part, true, depth + 1));
            }
            continue;
        }
        // Strip leading Go slices/arrays/channels/maps and C/Rust/Go pointers/refs/qualifiers.
        let mut changed = true;
        while changed {
            changed = false;
            s = s.trim();
            for prefix in [
                "const ",
                "volatile ",
                "mut ",
                "dyn ",
                "impl ",
                "struct ",
                "enum ",
                "class ",
                "union ",
                "typename ",
                "readonly ",
                "static ",
                "final ",
                "chan ",
                "<-chan ",
                "chan<- ",
            ] {
                if let Some(rest) = s.strip_prefix(prefix) {
                    if prefix.contains("chan") {
                        indirect = true;
                    }
                    s = rest.trim();
                    changed = true;
                }
            }
            if let Some(rest) = s.strip_prefix("map[") {
                indirect = true;
                if let Some(close) = rest.find(']') {
                    work.push((&rest[..close], true, depth + 1));
                    s = rest[close + 1..].trim();
                    changed = true;
                    continue;
                }
            }
            if let Some(rest) = s.strip_prefix("[]") {
                indirect = true;
                s = rest.trim();
                changed = true;
            } else if s.starts_with('[')
                && let Some(close) = s.find(']')
            {
                s = s[close + 1..].trim();
                changed = true;
            } else if let Some(rest) = s.strip_prefix('&') {
                indirect = true;
                s = rest.trim();
                // Skip Rust lifetimes (`'a `, `'static `).
                if let Some(after_quote) = s.strip_prefix('\'') {
                    let skip =
                        after_quote.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(after_quote.len());
                    s = after_quote[skip..].trim();
                }
                changed = true;
            } else if let Some(rest) = s.strip_prefix('*') {
                indirect = true;
                s = rest.trim();
                changed = true;
            }
            for suffix in ["[]", "?", " const", " volatile", "*", "&"] {
                if let Some(rest) = s.strip_suffix(suffix) {
                    if matches!(suffix, "[]" | "?" | "*" | "&") {
                        indirect = true;
                    }
                    s = rest.trim();
                    changed = true;
                }
            }
        }
        if s.is_empty() {
            continue;
        }
        // Check for generic arguments `<...>` (Rust/C++/Java/TS) or `[...]` (Python/Go).
        let gen_open = s.find(['<', '[']);
        if let Some(open) = gen_open {
            let close_ch = if s.as_bytes()[open] == b'<' { '>' } else { ']' };
            if s.ends_with(close_ch) {
                let head = s[..open].trim().trim_end_matches("::");
                let args = &s[open + 1..s.len() - 1];
                let (leaf, qual) = split_type_path(head);
                if is_owning_wrapper(&leaf) {
                    for arg in split_top_level(args, &[',']) {
                        work.push((arg, indirect, depth + 1));
                    }
                    continue;
                }
                if is_aggregating_wrapper(&leaf) {
                    for arg in split_top_level(args, &[',']) {
                        work.push((arg, true, depth + 1));
                    }
                    continue;
                }
                // User-defined generic type (e.g. `MyContainer<Item>`): record `MyContainer`.
                if is_valid_type_ident(&leaf)
                    && !is_noise_type(&leaf)
                    && !is_type_param(&leaf)
                    && seen.insert(leaf.clone())
                {
                    let kind = if indirect { RelationKind::Aggregates } else { RelationKind::Composes };
                    out.push((leaf, qual, kind));
                }
                continue;
            }
        }
        let (leaf, qual) = split_type_path(s);
        if is_valid_type_ident(&leaf) && !is_noise_type(&leaf) && !is_type_param(&leaf) && seen.insert(leaf.clone()) {
            let kind = if indirect { RelationKind::Aggregates } else { RelationKind::Composes };
            out.push((leaf, qual, kind));
        }
    }
    out
}

fn is_type_param(s: &str) -> bool {
    s.len() == 1 && s.as_bytes()[0].is_ascii_uppercase()
}

fn is_valid_type_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    (first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests;
