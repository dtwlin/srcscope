//! srcscope: a read-only, keyboard-driven terminal source code explorer.
//!
//! This library target exists so the `srcscope` binary and its integration tests can share
//! code. It is not a supported API: modules, types, and functions may change or disappear
//! in any release without notice. Depend on the binary, not on this crate.

#[doc(hidden)]
pub mod ai;
#[doc(hidden)]
pub mod clipboard;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod editor;
#[doc(hidden)]
pub mod entry;
#[doc(hidden)]
pub mod eval;
#[doc(hidden)]
pub mod git;
#[doc(hidden)]
pub mod graph;
#[doc(hidden)]
pub mod index;
#[doc(hidden)]
pub mod intel;
#[doc(hidden)]
pub mod logging;
#[doc(hidden)]
pub mod lsp;
#[doc(hidden)]
pub mod model;
#[doc(hidden)]
pub mod nav;
#[doc(hidden)]
pub mod session;
#[doc(hidden)]
pub mod syntax;
#[doc(hidden)]
pub mod text;
#[doc(hidden)]
pub mod trust;
#[doc(hidden)]
pub mod tui;
#[doc(hidden)]
pub mod util;
#[doc(hidden)]
pub mod workspace;
