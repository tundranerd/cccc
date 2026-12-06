//! Source-level complexity annotations (`cccc:` directives in comments).
//!
//! A project-wide ceiling is right for most code and wrong for a file or a
//! function whose complexity is deliberate. Annotations let that be stated
//! where the code is:
//!
//! ```ignore
//! // cccc:max-cognitive=15, max-cyclomatic=10
//! fn reconcile(ledger: &Ledger) -> Outcome { … }
//!
//! // cccc:exclude
//! fn legacy_import(path: &Path) -> Outcome { … }
//! ```
//!
//! ```ignore
//! # cccc:exclude-file
//! ```
//!
//! ## Grammar
//!
//! The directive must be the **entire** comment body (leading/trailing space
//! allowed), so prose that mentions a directive never takes effect. One comment
//! may carry several directives separated by commas. The comment marker is the
//! language's own (`//`, `#`, `;`, `'`).
//!
//! ## Attachment
//!
//! `exclude` and `max-*` apply to the **next function-like unit** whose
//! declaration line follows the comment, skipping decorators, attributes and
//! intervening comments. A directive with no following function is reported as
//! a warning rather than silently ignored — a typo must not quietly disable a
//! gate.
//!
//! ## Where directives are applied
//!
//! `exclude` has to drop the function *before* the engine scores it: the file
//! total is the sum of module-level code and every function, so deleting a
//! [`FunctionReport`] afterwards would leave the total still counting it. This
//! module therefore resolves directive lines against the IR (`resolve`) and the
//! caller strips excluded `Node::Function`s before scoring. Ceilings are
//! attached to the report afterwards (`apply_limits`), which is why a cached run
//! keeps them without re-scanning comments.
//!
//! Scanning is line-anchored: a directive is recognized only when its comment
//! starts a line (after optional whitespace). That keeps the scan cheap and
//! keeps text inside string literals from being mistaken for a comment.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::ir::Node;
use crate::report::{FileReport, FunctionReport};

/// Every directive starts with this token, after the comment marker.
pub const PREFIX: &str = "cccc:";

/// Per-function ceilings granted by an annotation or a config override. An
/// absent metric means "keep the enclosing file's ceiling".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cognitive: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cyclomatic: Option<u32>,
}

impl Limits {
    /// True when neither ceiling is set, so callers can skip it entirely.
    pub fn is_empty(&self) -> bool {
        self.max_cognitive.is_none() && self.max_cyclomatic.is_none()
    }

    /// Merge `other` over `self`, keeping any metric `other` leaves unset.
    pub fn overlaid(self, other: Limits) -> Limits {
        Limits {
            max_cognitive: other.max_cognitive.or(self.max_cognitive),
            max_cyclomatic: other.max_cyclomatic.or(self.max_cyclomatic),
        }
    }
}

/// How a language spells comments. `line` lists the accepted markers; `block`
/// is the `(open, close)` pair for block comments, when the language has one.
pub struct CommentStyle {
    pub line: &'static [&'static str],
    pub block: Option<(&'static str, &'static str)>,
}

const SLASH: &CommentStyle = &CommentStyle {
    line: &["//"],
    block: Some(("/*", "*/")),
};
const SLASH_OR_HASH: &CommentStyle = &CommentStyle {
    line: &["//", "#"],
    block: Some(("/*", "*/")),
};
const HASH: &CommentStyle = &CommentStyle {
    line: &["#"],
    block: None,
};
const SEMICOLON: &CommentStyle = &CommentStyle {
    line: &[";"],
    block: None,
};
const APOSTROPHE: &CommentStyle = &CommentStyle {
    line: &["'"],
    block: None,
};

/// The comment style for a file, by extension. Extensions are grouped by the
/// comment syntax they share, not by adapter: two adapters with the same syntax
/// need only one entry here.
pub fn style_for_path(path: &std::path::Path) -> Option<&'static CommentStyle> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        // C-family: `//` and `/* */`.
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "h++" | "tpp" | "ipp" | "cs"
        | "csx" | "dart" | "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" | "go"
        | "java" | "kt" | "kts" | "scala" | "sc" | "swift" | "zig" | "rs" => SLASH,
        // PHP accepts both `//` and `#`.
        "php" => SLASH_OR_HASH,
        // `#` to end of line.
        "py" | "pyi" | "rb" | "sh" | "bash" | "bats" | "pl" | "pm" | "t" => HASH,
        // Lisp family.
        "scm" | "ss" | "sld" | "rkt" | "rktl" | "rktd" | "clj" | "cljs" | "cljc" | "lisp"
        | "lsp" | "cl" | "el" => SEMICOLON,
        // VB.NET.
        "vb" => APOSTROPHE,
        _ => return None,
    })
}

/// One parsed directive attached to the comment line it appeared on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Entry {
    limits: Limits,
    exclude: bool,
}

/// The directives found in one file.
#[derive(Debug, Default)]
pub struct Directives {
    /// Drop the whole file from analysis.
    pub exclude_file: bool,
    /// Directive line (1-based) → what it asks for.
    entries: BTreeMap<u32, Entry>,
    /// Malformed directives, surfaced to the user.
    pub warnings: Vec<String>,
}

impl Directives {
    /// True when the file carries nothing to act on.
    pub fn is_empty(&self) -> bool {
        !self.exclude_file && self.entries.is_empty()
    }

    /// True when directives other than `exclude-file` are present, i.e. ones it
    /// makes moot.
    pub fn has_other_directives(&self) -> bool {
        !self.entries.is_empty()
    }
}

/// The effects of a file's directives, resolved against its IR.
#[derive(Debug, Default)]
pub struct Targets {
    /// Declaration lines of the functions to drop.
    pub excluded: HashSet<u32>,
    /// Declaration line → the ceilings that function gets.
    pub limits: BTreeMap<u32, Limits>,
    /// Directives that named no function.
    pub warnings: Vec<String>,
}

/// Scan `source` for `cccc:` directives using `style`. Returns empty directives
/// for a file with no recognized extension or no `cccc:` token at all, so the
/// common case costs one substring search.
pub fn scan(source: &str, style: Option<&CommentStyle>) -> Directives {
    let mut out = Directives::default();
    let Some(style) = style else { return out };
    if !source.contains(PREFIX) {
        return out;
    }
    let lines: Vec<&str> = source.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        let line_no = i as u32 + 1;
        if let Some(body) = line_body(trimmed, style) {
            parse_into(body, line_no, &mut out);
            i += 1;
            continue;
        }
        if let Some((open, close)) = style.block {
            if let Some(rest) = trimmed.strip_prefix(open) {
                // Single-line `/* … */` is the common form; a multi-line block
                // is scanned to its close so its body is judged whole.
                if let Some(end) = rest.find(close) {
                    parse_into(&rest[..end], line_no, &mut out);
                    i += 1;
                    continue;
                }
                let mut body = String::from(rest);
                let mut j = i + 1;
                while j < lines.len() {
                    match lines[j].find(close) {
                        Some(end) => {
                            body.push('\n');
                            body.push_str(&lines[j][..end]);
                            break;
                        }
                        None => {
                            body.push('\n');
                            body.push_str(lines[j]);
                            j += 1;
                        }
                    }
                }
                parse_into(&body, line_no, &mut out);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The comment body when `trimmed` starts with one of the style's line
/// markers. Extra leading slashes (`///`, `/*!`, `//!`) are stripped so Rust
/// doc comments parse the same as plain ones.
fn line_body<'a>(trimmed: &'a str, style: &CommentStyle) -> Option<&'a str> {
    for marker in style.line {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            let rest = rest.trim_start_matches('/');
            return Some(rest);
        }
    }
    None
}

/// Parse one comment body into directives. A body that does not start with
/// [`PREFIX`] is prose and is ignored entirely.
fn parse_into(body: &str, line: u32, out: &mut Directives) {
    // A block comment's continuation lines carry a leading `*`. Strip it so
    // `/*\n * cccc:max-cognitive=9\n */` parses like the one-line form.
    let body = body.trim().trim_start_matches(['*', ' ', '\t']);
    let Some(rest) = body.strip_prefix(PREFIX) else {
        return;
    };
    let mut entry = Entry::default();
    let mut saw_any = false;
    for part in rest.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match parse_one(part) {
            Some(One::Exclude) => {
                entry.exclude = true;
                saw_any = true;
            }
            Some(One::ExcludeFile) => {
                out.exclude_file = true;
                saw_any = true;
            }
            Some(One::Limit { cognitive, cyclomatic }) => {
                if let Some(v) = cognitive {
                    entry.limits.max_cognitive = Some(v);
                }
                if let Some(v) = cyclomatic {
                    entry.limits.max_cyclomatic = Some(v);
                }
                saw_any = true;
            }
            None => out.warnings.push(format!(
                "line {line}: unrecognized directive `cccc:{part}` (known: exclude, exclude-file, max-cognitive=N, max-cyclomatic=N)"
            )),
        }
    }
    if !saw_any {
        return;
    }
    // A directive naming no metric and not excluding (e.g. `cccc:max-cognitive=`)
    // parses to nothing; say so rather than attaching an empty entry.
    if entry.exclude || !entry.limits.is_empty() {
        out.entries.insert(line, entry);
    }
}

enum One {
    Exclude,
    ExcludeFile,
    Limit {
        cognitive: Option<u32>,
        cyclomatic: Option<u32>,
    },
}

fn parse_one(part: &str) -> Option<One> {
    match part {
        "exclude" => return Some(One::Exclude),
        "exclude-file" => return Some(One::ExcludeFile),
        _ => {}
    }
    let (key, value) = part.split_once('=')?;
    let value: u32 = value.trim().parse().ok()?;
    match key.trim() {
        "max-cognitive" => Some(One::Limit {
            cognitive: Some(value),
            cyclomatic: None,
        }),
        "max-cyclomatic" => Some(One::Limit {
            cognitive: None,
            cyclomatic: Some(value),
        }),
        _ => None,
    }
}

impl Directives {
    /// Resolve each directive to the function it names: the first function
    /// (at any depth) whose declaration line follows the comment.
    pub fn resolve(&self, nodes: &[Node]) -> Targets {
        let mut lines = Vec::new();
        collect_function_lines(nodes, &mut lines);
        lines.sort_unstable();
        lines.dedup();

        let mut targets = Targets::default();
        for (&line, entry) in &self.entries {
            let Some(&target) = lines.iter().find(|&&l| l > line) else {
                targets.warnings.push(format!(
                    "line {line}: `cccc:` directive has no following function; ignored"
                ));
                continue;
            };
            if entry.exclude {
                targets.excluded.insert(target);
                if !entry.limits.is_empty() {
                    targets.warnings.push(format!(
                        "line {line}: `cccc:exclude` wins over its max-* ceiling"
                    ));
                }
            } else {
                let slot = targets.limits.entry(target).or_default();
                // Duplicate keys across several comments: the later value wins.
                *slot = slot.overlaid(entry.limits);
            }
        }
        targets
    }
}

/// Every function declaration line in `nodes`, at any depth.
fn collect_function_lines(nodes: &[Node], out: &mut Vec<u32>) {
    for node in nodes {
        match node {
            Node::Function { line, body, .. } => {
                out.push(*line);
                collect_function_lines(body, out);
            }
            Node::Branch {
                test,
                then,
                alternate,
            } => {
                collect_function_lines(test, out);
                collect_function_lines(then, out);
                if let Some(a) = alternate {
                    collect_function_lines(std::slice::from_ref(a.as_ref()), out);
                }
            }
            Node::Conditional {
                test,
                then,
                alternate,
            } => {
                collect_function_lines(test, out);
                collect_function_lines(then, out);
                collect_function_lines(alternate, out);
            }
            Node::Loop { body }
            | Node::Catch { body }
            | Node::NullGuard { body }
            | Node::Group(body) => collect_function_lines(body, out),
            Node::Switch { cases } => {
                for case in cases {
                    collect_function_lines(&case.body, out);
                }
            }
            Node::Logical { operands, .. } => collect_function_lines(operands, out),
            Node::Jump { .. } | Node::Call { .. } => {}
        }
    }
}

/// Drop every function whose declaration line is in `excluded`, together with
/// everything nested inside it. Applied before scoring so the file total stops
/// counting the removed code.
pub fn strip_excluded(nodes: &mut Vec<Node>, excluded: &HashSet<u32>) {
    if excluded.is_empty() {
        return;
    }
    nodes.retain_mut(|node| {
        if let Node::Function { line, .. } = node
            && excluded.contains(line)
        {
            return false;
        }
        strip_children(node, excluded);
        true
    });
}

fn strip_children(node: &mut Node, excluded: &HashSet<u32>) {
    match node {
        Node::Function { body, .. }
        | Node::Loop { body }
        | Node::Catch { body }
        | Node::NullGuard { body }
        | Node::Group(body) => strip_excluded(body, excluded),
        Node::Branch {
            test,
            then,
            alternate,
        } => {
            strip_excluded(test, excluded);
            strip_excluded(then, excluded);
            if let Some(a) = alternate {
                if let Node::Function { line, .. } = a.as_ref()
                    && excluded.contains(line)
                {
                    *alternate = None;
                } else {
                    strip_children(a.as_mut(), excluded);
                }
            }
        }
        Node::Conditional {
            test,
            then,
            alternate,
        } => {
            strip_excluded(test, excluded);
            strip_excluded(then, excluded);
            strip_excluded(alternate, excluded);
        }
        Node::Switch { cases } => {
            for case in cases {
                strip_excluded(&mut case.body, excluded);
            }
        }
        Node::Logical { operands, .. } => strip_excluded(operands, excluded),
        Node::Jump { .. } | Node::Call { .. } => {}
    }
}

/// Attach each resolved ceiling to the function that starts on its line.
pub fn apply_limits(functions: &mut [FunctionReport], limits: &BTreeMap<u32, Limits>) {
    if limits.is_empty() {
        return;
    }
    for f in functions {
        if let Some(granted) = limits.get(&f.line).copied() {
            f.limits = f.limits.overlaid(granted);
        }
        apply_limits(&mut f.children, limits);
    }
}

/// The report a `cccc:exclude-file` file gets: nothing measured, nothing
/// scored, marked so the CLI can drop it from the run entirely.
pub fn excluded_report(label: &str, warnings: Vec<String>) -> FileReport {
    FileReport {
        path: label.to_string(),
        cognitive: 0,
        cyclomatic: 0,
        functions: Vec::new(),
        parse_errors: Vec::new(),
        warnings,
        excluded: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_rs(src: &str) -> Directives {
        scan(src, style_for_path(std::path::Path::new("t.rs")))
    }

    /// A single `fn a` at line 1, so nothing follows it.
    fn nodes_ending_at(line: u32) -> Vec<Node> {
        vec![Node::Function {
            name: "a".into(),
            kind: "function".into(),
            line,
            body: Vec::new(),
        }]
    }

    /// `fn a` at line 2, `fn b` at line 4.
    fn two_fns() -> Vec<Node> {
        vec![
            Node::Function {
                name: "a".into(),
                kind: "function".into(),
                line: 2,
                body: Vec::new(),
            },
            Node::Function {
                name: "b".into(),
                kind: "function".into(),
                line: 4,
                body: Vec::new(),
            },
        ]
    }

    #[test]
    fn no_token_is_cheap_and_empty() {
        let d = scan_rs("fn a() {}\n// ordinary comment\n");
        assert!(d.is_empty());
        assert!(d.warnings.is_empty());
    }

    #[test]
    fn prose_mentioning_a_directive_is_ignored() {
        let d = scan_rs("// the cccc:exclude directive skips a function\nfn a() {}\n");
        assert!(d.is_empty(), "the directive must be the whole comment body");
    }

    #[test]
    fn doc_comment_marker_is_recognized() {
        let d = scan_rs("/// cccc:max-cognitive=15\nfn a() {}\n");
        assert_eq!(d.entries.len(), 1, "`///` parses like `//`");
    }

    #[test]
    fn combined_directives_parse() {
        let d = scan_rs("// cccc:max-cognitive=15, max-cyclomatic=10\nfn a() {}\n");
        let entry = d.entries.values().next().unwrap();
        assert_eq!(entry.limits.max_cognitive, Some(15));
        assert_eq!(entry.limits.max_cyclomatic, Some(10));
    }

    #[test]
    fn exclude_file_is_recognized() {
        assert!(scan_rs("# cccc:exclude-file\n").warnings.is_empty());
        assert!(scan("# cccc:exclude-file\n", Some(HASH)).exclude_file);
    }

    #[test]
    fn unknown_directive_warns() {
        let d = scan_rs("// cccc:bogus\nfn a() {}\n");
        assert!(d.entries.is_empty());
        assert_eq!(d.warnings.len(), 1);
        assert!(d.warnings[0].contains("bogus"));
    }

    #[test]
    fn non_numeric_ceiling_warns() {
        let d = scan_rs("// cccc:max-cognitive=high\nfn a() {}\n");
        assert!(d.entries.is_empty());
        assert_eq!(d.warnings.len(), 1);
    }

    #[test]
    fn directive_inside_a_string_is_not_a_comment() {
        // Line-anchored scanning: only a comment that starts the line counts.
        let d = scan_rs("let s = \"// cccc:exclude\";\nfn a() {}\n");
        assert!(d.is_empty());
    }

    #[test]
    fn block_comment_on_one_line_parses() {
        let d = scan_rs("/* cccc:max-cyclomatic=7 */\nfn a() {}\n");
        let entry = d.entries.values().next().unwrap();
        assert_eq!(entry.limits.max_cyclomatic, Some(7));
    }

    #[test]
    fn multi_line_block_comment_parses() {
        let d = scan_rs("/*\n * cccc:max-cognitive=9\n */\nfn a() {}\n");
        let entry = d.entries.values().next().unwrap();
        assert_eq!(entry.limits.max_cognitive, Some(9));
    }

    #[test]
    fn python_hash_and_quote_styles() {
        let py = scan(
            "# cccc:max-cognitive=4\n",
            style_for_path(std::path::Path::new("t.py")),
        );
        assert_eq!(
            py.entries.values().next().unwrap().limits.max_cognitive,
            Some(4)
        );
        let vb = scan(
            "' cccc:max-cognitive=4\n",
            style_for_path(std::path::Path::new("t.vb")),
        );
        assert_eq!(
            vb.entries.values().next().unwrap().limits.max_cognitive,
            Some(4)
        );
        let lisp = scan(
            "; cccc:max-cognitive=4\n",
            style_for_path(std::path::Path::new("t.clj")),
        );
        assert_eq!(
            lisp.entries.values().next().unwrap().limits.max_cognitive,
            Some(4)
        );
    }

    #[test]
    fn directive_attaches_to_the_next_function() {
        let d = scan_rs("// cccc:max-cognitive=9\nfn a() {}\nfn b() {}\n");
        let t = d.resolve(&two_fns());
        assert_eq!(t.limits.get(&2).unwrap().max_cognitive, Some(9));
        assert!(!t.limits.contains_key(&4));
    }

    #[test]
    fn directive_above_decorators_still_attaches() {
        // Decorators sit between the comment and `def`; the function line is
        // the declaration, so the nearest following function is still right.
        let d = scan_rs("// cccc:exclude\nfn a() {}\n");
        let nodes = vec![Node::Function {
            name: "a".into(),
            kind: "method".into(),
            line: 3,
            body: Vec::new(),
        }];
        assert!(d.resolve(&nodes).excluded.contains(&3));
    }

    #[test]
    fn nested_function_is_targetable() {
        let d = scan_rs("// cccc:max-cognitive=9\n// cccc:max-cyclomatic=3\n");
        let nodes = vec![Node::Function {
            name: "outer".into(),
            kind: "function".into(),
            line: 5,
            body: vec![Node::Function {
                name: "inner".into(),
                kind: "arrow".into(),
                line: 9,
                body: Vec::new(),
            }],
        }];
        let t = d.resolve(&nodes);
        assert_eq!(t.limits.get(&5).unwrap().max_cyclomatic, Some(3));
        assert_eq!(t.limits.get(&5).unwrap().max_cognitive, Some(9));
    }

    #[test]
    fn dangling_directive_warns() {
        // The directive follows the last function, so it names nothing.
        let d = scan_rs("// cccc:exclude\n");
        let t = d.resolve(&nodes_ending_at(1));
        assert_eq!(t.warnings.len(), 1);
        assert!(t.warnings[0].contains("no following function"));
    }

    #[test]
    fn exclusion_wins_over_a_ceiling() {
        let d = scan_rs("// cccc:exclude, max-cognitive=9\nfn a() {}\n");
        let t = d.resolve(&two_fns());
        assert!(t.excluded.contains(&2));
        assert_eq!(t.warnings.len(), 1, "the ignored ceiling is reported");
    }

    #[test]
    fn strip_removes_the_function_and_its_children() {
        let mut nodes = vec![Node::Function {
            name: "outer".into(),
            kind: "function".into(),
            line: 5,
            body: vec![Node::Function {
                name: "inner".into(),
                kind: "arrow".into(),
                line: 9,
                body: Vec::new(),
            }],
        }];
        let excluded: HashSet<u32> = [5].into_iter().collect();
        strip_excluded(&mut nodes, &excluded);
        assert!(nodes.is_empty(), "outer and its nested inner are gone");
    }

    #[test]
    fn strip_leaves_siblings_alone() {
        let mut nodes = two_fns();
        let excluded: HashSet<u32> = [2].into_iter().collect();
        strip_excluded(&mut nodes, &excluded);
        assert_eq!(nodes.len(), 1);
        assert!(matches!(&nodes[0], Node::Function { name, .. } if name == "b"));
    }

    #[test]
    fn strip_reaches_functions_inside_branches() {
        let mut nodes = vec![Node::Branch {
            test: Vec::new(),
            then: vec![Node::Function {
                name: "inner".into(),
                kind: "arrow".into(),
                line: 7,
                body: Vec::new(),
            }],
            alternate: None,
        }];
        let excluded: HashSet<u32> = [7].into_iter().collect();
        strip_excluded(&mut nodes, &excluded);
        let Node::Branch { then, .. } = &nodes[0] else {
            panic!("branch survives")
        };
        assert!(then.is_empty());
    }

    #[test]
    fn limits_attach_to_the_report_tree() {
        let mut fns = vec![FunctionReport {
            name: "outer".into(),
            kind: "function".into(),
            line: 5,
            cognitive: 1,
            cyclomatic: 1,
            children: vec![FunctionReport {
                name: "inner".into(),
                kind: "arrow".into(),
                line: 9,
                cognitive: 1,
                cyclomatic: 1,
                children: Vec::new(),
                limits: Limits::default(),
            }],
            limits: Limits::default(),
        }];
        let limits: BTreeMap<u32, Limits> = [(
            9,
            Limits {
                max_cognitive: Some(3),
                max_cyclomatic: None,
            },
        )]
        .into_iter()
        .collect();
        apply_limits(&mut fns, &limits);
        assert_eq!(fns[0].children[0].limits.max_cognitive, Some(3));
        assert!(fns[0].limits.is_empty(), "the parent is untouched");
    }

    #[test]
    fn overlay_keeps_unset_metrics() {
        let base = Limits {
            max_cognitive: Some(5),
            max_cyclomatic: Some(6),
        };
        let over = Limits {
            max_cognitive: Some(9),
            max_cyclomatic: None,
        };
        assert_eq!(
            base.overlaid(over),
            Limits {
                max_cognitive: Some(9),
                max_cyclomatic: Some(6)
            }
        );
    }
}
