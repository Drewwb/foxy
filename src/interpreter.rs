use std::collections::HashMap;

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OpenFlags, config::DbConfig};

use crate::ast::{BinOp, Expr, LogicalOp, Param, Stmt, TypeExpr, UnaryOp};
use crate::browse::{self, Grid};
use crate::types::{self, TypeError};
use crate::value::Value;

/// One level of variables, plus the declared type of any that were
/// annotated (`var x: T = ...` or a typed parameter), so reassigning them is
/// checked and converted like the declaration was (typing spec D4, D5).
#[derive(Debug, Clone, Default)]
pub struct Scope {
    values: HashMap<String, Value>,
    declared: HashMap<String, TypeExpr>,
}

impl Scope {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }

    /// Binds `name`, replacing any earlier binding in this scope along with
    /// its declared type.
    fn declare(&mut self, name: String, value: Value, ty: Option<TypeExpr>) {
        match ty {
            Some(ty) => self.declared.insert(name.clone(), ty),
            None => self.declared.remove(&name),
        };
        self.values.insert(name, value);
    }
}

impl FromIterator<(String, Value)> for Scope {
    fn from_iter<I: IntoIterator<Item = (String, Value)>>(iter: I) -> Self {
        Scope {
            values: iter.into_iter().collect(),
            declared: HashMap::new(),
        }
    }
}

type ScopeStack = Vec<Scope>;

#[derive(Debug, Clone, PartialEq)]
struct FunctionDef {
    params: Vec<Param>,
    return_type: Option<TypeExpr>,
    body: Vec<Stmt>,
}

impl FunctionDef {
    /// The name and definition of a `fn` declaration, or `None` for any
    /// other statement.
    fn from_decl(stmt: &Stmt) -> Option<(String, FunctionDef)> {
        let Stmt::FnDecl {
            name,
            params,
            return_type,
            body,
            ..
        } = stmt
        else {
            return None;
        };
        Some((
            name.clone(),
            FunctionDef {
                params: params.clone(),
                return_type: return_type.clone(),
                body: body.clone(),
            },
        ))
    }
}

/// Checks a value crossing an annotation (typing spec D4), converting an
/// `int` to a `float` where one is expected (D5). `place` names the
/// boundary for the error message, e.g. "d(): argument 'n'".
fn cross(ty: &TypeExpr, value: Value, place: impl FnOnce() -> String) -> SigResult<Value> {
    types::conform(ty, value).map_err(|rejected| {
        Signal::Fatal(match rejected.error {
            TypeError::BadType(why) => format!("{}: bad type annotation: {why}", place()),
            TypeError::Mismatch => format!(
                "{} expects {ty}, got {}",
                place(),
                types::describe(&rejected.value)
            ),
        })
    })
}

/// Unwinding signal threaded through statement/expression evaluation.
/// `Fatal` always halts the whole program; `Return`/`Propagate` are caught
/// at the nearest function-call boundary (or the top of the program, for
/// top-level code).
enum Signal {
    Return(Value),
    Propagate(Value),
    Fatal(String),
}

type SigResult<T> = Result<T, Signal>;

/// Lets the SQL helpers, which `browse` shares and which can only fail
/// fatally, return plain `String` errors and still work with `?` here.
impl From<String> for Signal {
    fn from(message: String) -> Self {
        Signal::Fatal(message)
    }
}

/// A whole table read from the database: column names, rows in column order,
/// and (when asked for) each row's SQLite rowid.
pub(crate) struct TableData {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Vec<Value>>,
    pub(crate) rowids: Vec<i64>,
}

/// Maximum nesting of Foxy function calls. Deep (usually runaway) recursion
/// becomes a Foxy runtime error instead of overflowing the host stack and
/// aborting the whole process -- which in the REPL would lose the session.
/// The `foxy` binary runs the interpreter on a thread with a large stack
/// (see `main.rs`) so this limit is always hit first.
pub const MAX_CALL_DEPTH: usize = 1000;

pub struct Interpreter {
    functions: HashMap<String, FunctionDef>,
    call_depth: usize,
    /// The database opened by the most recent `open` statement, if any.
    db: Option<Connection>,
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

impl Interpreter {
    pub fn new() -> Self {
        Interpreter {
            functions: HashMap::new(),
            call_depth: 0,
            db: None,
        }
    }

    /// Runs a whole program in a fresh top-level scope: hoists `fn`
    /// declarations first (so call order doesn't matter), then executes the
    /// remaining top-level statements in order, as if they were the body of
    /// an implicit `main`. This is what `foxy run` uses.
    pub fn run_program(&mut self, program: &[Stmt]) -> Result<(), String> {
        let mut scopes: Vec<Scope> = vec![Scope::new()];
        self.run_in_scopes(program, &mut scopes)
    }

    /// Same as [`Self::run_program`], but against a scope stack the caller
    /// owns and can reuse across calls -- what the REPL uses to keep
    /// variables and functions alive between lines.
    pub fn run_in_scopes(
        &mut self,
        program: &[Stmt],
        scopes: &mut Vec<Scope>,
    ) -> Result<(), String> {
        self.functions
            .extend(program.iter().filter_map(FunctionDef::from_decl));

        for stmt in program {
            if matches!(stmt, Stmt::FnDecl { .. }) {
                continue;
            }
            match self.exec_stmt(stmt, scopes) {
                Ok(()) => {}
                Err(Signal::Return(_)) => break,
                Err(Signal::Propagate(v)) => {
                    return Err(format!("unhandled error propagated to top level: {v}"));
                }
                Err(Signal::Fatal(msg)) => return Err(msg),
            }
        }
        Ok(())
    }

    /// Evaluates a single expression against a persistent scope stack and
    /// returns its value, for the REPL's "bare expression prints its value"
    /// behavior. `return`/`?` at this level (outside any function) are
    /// reported as errors rather than silently doing something surprising.
    pub fn eval_repl_expr(
        &mut self,
        expr: &Expr,
        scopes: &mut Vec<Scope>,
    ) -> Result<Value, String> {
        match self.eval_expr(expr, scopes) {
            Ok(v) => Ok(v),
            Err(Signal::Fatal(msg)) => Err(msg),
            Err(Signal::Propagate(v)) => {
                Err(format!("unhandled error propagated to top level: {v}"))
            }
            Err(Signal::Return(_)) => Err("'return' is not valid outside a function".to_string()),
        }
    }

    fn exec_block(&mut self, stmts: &[Stmt], scopes: &mut ScopeStack) -> SigResult<()> {
        scopes.push(Scope::new());
        let result = self.exec_stmts(stmts, scopes);
        scopes.pop();
        result
    }

    fn exec_stmts(&mut self, stmts: &[Stmt], scopes: &mut ScopeStack) -> SigResult<()> {
        for stmt in stmts {
            self.exec_stmt(stmt, scopes)?;
        }
        Ok(())
    }

    fn exec_stmt(&mut self, stmt: &Stmt, scopes: &mut ScopeStack) -> SigResult<()> {
        match stmt {
            Stmt::VarDecl {
                name,
                type_expr,
                value,
                ..
            } => {
                let mut v = self.eval_expr(value, scopes)?;
                // A declaration is a boundary too: `var total: float = 0`
                // must hold a float, so later arithmetic is float arithmetic.
                if let Some(ty) = type_expr {
                    v = cross(ty, v, || format!("var '{name}'"))?;
                }
                scopes
                    .last_mut()
                    .expect("scope stack is never empty")
                    .declare(name.clone(), v, type_expr.clone());
                Ok(())
            }
            Stmt::Assign { name, value, .. } => {
                let v = self.eval_expr(value, scopes)?;
                let Some(scope) = scopes
                    .iter_mut()
                    .rev()
                    .find(|s| s.values.contains_key(name))
                else {
                    return Err(Signal::Fatal(format!(
                        "cannot assign to undefined variable '{name}'"
                    )));
                };
                // A declared variable keeps its type: `total = 5` stores 5.0
                // into a `var total: float`, and `total = "x"` is an error.
                let v = match scope.declared.get(name) {
                    Some(ty) => cross(ty, v, || format!("assignment to '{name}'"))?,
                    None => v,
                };
                scope.values.insert(name.clone(), v);
                Ok(())
            }
            // Top-level `fn`s are hoisted before execution and never reach
            // here. One that does is nested inside a block; until there's a
            // decision on how nested functions scope (closures? visibility?),
            // say so loudly rather than silently dropping the declaration.
            Stmt::FnDecl { name, .. } => Err(Signal::Fatal(format!(
                "fn '{name}' is declared inside a block; only top-level fn declarations are supported for now"
            ))),
            Stmt::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                let cond = self.eval_bool(condition, scopes)?;
                if cond {
                    self.exec_block(then_branch, scopes)
                } else if let Some(else_branch) = else_branch {
                    self.exec_block(else_branch, scopes)
                } else {
                    Ok(())
                }
            }
            Stmt::While {
                condition, body, ..
            } => {
                while self.eval_bool(condition, scopes)? {
                    self.exec_block(body, scopes)?;
                }
                Ok(())
            }
            Stmt::For {
                var_name,
                iterable,
                body,
                ..
            } => {
                let items = match self.eval_expr(iterable, scopes)? {
                    Value::List(items) => items,
                    other => {
                        return Err(Signal::Fatal(format!(
                            "'for ... in' expects a list, got {other}"
                        )));
                    }
                };
                for item in items {
                    scopes.push(Scope::from_iter([(var_name.clone(), item)]));
                    let result = self.exec_stmts(body, scopes);
                    scopes.pop();
                    result?;
                }
                Ok(())
            }
            Stmt::Return { value, .. } => {
                let v = match value {
                    Some(e) => self.eval_expr(e, scopes)?,
                    None => Value::Null,
                };
                Err(Signal::Return(v))
            }
            Stmt::Import(_) => Ok(()), // module resolution is out of scope until Den (Milestone 4)
            Stmt::Insert { table, record, .. } => self.exec_insert(table, record, scopes),
            Stmt::Update {
                table,
                assignments,
                where_clause,
                ..
            } => self.exec_update(table, assignments, where_clause, scopes),
            Stmt::Delete {
                table,
                where_clause,
                ..
            } => self.exec_delete(table, where_clause, scopes),
            Stmt::Browse { name, .. } => self.exec_browse(name, scopes),
            Stmt::Open(path) => {
                // No CREATE flag: opening a path that doesn't exist is an
                // error, so a typo'd filename can't silently make an empty db.
                let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let conn = Connection::open_with_flags(path, flags)
                    .map_err(|e| Signal::Fatal(format!("cannot open database '{path}': {e}")))?;
                // SQLite's legacy "double-quoted string" mode would turn a
                // misspelled quoted column name into a text literal instead of
                // an error. Turn it off so typos fail loudly.
                conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)
                    .map_err(|e| Signal::Fatal(format!("cannot configure database: {e}")))?;
                self.db = Some(conn);
                Ok(())
            }
            Stmt::ExprStmt { expr, .. } => {
                self.eval_expr(expr, scopes)?;
                Ok(())
            }
        }
    }

    fn eval_bool(&mut self, expr: &Expr, scopes: &mut ScopeStack) -> SigResult<bool> {
        match self.eval_expr(expr, scopes)? {
            Value::Bool(b) => Ok(b),
            other => Err(Signal::Fatal(format!(
                "condition must be a bool, got {other}"
            ))),
        }
    }

    fn eval_expr(&mut self, expr: &Expr, scopes: &mut ScopeStack) -> SigResult<Value> {
        match expr {
            Expr::Int(n) => Ok(Value::Int(*n)),
            Expr::Float(n) => Ok(Value::Float(*n)),
            Expr::Str(s) => Ok(Value::Str(s.clone())),
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Null => Ok(Value::Null),
            Expr::Ident(name) => {
                for scope in scopes.iter().rev() {
                    if let Some(v) = scope.get(name) {
                        return Ok(v.clone());
                    }
                }
                Err(Signal::Fatal(format!("undefined variable '{name}'")))
            }
            Expr::List(elements) => {
                let mut values = Vec::with_capacity(elements.len());
                for e in elements {
                    values.push(self.eval_expr(e, scopes)?);
                }
                Ok(Value::List(values))
            }
            Expr::Record(fields) => {
                let mut values = Vec::with_capacity(fields.len());
                for (name, e) in fields {
                    values.push((name.clone(), self.eval_expr(e, scopes)?));
                }
                Ok(Value::Record(values))
            }
            Expr::Unary { op, expr } => {
                let v = self.eval_expr(expr, scopes)?;
                match (op, v) {
                    (UnaryOp::Neg, Value::Int(n)) => n
                        .checked_neg()
                        .map(Value::Int)
                        .ok_or_else(|| Signal::Fatal("integer overflow".to_string())),
                    (UnaryOp::Neg, Value::Float(n)) => Ok(Value::Float(-n)),
                    (UnaryOp::Not, Value::Bool(b)) => Ok(Value::Bool(!b)),
                    (op, other) => Err(Signal::Fatal(format!(
                        "unary '{}' is not defined for {}",
                        match op {
                            UnaryOp::Neg => "-",
                            UnaryOp::Not => "!",
                        },
                        types::describe(&other)
                    ))),
                }
            }
            Expr::Logical { op, left, right } => {
                let word = match op {
                    LogicalOp::And => "and",
                    LogicalOp::Or => "or",
                };
                let as_bool = |v: Value, side: &str| match v {
                    Value::Bool(b) => Ok(b),
                    other => Err(Signal::Fatal(format!(
                        "'{word}' needs a bool on the {side}, got {other}"
                    ))),
                };
                let l = as_bool(self.eval_expr(left, scopes)?, "left")?;
                // Short-circuit: `false and _` is false, `true or _` is true.
                if (*op == LogicalOp::And && !l) || (*op == LogicalOp::Or && l) {
                    return Ok(Value::Bool(l));
                }
                let r = as_bool(self.eval_expr(right, scopes)?, "right")?;
                Ok(Value::Bool(r))
            }
            Expr::Binary { op, left, right } => {
                let l = self.eval_expr(left, scopes)?;
                let r = self.eval_expr(right, scopes)?;
                eval_binary(*op, l, r).map_err(Signal::Fatal)
            }
            Expr::Call { callee, args } => self.eval_call(callee, args, scopes),
            Expr::Index { target, index } => {
                let items = match self.eval_expr(target, scopes)? {
                    Value::List(items) => items,
                    other => {
                        return Err(Signal::Fatal(format!(
                            "cannot index into {other}; only lists can be indexed"
                        )));
                    }
                };
                let i = match self.eval_expr(index, scopes)? {
                    Value::Int(i) => i,
                    other => {
                        return Err(Signal::Fatal(format!(
                            "list index must be an int, got {other}"
                        )));
                    }
                };
                usize::try_from(i)
                    .ok()
                    .and_then(|i| items.into_iter().nth(i))
                    .ok_or_else(|| Signal::Fatal(format!("index {i} is out of range")))
            }
            Expr::FieldAccess { target, field } => match self.eval_expr(target, scopes)? {
                Value::Record(fields) => fields
                    .into_iter()
                    .find(|(name, _)| name == field)
                    .map(|(_, v)| v)
                    .ok_or_else(|| Signal::Fatal(format!("record has no field '{field}'"))),
                other => Err(Signal::Fatal(format!(
                    "cannot access field '{field}' on {other}"
                ))),
            },
            Expr::Try(inner) => match self.eval_expr(inner, scopes)? {
                Value::Result(Ok(v)) => Ok(*v),
                Value::Result(Err(v)) => Err(Signal::Propagate(*v)),
                other => Err(Signal::Fatal(format!(
                    "'?' can only be used on a Result value, got {other}"
                ))),
            },
            Expr::Ok(inner) => Ok(Value::Result(Ok(Box::new(self.eval_expr(inner, scopes)?)))),
            Expr::Err(inner) => Ok(Value::Result(Err(Box::new(self.eval_expr(inner, scopes)?)))),
            Expr::Describe { name, .. } => self.eval_describe(name, scopes),
            Expr::Select {
                columns,
                table,
                where_clause,
                ..
            } => self.eval_select(columns, table, where_clause.as_deref(), scopes),
        }
    }

    /// The open database, or a clear error if `open` hasn't run yet.
    fn db(&self) -> SigResult<&Connection> {
        self.db.as_ref().ok_or_else(|| {
            Signal::Fatal("no database is open; use `open \"file.db\"` first".to_string())
        })
    }

    /// `insert into table record`: the record's fields become the columns.
    fn exec_insert(
        &mut self,
        table: &str,
        record: &Expr,
        scopes: &mut ScopeStack,
    ) -> SigResult<()> {
        let fields = match self.eval_expr(record, scopes)? {
            Value::Record(fields) => fields,
            other => {
                return Err(Signal::Fatal(format!(
                    "insert expects a record like {{ name: \"Ann\" }}, got {other}"
                )));
            }
        };
        let db = self.db()?;
        let columns = fetch_table(db, table, false)?.columns;
        insert_record(db, table, &columns, &fields)?;
        Ok(())
    }

    /// `update table set ... where ...`. Every row's `where` (and, for
    /// matching rows, every new value) is evaluated first; then all changes are
    /// written in one transaction, so an error leaves the table untouched.
    fn exec_update(
        &mut self,
        table: &str,
        assignments: &[(String, Expr)],
        where_clause: &Expr,
        scopes: &mut ScopeStack,
    ) -> SigResult<()> {
        let data = fetch_table(self.db()?, table, true)?;
        let mut targets = Vec::with_capacity(assignments.len());
        for (column, _) in assignments {
            targets.push(resolve_column(table, &data.columns, column)?);
        }

        let mut changes = Vec::new();
        for (row, rowid) in data.rows.into_iter().zip(data.rowids) {
            scopes.push(data.columns.iter().cloned().zip(row).collect());
            let outcome = self.eval_update_row(assignments, where_clause, scopes);
            scopes.pop();
            if let Some(new_values) = outcome? {
                changes.push((rowid, new_values));
            }
        }

        write_rows(self.db()?, &update_sql(table, &targets), changes, "update")?;
        Ok(())
    }

    /// For one row (already in scope): `None` if `where` is false, otherwise
    /// the new value for each assignment, converted for SQLite.
    fn eval_update_row(
        &mut self,
        assignments: &[(String, Expr)],
        where_clause: &Expr,
        scopes: &mut ScopeStack,
    ) -> SigResult<Option<Vec<SqlValue>>> {
        if !self.eval_bool(where_clause, scopes)? {
            return Ok(None);
        }
        let mut values = Vec::with_capacity(assignments.len());
        for (column, expr) in assignments {
            values.push(to_sql(column, &self.eval_expr(expr, scopes)?)?);
        }
        Ok(Some(values))
    }

    /// `delete from table where ...`, evaluated and applied like `update`.
    fn exec_delete(
        &mut self,
        table: &str,
        where_clause: &Expr,
        scopes: &mut ScopeStack,
    ) -> SigResult<()> {
        let data = fetch_table(self.db()?, table, true)?;
        let mut doomed = Vec::new();
        for (row, rowid) in data.rows.into_iter().zip(data.rowids) {
            scopes.push(data.columns.iter().cloned().zip(row).collect());
            let keep = self.eval_bool(where_clause, scopes);
            scopes.pop();
            if keep? {
                doomed.push((rowid, Vec::new()));
            }
        }
        write_rows(self.db()?, &delete_sql(table), doomed, "delete")?;
        Ok(())
    }

    /// `browse name`: like `from`, a variable holding a list of records wins
    /// over a table. A list opens read-only (edits would have nowhere to go);
    /// a table opens editable. Returns once the user is done.
    fn exec_browse(&self, name: &str, scopes: &ScopeStack) -> SigResult<()> {
        let grid = match find_variable(scopes, name) {
            Some(value) => {
                let (columns, rows) = rows_from_records(name, value)?;
                Grid::List {
                    name: name.to_string(),
                    columns,
                    rows,
                }
            }
            None => Grid::Table {
                db: self.db()?,
                name: name.to_string(),
            },
        };
        Ok(browse::browse(&grid)?)
    }

    /// `describe name`: one record per column with its `column` name, `type`,
    /// and number of `nulls`. Like `from`, a variable holding a list of
    /// records wins over a table. For a table, `type` is the declared SQLite
    /// type ("any" if none); for a list, it's the Foxy types seen, joined
    /// with `|` ("null" if every value is null).
    fn eval_describe(&self, name: &str, scopes: &ScopeStack) -> SigResult<Value> {
        let (columns, rows, types) = match find_variable(scopes, name) {
            Some(value) => {
                let (columns, rows) = rows_from_records(name, value)?;
                let types = (0..columns.len()).map(|i| seen_types(&rows, i)).collect();
                (columns, rows, types)
            }
            None => {
                let db = self.db()?;
                let data = fetch_table(db, name, false)?;
                let types: Vec<String> = table_columns(db, name)?
                    .into_iter()
                    .map(|(_, declared)| declared)
                    .collect();
                (data.columns, data.rows, types)
            }
        };

        let mut out = Vec::with_capacity(columns.len());
        for (i, (column, type_text)) in columns.into_iter().zip(types).enumerate() {
            let nulls = rows.iter().filter(|row| row[i] == Value::Null).count();
            out.push(Value::Record(vec![
                ("column".into(), Value::Str(column)),
                ("type".into(), Value::Str(type_text)),
                ("nulls".into(), Value::Int(nulls as i64)),
            ]));
        }
        Ok(Value::List(out))
    }

    /// Evaluates a `select`: reads the source, keeps the rows where the
    /// `where` expression is true, and returns the chosen columns of each
    /// kept row as a record, fields in the order they were selected.
    ///
    /// The source after `from` is a variable holding a list of records if one
    /// with that name is in scope (a "cursor", so query results can be queried
    /// again), otherwise a table in the open database.
    ///
    /// Inside `where`, every column of the current row is in scope by name,
    /// including columns that aren't selected. Columns shadow variables of
    /// the same name, like in SQL.
    fn eval_select(
        &mut self,
        columns: &[String],
        table: &str,
        where_clause: Option<&Expr>,
        scopes: &mut ScopeStack,
    ) -> SigResult<Value> {
        let (column_names, rows) = match find_variable(scopes, table) {
            Some(value) => {
                let (column_names, rows) = rows_from_records(table, value)?;
                if rows.is_empty() {
                    // An empty cursor has no known columns to check against.
                    return Ok(Value::List(Vec::new()));
                }
                (column_names, rows)
            }
            None => {
                let data = fetch_table(self.db()?, table, false)?;
                (data.columns, data.rows)
            }
        };

        // Resolve each selected column to its position up front, so a typo
        // fails even when the table is empty. SQLite names are case-insensitive.
        let mut picks = Vec::with_capacity(columns.len());
        for col in columns {
            picks.push((col.clone(), column_index(table, &column_names, col)?));
        }

        let mut out = Vec::new();
        for row in rows {
            if let Some(condition) = where_clause {
                scopes.push(
                    column_names
                        .iter()
                        .cloned()
                        .zip(row.iter().cloned())
                        .collect(),
                );
                let keep = self.eval_bool(condition, scopes);
                scopes.pop();
                if !keep? {
                    continue;
                }
            }
            let fields = picks
                .iter()
                .map(|(name, i)| (name.clone(), row[*i].clone()))
                .collect();
            out.push(Value::Record(fields));
        }
        Ok(Value::List(out))
    }

    fn eval_call(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        scopes: &mut ScopeStack,
    ) -> SigResult<Value> {
        let Expr::Ident(name) = callee else {
            return Err(Signal::Fatal(
                "only calling a plain function name is supported right now".to_string(),
            ));
        };

        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.eval_expr(arg, scopes)?);
        }

        if let Some(result) = call_builtin(name, &values) {
            return result;
        }

        let Some(func) = self.functions.get(name).cloned() else {
            return Err(Signal::Fatal(format!("undefined function '{name}'")));
        };

        if func.params.len() != values.len() {
            return Err(Signal::Fatal(format!(
                "function '{name}' expects {} argument(s), got {}",
                func.params.len(),
                values.len()
            )));
        }

        if self.call_depth >= MAX_CALL_DEPTH {
            return Err(Signal::Fatal(format!(
                "maximum call depth ({MAX_CALL_DEPTH}) exceeded in '{name}' -- runaway recursion?"
            )));
        }

        let mut locals = Scope::new();
        for (param, value) in func.params.iter().zip(values) {
            let value = cross(&param.type_expr, value, || {
                format!("{name}(): argument '{}'", param.name)
            })?;
            locals.declare(param.name.clone(), value, Some(param.type_expr.clone()));
        }

        let mut fn_scopes: ScopeStack = vec![locals];
        self.call_depth += 1;
        let result = self.exec_stmts(&func.body, &mut fn_scopes);
        self.call_depth -= 1;
        let returned = match result {
            Ok(()) => Value::Null,
            Err(Signal::Return(v)) => v,
            Err(Signal::Propagate(v)) => Value::Result(Err(Box::new(v))),
            Err(Signal::Fatal(msg)) => return Err(Signal::Fatal(msg)),
        };
        match &func.return_type {
            Some(ty) => cross(ty, returned, || format!("{name}(): return value")),
            None => Ok(returned),
        }
    }
}

/// The value of variable `name` in the innermost scope that has it, if any.
/// `from`, `describe`, and `browse` use this to let a variable win over a
/// table of the same name.
fn find_variable(scopes: &ScopeStack, name: &str) -> Option<Value> {
    scopes
        .iter()
        .rev()
        .find_map(|scope| scope.get(name))
        .cloned()
}

/// Turns a variable used as a `select` source into columns and rows. It must
/// hold a list of records. Columns are every field name seen, in first-seen
/// order; a record missing a field contributes `null` for it.
fn rows_from_records(name: &str, value: Value) -> SigResult<(Vec<String>, Vec<Vec<Value>>)> {
    let not_queryable = || {
        Signal::Fatal(format!(
            "cannot select from '{name}': it is not a list of records"
        ))
    };
    let Value::List(items) = value else {
        return Err(not_queryable());
    };

    let mut records = Vec::with_capacity(items.len());
    let mut column_names: Vec<String> = Vec::new();
    for item in items {
        let Value::Record(fields) = item else {
            return Err(not_queryable());
        };
        for (field, _) in &fields {
            if !column_names.contains(field) {
                column_names.push(field.clone());
            }
        }
        records.push(fields);
    }

    let rows = records
        .into_iter()
        .map(|fields| {
            column_names
                .iter()
                .map(|col| {
                    fields
                        .iter()
                        .find(|(f, _)| f == col)
                        .map(|(_, v)| v.clone())
                        .unwrap_or(Value::Null)
                })
                .collect()
        })
        .collect();
    Ok((column_names, rows))
}

/// The Foxy types seen in column `i` of `rows`, joined with `|` ("null" if
/// every value is null): a list's column type, for `describe` and `browse`.
pub(crate) fn seen_types(rows: &[Vec<Value>], i: usize) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for row in rows {
        let t = row[i].type_name();
        if row[i] != Value::Null && !seen.contains(&t) {
            seen.push(t);
        }
    }
    if seen.is_empty() {
        "null".to_string()
    } else {
        seen.join("|")
    }
}

// --- SQL helpers, shared by the write statements and `browse` ---

/// Reads every row of `table`, as Foxy values in column order. With
/// `with_rowids`, also returns each row's SQLite rowid, which `update`,
/// `delete`, and `browse` use to target exactly the right rows.
pub(crate) fn fetch_table(
    db: &Connection,
    table: &str,
    with_rowids: bool,
) -> Result<TableData, String> {
    let selected = if with_rowids { "rowid, *" } else { "*" };
    let sql = format!("SELECT {selected} FROM {}", quote_ident(table));
    read_rows(db, table, &sql, [], with_rowids)
}

/// The row of `table` with this rowid, or `None` if there isn't one.
pub(crate) fn fetch_row(
    db: &Connection,
    table: &str,
    rowid: i64,
) -> Result<Option<Vec<Value>>, String> {
    let sql = format!("SELECT * FROM {} WHERE rowid = ?", quote_ident(table));
    let data = read_rows(db, table, &sql, [rowid], false)?;
    Ok(data.rows.into_iter().next())
}

/// Runs a `SELECT` on `table` and converts each row to Foxy values. With
/// `with_rowids`, the first result column is the rowid.
fn read_rows(
    db: &Connection,
    table: &str,
    sql: &str,
    params: impl rusqlite::Params,
    with_rowids: bool,
) -> Result<TableData, String> {
    let sql_err = |e: rusqlite::Error| table_error(table, e);

    let mut stmt = db.prepare(sql).map_err(sql_err)?;
    let skip = usize::from(with_rowids);
    let columns: Vec<String> = stmt
        .column_names()
        .into_iter()
        .skip(skip)
        .map(String::from)
        .collect();
    let mut result = stmt.query(params).map_err(sql_err)?;
    let mut rows = Vec::new();
    let mut rowids = Vec::new();
    while let Some(row) = result.next().map_err(sql_err)? {
        if with_rowids {
            rowids.push(row.get::<_, i64>(0).map_err(sql_err)?);
        }
        let mut values = Vec::with_capacity(columns.len());
        for (i, name) in columns.iter().enumerate() {
            values.push(match row.get_ref(i + skip).map_err(sql_err)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => Value::Int(n),
                ValueRef::Real(f) => Value::Float(f),
                ValueRef::Text(bytes) => Value::Str(String::from_utf8_lossy(bytes).into_owned()),
                ValueRef::Blob(_) => {
                    return Err(format!(
                        "column '{name}' holds binary data, which Foxy can't represent yet"
                    ));
                }
            });
        }
        rows.push(values);
    }
    Ok(TableData {
        columns,
        rows,
        rowids,
    })
}

/// Each column of `table` with its declared SQLite type ("any" if none), in
/// column order: what `describe` and `browse` report. These are exactly the
/// columns `SELECT *` returns, so they line up with [`fetch_table`]'s:
/// `table_xinfo` includes generated columns (which plain `table_info` skips),
/// and hidden columns of virtual tables (`hidden = 1`) are left out.
pub(crate) fn table_columns(db: &Connection, table: &str) -> Result<Vec<(String, String)>, String> {
    let sql = "SELECT name, type FROM pragma_table_xinfo(?) WHERE hidden != 1";
    let fail = |e: rusqlite::Error| table_error(table, e);
    let mut stmt = db.prepare(sql).map_err(fail)?;
    let columns = stmt
        .query_map([table], |r| {
            let declared: String = r.get(1)?;
            let declared = if declared.is_empty() {
                "any".to_string()
            } else {
                declared
            };
            Ok((r.get(0)?, declared))
        })
        .map_err(fail)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(fail)?;
    Ok(columns)
}

/// Inserts one row into `table`, whose `columns` are already known. Field
/// names pick the columns (matched like [`resolve_column`]); no fields means
/// a row of defaults. Returns the new row's rowid.
pub(crate) fn insert_record(
    db: &Connection,
    table: &str,
    columns: &[String],
    fields: &[(String, Value)],
) -> Result<i64, String> {
    let mut names = Vec::with_capacity(fields.len());
    let mut params = Vec::with_capacity(fields.len());
    for (field, value) in fields {
        names.push(quote_ident(&resolve_column(table, columns, field)?));
        params.push(to_sql(field, value)?);
    }

    let sql = if names.is_empty() {
        format!("INSERT INTO {} DEFAULT VALUES", quote_ident(table))
    } else {
        let placeholders = vec!["?"; names.len()].join(", ");
        format!(
            "INSERT INTO {} ({}) VALUES ({placeholders})",
            quote_ident(table),
            names.join(", ")
        )
    };
    db.execute(&sql, rusqlite::params_from_iter(params))
        .map_err(|e| format!("insert failed: {e}"))?;
    Ok(db.last_insert_rowid())
}

/// `UPDATE table SET col = ?, ... WHERE rowid = ?`, for [`write_rows`].
pub(crate) fn update_sql(table: &str, columns: &[String]) -> String {
    let set_list = columns
        .iter()
        .map(|c| format!("{} = ?", quote_ident(c)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "UPDATE {} SET {set_list} WHERE rowid = ?",
        quote_ident(table)
    )
}

/// `DELETE FROM table WHERE rowid = ?`, for [`write_rows`].
pub(crate) fn delete_sql(table: &str) -> String {
    format!("DELETE FROM {} WHERE rowid = ?", quote_ident(table))
}

/// Runs `sql` once per (rowid, values) pair inside one transaction, and
/// returns how many rows it changed. The values bind to the leading `?`s and
/// the rowid to the last one.
pub(crate) fn write_rows(
    db: &Connection,
    sql: &str,
    rows: Vec<(i64, Vec<SqlValue>)>,
    what: &str,
) -> Result<usize, String> {
    let fail = |e: rusqlite::Error| format!("{what} failed: {e}");
    let tx = db.unchecked_transaction().map_err(fail)?;
    let mut changed = 0;
    {
        let mut stmt = tx.prepare(sql).map_err(fail)?;
        for (rowid, mut values) in rows {
            values.push(SqlValue::Integer(rowid));
            changed += stmt
                .execute(rusqlite::params_from_iter(values))
                .map_err(fail)?;
        }
    }
    tx.commit().map_err(fail)?;
    Ok(changed)
}

/// Turns a SQLite error from reading `table` into a Foxy error message.
fn table_error(table: &str, e: rusqlite::Error) -> String {
    let msg = e.to_string();
    if msg.starts_with("no such table") {
        format!("unknown table '{table}'")
    } else if msg.contains("no such column: rowid") {
        format!(
            "table '{table}' has no rowid, which update, delete, and browse need (views and WITHOUT ROWID tables aren't supported)"
        )
    } else {
        format!("query failed: {msg}")
    }
}

/// Where `name` is among a table's columns, matched case-insensitively like
/// SQLite.
pub(crate) fn column_index(table: &str, columns: &[String], name: &str) -> Result<usize, String> {
    columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            format!(
                "unknown column '{name}' in '{table}' (columns: {})",
                columns.join(", ")
            )
        })
}

/// Finds `name` among a table's columns, like [`column_index`], and returns
/// the column's real spelling.
fn resolve_column(table: &str, columns: &[String], name: &str) -> Result<String, String> {
    column_index(table, columns, name).map(|i| columns[i].clone())
}

/// Converts a Foxy value into one SQLite can store. Bools are stored as 1/0,
/// SQLite's convention; lists, records, and Results can't be stored.
pub(crate) fn to_sql(column: &str, value: &Value) -> Result<SqlValue, String> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Int(n) => SqlValue::Integer(*n),
        Value::Float(f) => SqlValue::Real(*f),
        Value::Str(s) => SqlValue::Text(s.clone()),
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        other => {
            return Err(format!(
                "cannot store {other} in column '{column}': only numbers, strings, bools, and null fit in a table"
            ));
        }
    })
}

/// Wraps a table or column name in double quotes for SQL, so names are never
/// read as SQL keywords. The lexer only produces plain identifiers, but quotes
/// inside a name are escaped anyway.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Built-in functions available without any `import`. Returns `None` if
/// `name` isn't one, so the caller falls through to user-defined functions.
fn call_builtin(name: &str, args: &[Value]) -> Option<SigResult<Value>> {
    match name {
        "print" => {
            let rendered = args
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            println!("{rendered}");
            Some(Ok(Value::Null))
        }
        "read_file" => Some(builtin_read_file(args)),
        "write_file" => Some(builtin_write_file(args)),
        "histogram" => Some(builtin_histogram(args)),
        _ => None,
    }
}

/// `histogram(rows, "column")` -> a text bar chart, as a string.
fn builtin_histogram(args: &[Value]) -> SigResult<Value> {
    let [Value::List(rows), Value::Str(column)] = args else {
        return Err(Signal::Fatal(
            "histogram(rows, column) expects a list of records and a column name string"
                .to_string(),
        ));
    };
    crate::histogram::histogram(rows, column)
        .map(Value::Str)
        .map_err(Signal::Fatal)
}

fn builtin_read_file(args: &[Value]) -> SigResult<Value> {
    let [Value::Str(path)] = args else {
        return Err(Signal::Fatal(
            "read_file(path) expects a single string argument".to_string(),
        ));
    };
    let result = match std::fs::read_to_string(path) {
        Ok(contents) => Ok(Box::new(Value::Str(contents))),
        Err(e) => Err(Box::new(Value::Str(e.to_string()))),
    };
    Ok(Value::Result(result))
}

fn builtin_write_file(args: &[Value]) -> SigResult<Value> {
    let [Value::Str(path), Value::Str(contents)] = args else {
        return Err(Signal::Fatal(
            "write_file(path, contents) expects two string arguments".to_string(),
        ));
    };
    let result = match std::fs::write(path, contents) {
        Ok(()) => Ok(Box::new(Value::Null)),
        Err(e) => Err(Box::new(Value::Str(e.to_string()))),
    };
    Ok(Value::Result(result))
}

fn eval_binary(op: BinOp, left: Value, right: Value) -> Result<Value, String> {
    use Value::{Bool, Float, Int, Str};

    if op == BinOp::Add
        && let (Str(a), Str(b)) = (&left, &right)
    {
        return Ok(Str(format!("{a}{b}")));
    }

    match op {
        BinOp::Eq => return Ok(Bool(values_equal(&left, &right))),
        BinOp::NotEq => return Ok(Bool(!values_equal(&left, &right))),
        _ => {}
    }

    // Strings are ordered by code point (typing spec D13), so `where name < "M"`
    // works. Rust compares `str` byte-wise, which for UTF-8 is the same order.
    if let (Str(a), Str(b)) = (&left, &right) {
        match op {
            BinOp::Lt => return Ok(Bool(a < b)),
            BinOp::LtEq => return Ok(Bool(a <= b)),
            BinOp::Gt => return Ok(Bool(a > b)),
            BinOp::GtEq => return Ok(Bool(a >= b)),
            _ => {}
        }
    }

    // Int op Int stays Int; any Float operand promotes the whole expression
    // to Float. Anything else (strings, bools, ...) is a type error here.
    match (left, right) {
        (Int(a), Int(b)) => int_binary(op, a, b),
        (Int(a), Float(b)) => float_binary(op, a as f64, b),
        (Float(a), Int(b)) => float_binary(op, a, b as f64),
        (Float(a), Float(b)) => float_binary(op, a, b),
        (l, r) => Err(format!(
            "'{}' is not defined for {} and {}",
            binop_symbol(op),
            types::describe(&l),
            types::describe(&r)
        )),
    }
}

/// An operator as written in source, for error messages.
fn binop_symbol(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::Eq => "==",
        BinOp::NotEq => "!=",
        BinOp::Lt => "<",
        BinOp::LtEq => "<=",
        BinOp::Gt => ">",
        BinOp::GtEq => ">=",
    }
}

fn int_binary(op: BinOp, a: i64, b: i64) -> Result<Value, String> {
    use Value::{Bool, Int};
    // Checked arithmetic throughout: overflow is a Foxy runtime error, never a
    // Rust panic (debug builds) or a silent wraparound (release builds).
    let checked = |r: Option<i64>| r.map(Int).ok_or_else(|| "integer overflow".to_string());
    match op {
        BinOp::Add => checked(a.checked_add(b)),
        BinOp::Sub => checked(a.checked_sub(b)),
        BinOp::Mul => checked(a.checked_mul(b)),
        BinOp::Div | BinOp::Mod if b == 0 => Err("division by zero".to_string()),
        BinOp::Div => checked(a.checked_div(b)),
        BinOp::Mod => checked(a.checked_rem(b)),
        BinOp::Lt => Ok(Bool(a < b)),
        BinOp::LtEq => Ok(Bool(a <= b)),
        BinOp::Gt => Ok(Bool(a > b)),
        BinOp::GtEq => Ok(Bool(a >= b)),
        BinOp::Eq | BinOp::NotEq => unreachable!("handled by values_equal"),
    }
}

fn float_binary(op: BinOp, a: f64, b: f64) -> Result<Value, String> {
    use Value::{Bool, Float};
    match op {
        BinOp::Add => Ok(Float(a + b)),
        BinOp::Sub => Ok(Float(a - b)),
        BinOp::Mul => Ok(Float(a * b)),
        BinOp::Div => {
            if b == 0.0 {
                Err("division by zero".to_string())
            } else {
                Ok(Float(a / b))
            }
        }
        BinOp::Mod => {
            if b == 0.0 {
                Err("division by zero".to_string())
            } else {
                Ok(Float(a % b))
            }
        }
        BinOp::Lt => Ok(Bool(a < b)),
        BinOp::LtEq => Ok(Bool(a <= b)),
        BinOp::Gt => Ok(Bool(a > b)),
        BinOp::GtEq => Ok(Bool(a >= b)),
        BinOp::Eq | BinOp::NotEq => unreachable!("handled by values_equal"),
    }
}

/// Foxy `==`. Ints and floats compare numerically (`1 == 1.0`), and that
/// applies inside lists, records and Results too, so `[1] == [1.0]` agrees
/// with `1 == 1.0`. Records compare field-by-field in order.
fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x), Value::Float(y)) | (Value::Float(y), Value::Int(x)) => *x as f64 == *y,
        (Value::List(xs), Value::List(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| values_equal(x, y))
        }
        (Value::Record(xs), Value::Record(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys)
                    .all(|((kx, x), (ky, y))| kx == ky && values_equal(x, y))
        }
        (Value::Result(Ok(x)), Value::Result(Ok(y)))
        | (Value::Result(Err(x)), Value::Result(Err(y))) => values_equal(x, y),
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn run(src: &str) -> Result<(), String> {
        let tokens = Lexer::new(src).tokenize().expect("lex should succeed");
        let program = Parser::new(tokens)
            .parse_program()
            .expect("parse should succeed");
        Interpreter::new().run_program(&program)
    }

    /// Runs a program whose final top-level statement is `var result = <expr>`,
    /// and returns the value bound to `result`.
    fn eval_result(src: &str) -> Value {
        let full = format!("{src}\nvar __probe_result = result");
        let tokens = Lexer::new(&full).tokenize().expect("lex should succeed");
        let program = Parser::new(tokens)
            .parse_program()
            .expect("parse should succeed");

        let mut interp = Interpreter::new();
        interp
            .functions
            .extend(program.iter().filter_map(FunctionDef::from_decl));
        let mut scopes: ScopeStack = vec![Scope::new()];
        for stmt in &program {
            if matches!(stmt, Stmt::FnDecl { .. }) {
                continue;
            }
            match interp.exec_stmt(stmt, &mut scopes) {
                Ok(()) => {}
                Err(Signal::Fatal(msg)) => panic!("runtime error: {msg}"),
                Err(Signal::Propagate(v)) => panic!("unhandled propagation: {v}"),
                Err(Signal::Return(_)) => break,
            }
        }
        scopes
            .last()
            .unwrap()
            .get("__probe_result")
            .cloned()
            .expect("__probe_result should be set")
    }

    #[test]
    fn evaluates_arithmetic_with_int_float_promotion() {
        assert_eq!(eval_result("var result = 1 + 2"), Value::Int(3));
        assert_eq!(eval_result("var result = 1 + 2.5"), Value::Float(3.5));
        assert_eq!(eval_result("var result = 2.5 + 1"), Value::Float(3.5));
    }

    #[test]
    fn integer_division_and_modulo_stay_integer() {
        assert_eq!(eval_result("var result = 7 / 2"), Value::Int(3));
        assert_eq!(eval_result("var result = 7 % 2"), Value::Int(1));
    }

    #[test]
    fn division_by_zero_is_a_runtime_error() {
        let err = run("var x = 1 / 0").unwrap_err();
        assert!(err.contains("division by zero"));
    }

    #[test]
    fn string_concatenation_with_plus() {
        assert_eq!(
            eval_result(r#"var result = "Hello, " + "world""#),
            Value::Str("Hello, world".into())
        );
    }

    #[test]
    fn comparisons_and_equality() {
        assert_eq!(eval_result("var result = 1 == 1.0"), Value::Bool(true));
        assert_eq!(eval_result("var result = 3 > 2"), Value::Bool(true));
        assert_eq!(eval_result(r#"var result = 1 == "1""#), Value::Bool(false));
    }

    #[test]
    fn if_else_branches() {
        // `var` inside a branch is block-scoped and doesn't leak out -- `result`
        // has to be declared outside and reassigned inside to observe it here.
        assert_eq!(
            eval_result("var result = 0\nif true {\n    result = 1\n} else {\n    result = 2\n}"),
            Value::Int(1)
        );
    }

    #[test]
    fn while_loop_accumulates() {
        let src = "var total = 0\nvar i = 1\nwhile i <= 5 {\n    total = total + i\n    i = i + 1\n}\nvar result = total";
        assert_eq!(eval_result(src), Value::Int(15));
    }

    #[test]
    fn for_in_loop_over_list() {
        let src =
            "var total = 0\nfor n in [1, 2, 3, 4] {\n    total = total + n\n}\nvar result = total";
        assert_eq!(eval_result(src), Value::Int(10));
    }

    #[test]
    fn function_call_and_return() {
        let src = "fn double(n: int) -> int {\n    return n * 2\n}\nvar result = double(21)";
        assert_eq!(eval_result(src), Value::Int(42));
    }

    #[test]
    fn function_without_explicit_return_yields_null() {
        let src = "fn noop() {\n    var x = 1\n}\nvar result = noop()";
        assert_eq!(eval_result(src), Value::Null);
    }

    #[test]
    fn try_operator_unwraps_ok_inside_function() {
        let src = "fn safe_div(a: int, b: int) -> Result<int, string> {\n    if b == 0 {\n        return Err(\"div by zero\")\n    }\n    return Ok(a / b)\n}\nfn double_safe(a: int, b: int) -> int {\n    var v = safe_div(a, b)?\n    return v * 2\n}\nvar result = double_safe(10, 2)";
        assert_eq!(eval_result(src), Value::Int(10));
    }

    #[test]
    fn try_operator_propagates_err_as_function_result() {
        let src = "fn safe_div(a: int, b: int) -> Result<int, string> {\n    if b == 0 {\n        return Err(\"div by zero\")\n    }\n    return Ok(a / b)\n}\nfn double_safe(a: int, b: int) -> Result<int, string> {\n    var v = safe_div(a, b)?\n    return Ok(v * 2)\n}\nvar result = double_safe(10, 0)";
        assert_eq!(
            eval_result(src),
            Value::Result(Err(Box::new(Value::Str("div by zero".into()))))
        );
    }

    #[test]
    fn try_operator_at_top_level_halts_with_the_wrapped_error() {
        let src = "fn always_fails() -> Result<int, string> {\n    return Err(\"nope\")\n}\nvar x = always_fails()?";
        let err = run(src).unwrap_err();
        assert!(err.contains("nope"));
    }

    #[test]
    fn undefined_variable_is_a_runtime_error() {
        let err = run("var x = y").unwrap_err();
        assert!(err.contains("undefined variable"));
    }

    #[test]
    fn assign_to_undeclared_variable_is_a_runtime_error() {
        let err = run("x = 1").unwrap_err();
        assert!(err.contains("undefined variable"));
    }

    #[test]
    fn record_field_access() {
        assert_eq!(
            eval_result(
                r#"var p = { name: "Alice", age: 30 }
var result = p.age"#
            ),
            Value::Int(30)
        );
    }

    #[test]
    fn print_builtin_does_not_error() {
        assert!(run(r#"print("hello", 1, true)"#).is_ok());
    }

    #[test]
    fn runs_fizzbuzz_example() {
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/fizzbuzz.foxy"
        ))
        .expect("fizzbuzz example should exist");
        assert!(run(&src).is_ok());
    }

    #[test]
    fn write_file_then_read_file_round_trips_via_result() {
        let path = std::env::temp_dir().join("foxy_interp_test_round_trip.txt");
        let path_str = path.to_str().unwrap().replace('\\', "\\\\");
        let src = format!(
            r#"var w = write_file("{path_str}", "hello from foxy")?
var result = read_file("{path_str}")?"#
        );
        assert_eq!(eval_result(&src), Value::Str("hello from foxy".into()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_file_missing_path_is_an_err_variant() {
        match eval_result(r#"var result = read_file("/no/such/path/foxy_missing.txt")"#) {
            Value::Result(Err(_)) => {}
            other => panic!("expected an Err Result, got {other:?}"),
        }
    }

    #[test]
    fn integer_overflow_is_a_runtime_error_not_a_panic() {
        for src in [
            "var x = 9223372036854775807 + 1",
            "var x = -9223372036854775807 - 2",
            "var x = 9223372036854775807 * 2",
            "var m = -9223372036854775807 - 1\nvar x = -m",
            "var m = -9223372036854775807 - 1\nvar x = m / -1",
            "var m = -9223372036854775807 - 1\nvar x = m % -1",
        ] {
            let err = run(src).unwrap_err();
            assert!(err.contains("integer overflow"), "{src}: {err}");
        }
    }

    #[test]
    fn runaway_recursion_is_a_runtime_error_not_a_stack_overflow() {
        // Real `foxy` runs on a big-stack thread (main.rs); mirror that here,
        // since the default test-thread stack is smaller than the call-depth
        // limit needs.
        let err = std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(|| run("fn f(n: int) -> int {\n    return f(n + 1)\n}\nf(0)").unwrap_err())
            .unwrap()
            .join()
            .unwrap();
        assert!(err.contains("maximum call depth"), "{err}");
    }

    #[test]
    fn call_depth_resets_after_an_error_so_later_calls_still_work() {
        let mut interp = Interpreter::new();
        let mut scopes: ScopeStack = vec![Scope::new()];
        let program = |src: &str| {
            Parser::new(Lexer::new(src).tokenize().unwrap())
                .parse_program()
                .unwrap()
        };
        let boom = program("fn boom(n: int) -> int {\n    return 1 / n\n}\nboom(0)");
        assert!(interp.run_in_scopes(&boom, &mut scopes).is_err());
        assert_eq!(interp.call_depth, 0);
    }

    #[test]
    fn nested_fn_declaration_is_a_clear_error_not_silently_dropped() {
        let src = "fn outer() -> int {\n    fn inner() -> int {\n        return 1\n    }\n    return inner()\n}\nouter()";
        let err = run(src).unwrap_err();
        assert!(err.contains("only top-level fn"), "{err}");
    }

    #[test]
    fn numeric_equality_is_consistent_inside_collections() {
        assert_eq!(
            eval_result("var result = [1, 2] == [1.0, 2.0]"),
            Value::Bool(true)
        );
        assert_eq!(
            eval_result("var result = { a: 1 } == { a: 1.0 }"),
            Value::Bool(true)
        );
        assert_eq!(
            eval_result("var result = Ok(1) == Ok(1.0)"),
            Value::Bool(true)
        );
        assert_eq!(
            eval_result("var result = Ok(1) == Err(1)"),
            Value::Bool(false)
        );
        assert_eq!(
            eval_result("var result = [1] == [1, 2]"),
            Value::Bool(false)
        );
        assert_eq!(
            eval_result("var result = { a: 1 } == { b: 1 }"),
            Value::Bool(false)
        );
    }

    #[test]
    fn arguments_are_checked_against_parameter_types() {
        let err = run("fn d(n: int) -> int {\n    return n\n}\nd(\"hello\")").unwrap_err();
        assert_eq!(err, "d(): argument 'n' expects int, got string");
        let err = run("fn first(r: { name: string }) {\n    print(r.name)\n}\nfirst({ age: 3 })")
            .unwrap_err();
        assert_eq!(
            err,
            "first(): argument 'r' expects { name: string }, got { age }"
        );
        // `any` and unannotated returns accept anything.
        assert!(run("fn id(x: any) {\n    return x\n}\nid([1])\nid(null)").is_ok());
    }

    #[test]
    fn return_values_are_checked_against_the_return_type() {
        let err = run("fn d(n: int) -> string {\n    return n\n}\nd(1)").unwrap_err();
        assert_eq!(err, "d(): return value expects string, got int");
        // Falling off the end returns null, which an `int` doesn't allow.
        let err = run("fn d() -> int {\n    var x = 1\n}\nd()").unwrap_err();
        assert_eq!(err, "d(): return value expects int, got null");
        assert!(run("fn d() -> int? {\n    var x = 1\n}\nd()").is_ok());
        // `?` in a function that doesn't return a Result hands back an Err,
        // which the annotation rejects.
        let err =
            run("fn d() -> int {\n    var x = Err(\"no\")?\n    return 1\n}\nd()").unwrap_err();
        assert_eq!(err, "d(): return value expects int, got Result");
    }

    #[test]
    fn int_widens_to_float_across_boundaries_and_becomes_a_float() {
        // Without the conversion, `x / 2` would be integer division: 1.
        let src = "fn half(x: float) -> float {\n    return x / 2\n}\nvar result = half(3)";
        assert_eq!(eval_result(src), Value::Float(1.5));
        let src = "fn one() -> float {\n    return 1\n}\nvar result = one()";
        assert_eq!(eval_result(src), Value::Float(1.0));
        assert_eq!(eval_result("var result: float = 0"), Value::Float(0.0));
    }

    #[test]
    fn var_annotations_are_checked_when_declared() {
        assert_eq!(
            run("var name: string = 42").unwrap_err(),
            "var 'name' expects string, got int"
        );
        assert_eq!(eval_result("var result: string? = null"), Value::Null);
        assert_eq!(
            eval_result("var result: Result<null, string> = Ok(null)"),
            Value::Result(Ok(Box::new(Value::Null)))
        );
    }

    #[test]
    fn nested_ints_become_floats_so_division_is_float_division() {
        // The checker types `w` as float, so the runtime must agree (D5).
        let src = "fn ratio() -> Result<float, string> {\n    return Ok(4)\n}\nvar w = ratio()?\nvar result = w / 8";
        assert_eq!(eval_result(src), Value::Float(0.5));
        assert_eq!(
            eval_result("var xs: List<float> = [4]\nvar result = xs[0] / 8"),
            Value::Float(0.5)
        );
        let src = "fn half(r: { a: float }) -> float {\n    return r.a / 2\n}\nvar result = half({ a: 3, b: 1 })";
        assert_eq!(eval_result(src), Value::Float(1.5));
    }

    #[test]
    fn declared_variables_keep_their_type_when_reassigned() {
        // `total = 5` into a `float` stores 5.0, so `/` stays float division.
        assert_eq!(
            eval_result("var total: float = 0\ntotal = 5\nvar result = total / 2"),
            Value::Float(2.5)
        );
        assert_eq!(
            run("var name: string = \"a\"\nname = 1").unwrap_err(),
            "assignment to 'name' expects string, got int"
        );
        // Typed parameters are declared too.
        let src = "fn f(x: float) -> float {\n    x = 3\n    return x / 2\n}\nvar result = f(1.0)";
        assert_eq!(eval_result(src), Value::Float(1.5));
        // Unannotated variables are unconstrained at runtime (the static
        // checker handles inferred types, typing spec D2).
        assert_eq!(
            eval_result("var result = 1\nresult = \"now a string\""),
            Value::Str("now a string".into())
        );
        // Redeclaring without a type drops the old declared type.
        assert_eq!(
            eval_result("var result: int = 1\nvar result = \"x\"\nresult = true"),
            Value::Bool(true)
        );
    }

    #[test]
    fn malformed_annotations_are_reported_at_the_boundary() {
        assert_eq!(
            run("fn d(n: strng) {\n    print(n)\n}\nd(1)").unwrap_err(),
            "d(): argument 'n': bad type annotation: unknown type 'strng'"
        );
        assert_eq!(
            run("var xs: List<int, int> = []").unwrap_err(),
            "var 'xs': bad type annotation: 'List' takes 1 type argument, got 2"
        );
    }

    #[test]
    fn strings_are_ordered_by_code_point() {
        assert_eq!(
            eval_result(r#"var result = "apple" < "banana""#),
            Value::Bool(true)
        );
        assert_eq!(eval_result(r#"var result = "b" >= "b""#), Value::Bool(true));
        // Code-point order: uppercase sorts before lowercase.
        assert_eq!(
            eval_result(r#"var result = "Zed" < "apple""#),
            Value::Bool(true)
        );
        let src = "var rows = [{ name: \"Ann\" }, { name: \"Zoe\" }]\nvar result = select name from rows where name < \"M\"";
        assert_eq!(
            eval_result(src),
            Value::List(vec![Value::Record(vec![(
                "name".into(),
                Value::Str("Ann".into())
            )])])
        );
    }

    #[test]
    fn operator_errors_name_the_operator_and_the_types() {
        assert_eq!(
            run(r#"var x = "a" < 1"#).unwrap_err(),
            "'<' is not defined for string and int"
        );
        assert_eq!(
            run("var x = null + 1").unwrap_err(),
            "'+' is not defined for null and int"
        );
        assert_eq!(
            run(r#"var x = -"a""#).unwrap_err(),
            "unary '-' is not defined for string"
        );
        // Bools still aren't ordered.
        assert!(run("var x = true < false").is_err());
    }

    #[test]
    fn runs_file_io_example() {
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/file_io.foxy"
        ))
        .expect("file_io example should exist");
        assert!(run(&src).is_ok());
    }

    /// Creates a fresh SQLite file in the temp dir with a small `customers`
    /// table, and returns its path escaped for use inside a Foxy string.
    fn temp_db(name: &str) -> (std::path::PathBuf, String) {
        let path = std::env::temp_dir().join(format!("foxy_test_{name}.db"));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).expect("create test db");
        conn.execute_batch(
            "CREATE TABLE customers (name TEXT, age INTEGER, balance REAL, note TEXT);
             INSERT INTO customers VALUES ('Ann', 34, 12.5, NULL);
             INSERT INTO customers VALUES ('Bo', 17, 0.0, 'minor');",
        )
        .expect("seed test db");
        let escaped = path.to_str().unwrap().replace('\\', "\\\\");
        (path, escaped)
    }

    #[test]
    fn select_returns_rows_as_records_in_column_order() {
        let (path, db) = temp_db("select_rows");
        let src = format!(
            r#"open "{db}"
var result = select age, name from customers"#
        );
        assert_eq!(
            eval_result(&src),
            Value::List(vec![
                Value::Record(vec![
                    ("age".into(), Value::Int(34)),
                    ("name".into(), Value::Str("Ann".into())),
                ]),
                Value::Record(vec![
                    ("age".into(), Value::Int(17)),
                    ("name".into(), Value::Str("Bo".into())),
                ]),
            ])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_maps_sqlite_real_and_null_to_foxy_values() {
        let (path, db) = temp_db("select_types");
        let src = format!(
            r#"open "{db}"
var rows = select balance, note from customers
var result = rows"#
        );
        match eval_result(&src) {
            Value::List(rows) => assert_eq!(
                rows[0],
                Value::Record(vec![
                    ("balance".into(), Value::Float(12.5)),
                    ("note".into(), Value::Null),
                ])
            ),
            other => panic!("expected a list, got {other:?}"),
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_rows_work_with_for_and_field_access() {
        let (path, db) = temp_db("select_for");
        let src = format!(
            r#"open "{db}"
var total = 0
for row in select age from customers {{
    total = total + row.age
}}
var result = total"#
        );
        assert_eq!(eval_result(&src), Value::Int(51));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_without_open_is_an_error() {
        let err = run("var rows = select name from customers").unwrap_err();
        assert!(err.contains("no database is open"), "{err}");
    }

    #[test]
    fn open_missing_file_is_an_error_and_creates_nothing() {
        let path = std::env::temp_dir().join("foxy_test_does_not_exist.db");
        let _ = std::fs::remove_file(&path);
        let db = path.to_str().unwrap().replace('\\', "\\\\");
        let err = run(&format!(r#"open "{db}""#)).unwrap_err();
        assert!(err.contains("cannot open database"), "{err}");
        assert!(!path.exists());
    }

    #[test]
    fn select_unknown_column_reports_the_sqlite_error() {
        let (path, db) = temp_db("select_bad_column");
        let err = run(&format!(
            r#"open "{db}"
var rows = select nmae from customers"#
        ))
        .unwrap_err();
        assert!(err.contains("unknown column 'nmae'"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_where_filters_rows() {
        let (path, db) = temp_db("where_filter");
        let src = format!(
            r#"open "{db}"
var result = select name from customers where age >= 18"#
        );
        assert_eq!(
            eval_result(&src),
            Value::List(vec![Value::Record(vec![(
                "name".into(),
                Value::Str("Ann".into())
            )])])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_where_can_use_variables_and_functions() {
        let (path, db) = temp_db("where_fn");
        let src = format!(
            r#"fn is_minor(a: int, limit: int) -> bool {{
    return a < limit
}}
open "{db}"
var limit = 18
var result = select name from customers where is_minor(age, limit)"#
        );
        assert_eq!(
            eval_result(&src),
            Value::List(vec![Value::Record(vec![(
                "name".into(),
                Value::Str("Bo".into())
            )])])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_where_with_no_matches_is_an_empty_list() {
        let (path, db) = temp_db("where_empty");
        let src = format!(
            r#"open "{db}"
var result = select name from customers where age > 100"#
        );
        assert_eq!(eval_result(&src), Value::List(vec![]));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_where_must_be_a_bool() {
        let (path, db) = temp_db("where_not_bool");
        let err = run(&format!(
            r#"open "{db}"
var rows = select name from customers where age"#
        ))
        .unwrap_err();
        assert!(err.contains("condition must be a bool"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_unknown_table_is_a_clear_error() {
        let (path, db) = temp_db("bad_table");
        let err = run(&format!(
            r#"open "{db}"
var rows = select name from custmers"#
        ))
        .unwrap_err();
        assert!(err.contains("unknown table 'custmers'"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn runs_hello_data_example() {
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/hello_data.foxy"
        ))
        .expect("hello_data example should exist");
        assert!(run(&src).is_ok());
    }

    #[test]
    fn select_from_a_previous_result_queries_it_again() {
        let (path, db) = temp_db("cursor_chain");
        let src = format!(
            r#"open "{db}"
var everyone = select name, age from customers
var result = select name from everyone where age < 18"#
        );
        assert_eq!(
            eval_result(&src),
            Value::List(vec![Value::Record(vec![(
                "name".into(),
                Value::Str("Bo".into())
            )])])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_from_a_hand_built_list_needs_no_database() {
        let src = r#"var people = [{ name: "Ann", age: 34 }, { name: "Bo" }]
var result = select age, name from people"#;
        assert_eq!(
            eval_result(src),
            Value::List(vec![
                Value::Record(vec![
                    ("age".into(), Value::Int(34)),
                    ("name".into(), Value::Str("Ann".into())),
                ]),
                Value::Record(vec![
                    ("age".into(), Value::Null),
                    ("name".into(), Value::Str("Bo".into())),
                ]),
            ])
        );
    }

    #[test]
    fn a_variable_wins_over_a_table_with_the_same_name() {
        let (path, db) = temp_db("cursor_shadow");
        let src = format!(
            r#"open "{db}"
var customers = [{{ name: "Zed" }}]
var result = select name from customers"#
        );
        assert_eq!(
            eval_result(&src),
            Value::List(vec![Value::Record(vec![(
                "name".into(),
                Value::Str("Zed".into())
            )])])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn select_from_an_empty_result_is_empty() {
        let src = r#"var nobody = []
var result = select name from nobody where age > 1"#;
        assert_eq!(eval_result(src), Value::List(vec![]));
    }

    #[test]
    fn select_from_a_non_record_variable_is_an_error() {
        let err = run("var nums = [1, 2]\nvar rows = select x from nums").unwrap_err();
        assert!(err.contains("not a list of records"), "{err}");
    }

    #[test]
    fn select_unknown_column_in_a_cursor_is_an_error() {
        let err =
            run("var people = [{ name: \"Ann\" }]\nvar rows = select age from people").unwrap_err();
        assert!(err.contains("unknown column 'age' in 'people'"), "{err}");
    }

    /// Reads `SELECT name, age FROM customers ORDER BY rowid` straight from
    /// SQLite, to check what writes actually stored.
    fn names_and_ages(path: &std::path::Path) -> Vec<(String, Option<i64>)> {
        let conn = Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT name, age FROM customers ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn insert_adds_a_row_from_a_record() {
        let (path, db) = temp_db("insert");
        run(&format!(
            r#"open "{db}"
insert into customers {{ name: "Fay", age: 40 }}"#
        ))
        .unwrap();
        assert_eq!(
            names_and_ages(&path).last().unwrap(),
            &("Fay".into(), Some(40))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn insert_accepts_a_record_variable_and_stores_bools_as_numbers() {
        let (path, db) = temp_db("insert_var");
        run(&format!(
            r#"open "{db}"
var c = {{ name: "Gus", age: true }}
insert into customers c"#
        ))
        .unwrap();
        assert_eq!(
            names_and_ages(&path).last().unwrap(),
            &("Gus".into(), Some(1))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn insert_unknown_column_or_non_record_is_an_error() {
        let (path, db) = temp_db("insert_bad");
        let err = run(&format!(
            r#"open "{db}"
insert into customers {{ nmae: "Fay" }}"#
        ))
        .unwrap_err();
        assert!(err.contains("unknown column 'nmae'"), "{err}");
        let err = run(&format!(
            r#"open "{db}"
insert into customers 5"#
        ))
        .unwrap_err();
        assert!(err.contains("insert expects a record"), "{err}");
        assert_eq!(names_and_ages(&path).len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn update_changes_only_matching_rows_using_their_own_values() {
        let (path, db) = temp_db("update");
        run(&format!(
            r#"open "{db}"
update customers set age = age + 1, name = name + "!" where age < 18"#
        ))
        .unwrap();
        assert_eq!(
            names_and_ages(&path),
            vec![("Ann".into(), Some(34)), ("Bo!".into(), Some(18))]
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn update_where_true_changes_every_row() {
        let (path, db) = temp_db("update_all");
        run(&format!(
            r#"open "{db}"
update customers set age = 0 where true"#
        ))
        .unwrap();
        assert_eq!(
            names_and_ages(&path),
            vec![("Ann".into(), Some(0)), ("Bo".into(), Some(0))]
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn delete_removes_only_matching_rows() {
        let (path, db) = temp_db("delete");
        run(&format!(
            r#"open "{db}"
delete from customers where age < 18"#
        ))
        .unwrap();
        assert_eq!(names_and_ages(&path), vec![("Ann".into(), Some(34))]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_failed_update_leaves_the_table_unchanged() {
        let (path, db) = temp_db("update_atomic");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE strict_people (name TEXT NOT NULL, age INTEGER);
                 INSERT INTO strict_people VALUES ('Ann', 1), ('Bo', 2);",
            )
            .unwrap();
        // Row 1 gets a valid name; row 2 gets null, which violates NOT NULL.
        // (`string?`, so the null gets past the function's own return check
        // and it's SQLite's NOT NULL that fails, mid-update.)
        let err = run(&format!(
            r#"fn new_name(a: int) -> string? {{
    if a == 1 {{
        return "Changed"
    }}
    return null
}}
open "{db}"
update strict_people set name = new_name(age) where true"#
        ))
        .unwrap_err();
        assert!(err.contains("update failed"), "{err}");
        let conn = Connection::open(&path).unwrap();
        let first: String = conn
            .query_row("SELECT name FROM strict_people WHERE age = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(first, "Ann", "row 1 must be rolled back");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn update_cannot_store_a_list() {
        let (path, db) = temp_db("update_list");
        let err = run(&format!(
            r#"open "{db}"
update customers set name = [1] where true"#
        ))
        .unwrap_err();
        assert!(err.contains("cannot store"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn indexes_lists_from_zero() {
        assert_eq!(
            eval_result("var xs = [10, 20, 30]\nvar result = xs[1]"),
            Value::Int(20)
        );
        assert_eq!(
            eval_result("var result = [[1, 2], [3]][1][0]"),
            Value::Int(3)
        );
    }

    #[test]
    fn indexes_a_select_result_and_reads_a_field() {
        let (path, db) = temp_db("index_rows");
        let src = format!(
            r#"open "{db}"
var rows = select name from customers where age < 18
var result = rows[0].name"#
        );
        assert_eq!(eval_result(&src), Value::Str("Bo".into()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn out_of_range_and_negative_indexes_are_errors() {
        for src in [
            "var xs = [1]\nvar x = xs[1]",
            "var xs = [1]\nvar x = xs[0 - 1]",
        ] {
            let err = run(src).unwrap_err();
            assert!(err.contains("out of range"), "{err}");
        }
    }

    #[test]
    fn index_must_be_an_int_on_a_list() {
        let err = run("var xs = [1]\nvar x = xs[\"0\"]").unwrap_err();
        assert!(err.contains("must be an int"), "{err}");
        let err = run("var n = 5\nvar x = n[0]").unwrap_err();
        assert!(err.contains("only lists can be indexed"), "{err}");
    }

    #[test]
    fn describe_a_table_lists_columns_types_and_nulls() {
        let (path, db) = temp_db("describe_table");
        let src = format!(
            r#"open "{db}"
var result = describe customers"#
        );
        let row = |c: &str, t: &str, n: i64| {
            Value::Record(vec![
                ("column".into(), Value::Str(c.into())),
                ("type".into(), Value::Str(t.into())),
                ("nulls".into(), Value::Int(n)),
            ])
        };
        assert_eq!(
            eval_result(&src),
            Value::List(vec![
                row("name", "TEXT", 0),
                row("age", "INTEGER", 0),
                row("balance", "REAL", 0),
                row("note", "TEXT", 1),
            ])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn describe_lines_types_up_with_generated_columns() {
        let (path, db) = temp_db("describe_generated");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE sized (w INTEGER, area INTEGER AS (w * w), label TEXT);
                 INSERT INTO sized (w, label) VALUES (3, 'small');",
            )
            .unwrap();
        let src = format!(
            r#"open "{db}"
var d = describe sized
var result = select column, type from d"#
        );
        let row = |c: &str, t: &str| {
            Value::Record(vec![
                ("column".into(), Value::Str(c.into())),
                ("type".into(), Value::Str(t.into())),
            ])
        };
        assert_eq!(
            eval_result(&src),
            Value::List(vec![
                row("w", "INTEGER"),
                row("area", "INTEGER"),
                row("label", "TEXT"),
            ])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn describe_a_list_reports_the_types_it_sees() {
        let src = r#"var people = [{ name: "Ann", age: 34 }, { name: "Bo", age: 1.5 }, { name: "Cy" }]
var d = describe people
var result = select type, nulls from d where column == "age""#;
        assert_eq!(
            eval_result(src),
            Value::List(vec![Value::Record(vec![
                ("type".into(), Value::Str("int|float".into())),
                ("nulls".into(), Value::Int(1)),
            ])])
        );
    }

    #[test]
    fn describe_an_unknown_table_is_an_error() {
        let (path, db) = temp_db("describe_bad");
        let err = run(&format!(
            r#"open "{db}"
var d = describe custmers"#
        ))
        .unwrap_err();
        assert!(err.contains("unknown table 'custmers'"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn browse_errors_before_starting_a_server() {
        // Each of these fails while resolving the name, so no URL is printed
        // and nothing waits for the user.
        let err = run("browse customers").unwrap_err();
        assert!(err.contains("no database is open"), "{err}");
        let err = run("var nums = [1, 2]\nbrowse nums").unwrap_err();
        assert!(err.contains("not a list of records"), "{err}");
        let (path, db) = temp_db("browse_bad");
        let err = run(&format!("open \"{db}\"\nbrowse custmers")).unwrap_err();
        assert!(err.contains("unknown table 'custmers'"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn and_or_follow_truth_tables_and_precedence() {
        assert_eq!(
            eval_result("var result = true and false"),
            Value::Bool(false)
        );
        assert_eq!(eval_result("var result = false or true"), Value::Bool(true));
        // `or` binds looser than `and`: true or (false and false).
        assert_eq!(
            eval_result("var result = true or false and false"),
            Value::Bool(true)
        );
        // Comparisons bind tighter than both.
        assert_eq!(
            eval_result("var result = 1 < 2 and 3 > 4 or 5 == 5"),
            Value::Bool(true)
        );
        assert_eq!(
            eval_result("var result = !(1 < 2 and true)"),
            Value::Bool(false)
        );
    }

    #[test]
    fn and_or_short_circuit() {
        // The right side would be a runtime error (division by zero) if evaluated.
        assert_eq!(
            eval_result("var result = false and 1 / 0 == 1"),
            Value::Bool(false)
        );
        assert_eq!(
            eval_result("var result = true or 1 / 0 == 1"),
            Value::Bool(true)
        );
    }

    #[test]
    fn and_or_need_bools() {
        let err = run("var x = 1 and true").unwrap_err();
        assert!(err.contains("'and' needs a bool on the left"), "{err}");
        let err = run("var x = false or \"yes\"").unwrap_err();
        assert!(err.contains("'or' needs a bool on the right"), "{err}");
    }

    #[test]
    fn where_can_combine_conditions() {
        let (path, db) = temp_db("where_and_or");
        let src = format!(
            r#"open "{db}"
var result = select name from customers where age > 30 or note == "minor" and age < 18"#
        );
        assert_eq!(
            eval_result(&src),
            Value::List(vec![
                Value::Record(vec![("name".into(), Value::Str("Ann".into()))]),
                Value::Record(vec![("name".into(), Value::Str("Bo".into()))]),
            ])
        );
        let _ = std::fs::remove_file(&path);
    }
}
