mod repl;

use std::process::ExitCode;

use foxy::interpreter::Interpreter;
use foxy::lexer::Lexer;
use foxy::parser::Parser;

fn main() -> ExitCode {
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
    let (tokens, lines) = match Lexer::new(&source).tokenize_with_lines() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("foxy: lex error: {e}");
            return None;
        }
    };
    match Parser::with_lines(tokens, lines).parse_program() {
        Ok(program) => Some(program),
        Err(e) => {
            eprintln!("foxy: parse error: {e}");
            None
        }
    }
}

/// Checks table and column names against the database the script opens.
/// Prints each problem as `path:line: message`; true if there were none.
fn check_names(path: &str, program: &[foxy::ast::Stmt]) -> bool {
    let errors = foxy::check::check_program(program);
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
    if check_names(path, &program) {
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
    // Check first, so a typo'd table or column fails before anything runs
    // (and before any write happens).
    if !check_names(path, &program) {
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

    let tokens = match Lexer::new(&source).tokenize() {
        Ok(tokens) => tokens,
        Err(e) => {
            eprintln!("foxy: lex error: {e}");
            return ExitCode::FAILURE;
        }
    };

    match Parser::new(tokens).parse_program() {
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

fn cmd_fmt(paths: &[String]) -> ExitCode {
    if paths.is_empty() {
        println!("foxy fmt: not yet implemented (would format all .foxy files in the project)");
    } else {
        for path in paths {
            println!("foxy fmt: not yet implemented (would format {path})");
        }
    }
    ExitCode::SUCCESS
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
         \x20   repl             Start the REPL (same as no arguments)\n\
         \x20   run <path>       Check, then run a Foxy script\n\
         \x20   check <path>     Check table and column names without running\n\
         \x20   import <table.dbf> <database.db> [--encoding cp850]\n\
         \x20                    Copy a FoxPro/dBASE table into a SQLite database\n\
         \x20   fmt [path...]    Format Foxy source files (placeholder — not yet implemented)"
    );
    #[cfg(debug_assertions)]
    println!(
        "\x20   lex <path>       [debug] print the token stream for a file\n\
         \x20   parse <path>     [debug] print the parsed AST for a file"
    );
}
