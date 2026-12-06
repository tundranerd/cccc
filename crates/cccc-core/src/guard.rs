//! Keeps pathologically nested input from overflowing the stack.
//!
//! Every adapter's parser, lowering and the scoring [`engine`] recurse once per
//! nesting level, and a stack overflow aborts the whole process — one hostile
//! or generated file would take a multi-file run down with it. [`analyze`]
//! closes that off:
//!
//! * Source whose bracket nesting exceeds [`MAX_NESTING_DEPTH`] is refused
//!   before parsing and reported as a parse error. Brackets let input nest one
//!   level per byte, which no fixed stack can keep up with.
//! * The same limit caps how deeply the resulting [`FunctionReport`]s nest.
//!   Keyword-delimited functions (`lambda:`, `Sub()`, `def`) can nest past it
//!   without a single bracket, and the report outlives the large stack: the
//!   CLI serializes, caches and drops it on ordinary threads.
//! * Everything else runs with at least [`STACK_SIZE`] of stack, sized so the
//!   hungriest adapter (Rust, ~8 KiB per level) clears that depth with a wide
//!   margin, and long `else if` / operator chains — which nest the AST without
//!   nesting brackets — get the same headroom. A thread with less left gets a
//!   fresh stack for the call; one spawned with enough (as the CLI's are) runs
//!   it in place, sparing a map/unmap per file. Either way it is reserved, not
//!   committed: only the pages a file actually touches are backed by memory.

use std::path::Path;

use crate::annotations;
use crate::engine;
use crate::ir::Node;
use crate::report::{FileReport, FunctionReport};

/// Deepest `()`/`[]`/`{}` nesting [`analyze`] accepts. Hand-written code stays
/// far below this; only generated or adversarial input gets near it.
pub const MAX_NESTING_DEPTH: usize = 1000;

/// Stack [`analyze`] guarantees the adapter. Threads that call it for many
/// files should be spawned with this much plus their own needs, so it never
/// has to switch stacks.
pub const STACK_SIZE: usize = 256 << 20;

/// Everything [`analyze`] needs for one file.
///
/// A single struct rather than a positional signature, so the call can grow a
/// parameter without breaking every adapter: a new knob is added here and read
/// with `let Some(..)` inside [`analyze`], while existing callers keep their
/// `..Default::default()` (or leave the field `None`).
///
/// `to_ir` is the per-language lowering step. It is a generic parameter rather
/// than a field of `dyn FnOnce` so no adapter pays for a box per file.
pub struct AnalysisParams<'a> {
    pub path: &'a Path,
    pub source: &'a str,
    /// Lowering step for this file's language, set by
    /// [`AnalysisParams::with_ir`]. [`analyze`] requires it: every file is
    /// lowered by exactly one language.
    pub ir: Option<IrFn>,
    /// How this language writes comments, so a `cccc:` directive can be found
    /// in them. `None` falls back to the file extension; an adapter that knows
    /// its own syntax sets it with [`AnalysisParams::with_style`], so a file
    /// reached through `--ext` keeps its directives.
    pub style: Option<&'a annotations::CommentStyle>,
}

/// The lowering step an adapter hands to [`analyze`]: source in, module-level IR
/// plus any parser-error strings out.
///
/// Boxed so an adapter may pass a plain `fn` or a closure that carries per-dialect
/// context (the Lisp family forwards a preset and two dispatch `fn`s). Boxed
/// rather than `&dyn` because `&mut AnalysisParams` is invariant in its lifetime:
/// a method storing a borrow into it would demand a borrow that outlives every
/// caller, which no local can satisfy.
pub type IrFn = Box<dyn Fn(&Path, &str) -> (Vec<Node>, Vec<String>)>;

impl<'a> AnalysisParams<'a> {
    /// Params for one file. The adapter adds its lowering step with
    /// [`AnalysisParams::with_ir`] and, ideally, its comment style with
    /// [`AnalysisParams::with_style`].
    pub fn new(path: &'a Path, source: &'a str) -> Self {
        Self {
            path,
            source,
            ir: None,
            style: None,
        }
    }

    /// Replace the lowering step, boxing it for the caller.
    ///
    /// Takes any `Fn` — a plain `fn` or a closure carrying per-dialect context —
    /// so a caller never writes `Box::new` itself.
    pub fn with_ir<F>(&mut self, ir: F) -> &mut Self
    where
        F: for<'p, 's> Fn(&'p Path, &'s str) -> (Vec<Node>, Vec<String>) + 'static,
    {
        self.ir = Some(Box::new(ir));
        self
    }

    /// Set the language's own comment style.
    pub fn with_style(&mut self, style: &'a annotations::CommentStyle) -> &mut Self {
        self.style = Some(style);
        self
    }
}

/// Analyze one file, scoring its IR and applying its `cccc:` annotations.
///
/// Refuses over-deep input and runs on a stack big enough for anything that
/// passes, so a hostile or generated file cannot abort a multi-file run. This is
/// also where source annotations ([`crate::annotations`]) are applied:
/// `cccc:exclude-file` skips the file outright, `cccc:exclude` strips the named
/// functions from the IR *before* the engine scores it (the file total must not
/// keep counting them), and the `max-*` ceilings are attached to the report.
pub fn analyze(params: &mut AnalysisParams<'_>) -> FileReport {
    let AnalysisParams {
        path,
        source,
        style,
        ir,
    } = params;

    // Validate the params before anything else: a missing lowering step is a
    // caller mistake, so abort here rather than after reading the source,
    // resolving a comment style, or entering the large-stack closure.
    let label = path.display().to_string();
    let Some(to_ir) = ir.as_deref() else {
        return skipped(
            &label,
            "no lowering step supplied: call AnalysisParams::with_ir",
        );
    };

    // The optional knobs are read here, so adding one never changes the
    // signature above.
    let inferred;
    let style = match style {
        Some(style) => style,
        None => {
            inferred = style_for_extension(path);
            &inferred
        }
    };

    if let Some(line) = too_deep_at(source) {
        return refused(&label, &format!("line {line}: "));
    }

    let mut directives = annotations::scan(source, style);
    if directives.exclude_file {
        let mut warnings = std::mem::take(&mut directives.warnings);
        if directives.has_other_directives() {
            warnings.push("`cccc:exclude-file` makes the file's other directives moot".to_string());
        }
        return annotations::excluded_report(&label, warnings);
    }

    stacker::maybe_grow(STACK_SIZE, STACK_SIZE, || {
        let (mut nodes, parse_errors) = to_ir(path, source);
        let targets = directives.resolve(&nodes);
        annotations::strip_excluded(&mut nodes, &targets.excluded);
        let mut report = engine::analyze(&label, &nodes, parse_errors);
        annotations::apply_limits(&mut report.functions, &targets.limits);
        report.warnings.extend(directives.warnings);
        report.warnings.extend(targets.warnings);
        if function_depth(&report.functions) > MAX_NESTING_DEPTH {
            // Dropped here, on the large stack, like the IR above.
            return refused(&label, "functions ");
        }
        report
    })
}

/// The extension→comment-style table the extension fallback uses.
///
/// An adapter that passes its own [`annotations::CommentStyle`] never consults
/// this, so a language added that way needs no core change.
fn style_for_extension(path: &Path) -> annotations::CommentStyle {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        // `#` to end of line.
        Some("py" | "pyi" | "rb" | "sh" | "bash" | "bats" | "pl" | "pm" | "t") => {
            annotations::CommentStyle::HASH
        }
        // Lisp family.
        Some(
            "scm" | "ss" | "sld" | "rkt" | "rktl" | "rktd" | "clj" | "cljs" | "cljc" | "lisp"
            | "lsp" | "cl" | "el",
        ) => annotations::CommentStyle::SEMICOLON,
        // PHP also accepts `#`.
        Some("php") => annotations::CommentStyle {
            line: &["//", "#"],
            block: Some(("/*", "*/")),
        },
        // VB.NET: `'` to end of line, no block comment.
        Some("vb") => annotations::CommentStyle {
            line: &["'", "\u{2018}", "\u{2019}"],
            block: None,
        },
        // C family (and anything unrecognized).
        _ => annotations::CommentStyle::C,
    }
}

fn refused(label: &str, site: &str) -> FileReport {
    let msg = format!("{site}nested deeper than {MAX_NESTING_DEPTH} levels; file skipped");
    engine::analyze(label, &[], vec![msg])
}

/// A file skipped over a caller mistake, reported the same way as a refused
/// file: as a parse error on an empty report, so one bad call cannot panic a
/// multi-file run.
fn skipped(label: &str, reason: &str) -> FileReport {
    engine::analyze(label, &[], vec![reason.to_string()])
}

/// How many levels deep `functions` nest (0 for none), walked with an explicit
/// stack so the depth check cannot itself overflow.
fn function_depth(functions: &[FunctionReport]) -> usize {
    let mut max = 0;
    let mut pending: Vec<(&FunctionReport, usize)> = functions.iter().map(|f| (f, 1)).collect();
    while let Some((f, depth)) = pending.pop() {
        max = max.max(depth);
        pending.extend(f.children.iter().map(|c| (c, depth + 1)));
    }
    max
}

/// The 1-based line where bracket nesting first exceeds [`MAX_NESTING_DEPTH`],
/// if it does. The count is lexically blind — brackets inside strings and
/// comments count too — which can only over-estimate drift-free code by the
/// unbalanced brackets its literals carry, far short of the limit in practice.
/// A stray closer saturates at zero rather than going negative.
fn too_deep_at(source: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut line = 1;
    for b in source.bytes() {
        match b {
            b'(' | b'[' | b'{' => {
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return Some(line);
                }
            }
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'\n' => line += 1,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nested(depth: usize) -> String {
        "(".repeat(depth) + &")".repeat(depth)
    }

    #[test]
    fn depth_at_the_limit_is_accepted() {
        assert_eq!(too_deep_at(&nested(MAX_NESTING_DEPTH)), None);
    }

    #[test]
    fn depth_past_the_limit_is_reported_with_its_line() {
        let src = format!("a\n\n{}", nested(MAX_NESTING_DEPTH + 1));
        assert_eq!(too_deep_at(&src), Some(3));
    }

    #[test]
    fn mixed_bracket_kinds_share_one_depth() {
        let src = "([{".repeat(MAX_NESTING_DEPTH / 3 + 1);
        assert!(too_deep_at(&src).is_some());
    }

    #[test]
    fn stray_closers_do_not_bank_depth() {
        let src = ")".repeat(MAX_NESTING_DEPTH) + &nested(MAX_NESTING_DEPTH);
        assert_eq!(too_deep_at(&src), None);
    }

    /// `style: None` resolves from the extension; `with_style` overrides it.
    /// This is the knob that lets an adapter bypass the table.
    #[test]
    fn supplied_style_beats_the_extension_fallback() {
        // A Python file whose directive uses `#`. Reached as `t.ts` the
        // extension table would say C style and miss it.
        let src = "# cccc:exclude\ndef f():\n    pass\n";
        let inferred = analyze(
            AnalysisParams::new(Path::new("t.ts"), src).with_ir(|_, _| (Vec::new(), Vec::new())),
        );
        assert!(
            inferred.functions.is_empty(),
            "no functions lowered, so nothing to exclude — trivially empty"
        );

        // The same source lowered with a `def` node, extension still `.ts`:
        // the C-style fallback does not see the `#` directive, so `f` survives.
        fn lower(_: &Path, _: &str) -> (Vec<Node>, Vec<String>) {
            (
                vec![Node::Function {
                    name: "f".into(),
                    kind: "function".into(),
                    line: 2,
                    body: Vec::new(),
                }],
                Vec::new(),
            )
        }
        let by_extension = analyze(AnalysisParams::new(Path::new("t.ts"), src).with_ir(lower));
        assert_eq!(
            by_extension.functions.len(),
            1,
            "fallback missed the directive"
        );

        // Passing the real style for the language finds it and drops `f`.
        let with_style = analyze(
            AnalysisParams::new(Path::new("t.ts"), src)
                .with_ir(lower)
                .with_style(&annotations::CommentStyle::HASH),
        );
        assert!(with_style.functions.is_empty(), "supplied style honored");
    }

    /// `IrFn` that must never run: the nesting check rejects the input first.
    fn refuse(_: &Path, _: &str) -> (Vec<Node>, Vec<String>) {
        unreachable!("over-deep input must be refused before lowering")
    }

    /// A caller that forgot `with_ir` gets a reported skip, not a panic: one
    /// bad call must not abort a multi-file run.
    #[test]
    fn missing_ir_is_reported_not_panicked() {
        let report = analyze(&mut AnalysisParams::new(Path::new("t.rs"), "fn f() {}"));
        assert!(report.functions.is_empty());
        assert_eq!(report.parse_errors.len(), 1);
        assert!(report.parse_errors[0].contains("no lowering step"));
    }

    #[test]
    fn too_deep_input_never_reaches_the_adapter() {
        let report = analyze(
            AnalysisParams::new(Path::new("deep.x"), &nested(MAX_NESTING_DEPTH + 1))
                .with_ir(refuse),
        );
        assert_eq!(report.path, "deep.x");
        assert!(report.functions.is_empty());
        assert_eq!(report.parse_errors.len(), 1);
        assert!(report.parse_errors[0].starts_with("line 1: nested deeper than"));
    }

    fn chain(depth: usize) -> FunctionReport {
        let mut f = FunctionReport {
            name: "f".into(),
            kind: "function".into(),
            line: 1,
            cognitive: 0,
            cyclomatic: 1,
            limits: Default::default(),
            children: Vec::new(),
        };
        for _ in 1..depth {
            f = FunctionReport {
                children: vec![f.clone()],
                ..f
            };
        }
        f
    }

    #[test]
    fn function_depth_counts_the_deepest_branch() {
        assert_eq!(function_depth(&[]), 0);
        assert_eq!(function_depth(&[chain(1), chain(3), chain(2)]), 3);
    }

    #[test]
    fn functions_nested_past_the_limit_are_refused() {
        // Keyword-delimited nesting: no brackets for the source check to see.
        // A `fn` pointer cannot capture `depth`, so the two depths the test
        // needs are named explicitly.
        fn nest_to(depth: usize) -> (Vec<Node>, Vec<String>) {
            let mut node = Node::Function {
                name: "f".into(),
                kind: "function".into(),
                line: 1,
                body: Vec::new(),
            };
            for _ in 1..depth {
                node = Node::Function {
                    name: "f".into(),
                    kind: "function".into(),
                    line: 1,
                    body: vec![node],
                };
            }
            (vec![node], Vec::new())
        }
        fn nest_at_limit(_: &Path, _: &str) -> (Vec<Node>, Vec<String>) {
            nest_to(MAX_NESTING_DEPTH)
        }
        fn nest_past_limit(_: &Path, _: &str) -> (Vec<Node>, Vec<String>) {
            nest_to(MAX_NESTING_DEPTH + 1)
        }
        let ok = analyze(AnalysisParams::new(Path::new("ok.x"), "").with_ir(nest_at_limit));
        assert!(ok.parse_errors.is_empty());
        assert_eq!(function_depth(&ok.functions), MAX_NESTING_DEPTH);

        let deep = analyze(AnalysisParams::new(Path::new("deep.x"), "").with_ir(nest_past_limit));
        assert!(deep.functions.is_empty());
        assert_eq!(deep.parse_errors.len(), 1);
        assert!(deep.parse_errors[0].starts_with("functions nested deeper than"));
    }

    #[test]
    fn adapter_runs_on_the_large_stack() {
        // Recursion far past what a default 2 MiB thread stack holds.
        fn burn(n: usize) -> usize {
            let pad = std::hint::black_box([0u8; 1024]);
            if n == 0 {
                pad[0] as usize
            } else {
                burn(n - 1) + pad[n % 1024] as usize
            }
        }
        let report = analyze(AnalysisParams::new(Path::new("ok.x"), "").with_ir(|_, _| {
            std::hint::black_box(burn(64 * 1024));
            (Vec::new(), Vec::new())
        }));
        assert!(report.parse_errors.is_empty());
    }
}
