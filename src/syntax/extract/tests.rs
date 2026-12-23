use super::go::go_package_name;
use super::*;
use crate::model::default_macro_rules;
use crate::syntax::languages::{parse, ts_language};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use SymbolKind::*;
use Visibility::{Internal, Private, Protected, Public, Unknown};

const INDEXED: [LanguageId; 10] = [
    LanguageId::Rust,
    LanguageId::C,
    LanguageId::Cpp,
    LanguageId::Java,
    LanguageId::Go,
    LanguageId::Python,
    LanguageId::TypeScript,
    LanguageId::Tsx,
    LanguageId::JavaScript,
    LanguageId::Bash,
];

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
    assert_eq!(helper.map(|s| s.line), [line(C, "static int helper(int v);"), line(C, "static int helper(int v)\n")]);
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
    assert_eq!((run_method.start_line, run_method.signature.as_str()), (line(JAVA, "@Override"), "public void run()"));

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
fn non_tree_sitter_languages_are_empty() {
    let tree = parse(LanguageId::Rust, b"fn f() {}").unwrap();
    for lang in [LanguageId::PlainText, LanguageId::Assembly] {
        assert_eq!(extract(lang, &tree, b"fn f() {}", &ExtractOptions::default()), FileExtract::default());
    }
}

#[test]
fn python_definitions_calls_imports_and_relations() {
    let src = "\
import os, sys as s
from .util import helper as h, Widget

MAX_RETRIES = 3
default_name = 'x'

class Base:
    pass

class Mixin:
    pass

class Worker(Base, Mixin, Generic[T]):
    shared: list[Widget]
    _count: int = 0

    def __init__(self, cfg: Config, items: Optional[Item]):
        self.cfg: Config = cfg
        self.__secret = 1

    def run(self):
        self._step()
        h()

    def _step(self):
        pass

def top():
    Worker(None, None).run()
";
    let fx = run(LanguageId::Python, src);
    expect_symbols(
        &fx,
        &[
            ("MAX_RETRIES", Constant, Public, false, None),
            ("default_name", Variable, Public, false, None),
            ("Base", Class, Public, false, None),
            ("Worker", Class, Public, false, None),
            ("Worker.shared", Field, Public, false, Some("Worker")),
            ("Worker._count", Field, Internal, false, Some("Worker")),
            ("Worker.__init__", Method, Public, false, Some("Worker")),
            ("Worker.cfg", Field, Public, false, Some("Worker")),
            ("Worker.__secret", Field, Private, false, Some("Worker")),
            ("Worker.run", Method, Public, false, Some("Worker")),
            ("Worker._step", Method, Internal, false, Some("Worker")),
            ("top", Function, Public, false, None),
        ],
    );
    expect_calls(
        &fx,
        &[
            ("_step", Some("self"), EdgeKind::Call, Some("Worker.run")),
            ("h", None, EdgeKind::Call, Some("Worker.run")),
            ("run", Some("Worker(None,None)"), EdgeKind::Call, Some("top")),
        ],
    );
    let imports: Vec<(&str, Option<&str>)> =
        fx.imports.iter().map(|i| (i.raw_path.as_str(), i.imported_name.as_deref())).collect();
    assert!(imports.contains(&("os", Some("os"))), "{imports:?}");
    assert!(imports.contains(&("sys", Some("s"))), "{imports:?}");
    assert!(imports.contains(&(".util", Some("h"))), "{imports:?}");
    assert!(imports.contains(&(".util", Some("Widget"))), "{imports:?}");
    let rels: Vec<(&str, &str, RelationKind, Option<&str>)> = fx
        .type_relations
        .iter()
        .map(|r| (r.source_type.as_str(), r.target_type.as_str(), r.kind, r.field_name.as_deref()))
        .collect();
    assert!(rels.contains(&("Worker", "Base", RelationKind::Extends, None)), "{rels:?}");
    assert!(rels.contains(&("Worker", "Mixin", RelationKind::Extends, None)), "{rels:?}");
    assert!(rels.contains(&("Worker", "Widget", RelationKind::Aggregates, Some("shared"))), "{rels:?}");
    assert!(rels.contains(&("Worker", "Config", RelationKind::Composes, Some("cfg"))), "{rels:?}");
    assert!(!rels.iter().any(|r| r.1 == "Generic" || r.1 == "int"), "{rels:?}");
}

#[test]
fn typescript_and_javascript_extraction() {
    let ts = "\
import { Store } from './store';
const legacy = require('./legacy');

export interface Readable {
    read(): string;
}

export interface Stream extends Readable {
    close(): void;
}

export enum Mode { Fast = 1, Slow }
export type Id = string;

export class Engine extends BaseEngine implements Stream {
    private store: Store;
    protected items?: Array<Item>;
    #token: string = '';

    public run(): void {
        this.store.load();
        new Worker();
    }
}

export const start = () => {
    helper();
};

function helper() {}
";
    let fx = run(LanguageId::TypeScript, ts);
    expect_symbols(
        &fx,
        &[
            ("Readable", Interface, Public, false, None),
            ("Stream", Interface, Public, false, None),
            ("Mode", Enum, Public, false, None),
            ("Mode.Fast", EnumMember, Public, false, Some("Mode")),
            ("Mode.Slow", EnumMember, Public, false, Some("Mode")),
            ("Id", TypeAlias, Public, false, None),
            ("Engine", Class, Public, false, None),
            ("Engine.store", Field, Private, false, Some("Engine")),
            ("Engine.items", Field, Protected, false, Some("Engine")),
            ("Engine.#token", Field, Private, false, Some("Engine")),
            ("Engine.run", Method, Public, false, Some("Engine")),
            ("start", Function, Public, false, None),
            ("helper", Function, Internal, false, None),
        ],
    );
    expect_calls(
        &fx,
        &[
            ("load", Some("this.store"), EdgeKind::Call, Some("Engine.run")),
            ("Worker", None, EdgeKind::TypeRef, Some("Engine.run")),
            ("helper", None, EdgeKind::Call, Some("start")),
        ],
    );
    let imports: Vec<&str> = fx.imports.iter().map(|i| i.raw_path.as_str()).collect();
    assert!(imports.contains(&"./store"), "{imports:?}");
    assert!(imports.contains(&"./legacy"), "{imports:?}");
    let rels: Vec<(&str, &str, RelationKind)> =
        fx.type_relations.iter().map(|r| (r.source_type.as_str(), r.target_type.as_str(), r.kind)).collect();
    assert!(rels.contains(&("Stream", "Readable", RelationKind::Extends)), "{rels:?}");
    assert!(rels.contains(&("Engine", "BaseEngine", RelationKind::Extends)), "{rels:?}");
    assert!(rels.contains(&("Engine", "Stream", RelationKind::Implements)), "{rels:?}");
    assert!(rels.contains(&("Engine", "Store", RelationKind::Composes)), "{rels:?}");
    assert!(rels.contains(&("Engine", "Item", RelationKind::Aggregates)), "{rels:?}");

    let js = "class Child extends Parent { work() { helper(); } }\n";
    let jfx = run(LanguageId::JavaScript, js);
    expect_symbols(
        &jfx,
        &[("Child", Class, Internal, false, None), ("Child.work", Method, Public, false, Some("Child"))],
    );
    assert!(
        jfx.type_relations
            .iter()
            .any(|r| r.source_type == "Child" && r.target_type == "Parent" && r.kind == RelationKind::Extends)
    );
}

#[test]
fn bash_extraction() {
    let sh = "\
#!/usr/bin/env bash
source ./lib/common.sh
. \"./env.sh\"

readonly VERSION=1
PORT=8080

setup() {
    init_db
    echo done
}

function run_all {
    setup
}
";
    let fx = run(LanguageId::Bash, sh);
    expect_symbols(
        &fx,
        &[
            ("VERSION", Constant, Public, false, None),
            ("PORT", Variable, Public, false, None),
            ("setup", Function, Public, false, None),
            ("run_all", Function, Public, false, None),
        ],
    );
    let imports: Vec<&str> = fx.imports.iter().map(|i| i.raw_path.as_str()).collect();
    assert_eq!(imports, vec!["./lib/common.sh", "./env.sh"]);
    expect_calls(
        &fx,
        &[("init_db", None, EdgeKind::Call, Some("setup")), ("setup", None, EdgeKind::Call, Some("run_all"))],
    );
    assert!(!fx.calls.iter().any(|c| c.callee == "echo"));
}

#[test]
fn type_relations_across_rust_cpp_java_and_go() {
    let rs = "\
trait Base {}
trait Sub: Base {}
struct Engine {
    core: Box<Core>,
    pool: Arc<Pool>,
    name: String,
}
impl Sub for Engine {}
";
    let rfx = run(LanguageId::Rust, rs);
    let rrels: Vec<(&str, &str, RelationKind)> =
        rfx.type_relations.iter().map(|r| (r.source_type.as_str(), r.target_type.as_str(), r.kind)).collect();
    assert!(rrels.contains(&("Sub", "Base", RelationKind::Extends)), "{rrels:?}");
    assert!(rrels.contains(&("Engine", "Sub", RelationKind::Implements)), "{rrels:?}");
    assert!(rrels.contains(&("Engine", "Core", RelationKind::Composes)), "{rrels:?}");
    assert!(rrels.contains(&("Engine", "Pool", RelationKind::Aggregates)), "{rrels:?}");
    assert!(!rrels.iter().any(|r| r.1 == "String"), "{rrels:?}");

    let cpp = "\
class Base {};
class Derived : public Base {
    Core core;
    Node *next;
    std::shared_ptr<Cache> cache;
    int count;
};
";
    let cfx = run(LanguageId::Cpp, cpp);
    let crels: Vec<(&str, &str, RelationKind)> =
        cfx.type_relations.iter().map(|r| (r.source_type.as_str(), r.target_type.as_str(), r.kind)).collect();
    assert!(crels.contains(&("Derived", "Base", RelationKind::Extends)), "{crels:?}");
    assert!(crels.contains(&("Derived", "Core", RelationKind::Composes)), "{crels:?}");
    assert!(crels.contains(&("Derived", "Node", RelationKind::Aggregates)), "{crels:?}");
    assert!(crels.contains(&("Derived", "Cache", RelationKind::Aggregates)), "{crels:?}");

    let java = "\
interface A {}
interface B extends A {}
class Svc extends BaseSvc implements B {
    private Repo repo;
    private List<Task> tasks;
}
";
    let jfx = run(LanguageId::Java, java);
    let jrels: Vec<(&str, &str, RelationKind)> =
        jfx.type_relations.iter().map(|r| (r.source_type.as_str(), r.target_type.as_str(), r.kind)).collect();
    assert!(jrels.contains(&("B", "A", RelationKind::Extends)), "{jrels:?}");
    assert!(jrels.contains(&("Svc", "BaseSvc", RelationKind::Extends)), "{jrels:?}");
    assert!(jrels.contains(&("Svc", "B", RelationKind::Implements)), "{jrels:?}");
    assert!(jrels.contains(&("Svc", "Repo", RelationKind::Composes)), "{jrels:?}");
    assert!(jrels.contains(&("Svc", "Task", RelationKind::Aggregates)), "{jrels:?}");

    let go = "\
package p
type Reader interface { Read() }
type ReadCloser interface { Reader; Close() }
type Server struct {
    Base
    store Store
    peers []*Peer
}
";
    let gfx = run(LanguageId::Go, go);
    let grels: Vec<(&str, &str, RelationKind)> =
        gfx.type_relations.iter().map(|r| (r.source_type.as_str(), r.target_type.as_str(), r.kind)).collect();
    assert!(grels.contains(&("ReadCloser", "Reader", RelationKind::Extends)), "{grels:?}");
    assert!(grels.contains(&("Server", "Base", RelationKind::Composes)), "{grels:?}");
    assert!(grels.contains(&("Server", "Store", RelationKind::Composes)), "{grels:?}");
    assert!(grels.contains(&("Server", "Peer", RelationKind::Aggregates)), "{grels:?}");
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
        (LanguageId::Rust, "fn broken( { struct } impl for {{{ }}}\nmod x { pub(crate fn y() -> { ) }\nuse a::{b, ;\n"),
        (LanguageId::C, "int f( {\n}\nstruct s { int x } typedef ;\n#define\nSYSCALL_DEFINE3(open, int;\n"),
        (LanguageId::Cpp, "namespace { class A : public { void f() const = ; };\ntemplate <typename> struct ;\n"),
        (LanguageId::Java, "class A { void f( { int x = ; } interface { enum E { A, B( } record R( }\n"),
        (LanguageId::Go, "package p\nfunc (s *) M( {\n}\ntype T struct { a, b }\nimport ( \"x\" y )\nvar = 1\n"),
        (LanguageId::Python, "def broken(:\n    class Bad(:\n        x = [1,\nfrom import\n"),
        (LanguageId::TypeScript, "interface Bad { x: ; }\nclass Bad2 extends { m(a: ) {} }\nimport { from ;\n"),
        (LanguageId::Tsx, "export interface Bad { x: ; }\nclass Bad2 extends { render() { return <div a= />; } }\n"),
        (
            LanguageId::JavaScript,
            "function broken(a, ) { const x = ; }\nclass Bad extends { m( ) {} }\nimport { from ;\n",
        ),
        (LanguageId::Bash, "broken() { if then fi; }\nfor in ; do done\n"),
    ];
    let tails = [
        "fn ok() {}\n",
        "static DEFINE_PER_CPU(int);\nint ok(void) { return 0; }\n",
        "Foo::~ () {}\n}\nint ok() { return 0; }\n",
        "class Ok { void ok() {} }\n",
        "func ok() {}\n",
        "\ndef ok():\n    return 1\n",
        "\nfunction ok(): number { return 1; }\n",
        "\nexport function ok() { return <div />; }\n",
        "\nfunction ok() { return 1; }\n",
        "\nok() { echo hi; }\n",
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
        let (src, expect_calls) = match lang {
            LanguageId::Rust => {
                (format!("fn f() {{{}{}}}\nfn after() {{}}\n", "{ g(); ".repeat(DEPTH), "}".repeat(DEPTH)), Some(DEPTH))
            }
            LanguageId::Java => (
                format!(
                    "class A {{ void f() {{{}{}}} void after() {{}} }}\n",
                    "{ g(); ".repeat(DEPTH),
                    "}".repeat(DEPTH)
                ),
                Some(DEPTH),
            ),
            LanguageId::Go => (
                format!(
                    "package p\nfunc f() {{{}{}}}\nfunc after() {{}}\n",
                    "{ g(); ".repeat(DEPTH),
                    "}".repeat(DEPTH)
                ),
                Some(DEPTH),
            ),
            LanguageId::Python => (
                format!("def f():\n    x = {}g(){}\ndef after():\n    pass\n", "(".repeat(DEPTH), ")".repeat(DEPTH)),
                Some(1),
            ),
            LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript => (
                format!("function f() {{{}{}}}\nfunction after() {{}}\n", "{ g(); ".repeat(DEPTH), "}".repeat(DEPTH)),
                Some(DEPTH),
            ),
            LanguageId::Bash => {
                (format!("f() {{{}{}}}\nafter() {{ echo ok; }}\n", "{ g; ".repeat(DEPTH), "} ".repeat(DEPTH)), None)
            }
            _ => (
                format!("void f(void) {{{}{}}}\nvoid after(void) {{}}\n", "{ g(); ".repeat(DEPTH), "}".repeat(DEPTH)),
                Some(DEPTH),
            ),
        };
        let fx = run(lang, &src);
        assert!(fx.symbols.iter().any(|s| s.name == "after"), "{}", lang.name());
        if let Some(n) = expect_calls {
            assert_eq!(fx.calls.len(), n, "{}", lang.name());
        }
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
        "def",
        "function",
        "export",
        "extends",
        "implements",
        "source",
        "<div>",
        "</div>",
        "=>",
        "pass",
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
    // A quadratic slip takes many seconds; the slack absorbs debug builds on busy machines
    // and coverage instrumentation.
    let limit = Duration::from_secs(if cfg!(coverage) {
        6
    } else if cfg!(debug_assertions) {
        3
    } else {
        1
    });
    assert!(elapsed < limit, "took {elapsed:?}");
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

#[test]
fn bash_nested_command_substitution_and_source_stay_linear_and_bounded() {
    let rules = crate::model::default_macro_rules();
    let opts = ExtractOptions { macro_rules: &rules };
    let limit = if cfg!(debug_assertions) { Duration::from_secs(3) } else { Duration::from_millis(500) };

    // Nested `source "$(source "$(...)")"` must not allocate quadratic import strings.
    let n = 2_000;
    let src_nested = format!("{}./lib.sh{}", "source \"$(".repeat(n), ")\"".repeat(n));
    if let Some(tree) = crate::syntax::languages::parse_deadline(
        LanguageId::Bash,
        src_nested.as_bytes(),
        Instant::now() + Duration::from_secs(5),
        None,
    ) {
        let t0 = Instant::now();
        let fx = extract(LanguageId::Bash, &tree, src_nested.as_bytes(), &opts);
        let dt = t0.elapsed();
        let import_bytes: usize = fx.imports.iter().map(|i| i.raw_path.len()).sum();
        assert!(dt < limit, "Bash nested source took {dt:?}");
        assert!(import_bytes < 64 * 1024, "Bash import bytes unbounded: {import_bytes}");
    }

    // Nested `$(...x...)` command_name must stay linear.
    let n2 = 4_000;
    let sub_nested = format!("{}x{}", "$(".repeat(n2), ")".repeat(n2));
    if let Some(tree) = crate::syntax::languages::parse_deadline(
        LanguageId::Bash,
        sub_nested.as_bytes(),
        Instant::now() + Duration::from_secs(5),
        None,
    ) {
        let t0 = Instant::now();
        let _ = extract(LanguageId::Bash, &tree, sub_nested.as_bytes(), &opts);
        let dt = t0.elapsed();
        assert!(dt < limit, "Bash nested command substitution took {dt:?}");
    }
}

#[test]
fn tsx_extracts_components_classes_interfaces_relations_calls_and_imports() {
    let src = r#"
import React, { useState } from 'react';
import { ApiClient } from './api';

export interface PanelProps {
    client: ApiClient;
    title: string;
}

export class BasePanel {}

export class CodePanel extends BasePanel {
    client: ApiClient | null = null;
    renderHeader(): void {
        formatTitle(this.client);
    }
}

export function AppView(props: PanelProps) {
    const [open, setOpen] = useState(false);
    return <CodePanel title={props.title} />;
}
"#;
    let fx = run(LanguageId::Tsx, src);
    expect_symbols(
        &fx,
        &[
            ("PanelProps", Interface, Public, false, None),
            ("BasePanel", Class, Public, false, None),
            ("CodePanel", Class, Public, false, None),
            ("CodePanel.renderHeader", Method, Public, false, Some("CodePanel")),
            ("AppView", Function, Public, false, None),
        ],
    );
    expect_calls(
        &fx,
        &[("formatTitle", None, CALL, Some("CodePanel.renderHeader")), ("useState", None, CALL, Some("AppView"))],
    );
    assert!(fx.imports.iter().any(|i| i.raw_path == "./api"));
    let rels: Vec<(&str, &str, RelationKind)> =
        fx.type_relations.iter().map(|r| (r.source_type.as_str(), r.target_type.as_str(), r.kind)).collect();
    assert!(rels.contains(&("CodePanel", "BasePanel", RelationKind::Extends)), "{rels:?}");
    assert!(rels.contains(&("CodePanel", "ApiClient", RelationKind::Aggregates)), "{rels:?}");
}

#[test]
fn unwrap_type_targets_covers_wrappers_pointers_unions_maps_slices_and_caps() {
    use RelationKind::{Aggregates, Composes};

    // Owning wrappers stay Composes; aggregating wrappers/pointers/unions/channels become Aggregates.
    assert_eq!(unwrap_type_targets("Box<Engine>", false), vec![("Engine".into(), None, Composes)]);
    assert_eq!(
        unwrap_type_targets("std::sync::Arc<pkg::Worker>", false),
        vec![("Worker".into(), Some("pkg".into()), Aggregates)]
    );
    assert_eq!(unwrap_type_targets("&'static mut Engine", false), vec![("Engine".into(), None, Aggregates)]);
    assert_eq!(unwrap_type_targets("const struct Node *", false), vec![("Node".into(), None, Aggregates)]);
    assert_eq!(unwrap_type_targets("Node const*", false), vec![("Node".into(), None, Aggregates)]);
    assert_eq!(unwrap_type_targets("readonly Item[]", false), vec![("Item".into(), None, Aggregates)]);
    assert_eq!(unwrap_type_targets("Item?", false), vec![("Item".into(), None, Aggregates)]);
    assert_eq!(unwrap_type_targets("<-chan Event", false), vec![("Event".into(), None, Aggregates)]);
    assert_eq!(unwrap_type_targets("[4]Slot", false), vec![("Slot".into(), None, Composes)]);
    assert_eq!(unwrap_type_targets("[Slot; 4]", false), vec![("Slot".into(), None, Aggregates)]);
    assert_eq!(unwrap_type_targets("MyContainer<Item>", false), vec![("MyContainer".into(), None, Composes)]);

    let map = unwrap_type_targets("map[KeyType]*ValType", false);
    assert!(map.contains(&("KeyType".into(), None, Aggregates)), "{map:?}");
    assert!(map.contains(&("ValType".into(), None, Aggregates)), "{map:?}");

    let union = unwrap_type_targets("(Alpha | Beta, Gamma)", false);
    for name in ["Alpha", "Beta", "Gamma"] {
        assert!(union.iter().any(|(t, _, _)| t == name), "missing {name} in {union:?}");
    }

    // Noise types and single-letter generic parameters are filtered out.
    assert!(unwrap_type_targets("Option<T>", false).is_empty());
    assert!(unwrap_type_targets("Vec<u32>", false).is_empty());

    // Bounded at 8 targets and depth 12, and oversized multi-byte input does not panic.
    let many = (0..20).map(|i| format!("Type{i}")).collect::<Vec<_>>().join(" | ");
    assert_eq!(unwrap_type_targets(&many, false).len(), 8);
    let deep = format!("{}Leaf{}", "Box<".repeat(15), ">".repeat(15));
    assert!(unwrap_type_targets(&deep, false).is_empty());
    let huge = format!("{}é", " ".repeat(MAX_SCAN - 1));
    assert!(unwrap_type_targets(&huge, false).is_empty());
}
