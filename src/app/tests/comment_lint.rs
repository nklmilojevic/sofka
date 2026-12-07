use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommentKind {
    DocInner,
    DocOuter,
    Line,
    Block,
}

#[derive(Debug, Clone)]
struct CommentToken {
    kind: CommentKind,
    line: usize,
    text: String,
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn lex_rust(src: &str) -> (String, Vec<CommentToken>) {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut code = String::with_capacity(n);
    let mut comments = Vec::new();

    while i < n {
        let ch = bytes[i];
        let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');

        let raw_prefix = if !prev_is_ident && ch == b'r' {
            1
        } else if !prev_is_ident && matches!(ch, b'b' | b'c') && i + 1 < n && bytes[i + 1] == b'r' {
            2
        } else {
            0
        };
        if raw_prefix > 0 {
            let mut j = i + raw_prefix;
            let mut hashes = 0usize;
            while j < n && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < n && bytes[j] == b'"' {
                j += 1;
                let mut marker = String::with_capacity(1 + hashes);
                marker.push('"');
                for _ in 0..hashes {
                    marker.push('#');
                }
                let end = src[j..]
                    .find(&marker)
                    .map_or(n, |off| j + off + marker.len());
                let chunk = &src[i..end];
                let newlines = chunk.bytes().filter(|&b| b == b'\n').count();
                line += newlines;
                for _ in 0..newlines {
                    code.push('\n');
                }
                code.push(' ');
                i = end;
                continue;
            }
        }

        if ch == b'"'
            || (!prev_is_ident && matches!(ch, b'b' | b'c') && i + 1 < n && bytes[i + 1] == b'"')
        {
            let mut j = i + if ch == b'"' { 1 } else { 2 };
            while j < n {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(n);
                    continue;
                }
                if bytes[j] == b'"' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            let chunk = &src[i..j];
            let newlines = chunk.bytes().filter(|&b| b == b'\n').count();
            line += newlines;
            for _ in 0..newlines {
                code.push('\n');
            }
            code.push(' ');
            i = j;
            continue;
        }

        if ch == b'\'' || (!prev_is_ident && ch == b'b' && i + 1 < n && bytes[i + 1] == b'\'') {
            let q = i + usize::from(ch == b'b');
            if q + 1 < n && bytes[q + 1] == b'\\' {
                let mut j = q + 2;
                while j < n && bytes[j] != b'\'' && bytes[j] != b'\n' {
                    j += 1;
                }
                if j < n && bytes[j] == b'\'' {
                    code.push(' ');
                    i = j + 1;
                    continue;
                }
            } else if q + 1 < n && bytes[q + 1] != b'\n' {
                let rest = &src[q + 1..];
                if let Some(c) = rest.chars().next() {
                    let after = q + 1 + c.len_utf8();
                    if after < n && bytes[after] == b'\'' {
                        code.push(' ');
                        i = after + 1;
                        continue;
                    }
                }
            }
        }

        if ch == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            let start_line = line;
            let end = src[i..].find('\n').map_or(n, |off| i + off);
            let text = &src[i..end];
            let kind = if text.starts_with("//!") {
                CommentKind::DocInner
            } else if text.starts_with("///") && !text.starts_with("////") {
                CommentKind::DocOuter
            } else {
                CommentKind::Line
            };
            comments.push(CommentToken {
                kind,
                line: start_line,
                text: text.to_string(),
            });
            code.push(' ');
            i = end;
            continue;
        }

        if ch == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let start_line = line;
            let start = i;
            i += 2;
            let mut depth = 1usize;
            while i < n && depth > 0 {
                if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                        code.push('\n');
                    }
                    i += 1;
                }
            }
            let text = &src[start..i];
            let kind = if text.starts_with("/*!") {
                CommentKind::DocInner
            } else if text.starts_with("/**") && !text.starts_with("/***") {
                CommentKind::DocOuter
            } else {
                CommentKind::Block
            };
            comments.push(CommentToken {
                kind,
                line: start_line,
                text: text.to_string(),
            });
            code.push(' ');
            continue;
        }

        if ch == b'\n' {
            line += 1;
        }
        let c = src[i..].chars().next().unwrap();
        code.push(c);
        i += c.len_utf8();
    }

    (code, comments)
}

fn clap_doc_line_ranges(code: &str, comments: &[CommentToken]) -> Vec<(usize, usize)> {
    let lines: Vec<&str> = code.lines().collect();
    let doc_lines: std::collections::HashSet<usize> = comments
        .iter()
        .filter(|c| c.kind == CommentKind::DocOuter)
        .map(|c| c.line)
        .collect();
    let mut ranges = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        let is_clap_derive = trimmed.starts_with("#[derive(")
            && (trimmed.contains("Parser")
                || trimmed.contains("clap::Args")
                || trimmed.contains("clap::Subcommand")
                || trimmed.contains("clap::ValueEnum"));
        if !is_clap_derive {
            idx += 1;
            continue;
        }

        let mut start = idx + 1;
        while start > 1 {
            let prev = start - 1;
            let prev_code = lines[prev - 1].trim();
            if doc_lines.contains(&prev) || prev_code.starts_with('#') {
                start = prev;
            } else {
                break;
            }
        }

        let mut brace_depth = 0i32;
        let mut saw_brace = false;
        let mut end = idx + 1;
        let mut scan = idx;
        while scan < lines.len() {
            for b in lines[scan].bytes() {
                if b == b'{' {
                    brace_depth += 1;
                    saw_brace = true;
                } else if b == b'}' {
                    brace_depth -= 1;
                }
            }
            end = scan + 1;
            if saw_brace && brace_depth <= 0 {
                break;
            }
            scan += 1;
        }
        ranges.push((start, end));
        idx = end;
    }

    ranges
}

fn is_banner_comment(text: &str) -> bool {
    let body = text
        .trim_start_matches("///")
        .trim_start_matches("//!")
        .trim_start_matches("//")
        .trim_start_matches("/*")
        .trim_end_matches("*/")
        .trim();
    for ch in ['-', '=', '*'] {
        let run = std::iter::repeat_n(ch, 3).collect::<String>();
        if body.starts_with(&run) || body.ends_with(&run) {
            return true;
        }
    }
    false
}

fn banned_constraint_phrase(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    [
        "keep in sync",
        "keep in step",
        "do not remove",
        "don't remove",
    ]
    .into_iter()
    .find(|phrase| lower.contains(*phrase))
}

fn allowed_suppression(attr_inner: &str) -> bool {
    let compact: String = attr_inner.chars().filter(|c| !c.is_whitespace()).collect();
    matches!(
        compact.as_str(),
        "allow(clippy::too_many_arguments)"
            | "allow(clippy::zombie_processes)"
            | "cfg_attr(not(unix),allow(dead_code))"
    )
}

fn check_source(rel_path: &str, src: &str) -> Vec<String> {
    let (code, comments) = lex_rust(src);
    let mut violations = Vec::new();

    let is_clap_file = matches!(
        rel_path,
        "src/main.rs" | "src/plugin_cli.rs" | "src/k9s_import.rs"
    );
    let clap_ranges = if is_clap_file {
        clap_doc_line_ranges(&code, &comments)
    } else {
        Vec::new()
    };

    for comment in &comments {
        if matches!(comment.kind, CommentKind::DocInner | CommentKind::DocOuter) {
            let allowed_lib_header = rel_path == "src/lib.rs"
                && comment.kind == CommentKind::DocInner
                && comment.line <= 10;
            let allowed_clap_doc = comment.kind == CommentKind::DocOuter
                && clap_ranges
                    .iter()
                    .any(|&(lo, hi)| comment.line >= lo && comment.line <= hi);
            if !allowed_lib_header && !allowed_clap_doc {
                violations.push(format!(
                    "{rel_path}:{}: crate-internal doc comment not allowed ({})",
                    comment.line,
                    comment.text.trim()
                ));
            }
        }
        if is_banner_comment(&comment.text) {
            violations.push(format!(
                "{rel_path}:{}: section banner comment not allowed ({})",
                comment.line,
                comment.text.trim()
            ));
        }
        if let Some(phrase) = banned_constraint_phrase(&comment.text) {
            violations.push(format!(
                "{rel_path}:{}: constraint prose '{phrase}' should be encoded in code/tests",
                comment.line
            ));
        }
    }

    let bytes = code.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'#' {
            let mut j = i + 1;
            if j < bytes.len() && bytes[j] == b'!' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'[' {
                let start_line = line;
                let inner_start = j + 1;
                let mut depth = 1usize;
                j += 1;
                while j < bytes.len() && depth > 0 {
                    if bytes[j] == b'[' {
                        depth += 1;
                    } else if bytes[j] == b']' {
                        depth -= 1;
                    } else if bytes[j] == b'\n' {
                        line += 1;
                    }
                    j += 1;
                }
                let inner = &code[inner_start..j.saturating_sub(1)];
                let compact: String = inner.chars().filter(|c| !c.is_whitespace()).collect();
                let is_suppression = compact.starts_with("allow(")
                    || compact.starts_with("expect(")
                    || (compact.starts_with("cfg_attr(")
                        && (compact.contains(",allow(") || compact.contains(",expect(")));
                if is_suppression && !allowed_suppression(inner) {
                    violations.push(format!(
                        "{rel_path}:{start_line}: disallowed lint suppression #[{inner}]"
                    ));
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }

    violations
}

#[test]
fn comment_and_suppression_lint_rules_hold_across_src() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src_dir = manifest_dir.join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    assert!(!files.is_empty(), "expected Rust source files under src/");

    let mut all_violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .expect("strip manifest dir")
            .to_string_lossy()
            .replace('\\', "/");
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        all_violations.extend(check_source(&rel, &content));
    }

    assert!(
        all_violations.is_empty(),
        "comment/suppression lint violations:\n{}",
        all_violations.join("\n")
    );
}

#[test]
fn comment_lint_catches_seeded_violations_and_ignores_strings() {
    let bad = concat!(
        "/// internal doc\n",
        "// --- section banner ---\n",
        "// keep in sync with other_file.rs\n",
        "#[allow(dead_code)]\n",
        "#[allow(clippy::permissions_set_readonly_false)]\n",
        "fn f() {\n",
        "    let s = \"/// not doc // --- keep in sync #[allow(dead_code)]\";\n",
        "    let r = r#\"/// raw string #[expect(dead_code)]\"#;\n",
        "    let _ = (s, r);\n",
        "}\n",
    );
    let hits = check_source("src/example.rs", bad);
    assert_eq!(
        hits.len(),
        5,
        "expected 5 violations, got:\n{}",
        hits.join("\n")
    );
    assert!(
        hits.iter()
            .any(|h| h.contains("crate-internal doc comment"))
    );
    assert!(hits.iter().any(|h| h.contains("section banner")));
    assert!(hits.iter().any(|h| h.contains("keep in sync")));
    assert!(hits.iter().any(|h| h.contains("allow(dead_code)")));
    assert!(
        hits.iter()
            .any(|h| h.contains("permissions_set_readonly_false"))
    );

    let good_clap = concat!(
        "/// CLI help\n",
        "#[derive(clap::Args)]\n",
        "pub struct Demo {\n",
        "    /// Flag help\n",
        "    pub flag: bool,\n",
        "}\n",
        "#[allow(clippy::too_many_arguments)]\n",
        "#[cfg_attr(not(unix), allow(dead_code))]\n",
        "fn g() {}\n",
    );
    assert!(
        check_source("src/plugin_cli.rs", good_clap).is_empty(),
        "valid clap docs and allowlisted suppressions should pass"
    );

    let good_lib = "//! Crate disclaimer.\npub mod foo;\n";
    assert!(
        check_source("src/lib.rs", good_lib).is_empty(),
        "src/lib.rs header should pass"
    );
}
