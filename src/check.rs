//! Check-time validation: before a script runs, table and column names in
//! queries and writes are checked against the database the script opens, so
//! a typo fails before anything executes (Milestone 2 exit criterion).
//!
//! What is checked (see docs/grammar.md):
//! - the table after `from`, `into`, `update`, and `delete from`, and after
//!   `describe` and `browse` unless the name is a variable;
//! - selected columns, the field names of an `insert` record literal, and the
//!   columns after `set`;
//! - names used in `where` and `set` expressions, which must be a column of
//!   the table or a variable, parameter, or loop variable declared somewhere
//!   in the script.
//!
//! The checker is conservative so it never rejects a correct script:
//! - the database is the one named by the most recent `open "path"` above the
//!   query in the source; if it can't be opened now, queries are not checked;
//! - a `from` name that is also a variable anywhere in the script is treated
//!   as a cursor and skipped, since its fields aren't known until it runs.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OpenFlags};

use crate::ast::{Expr, Stmt};

#[derive(Debug, Clone, PartialEq)]
pub struct CheckError {
    /// Source line of the query or write (0 if unknown).
    pub line: usize,
    pub message: String,
}

/// Checks a parsed program and returns every problem found, in source order.
pub fn check_program(program: &[Stmt]) -> Vec<CheckError> {
    let mut declared = HashSet::new();
    collect_declared(program, &mut declared);
    let mut checker = Checker {
        declared,
        schema: None,
        errors: Vec::new(),
    };
    checker.stmts(program);
    checker.errors
}

/// Tables of one database: lowercase table name -> (real name, columns).
type Schema = HashMap<String, (String, Vec<String>)>;

struct Checker {
    /// Every variable, parameter, loop variable, and function name in the
    /// script. Scoping is ignored on purpose (conservative).
    declared: HashSet<String>,
    /// Schema of the most recently opened database; `None` before any
    /// `open`, or if that database couldn't be read.
    schema: Option<Schema>,
    errors: Vec<CheckError>,
}

impl Checker {
    fn stmts(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            self.stmt(stmt);
        }
    }

    fn stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Open(path) => self.schema = load_schema(path),
            Stmt::VarDecl { value, .. } | Stmt::Assign { value, .. } => self.expr(value),
            Stmt::ExprStmt { expr, .. } => self.expr(expr),
            Stmt::Return { value, .. } => {
                if let Some(e) = value {
                    self.expr(e);
                }
            }
            Stmt::FnDecl { body, .. } => self.stmts(body),
            Stmt::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.expr(condition);
                self.stmts(then_branch);
                if let Some(else_branch) = else_branch {
                    self.stmts(else_branch);
                }
            }
            Stmt::While {
                condition, body, ..
            } => {
                self.expr(condition);
                self.stmts(body);
            }
            Stmt::For { iterable, body, .. } => {
                self.expr(iterable);
                self.stmts(body);
            }
            Stmt::Import(_) => {}
            Stmt::Insert {
                table,
                record,
                line,
            } => {
                self.expr(record);
                if let Some(columns) = self.table(table, *line)
                    && let Expr::Record(fields) = record
                {
                    for (field, _) in fields {
                        self.column(table, &columns, field, *line);
                    }
                }
            }
            Stmt::Update {
                table,
                assignments,
                where_clause,
                line,
            } => {
                for (_, value) in assignments {
                    self.expr(value);
                }
                self.expr(where_clause);
                if let Some(columns) = self.table(table, *line) {
                    for (column, value) in assignments {
                        self.column(table, &columns, column, *line);
                        self.names_in(value, table, &columns, "set", *line);
                    }
                    self.names_in(where_clause, table, &columns, "where", *line);
                }
            }
            Stmt::Delete {
                table,
                where_clause,
                line,
            } => {
                self.expr(where_clause);
                if let Some(columns) = self.table(table, *line) {
                    self.names_in(where_clause, table, &columns, "where", *line);
                }
            }
            Stmt::Browse { name, line } => self.table_unless_variable(name, *line),
        }
    }

    /// Walks an expression looking for `select`s to check.
    fn expr(&mut self, expr: &Expr) {
        for_each_child(expr, &mut |child| self.expr(child));
        if let Expr::Describe { name, line } = expr {
            self.table_unless_variable(name, *line);
        }
        if let Expr::Select {
            columns,
            table,
            where_clause,
            line,
        } = expr
        {
            if self.declared.contains(table) {
                return; // a cursor: fields unknown until it runs
            }
            if let Some(table_columns) = self.table(table, *line) {
                for column in columns {
                    self.column(table, &table_columns, column, *line);
                }
                if let Some(w) = where_clause {
                    self.names_in(w, table, &table_columns, "where", *line);
                }
            }
        }
    }

    /// `describe name` and `browse name`: a name that isn't a variable must
    /// be a table.
    fn table_unless_variable(&mut self, name: &str, line: usize) {
        if !self.declared.contains(name) {
            self.table(name, line);
        }
    }

    /// The columns of `table`, or `None` if the schema is unknown or the
    /// table doesn't exist (reporting the latter).
    fn table(&mut self, table: &str, line: usize) -> Option<Vec<String>> {
        let schema = self.schema.as_ref()?;
        match schema.get(&table.to_lowercase()) {
            Some((_, columns)) => Some(columns.clone()),
            None => {
                let mut names: Vec<&str> = schema.values().map(|(n, _)| n.as_str()).collect();
                names.sort_unstable();
                self.error(
                    line,
                    format!("unknown table '{table}' (tables: {})", names.join(", ")),
                );
                None
            }
        }
    }

    fn column(&mut self, table: &str, columns: &[String], name: &str, line: usize) {
        if !columns.iter().any(|c| c.eq_ignore_ascii_case(name)) {
            self.error(
                line,
                format!(
                    "unknown column '{name}' in '{table}' (columns: {})",
                    columns.join(", ")
                ),
            );
        }
    }

    /// Reports names in a `where`/`set` expression that are neither a column
    /// of the table nor declared anywhere in the script. Function names in
    /// call position and nested selects (checked on their own) are skipped.
    fn names_in(
        &mut self,
        expr: &Expr,
        table: &str,
        columns: &[String],
        clause: &str,
        line: usize,
    ) {
        let mut unknown = Vec::new();
        free_names(expr, &mut |name| {
            let is_column = columns.iter().any(|c| c.eq_ignore_ascii_case(name));
            if !is_column && !self.declared.contains(name) && !unknown.contains(&name.to_string()) {
                unknown.push(name.to_string());
            }
        });
        for name in unknown {
            self.error(
                line,
                format!(
                    "unknown name '{name}' in {clause}: not a column of '{table}' or a variable (columns: {})",
                    columns.join(", ")
                ),
            );
        }
    }

    fn error(&mut self, line: usize, message: String) {
        self.errors.push(CheckError { line, message });
    }
}

/// Reads every table and its columns from the database at `path`, opened
/// read-only. `None` if it can't be read; the run will report that itself.
fn load_schema(path: &str) -> Option<Schema> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')")
        .ok()?;
    let tables: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    let mut schema = Schema::new();
    for table in tables {
        // `table_xinfo`, unlike `table_info`, includes generated columns,
        // which can be selected like any other.
        let mut info = conn
            .prepare(&format!(
                "PRAGMA table_xinfo(\"{}\")",
                table.replace('"', "\"\"")
            ))
            .ok()?;
        let columns: Vec<String> = info
            .query_map([], |r| r.get(1))
            .ok()?
            .collect::<Result<_, _>>()
            .ok()?;
        schema.insert(table.to_lowercase(), (table, columns));
    }
    Some(schema)
}

/// Every name the script declares: variables, assignments' targets,
/// functions, parameters, and loop variables.
fn collect_declared(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::VarDecl { name, .. } | Stmt::Assign { name, .. } => {
                out.insert(name.clone());
            }
            Stmt::FnDecl {
                name, params, body, ..
            } => {
                out.insert(name.clone());
                out.extend(params.iter().map(|p| p.name.clone()));
                collect_declared(body, out);
            }
            Stmt::For { var_name, body, .. } => {
                out.insert(var_name.clone());
                collect_declared(body, out);
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                collect_declared(then_branch, out);
                if let Some(e) = else_branch {
                    collect_declared(e, out);
                }
            }
            Stmt::While { body, .. } => collect_declared(body, out),
            _ => {}
        }
    }
}

/// Calls `f` on each direct child expression of `expr`.
fn for_each_child(expr: &Expr, f: &mut dyn FnMut(&Expr)) {
    match expr {
        Expr::List(items) => items.iter().for_each(&mut *f),
        Expr::Record(fields) => fields.iter().for_each(|(_, e)| f(e)),
        Expr::Unary { expr, .. } => f(expr),
        Expr::Binary { left, right, .. } | Expr::Logical { left, right, .. } => {
            f(left);
            f(right);
        }
        Expr::Call { callee, args } => {
            f(callee);
            args.iter().for_each(&mut *f);
        }
        Expr::FieldAccess { target, .. } => f(target),
        Expr::Index { target, index } => {
            f(target);
            f(index);
        }
        Expr::Try(e) | Expr::Ok(e) | Expr::Err(e) => f(e),
        Expr::Select { where_clause, .. } => {
            if let Some(w) = where_clause {
                f(w);
            }
        }
        Expr::Describe { .. }
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Str(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::Ident(_) => {}
    }
}

/// Calls `f` on each plain name used as a value in `expr`: not function
/// names being called, not field names after `.`, and not inside nested
/// selects, which have their own table.
fn free_names(expr: &Expr, f: &mut dyn FnMut(&str)) {
    match expr {
        Expr::Ident(name) => f(name),
        Expr::Call { callee, args } => {
            if !matches!(**callee, Expr::Ident(_)) {
                free_names(callee, f);
            }
            args.iter().for_each(|a| free_names(a, f));
        }
        Expr::Select { .. } => {}
        other => for_each_child(other, &mut |child| free_names(child, f)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn temp_db(name: &str) -> (std::path::PathBuf, String) {
        let path = std::env::temp_dir().join(format!("foxy_check_{name}.db"));
        let _ = std::fs::remove_file(&path);
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE customers (name TEXT, age INTEGER, city TEXT);")
            .unwrap();
        let escaped = path.to_str().unwrap().replace('\\', "\\\\");
        (path, escaped)
    }

    fn check(src: &str) -> Vec<CheckError> {
        let (tokens, spans) = Lexer::new(src).tokenize_with_spans().unwrap();
        let program = Parser::with_spans(tokens, spans).parse_program().unwrap();
        check_program(&program)
    }

    fn messages(src: &str) -> Vec<String> {
        check(src).into_iter().map(|e| e.message).collect()
    }

    #[test]
    fn a_correct_script_has_no_errors() {
        let (path, db) = temp_db("ok");
        let src = format!(
            r#"open "{db}"
fn older(a: int, limit: int) -> bool {{
    return a > limit
}}
var limit = 18
var adults = select name, age from customers where older(age, limit)
var names = select name from adults where age > 30
insert into customers {{ name: "Fay", age: 40 }}
update customers set age = age + 1 where name == "Fay"
delete from customers where age < limit"#
        );
        assert_eq!(check(&src), vec![]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reports_typos_with_their_line() {
        let (path, db) = temp_db("typos");
        let src = format!(
            r#"open "{db}"

var a = select nmae from customers
var b = select name from custmers"#
        );
        let errors = check(&src);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(errors[0].line, 3);
        assert!(
            errors[0]
                .message
                .starts_with("unknown column 'nmae' in 'customers'")
        );
        assert_eq!(errors[1].line, 4);
        assert!(errors[1].message.starts_with("unknown table 'custmers'"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn checks_where_set_and_insert_names() {
        let (path, db) = temp_db("names");
        let src = format!(
            r#"open "{db}"
var a = select name from customers where agee > 1
insert into customers {{ nmae: "Fay" }}
update customers set aeg = 1 where true
update customers set age = agee where true
delete from customers where citty == "Olympia""#
        );
        let m = messages(&src);
        assert_eq!(m.len(), 5, "{m:?}");
        assert!(m[0].starts_with("unknown name 'agee' in where"));
        assert!(m[1].starts_with("unknown column 'nmae'"));
        assert!(m[2].starts_with("unknown column 'aeg'"));
        assert!(m[3].starts_with("unknown name 'agee' in set"));
        assert!(m[4].starts_with("unknown name 'citty' in where"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn queries_inside_functions_and_loops_are_checked() {
        let (path, db) = temp_db("nested");
        let src = format!(
            r#"open "{db}"
fn f() -> int {{
    for r in select nmae from customers {{
        print(r)
    }}
    return 0
}}"#
        );
        assert_eq!(check(&src).len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn skips_what_it_cannot_know() {
        // No open: nothing to check against.
        assert_eq!(check("var a = select nmae from customers"), vec![]);
        // An open that can't be read now: the run will report it.
        assert_eq!(
            check("open \"/no/such/foxy.db\"\nvar a = select nmae from customers"),
            vec![]
        );
        // A cursor: its fields are only known at run time.
        let (path, db) = temp_db("cursor");
        let src = format!(
            r#"open "{db}"
var people = [{{ anything: 1 }}]
var a = select anything from people"#
        );
        assert_eq!(check(&src), vec![]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn describe_of_an_unknown_table_is_reported() {
        let (path, db) = temp_db("describe");
        let src = format!(
            r#"open "{db}"
var d = describe custmers
var people = [{{ a: 1 }}]
var e = describe people"#
        );
        let errors = check(&src);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].message.starts_with("unknown table 'custmers'"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn browse_of_an_unknown_table_is_reported() {
        let (path, db) = temp_db("browse");
        let src = format!(
            r#"open "{db}"
browse customers
browse custmers
var people = [{{ a: 1 }}]
browse people"#
        );
        let errors = check(&src);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].line, 3);
        assert!(errors[0].message.starts_with("unknown table 'custmers'"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn generated_columns_are_known() {
        let (path, db) = temp_db("generated");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE sized (w INTEGER, area INTEGER AS (w * w));")
            .unwrap();
        let src = format!(
            r#"open "{db}"
var a = select area from sized"#
        );
        assert_eq!(check(&src), vec![]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn column_and_table_names_are_case_insensitive() {
        let (path, db) = temp_db("case");
        let src = format!(
            r#"open "{db}"
var a = select NAME from Customers where AGE > 1"#
        );
        assert_eq!(check(&src), vec![]);
        let _ = std::fs::remove_file(&path);
    }
}
