//! Core data types shared across modules.

use serde::{Deserialize, Serialize};

/// Languages known to srcscope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum LanguageId {
    PlainText = 0,
    Rust = 1,
    C = 2,
    Cpp = 3,
    Assembly = 4,
    Java = 5,
    Go = 6,
    Python = 7,
    TypeScript = 8,
    Tsx = 9,
    JavaScript = 10,
    Bash = 11,
}

impl LanguageId {
    pub const ALL: [LanguageId; 12] = [
        LanguageId::PlainText,
        LanguageId::Rust,
        LanguageId::C,
        LanguageId::Cpp,
        LanguageId::Assembly,
        LanguageId::Java,
        LanguageId::Go,
        LanguageId::Python,
        LanguageId::TypeScript,
        LanguageId::Tsx,
        LanguageId::JavaScript,
        LanguageId::Bash,
    ];

    pub fn from_u8(v: u8) -> LanguageId {
        Self::ALL.get(v as usize).copied().unwrap_or(LanguageId::PlainText)
    }

    pub fn name(self) -> &'static str {
        match self {
            LanguageId::PlainText => "Text",
            LanguageId::Rust => "Rust",
            LanguageId::C => "C",
            LanguageId::Cpp => "C++",
            LanguageId::Assembly => "Assembly",
            LanguageId::Java => "Java",
            LanguageId::Go => "Go",
            LanguageId::Python => "Python",
            LanguageId::TypeScript => "TypeScript",
            LanguageId::Tsx => "TSX",
            LanguageId::JavaScript => "JavaScript",
            LanguageId::Bash => "Bash",
        }
    }

    /// True for languages parsed with Tree-sitter (Assembly uses its own scanner).
    pub fn has_tree_sitter(self) -> bool {
        !matches!(self, LanguageId::PlainText | LanguageId::Assembly)
    }

    /// True for languages whose definitions are indexed in this build.
    pub fn is_indexed(self) -> bool {
        !matches!(self, LanguageId::PlainText)
    }

    /// Languages whose symbols commonly link against each other (C, C++, Assembly).
    pub fn is_native_family(self) -> bool {
        matches!(self, LanguageId::C | LanguageId::Cpp | LanguageId::Assembly)
    }

    /// Languages whose symbols and types may refer to each other across files.
    pub fn compatible_family(self) -> &'static [LanguageId] {
        use LanguageId::*;
        match self {
            C | Cpp | Assembly => &[C, Cpp, Assembly],
            TypeScript | Tsx | JavaScript => &[TypeScript, Tsx, JavaScript],
            Rust => &[Rust],
            Java => &[Java],
            Go => &[Go],
            Python => &[Python],
            Bash => &[Bash],
            PlainText => &[PlainText],
        }
    }
}

/// Kind of an indexed symbol. Values are stored in the index; never renumber.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum SymbolKind {
    Function = 1,
    Method = 2,
    Struct = 3,
    Class = 4,
    Trait = 5,
    Enum = 6,
    Macro = 7,
    Label = 8,
    Constant = 9,
    TypeAlias = 10,
    Module = 11,
    Field = 12,
    Interface = 13,
    Union = 14,
    Variable = 15,
    EnumMember = 16,
}

impl SymbolKind {
    pub fn from_u8(v: u8) -> Option<SymbolKind> {
        use SymbolKind::*;
        Some(match v {
            1 => Function,
            2 => Method,
            3 => Struct,
            4 => Class,
            5 => Trait,
            6 => Enum,
            7 => Macro,
            8 => Label,
            9 => Constant,
            10 => TypeAlias,
            11 => Module,
            12 => Field,
            13 => Interface,
            14 => Union,
            15 => Variable,
            16 => EnumMember,
            _ => return None,
        })
    }

    /// Short label used in lists and pickers.
    pub fn label(self) -> &'static str {
        use SymbolKind::*;
        match self {
            Function => "fn",
            Method => "method",
            Struct => "struct",
            Class => "class",
            Trait => "trait",
            Enum => "enum",
            Macro => "macro",
            Label => "label",
            Constant => "const",
            TypeAlias => "type",
            Module => "mod",
            Field => "field",
            Interface => "iface",
            Union => "union",
            Variable => "var",
            EnumMember => "variant",
        }
    }

    /// Single-character icon for compact lists (ASCII-safe).
    pub fn icon(self) -> char {
        use SymbolKind::*;
        match self {
            Function | Method => 'f',
            Struct | Class | Union => 'S',
            Trait | Interface => 'I',
            Enum => 'E',
            EnumMember => 'e',
            Macro => 'M',
            Label => 'L',
            Constant => 'C',
            TypeAlias => 'T',
            Module => 'N',
            Field => '.',
            Variable => 'v',
        }
    }

    pub fn is_callable(self) -> bool {
        matches!(self, SymbolKind::Function | SymbolKind::Method | SymbolKind::Macro | SymbolKind::Label)
    }

    pub fn is_type(self) -> bool {
        matches!(
            self,
            SymbolKind::Struct
                | SymbolKind::Class
                | SymbolKind::Trait
                | SymbolKind::Enum
                | SymbolKind::TypeAlias
                | SymbolKind::Interface
                | SymbolKind::Union
        )
    }
}

/// Declared visibility of a symbol. Values are stored in the index; never renumber.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Visibility {
    #[default]
    Unknown = 0,
    Public = 1,
    Private = 2,
    Protected = 3,
    Internal = 4,
}

impl Visibility {
    pub fn from_u8(v: u8) -> Visibility {
        match v {
            1 => Visibility::Public,
            2 => Visibility::Private,
            3 => Visibility::Protected,
            4 => Visibility::Internal,
            _ => Visibility::Unknown,
        }
    }

    /// Compact UML visibility prefix (`+`, `-`, `#`, `~`, or space when unknown).
    pub fn uml_symbol(self) -> char {
        match self {
            Visibility::Public => '+',
            Visibility::Private => '-',
            Visibility::Protected => '#',
            Visibility::Internal => '~',
            Visibility::Unknown => ' ',
        }
    }
}

/// Kind of a structural relationship between two types. Stored in the index; never renumber.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum RelationKind {
    Extends = 1,
    Implements = 2,
    Composes = 3,
    Aggregates = 4,
}

impl RelationKind {
    /// Every kind (the values stored in the index).
    pub const ALL: [RelationKind; 4] =
        [RelationKind::Extends, RelationKind::Implements, RelationKind::Composes, RelationKind::Aggregates];

    pub fn from_u8(v: u8) -> Option<RelationKind> {
        match v {
            1 => Some(RelationKind::Extends),
            2 => Some(RelationKind::Implements),
            3 => Some(RelationKind::Composes),
            4 => Some(RelationKind::Aggregates),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RelationKind::Extends => "extends",
            RelationKind::Implements => "implements",
            RelationKind::Composes => "composes",
            RelationKind::Aggregates => "aggregates",
        }
    }
}

/// Kind of a structural edge from one symbol to a name. Stored in the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum EdgeKind {
    Call = 1,
    Branch = 2,
    TypeRef = 3,
}

impl EdgeKind {
    /// Every kind (the values stored in the index).
    pub const ALL: [EdgeKind; 3] = [EdgeKind::Call, EdgeKind::Branch, EdgeKind::TypeRef];

    pub fn from_u8(v: u8) -> Option<EdgeKind> {
        match v {
            1 => Some(EdgeKind::Call),
            2 => Some(EdgeKind::Branch),
            3 => Some(EdgeKind::TypeRef),
            _ => None,
        }
    }
}

/// A definition or declaration found in one file.
///
/// Coordinates are 0-based; columns are UTF-8 byte offsets within the line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedSymbol {
    pub name: String,
    /// Name qualified with enclosing types/namespaces, e.g. `Foo::bar`.
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    /// True for prototypes, forward declarations, and export markers.
    pub is_declaration: bool,
    /// Type that owns a method or field (`impl Foo`, Go receiver, `Foo::m`).
    pub owner_type: Option<String>,
    /// Line of the name token (jump target).
    pub line: u32,
    /// Byte column of the name token.
    pub col: u32,
    /// First line of the full definition (including signature, excluding doc comments).
    pub start_line: u32,
    /// Last line of the full definition (inclusive).
    pub end_line: u32,
    /// One-line signature with whitespace collapsed, at most 240 bytes.
    pub signature: String,
    /// Index of the enclosing symbol within the same `FileExtract::symbols`.
    pub parent: Option<u32>,
}

/// A call, branch, or type reference made from inside a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedCall {
    /// Bare callee name, e.g. `bar` for `foo::bar()` or `obj.bar()`.
    pub callee: String,
    /// Syntactic qualifier when present: `foo` in `foo::bar()`, `obj` in `obj.bar()`.
    pub qualifier: Option<String>,
    pub line: u32,
    pub col: u32,
    pub kind: EdgeKind,
    /// Index of the enclosing symbol within the same `FileExtract::symbols`.
    pub enclosing: Option<u32>,
}

/// An include/import/use statement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedImport {
    /// Path or module as written: `linux/sched.h`, `crate::index::store`, `fmt`.
    pub raw_path: String,
    /// Specific imported item when the syntax names one (`HashMap` in `use std::collections::HashMap`).
    pub imported_name: Option<String>,
    pub line: u32,
    /// True for `#include <...>` style system includes.
    pub system: bool,
}

/// A structural relationship between two types extracted from one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedTypeRelation {
    /// Name of the owning/derived/implementing type.
    pub source_type: String,
    /// Optional namespace/module qualifier on `source_type`.
    pub source_qualifier: Option<String>,
    /// Name of the base, trait/interface, or field target type.
    pub target_type: String,
    /// Optional namespace/module qualifier on `target_type`.
    pub target_qualifier: Option<String>,
    /// Field name for `Composes` / `Aggregates` relationships.
    pub field_name: Option<String>,
    pub kind: RelationKind,
    /// Index of the source type symbol within the same `FileExtract::symbols`, or `None`
    /// for out-of-line blocks (e.g. Rust `impl Trait for Type`).
    pub source_sym: Option<u32>,
    pub line: u32,
}

/// Everything extracted from one file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileExtract {
    pub symbols: Vec<ExtractedSymbol>,
    pub calls: Vec<ExtractedCall>,
    pub imports: Vec<ExtractedImport>,
    pub type_relations: Vec<ExtractedTypeRelation>,
}

/// Semantic token kinds used for syntax highlighting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HighlightKind {
    Comment,
    DocComment,
    String,
    Escape,
    Number,
    Constant,
    Keyword,
    KeywordControl,
    Function,
    Method,
    Macro,
    Type,
    TypeBuiltin,
    Attribute,
    Field,
    Parameter,
    Variable,
    VariableBuiltin,
    Operator,
    Punctuation,
    Namespace,
    Label,
    Tag,
    /// Assembly mnemonic.
    Instruction,
    /// Assembly register.
    Register,
    /// Assembly or preprocessor directive.
    Directive,
}

/// Rule mapping a definition macro invocation to the symbol it defines,
/// e.g. `SYSCALL_DEFINE3(open, ...)` defines `sys_open`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroRule {
    /// Macro name; a trailing `*` matches any suffix (`SYSCALL_DEFINE*`).
    pub pattern: String,
    /// 0-based argument holding the defined name; negative counts from the end (-1 = last).
    pub arg: i32,
    /// Symbol name template; `{}` is replaced by the argument text.
    #[serde(default = "default_template")]
    pub template: String,
    pub kind: SymbolKind,
    /// True for markers such as `EXPORT_SYMBOL` that should rank below real definitions.
    #[serde(default)]
    pub declaration: bool,
}

fn default_template() -> String {
    "{}".to_string()
}

impl MacroRule {
    pub fn matches(&self, macro_name: &str) -> bool {
        match self.pattern.strip_suffix('*') {
            Some(prefix) => macro_name.starts_with(prefix),
            None => macro_name == self.pattern,
        }
    }

    /// Picks the argument this rule names, if present.
    pub fn select_arg<'a>(&self, args: &[&'a str]) -> Option<&'a str> {
        let idx =
            if self.arg < 0 { args.len().checked_sub(self.arg.unsigned_abs() as usize)? } else { self.arg as usize };
        args.get(idx).copied()
    }

    pub fn render(&self, arg: &str) -> String {
        self.template.replace("{}", arg)
    }
}

/// Default definition-macro rules for C/C++ systems code.
pub fn default_macro_rules() -> Vec<MacroRule> {
    let rule = |pattern: &str, arg: i32, template: &str, kind: SymbolKind, declaration: bool| MacroRule {
        pattern: pattern.to_string(),
        arg,
        template: template.to_string(),
        kind,
        declaration,
    };
    vec![
        rule("COMPAT_SYSCALL_DEFINE*", 0, "compat_sys_{}", SymbolKind::Function, false),
        rule("SYSCALL_DEFINE*", 0, "sys_{}", SymbolKind::Function, false),
        rule("DEFINE_PER_CPU*", -1, "{}", SymbolKind::Variable, false),
        rule("DECLARE_PER_CPU*", -1, "{}", SymbolKind::Variable, true),
        rule("DEFINE_*", 0, "{}", SymbolKind::Variable, false),
        rule("DECLARE_*", 0, "{}", SymbolKind::Variable, true),
        rule("EXPORT_SYMBOL*", 0, "{}", SymbolKind::Function, true),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_roundtrip() {
        for l in LanguageId::ALL {
            assert_eq!(LanguageId::from_u8(l as u8), l);
        }
    }

    #[test]
    fn symbol_kind_roundtrip() {
        for v in 1..=16u8 {
            let k = SymbolKind::from_u8(v).unwrap();
            assert_eq!(k as u8, v);
        }
        assert!(SymbolKind::from_u8(0).is_none());
        assert!(SymbolKind::from_u8(17).is_none());
    }

    #[test]
    fn edge_kind_roundtrip() {
        // A new variant breaks this match; add it to `EdgeKind::ALL` as well.
        let _ = |k: EdgeKind| match k {
            EdgeKind::Call | EdgeKind::Branch | EdgeKind::TypeRef => (),
        };
        for k in EdgeKind::ALL {
            assert_eq!(EdgeKind::from_u8(k as u8), Some(k));
        }
        assert!(EdgeKind::from_u8(0).is_none());
        for v in EdgeKind::TypeRef as u8 + 1..=u8::MAX {
            assert!(EdgeKind::from_u8(v).is_none(), "{v}");
        }
    }

    #[test]
    fn relation_kind_roundtrip() {
        let _ = |k: RelationKind| match k {
            RelationKind::Extends | RelationKind::Implements | RelationKind::Composes | RelationKind::Aggregates => (),
        };
        for k in RelationKind::ALL {
            assert_eq!(RelationKind::from_u8(k as u8), Some(k));
        }
        assert!(RelationKind::from_u8(0).is_none());
        for v in RelationKind::Aggregates as u8 + 1..=u8::MAX {
            assert!(RelationKind::from_u8(v).is_none(), "{v}");
        }
    }

    #[test]
    fn macro_rule_selects_args() {
        let rules = default_macro_rules();
        let sys = rules.iter().find(|r| r.matches("SYSCALL_DEFINE3")).unwrap();
        assert_eq!(sys.select_arg(&["open", "const char *", "filename"]), Some("open"));
        assert_eq!(sys.render("open"), "sys_open");
        let percpu = rules.iter().find(|r| r.matches("DEFINE_PER_CPU")).unwrap();
        assert_eq!(percpu.select_arg(&["int", "counter"]), Some("counter"));
        assert!(percpu.select_arg(&[]).is_none());
        let compat = rules.iter().find(|r| r.matches("COMPAT_SYSCALL_DEFINE2")).unwrap();
        assert_eq!(compat.render("x"), "compat_sys_x");
    }
}
