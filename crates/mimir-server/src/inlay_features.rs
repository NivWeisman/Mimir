//! Parameter-name inlay hints: resolve each call site in a viewport to its callee and label its arguments.
//!
//! Sync helpers, no locks: the `inlay_hint` handler in `backend.rs` gathers
//! the snapshots (tree, same-file index, workspace index, fresh slang AST)
//! and hands them to [`parameter_hints`].
//!
//! Routing per call site:
//!
//! * **Method calls** (`obj.m(…)`, `this.m(…)`, `super.m(…)`, `new(…)`):
//!   slang's reference map first — it resolves the method token to its
//!   declaration wherever it lives in the inheritance chain, including UVM
//!   bases the tree-sitter index never sees. Otherwise the tree-sitter
//!   resolver in [`crate::member_features::resolve_method_symbol`].
//! * **Functions / macros**: by name, same-file index first, then the
//!   workspace index.

use mimir_ast::MimirAst;
use mimir_core::Range as MRange;
use mimir_syntax::calls::{call_sites_in, CallKind, CallSite};
use mimir_syntax::inlay::hints_for;
use mimir_syntax::{MethodHintMode, Symbol, SyntaxTree};
use ropey::Rope;
use tower_lsp::lsp_types::InlayHint;
use tracing::debug;

use crate::ast_features;
use crate::lsp_convert::param_inlay_hint;
use crate::member_features::{resolve_method_symbol, synth_method_symbol, MethodResolution};
use crate::workspace_index::WorkspaceIndex;

/// Everything [`parameter_hints`] reads, snapshotted by the caller.
pub(crate) struct InlayContext<'a> {
    /// The document's parse tree.
    pub tree: &'a SyntaxTree,
    /// Rope over `tree.source()` (positions in the tree's own text).
    pub rope: &'a Rope,
    /// The document's own symbol index (same parse as `tree`).
    pub same_file_index: &'a [Symbol],
    /// Workspace-wide symbol index.
    pub workspace: &'a WorkspaceIndex,
    /// The slang AST, only when it is fresh for this document.
    pub ast: Option<&'a MimirAst>,
    /// The document's filesystem path, as slang keys its files.
    pub file_path: Option<&'a str>,
    /// Which method-call arguments get labels.
    pub mode: MethodHintMode,
}

/// Parameter-name hints for every call site inside `viewport`.
pub(crate) fn parameter_hints(ctx: &InlayContext<'_>, viewport: MRange) -> Vec<InlayHint> {
    let call_sites = call_sites_in(ctx.tree, ctx.rope, viewport);
    debug!(
        calls = call_sites.len(),
        "inlay_hint trace: scanning AST for call sites in viewport",
    );
    let mut hints: Vec<InlayHint> = Vec::new();
    for call in &call_sites {
        let Some(sym) = callee_symbol(ctx, call) else {
            continue;
        };
        hints.extend(hints_for(call, &sym, ctx.mode).into_iter().map(param_inlay_hint));
    }
    debug!(
        emitted = hints.len(),
        "inlay_hint trace: done — these are the hints the editor will show",
    );
    hints
}

/// The declaration whose parameters label `call`'s arguments, if any.
fn callee_symbol(ctx: &InlayContext<'_>, call: &CallSite) -> Option<Symbol> {
    match &call.kind {
        CallKind::Method { receiver_text, .. } => method_symbol(ctx, call, receiver_text),
        CallKind::Function | CallKind::Macro => named_symbol(ctx, call),
    }
}

/// Method-call routing. Four receiver shapes:
///   * `this.X(...)`  → resolve via enclosing class
///   * `super.X(...)` → resolve via enclosing class's `extends` chain
///   * `new(...)`     → resolve via LHS of the surrounding assignment
///     (receiver text is empty for `class_new` calls)
///   * `obj.X(...)`   → resolve via the AST-declared type of `obj`
fn method_symbol(ctx: &InlayContext<'_>, call: &CallSite, recv: &str) -> Option<Symbol> {
    // Slang-first: the reference map resolves the method name token to its
    // declaration regardless of where in the inheritance chain it lives.
    if let (Some(ast), Some(path)) = (ctx.ast, ctx.file_path) {
        let name_pos = mimir_ast::MimirPos {
            line: call.name_range.start.line,
            character: call.name_range.start.character,
        };
        if let Some(params) = ast_features::method_params_at(ast, path, name_pos) {
            let sym = synth_method_symbol(call, params);
            debug!(
                name = %call.name,
                receiver = recv,
                via = "slang-refmap",
                sym_params = sym.params.as_ref().map_or(0, Vec::len),
                call_args = call.args.len(),
                "inlay_hint trace: method resolved",
            );
            return Some(sym);
        }
    }

    match resolve_method_symbol(call, recv, ctx.tree, ctx.rope, ctx.same_file_index, ctx.workspace) {
        MethodResolution::Resolved(sym, source_label) => {
            debug!(
                name = %call.name,
                receiver = recv,
                via = source_label,
                sym_params = sym.params.as_ref().map_or(0, Vec::len),
                call_args = call.args.len(),
                "inlay_hint trace: method resolved",
            );
            Some(sym)
        }
        MethodResolution::NotResolved(reason) => {
            debug!(
                name = %call.name,
                receiver = recv,
                args = call.args.len(),
                line = call.name_range.start.line,
                col = call.name_range.start.character,
                reason,
                "inlay_hint trace: method NOT resolved — slang would help here",
            );
            None
        }
    }
}

/// Function / macro calls: same-file index first, then the workspace.
fn named_symbol(ctx: &InlayContext<'_>, call: &CallSite) -> Option<Symbol> {
    let same_file_hit = ctx.same_file_index.iter().find(|s| s.name == call.name);
    let workspace_hit = if same_file_hit.is_none() {
        ctx.workspace.lookup(&call.name).first().map(|e| &e.symbol)
    } else {
        None
    };
    let sym = same_file_hit.or(workspace_hit).cloned();
    debug!(
        name = %call.name,
        kind = if matches!(call.kind, CallKind::Macro) { "macro" } else { "function" },
        args = call.args.len(),
        line = call.name_range.start.line,
        col = call.name_range.start.character,
        same_file_hit = same_file_hit.is_some(),
        workspace_hit = workspace_hit.is_some(),
        resolved = sym.is_some(),
        slang_would_help = sym.is_none(),
        "inlay_hint trace: symbol lookup",
    );
    sym
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::Position as MPosition;
    use mimir_syntax::SyntaxParser;

    fn hints(src: &str, workspace: &WorkspaceIndex) -> Vec<String> {
        let tree = SyntaxParser::new().unwrap().parse(src, None).unwrap();
        let rope = Rope::from_str(tree.source());
        let index = mimir_syntax::symbols::index(&tree, &rope);
        let ctx = InlayContext {
            tree: &tree,
            rope: &rope,
            same_file_index: &index,
            workspace,
            ast: None,
            file_path: None,
            mode: MethodHintMode::default(),
        };
        let lines = src.lines().count() as u32;
        let all = MRange::new(MPosition::new(0, 0), MPosition::new(lines, 0));
        parameter_hints(&ctx, all)
            .into_iter()
            .map(|h| match h.label {
                tower_lsp::lsp_types::InlayHintLabel::String(s) => s,
                tower_lsp::lsp_types::InlayHintLabel::LabelParts(_) => String::new(),
            })
            .collect()
    }

    /// A same-file function call gets one label per argument.
    #[test]
    fn labels_same_file_function_arguments() {
        let src = "module m;\n  function int add(int a, int b); return a + b; endfunction\n  initial begin int x; x = add(1, 2); end\nendmodule\n";
        let labels = hints(src, &WorkspaceIndex::default());
        assert_eq!(labels.len(), 2, "{labels:?}");
        assert!(labels[0].starts_with('a') && labels[1].starts_with('b'), "{labels:?}");
    }

    /// A call to something no index knows yields no hints.
    #[test]
    fn unknown_callee_yields_nothing() {
        let src = "module m;\n  initial begin int x; x = mystery(1, 2); end\nendmodule\n";
        assert!(hints(src, &WorkspaceIndex::default()).is_empty());
    }
}
