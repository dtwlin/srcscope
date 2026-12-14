use tree_sitter::Node;

use super::{Ctx, Flow, MAX_FILE_CALLS, MAX_FILE_SYMBOLS, MAX_NAME, Walker};
use crate::model::{EdgeKind, SymbolKind, Visibility};

impl<'a, 't> Walker<'a, 't> {
    // ----- Bash -----------------------------------------------------------------------

    pub(super) fn visit_bash(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let ctx = self.scopes[scope].ctx;
        match node.kind() {
            "function_definition" => {
                let Some(mut sym) = self.named(scope, SymbolKind::Function, node) else {
                    return Flow::Descend;
                };
                sym.visibility = Visibility::Public;
                self.enter_function(scope, sym)
            }
            "variable_assignment" if ctx == Ctx::File => {
                if let Some(name) = node.child_by_field_name("name") {
                    let text = self.name_text(name);
                    if !text.is_empty() {
                        let sig = self.signature(node.start_byte(), node.end_byte());
                        let mut sym =
                            self.symbol_with_sig(scope, SymbolKind::Variable, text, name.start_position(), node, sig);
                        sym.visibility = Visibility::Public;
                        self.push(sym);
                    }
                }
                Flow::Skip
            }
            "declaration_command" if ctx == Ctx::File => self.bash_declaration(node, scope),
            "command" => {
                self.bash_command(node, scope);
                Flow::Descend
            }
            _ => Flow::Descend,
        }
    }

    fn bash_declaration(&mut self, node: Node<'t>, scope: usize) -> Flow<'t> {
        let head = self.signature(node.start_byte(), node.end_byte());
        let first_word = head.split_whitespace().next().unwrap_or("");
        let kind = if first_word == "readonly" { SymbolKind::Constant } else { SymbolKind::Variable };
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
                break;
            }
            let name_node = match child.kind() {
                "variable_assignment" => child.child_by_field_name("name"),
                "variable_name" => Some(child),
                _ => None,
            };
            let Some(name_node) = name_node else { continue };
            let name = self.name_text(name_node);
            if name.is_empty() {
                continue;
            }
            let sig = self.signature(node.start_byte(), node.end_byte());
            let mut sym = self.symbol_with_sig(scope, kind, name, name_node.start_position(), node, sig);
            sym.visibility = Visibility::Public;
            self.push(sym);
        }
        Flow::Skip
    }

    fn bash_command(&mut self, node: Node<'t>, scope: usize) {
        let Some(cmd_name) = node.child_by_field_name("name") else {
            return;
        };
        // Guard against nested `$(...)` command substitutions where `command_name` spans the
        // entire remaining subtree (prevents O(N^2) CPU / multi-GiB memory blowups).
        if cmd_name.end_byte().saturating_sub(cmd_name.start_byte()) > MAX_NAME {
            return;
        }
        let raw = self.text(cmd_name);
        let name = raw.trim();
        if name.is_empty() {
            return;
        }
        if matches!(name, "source" | ".") {
            let mut cursor = node.walk();
            for arg in node.children_by_field_name("argument", &mut cursor) {
                if arg.end_byte().saturating_sub(arg.start_byte()) > MAX_NAME {
                    break;
                }
                let s = self.text(arg);
                let s = s.trim().trim_matches(|c| c == '"' || c == '\'');
                if !s.is_empty() && !s.starts_with('-') && !s.contains('$') {
                    self.import(s.to_string(), None, node, false);
                    break;
                }
            }
            return;
        }
        if self.out.calls.len() >= MAX_FILE_CALLS || is_bash_noise_cmd(name) {
            return;
        }
        if !name.contains('$') && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')) {
            self.call_named(scope, name.to_string(), None, cmd_name.start_position(), EdgeKind::Call);
        }
    }
}

fn is_bash_noise_cmd(name: &str) -> bool {
    matches!(
        name,
        "[" | "[["
            | ":"
            | "true"
            | "false"
            | "return"
            | "exit"
            | "local"
            | "export"
            | "readonly"
            | "declare"
            | "typeset"
            | "unset"
            | "shift"
            | "eval"
            | "exec"
            | "set"
            | "shopt"
            | "break"
            | "continue"
            | "echo"
            | "printf"
            | "test"
            | "cd"
    )
}
