mod repl;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use foxy::interpreter::Interpreter;
use foxy::lexer::Lexer;
use foxy::parser::Parser;

/// Stack size for the thread that runs everything. The tree-walking
/// interpreter recurses on the host stack, and the platform default (1 MiB
/// for the Windows main thread) runs out long before
/// `interpreter::MAX_CALL_DEPTH` is reached. This is address space reserved
/// up front, not memory committed.
const INTERPRETER_STACK_BYTES: usize = 256 * 1024 * 1024;

fn main() -> ExitCode {
    std::thread::Builder::new()
        .name("foxy".to_string())
        .stack_size(INTERPRETER_STACK_BYTES)
        .spawn(real_main)
        .expect("failed to spawn the interpreter thread")
        .join()
        .unwrap_or(ExitCode::FAILURE)
}

fn real_main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("repl") => {
            repl::run();
            ExitCode::SUCCESS
        }
        Some("run") => cmd_run(&args[1..]),
        Some("check") => cmd_check(&args[1..]),
        Some("import") => cmd_import(&args[1..]),
        Some("fmt") => cmd_fmt(&args[1..]),
        Some("lex") => cmd_lex(&args[1..]),
        Some("parse") => cmd_parse(&args[1..]),
        Some(other) => {
            eprintln!("foxy: unknown command '{other}'\n");
            print_usage();
            ExitCode::FAILURE
        }
        // Running `foxy` with no arguments drops into the REPL -- it's meant
        // to be the default way to explore, per the design doc, not an
        // afterthought behind a subcommand.
        None => {
            repl::run();
            ExitCode::SUCCESS
        }
    }
}

fn cmd_import(args: &[String]) -> ExitCode {
    let (dbf, db, encoding) = match args {
        [dbf, db] => (dbf, db, None),
        [dbf, db, flag, enc] if flag == "--encoding" => (dbf, db, Some(enc.as_str())),
        _ => {
            eprintln!("usage: foxy import <table.dbf> <database.db> [--encoding cp850]");
            return ExitCode::FAILURE;
        }
    };
    match foxy::import::import_dbf(dbf.as_ref(), db.as_ref(), encoding) {
        Ok(summary) => {
            println!(
                "imported {} row(s) into table '{}' in {db} (columns: {})",
                summary.rows,
                summary.table,
                summary.columns.join(", ")
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("foxy: import failed: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Reads, lexes, and parses a script, with source lines recorded so the
/// checker can point at queries. Errors are already printed.
fn load_program(path: &str) -> Option<Vec<foxy::ast::Stmt>> {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("foxy: failed to read {path}: {e}");
            return None;
        }
    };
    let (tokens, spans) = match Lexer::new(&source).tokenize_with_spans() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("foxy: lex error: {e}");
            return None;
        }
    };
    match Parser::with_spans(tokens, spans).parse_program() {
        Ok(program) => Some(program),
        Err(e) => {
            eprintln!("foxy: parse error: {e}");
            None
        }
    }
}

/// Checks a script before it runs: table and column names against the
/// database it opens, then types. Prints each problem as `path:line: message`
/// in line order; true if there were none.
fn check_script(path: &str, program: &[foxy::ast::Stmt]) -> bool {
    let mut errors = foxy::check::check_program(program);
    errors.extend(foxy::typeck::check_types(program));
    errors.sort_by_key(|e| e.line);
    for e in &errors {
        eprintln!("{path}:{}: {}", e.line, e.message);
    }
    errors.is_empty()
}

fn cmd_check(paths: &[String]) -> ExitCode {
    let Some(path) = paths.first() else {
        eprintln!("usage: foxy check <path>");
        return ExitCode::FAILURE;
    };
    let Some(program) = load_program(path) else {
        return ExitCode::FAILURE;
    };
    if check_script(path, &program) {
        println!("{path}: ok");
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn cmd_run(paths: &[String]) -> ExitCode {
    let Some(path) = paths.first() else {
        eprintln!("usage: foxy run <path>");
        return ExitCode::FAILURE;
    };
    let Some(program) = load_program(path) else {
        return ExitCode::FAILURE;
    };
    // Check first, so a typo'd column or a type error fails before anything
    // runs (and before any write happens).
    if !check_script(path, &program) {
        eprintln!("nothing was run");
        return ExitCode::FAILURE;
    }

    match Interpreter::new().run_program(&program) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("foxy: runtime error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Debug command for the kernel work in progress: tokenizes a file and prints
/// the token stream. Not a real user-facing command yet — will likely be
/// replaced once there's a parser/interpreter to hand off to.
fn cmd_lex(paths: &[String]) -> ExitCode {
    let Some(path) = paths.first() else {
        eprintln!("usage: foxy lex <path>");
        return ExitCode::FAILURE;
    };

    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("foxy: failed to read {path}: {e}");
            return ExitCode::FAILURE;
        }
    };

    match Lexer::new(&source).tokenize() {
        Ok(tokens) => {
            for tok in tokens {
                println!("{tok:?}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("foxy: lex error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Debug command for the kernel work in progress: parses a file and prints
/// the AST. Not a real user-facing command yet — will likely be replaced
/// once there's an interpreter to hand off to.
fn cmd_parse(paths: &[String]) -> ExitCode {
    let Some(path) = paths.first() else {
        eprintln!("usage: foxy parse <path>");
        return ExitCode::FAILURE;
    };

    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("foxy: failed to read {path}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let (tokens, spans) = match Lexer::new(&source).tokenize_with_spans() {
        Ok(lexed) => lexed,
        Err(e) => {
            eprintln!("foxy: lex error: {e}");
            return ExitCode::FAILURE;
        }
    };

    match Parser::with_spans(tokens, spans).parse_program() {
        Ok(stmts) => {
            for stmt in stmts {
                println!("{stmt:#?}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("foxy: parse error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `foxy fmt [--check] [path...]`: rewrites `.foxy` files into canonical
/// form. Paths may be files or directories (searched recursively); no paths
/// means the current directory. `--check` changes nothing and exits non-zero
/// if any file isn't already formatted, for CI.
fn cmd_fmt(args: &[String]) -> ExitCode {
    let check = args.iter().any(|a| a == "--check");
    let mut roots: Vec<PathBuf> = args
        .iter()
        .filter(|a| *a != "--check")
        .map(PathBuf::from)
        .collect();
    if roots.is_empty() {
        roots.push(PathBuf::from("."));
    }

    let mut files = Vec::new();
    for root in &roots {
        if root.is_dir() {
            collect_foxy_files(root, &mut files);
        } else {
            files.push(root.clone());
        }
    }

    let mut failed = false;
    let mut unformatted = 0;
    for path in &files {
        let shown = path.display();
        let source = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("foxy fmt: failed to read {shown}: {e}");
                failed = true;
                continue;
            }
        };
        let formatted = match foxy::fmt::format_source(&source) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("foxy fmt: {shown}: {e}");
                failed = true;
                continue;
            }
        };
        if formatted == source {
            continue;
        }
        unformatted += 1;
        if check {
            println!("would reformat {shown}");
        } else if let Err(e) = std::fs::write(path, &formatted) {
            eprintln!("foxy fmt: failed to write {shown}: {e}");
            failed = true;
        } else {
            println!("formatted {shown}");
        }
    }

    if failed || (check && unformatted > 0) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Every `.foxy` file under `dir`, skipping hidden directories (`.git`, ...)
/// and build output (`target`), in a stable order.
fn collect_foxy_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if !name.starts_with('.') && name != "target" {
                collect_foxy_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "foxy") {
            out.push(path);
        }
    }
}

fn print_usage() {
    println!(
        "foxy — the Foxy language toolchain\n\
         \n\
         USAGE:\n\
         \x20   foxy               Start the REPL\n\
         \x20   foxy <command> [args]\n\
         \n\
         COMMANDS:\n\
         \x20   repl                     Start the REPL (same as no arguments)\n\
         \x20   run <path>               Check, then run a Foxy script\n\
         \x20   check <path>             Check table and column names without running\n\
         \x20   import <table.dbf> <database.db> [--encoding cp850]\n\
         \x20                            Copy a FoxPro/dBASE table into a SQLite database\n\
         \x20   fmt [--check] [path...]  Format .foxy files in place (default: current\n\
         \x20                            directory); --check only reports, for CI"
    );
    #[cfg(debug_assertions)]
    println!(
        "\x20   lex <path>               [debug] print the token stream for a file\n\
         \x20   parse <path>             [debug] print the parsed AST for a file"
    );
}
