//! Runs the type-checker corpus in `tests/typeck_corpus/` (see its README):
//! every `valid/` program must check clean and run to completion, and every
//! `invalid/` program must be rejected on exactly its `// error` lines.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use foxy::ast::Stmt;
use foxy::interpreter::Interpreter;
use foxy::lexer::Lexer;
use foxy::parser::Parser;
use foxy::typeck::check_types;

const MARKER: &str = "// error";

fn corpus(kind: &str) -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/typeck_corpus")
        .join(kind);
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("can't read {}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "foxy"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no programs in {}", dir.display());
    files
}

fn parse(path: &Path) -> (String, Vec<Stmt>) {
    let src = fs::read_to_string(path).unwrap();
    let (tokens, spans) = Lexer::new(&src).tokenize_with_spans().unwrap();
    let program = Parser::with_spans(tokens, spans)
        .parse_program()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    (src, program)
}

#[test]
fn valid_programs_check_clean_and_run() {
    for path in corpus("valid") {
        let (_, program) = parse(&path);
        let errors = check_types(&program);
        assert!(errors.is_empty(), "{}: {errors:?}", path.display());
        if let Err(e) = Interpreter::new().run_program(&program) {
            panic!("{}: runtime error: {e}", path.display());
        }
    }
}

#[test]
fn invalid_programs_are_rejected_on_their_marked_lines() {
    let mut problems = Vec::new();
    for path in corpus("invalid") {
        let (src, program) = parse(&path);
        // line -> the substring its message must contain ("" for a bare marker)
        let expected: BTreeMap<usize, &str> = src
            .lines()
            .enumerate()
            .filter_map(|(i, line)| {
                let rest = &line[line.find(MARKER)? + MARKER.len()..];
                Some((i + 1, rest.strip_prefix(':').unwrap_or(rest).trim()))
            })
            .collect();
        assert!(
            !expected.is_empty(),
            "{}: no {MARKER} markers",
            path.display()
        );

        let mut got: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for e in check_types(&program) {
            got.entry(e.line).or_default().push(e.message);
        }
        let name = path.file_name().unwrap().to_string_lossy();
        for (line, messages) in &got {
            if !expected.contains_key(line) {
                problems.push(format!("{name}:{line}: unexpected {messages:?}"));
            }
        }
        for (line, want) in expected {
            match got.get(&line) {
                None => problems.push(format!("{name}:{line}: no error reported")),
                Some(messages) if !messages.iter().any(|m| m.contains(want)) => problems.push(
                    format!("{name}:{line}: no message contains {want:?}: {messages:?}"),
                ),
                Some(_) => {}
            }
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}
