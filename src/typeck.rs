//! Static type checking (typing spec slice 3, docs/typing.md).
//!
//! Before a script runs, and before each REPL entry, every expression gets a
//! type, and the checker reports what is certainly wrong: calls with the
//! wrong number or types of arguments, `return`s that don't fit the
//! annotation, a `var` changing type (D2), a value that doesn't fit `var x:
//! T` (D3), operators on the wrong types, non-bool conditions, `for` over a
//! non-list, missing record fields (D8), misused `?` (D11), `==` between
//! types that can never be equal (D13), and malformed annotations. Messages
//! match the runtime's wherever it has one for the same mistake.
//!
//! The rule above all others: **never reject a correct program.** Whenever a
//! type isn't known for sure it is `any`, and `any` is never an error in
//! either direction; the runtime still catches what the checker can't see.
//!
//! Not yet, so nothing here errors on them:
//! - null narrowing (slice 5): until then a `T?` is used like a `T`, and only
//!   the type `null` itself is rejected where a non-nullable value is needed;
//! - column types (slice 4): everything read from a database is `any`, and so
//!   is every name in a `where` or `set` expression, since it may be a column;
//! - scoping (slice 6): an unknown name is `any`, and a function body sees
//!   the types of top-level variables declared above it.

use std::collections::HashMap;
use std::fmt;

use crate::ast::{BinOp, Expr, LogicalOp, Param, Stmt, TypeExpr, UnaryOp};
use crate::check::CheckError;
use crate::types::{self, TypeError};

/// A static type: what a [`TypeExpr`] means, without the spelling. `any?` is
/// just `any`, and a malformed annotation is `any` once it's been reported.
#[derive(Debug, Clone, PartialEq)]
enum Ty {
    Any,
    Int,
    Float,
    Str,
    Bool,
    Null,
    Nullable(Box<Ty>),
    List(Box<Ty>),
    Record(Vec<(String, Ty)>),
    Result(Box<Ty>, Box<Ty>),
}

impl Ty {
    /// `T?`. Making `any`, `null`, or an already nullable type nullable adds
    /// nothing, so `any?` is `any` and `null?` is `null`.
    fn nullable(ty: Ty) -> Ty {
        match ty {
            Ty::Any | Ty::Null | Ty::Nullable(_) => ty,
            other => Ty::Nullable(Box::new(other)),
        }
    }

    fn list(element: Ty) -> Ty {
        Ty::List(Box::new(element))
    }

    fn result(ok: Ty, err: Ty) -> Ty {
        Ty::Result(Box::new(ok), Box::new(err))
    }

    /// The type a value is used as by an operator, condition, `for`, `.`,
    /// `[i]` or `?`. Until null narrowing (slice 5), a `T?` is used like a
    /// `T`; otherwise `if x != null { x + 1 }` would be rejected.
    fn operand(&self) -> &Ty {
        match self {
            Ty::Nullable(inner) => inner,
            other => other,
        }
    }

    fn is_number(&self) -> bool {
        matches!(self, Ty::Int | Ty::Float)
    }

    /// What an unannotated `var` keeps (D2): its value's type, except that a
    /// `null` says nothing about what will be stored there later, so it's
    /// `any`, also inside lists, records and Results (`[null]`, `Ok(null)`).
    fn inferred(self) -> Ty {
        match self {
            Ty::Null => Ty::Any,
            Ty::List(element) => Ty::list(element.inferred()),
            Ty::Record(fields) => Ty::Record(
                fields
                    .into_iter()
                    .map(|(name, ty)| (name, ty.inferred()))
                    .collect(),
            ),
            Ty::Result(ok, err) => Ty::result(ok.inferred(), err.inferred()),
            other => other,
        }
    }
}

/// Types print the way they're written in annotations, like [`TypeExpr`]:
/// `int`, `string?`, `List<int>`, `{ name: string, age: int }`.
impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ty::Any => write!(f, "any"),
            Ty::Int => write!(f, "int"),
            Ty::Float => write!(f, "float"),
            Ty::Str => write!(f, "string"),
            Ty::Bool => write!(f, "bool"),
            Ty::Null => write!(f, "null"),
            Ty::Nullable(inner) => write!(f, "{inner}?"),
            Ty::List(element) => write!(f, "List<{element}>"),
            Ty::Result(ok, err) => write!(f, "Result<{ok}, {err}>"),
            Ty::Record(fields) if fields.is_empty() => write!(f, "{{}}"),
            Ty::Record(fields) => {
                write!(f, "{{ ")?;
                for (i, (name, ty)) in fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{name}: {ty}")?;
                }
                write!(f, " }}")
            }
        }
    }
}

/// What a well-formed annotation means. A malformed part is `any`, but
/// [`resolve`] reports those before this is reached.
impl From<&TypeExpr> for Ty {
    fn from(te: &TypeExpr) -> Self {
        match te {
            TypeExpr::Nullable(inner) => Ty::nullable(Ty::from(&**inner)),
            TypeExpr::Record(fields) => Ty::Record(
                fields
                    .iter()
                    .map(|(name, ty)| (name.clone(), Ty::from(ty)))
                    .collect(),
            ),
            TypeExpr::Named { name, args } => match (name.as_str(), args.as_slice()) {
                ("int", []) => Ty::Int,
                ("float", []) => Ty::Float,
                ("string", []) => Ty::Str,
                ("bool", []) => Ty::Bool,
                ("null", []) => Ty::Null,
                ("List", [element]) => Ty::list(Ty::from(element)),
                ("Result", [ok, err]) => Ty::result(Ty::from(ok), Ty::from(err)),
                _ => Ty::Any,
            },
        }
    }
}

/// The type an annotation means, or why it's malformed (an unknown name or
/// the wrong number of type arguments), worded as [`types::validate`] and the
/// runtime word it.
fn resolve(te: &TypeExpr) -> Result<Ty, String> {
    if let Err(TypeError::BadType(why)) = types::validate(te) {
        return Err(why);
    }
    Ok(Ty::from(te))
}

/// The type of field `name` in a record type. With a repeated field name the
/// first wins, as it does at runtime.
fn field_type<'a>(fields: &'a [(String, Ty)], name: &str) -> Option<&'a Ty> {
    fields.iter().find(|(n, _)| n == name).map(|(_, ty)| ty)
}

/// Whether a value of type `actual` may go where `expected` is required.
/// `any` fits everything both ways; an `int` fits a `float` (D5); records are
/// structural, so extra fields are fine (D8). Until narrowing (slice 5) a
/// `T?` fits wherever a `T` does; only `null` itself is kept out of a
/// non-nullable slot.
fn fits(actual: &Ty, expected: &Ty) -> bool {
    match (actual, expected) {
        (Ty::Any, _) | (_, Ty::Any) => true,
        (Ty::Null, Ty::Null | Ty::Nullable(_)) => true,
        (Ty::Null, _) => false,
        (Ty::Nullable(actual), expected) => fits(actual, expected),
        (actual, Ty::Nullable(expected)) => fits(actual, expected),
        (Ty::Int, Ty::Float) => true,
        (Ty::List(actual), Ty::List(expected)) => fits(actual, expected),
        (Ty::Result(ok, err), Ty::Result(want_ok, want_err)) => {
            fits(ok, want_ok) && fits(err, want_err)
        }
        (Ty::Record(have), Ty::Record(want)) => want.iter().all(|(name, expected)| {
            field_type(have, name).is_some_and(|actual| fits(actual, expected))
        }),
        (actual, expected) => actual == expected,
    }
}

/// Whether `a == b` can ever be true (D13). Numbers compare numerically,
/// `null` and nullable types may equal anything, and records may always
/// equal records. Any two lists may be equal, since both may be empty; two
/// Results may be equal if both are `Ok`s that can be, or both `Err`s.
fn comparable(a: &Ty, b: &Ty) -> bool {
    match (a, b) {
        (Ty::Any | Ty::Null | Ty::Nullable(_), _) | (_, Ty::Any | Ty::Null | Ty::Nullable(_)) => {
            true
        }
        (Ty::List(_), Ty::List(_)) | (Ty::Record(_), Ty::Record(_)) => true,
        (Ty::Result(a_ok, a_err), Ty::Result(b_ok, b_err)) => {
            comparable(a_ok, b_ok) || comparable(a_err, b_err)
        }
        (a, b) => a == b || (a.is_number() && b.is_number()),
    }
}

/// The element type of a list literal (D9): one type if every element has
/// it, `float` for ints mixed with floats, `T?` if `null`s are mixed in, and
/// `any` for anything else (including an empty list). Nested lists and
/// records join only when they're equal.
fn element_type(elements: Vec<Ty>) -> Ty {
    let mut has_null = false;
    let mut joined: Option<Ty> = None;
    for element in elements {
        let element = match element {
            Ty::Null => {
                has_null = true;
                continue;
            }
            Ty::Nullable(inner) => {
                has_null = true;
                *inner
            }
            other => other,
        };
        joined = Some(match joined {
            None => element,
            Some(so_far) if so_far == element => so_far,
            Some(so_far) if so_far.is_number() && element.is_number() => Ty::Float,
            Some(_) => Ty::Any,
        });
    }
    match joined {
        Some(ty) if has_null => Ty::nullable(ty),
        Some(ty) => ty,
        None if has_null => Ty::Null,
        None => Ty::Any,
    }
}

/// The result of `left op right` for every operator but `==` and `!=`, or
/// `None` where the runtime rejects it. `int op int` stays `int` (so `/` is
/// integer division); any `float` makes it `float` (D5).
fn operate(op: BinOp, left: &Ty, right: &Ty) -> Option<Ty> {
    let ordering = matches!(op, BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq);
    match (left, right) {
        (Ty::Any, _) | (_, Ty::Any) => Some(if ordering { Ty::Bool } else { Ty::Any }),
        (Ty::Str, Ty::Str) if ordering => Some(Ty::Bool),
        (Ty::Str, Ty::Str) if op == BinOp::Add => Some(Ty::Str),
        _ if !(left.is_number() && right.is_number()) => None,
        _ if ordering => Some(Ty::Bool),
        (Ty::Int, Ty::Int) => Some(Ty::Int),
        _ => Some(Ty::Float),
    }
}

/// An operator as written in source, for error messages.
fn symbol(op: BinOp) -> &'static str {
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

/// What a caller sees of a function.
#[derive(Debug, Clone)]
struct Signature {
    params: Vec<(String, Ty)>,
    /// `None` without a `->` annotation: callers then see `any`, and the
    /// body may return anything and use `?` freely.
    returns: Option<Ty>,
}

impl Signature {
    /// The signature of a `fn`, and why each malformed annotation in it is
    /// malformed (each is typed `any`).
    fn of(params: &[Param], return_type: Option<&TypeExpr>) -> (Signature, Vec<String>) {
        let mut bad = Vec::new();
        let mut resolve_or_any = |te: &TypeExpr| {
            resolve(te).unwrap_or_else(|why| {
                bad.push(why);
                Ty::Any
            })
        };
        let params = params
            .iter()
            .map(|p| (p.name.clone(), resolve_or_any(&p.type_expr)))
            .collect();
        let returns = return_type.map(&mut resolve_or_any);
        (Signature { params, returns }, bad)
    }
}

/// The function whose body is being checked, for `return` and `?`.
struct Enclosing {
    name: String,
    returns: Option<Ty>,
}

/// Variable types of one scope.
type Scope = HashMap<String, Ty>;

/// The types that outlive one check: top-level variables and functions. The
/// REPL keeps one across entries, as the interpreter keeps its scopes.
#[derive(Debug, Clone, Default)]
pub struct TypeChecker {
    globals: Scope,
    functions: HashMap<String, Signature>,
}

impl TypeChecker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks `program` against (and extends) the environment, returning
    /// every error in source order. If there are any, the environment is left
    /// exactly as it was, since the REPL won't run that entry.
    pub fn check(&mut self, program: &[Stmt]) -> Vec<CheckError> {
        let mut functions = self.functions.clone();
        // Hoisted like the interpreter hoists them, so a call never depends
        // on whether the `fn` comes before or after it. Bad annotations are
        // reported when the declaration itself is checked.
        functions.extend(program.iter().filter_map(|stmt| match stmt {
            Stmt::FnDecl {
                name,
                params,
                return_type,
                ..
            } => Some((name.clone(), Signature::of(params, return_type.as_ref()).0)),
            _ => None,
        }));
        let mut checker = Checker {
            globals: self.globals.clone(),
            locals: Vec::new(),
            functions,
            enclosing: None,
            in_row: false,
            line: 0,
            errors: Vec::new(),
        };
        checker.stmts(program);
        if checker.errors.is_empty() {
            self.globals = checker.globals;
            self.functions = checker.functions;
        }
        checker.errors
    }
}

/// Checks a whole script in a fresh environment.
pub fn check_types(program: &[Stmt]) -> Vec<CheckError> {
    TypeChecker::new().check(program)
}

/// One pass over a program.
struct Checker {
    globals: Scope,
    /// Block, loop and function scopes, innermost last. Inside a function
    /// these are only the function's own, as at runtime.
    locals: Vec<Scope>,
    functions: HashMap<String, Signature>,
    enclosing: Option<Enclosing>,
    /// Inside a `where` or `set` expression, where a name may be a column.
    in_row: bool,
    /// The line of the statement being checked; expressions have none.
    line: usize,
    errors: Vec<CheckError>,
}

impl Checker {
    fn stmts(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            self.stmt(stmt);
        }
    }

    /// Statements in a scope of their own, as the runtime runs a block.
    fn block(&mut self, stmts: &[Stmt], scope: Scope) {
        self.locals.push(scope);
        self.stmts(stmts);
        self.locals.pop();
    }

    fn stmt(&mut self, stmt: &Stmt) {
        self.line = stmt.line();
        match stmt {
            Stmt::VarDecl {
                name,
                type_expr,
                value,
                ..
            } => self.var_decl(name, type_expr.as_ref(), value),
            Stmt::Assign { name, value, .. } => {
                let actual = self.expr(value);
                if let Some(declared) = self.lookup(name).cloned() {
                    self.expect(&actual, &declared, || format!("assignment to '{name}'"));
                }
            }
            Stmt::FnDecl {
                name,
                params,
                return_type,
                body,
                ..
            } => self.fn_decl(name, params, return_type.as_ref(), body),
            Stmt::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.condition(condition);
                self.block(then_branch, Scope::new());
                if let Some(else_branch) = else_branch {
                    self.block(else_branch, Scope::new());
                }
            }
            Stmt::While {
                condition, body, ..
            } => {
                self.condition(condition);
                self.block(body, Scope::new());
            }
            Stmt::For {
                var_name,
                iterable,
                body,
                ..
            } => {
                let element = self.for_element(iterable);
                self.block(body, Scope::from([(var_name.clone(), element)]));
            }
            Stmt::Return { value, .. } => self.return_stmt(value.as_ref()),
            Stmt::Insert { record, .. } => {
                self.expr(record);
            }
            Stmt::Update {
                assignments,
                where_clause,
                ..
            } => self.with_row_names(|checker| {
                for (_, value) in assignments {
                    checker.expr(value);
                }
                checker.condition(where_clause);
            }),
            Stmt::Delete { where_clause, .. } => {
                self.with_row_names(|checker| checker.condition(where_clause));
            }
            Stmt::ExprStmt { expr, .. } => {
                self.expr(expr);
            }
            Stmt::Import(_) | Stmt::Open(_) | Stmt::Browse { .. } => {}
        }
    }

    /// `var name (: annotation)? = value`. Without an annotation the variable
    /// keeps the value's type (D2), with `null`s read as `any`.
    fn var_decl(&mut self, name: &str, annotation: Option<&TypeExpr>, value: &Expr) {
        let actual = self.expr(value);
        let ty = match annotation {
            Some(te) => {
                let declared = self.annotation(te);
                self.expect(&actual, &declared, || format!("var '{name}'"));
                declared
            }
            None => actual.inferred(),
        };
        let scope = self.locals.last_mut().unwrap_or(&mut self.globals);
        scope.insert(name.to_string(), ty);
    }

    /// A `fn` body runs in a scope of its own, holding the parameters. A
    /// `fn` nested in a block is a runtime error and is never callable, but
    /// its body is checked all the same.
    fn fn_decl(
        &mut self,
        name: &str,
        params: &[Param],
        return_type: Option<&TypeExpr>,
        body: &[Stmt],
    ) {
        let (signature, bad) = Signature::of(params, return_type);
        for why in bad {
            self.bad_annotation(&why);
        }
        let params: Scope = signature.params.into_iter().collect();
        let outer_locals = std::mem::replace(&mut self.locals, vec![params]);
        let outer_fn = self.enclosing.replace(Enclosing {
            name: name.to_string(),
            returns: signature.returns,
        });
        self.stmts(body);
        self.enclosing = outer_fn;
        self.locals = outer_locals;
    }

    /// `return` checks its value (`null` if none) against the enclosing
    /// function's annotation. At the top level it just ends the script.
    fn return_stmt(&mut self, value: Option<&Expr>) {
        let actual = value.map_or(Ty::Null, |e| self.expr(e));
        if let Some((name, declared)) = self.declared_return() {
            self.expect(&actual, &declared, || format!("{name}(): return value"));
        }
    }

    /// The enclosing function's name and annotated return type, if both exist.
    fn declared_return(&self) -> Option<(String, Ty)> {
        let enclosing = self.enclosing.as_ref()?;
        Some((enclosing.name.clone(), enclosing.returns.clone()?))
    }

    /// A condition must be a bool (`if`, `while`, `where`).
    fn condition(&mut self, condition: &Expr) {
        let ty = self.expr(condition);
        if !fits(&ty, &Ty::Bool) {
            self.error(format!("condition must be a bool, got {ty}"));
        }
    }

    /// The loop variable's type in `for x in iterable`.
    fn for_element(&mut self, iterable: &Expr) -> Ty {
        let ty = self.expr(iterable);
        match ty.operand() {
            Ty::List(element) => (**element).clone(),
            Ty::Any => Ty::Any,
            _ => {
                self.error(format!("'for ... in' expects a list, got {ty}"));
                Ty::Any
            }
        }
    }

    /// Runs `check` with every name typed `any`: in `where` and `set`, a name
    /// may be a column, whose type isn't known yet (slice 4).
    fn with_row_names<T>(&mut self, check: impl FnOnce(&mut Self) -> T) -> T {
        let outer = std::mem::replace(&mut self.in_row, true);
        let result = check(self);
        self.in_row = outer;
        result
    }

    fn lookup(&self, name: &str) -> Option<&Ty> {
        self.locals
            .iter()
            .rev()
            .chain(std::iter::once(&self.globals))
            .find_map(|scope| scope.get(name))
    }

    fn expr(&mut self, expr: &Expr) -> Ty {
        match expr {
            Expr::Int(_) => Ty::Int,
            Expr::Float(_) => Ty::Float,
            Expr::Str(_) => Ty::Str,
            Expr::Bool(_) => Ty::Bool,
            Expr::Null => Ty::Null,
            Expr::Ident(_) if self.in_row => Ty::Any,
            Expr::Ident(name) => self.lookup(name).cloned().unwrap_or(Ty::Any),
            Expr::List(elements) => {
                let types = elements.iter().map(|e| self.expr(e)).collect();
                Ty::list(element_type(types))
            }
            Expr::Record(fields) => Ty::Record(
                fields
                    .iter()
                    .map(|(name, e)| (name.clone(), self.expr(e)))
                    .collect(),
            ),
            Expr::Unary { op, expr } => {
                let ty = self.expr(expr);
                self.unary(*op, &ty)
            }
            Expr::Binary { op, left, right } => {
                let left = self.expr(left);
                let right = self.expr(right);
                self.binary(*op, &left, &right)
            }
            Expr::Logical { op, left, right } => {
                let left = self.expr(left);
                let right = self.expr(right);
                self.logical(*op, &left, &right)
            }
            Expr::Call { callee, args } => self.call(callee, args),
            Expr::FieldAccess { target, field } => {
                let ty = self.expr(target);
                self.field(&ty, field)
            }
            Expr::Index { target, index } => {
                let target = self.expr(target);
                let index = self.expr(index);
                self.index(&target, &index)
            }
            Expr::Try(inner) => {
                let ty = self.expr(inner);
                self.try_op(&ty)
            }
            Expr::Ok(inner) => Ty::result(self.expr(inner), Ty::Any),
            Expr::Err(inner) => Ty::result(Ty::Any, self.expr(inner)),
            Expr::Select { where_clause, .. } => {
                if let Some(condition) = where_clause {
                    self.with_row_names(|checker| checker.condition(condition));
                }
                Ty::list(Ty::Any)
            }
            Expr::Describe { .. } => Ty::list(Ty::Any),
        }
    }

    fn unary(&mut self, op: UnaryOp, ty: &Ty) -> Ty {
        let result = match (op, ty.operand()) {
            (UnaryOp::Neg, operand @ (Ty::Int | Ty::Float | Ty::Any)) => Some(operand.clone()),
            (UnaryOp::Not, Ty::Bool | Ty::Any) => Some(Ty::Bool),
            _ => None,
        };
        result.unwrap_or_else(|| {
            let symbol = match op {
                UnaryOp::Neg => "-",
                UnaryOp::Not => "!",
            };
            self.error(format!("unary '{symbol}' is not defined for {ty}"));
            Ty::Any
        })
    }

    fn binary(&mut self, op: BinOp, left: &Ty, right: &Ty) -> Ty {
        let symbol = symbol(op);
        if matches!(op, BinOp::Eq | BinOp::NotEq) {
            if comparable(left, right) {
                return Ty::Bool;
            }
            let always = if op == BinOp::Eq { "false" } else { "true" };
            self.error(format!(
                "'{symbol}' between {left} and {right} is always {always}"
            ));
            return Ty::Any;
        }
        operate(op, left.operand(), right.operand()).unwrap_or_else(|| {
            self.error(format!("'{symbol}' is not defined for {left} and {right}"));
            Ty::Any
        })
    }

    /// `and` / `or`: both sides must be bools, as at runtime.
    fn logical(&mut self, op: LogicalOp, left: &Ty, right: &Ty) -> Ty {
        let word = match op {
            LogicalOp::And => "and",
            LogicalOp::Or => "or",
        };
        let mut ok = true;
        for (side, ty) in [("left", left), ("right", right)] {
            if !fits(ty, &Ty::Bool) {
                self.error(format!("'{word}' needs a bool on the {side}, got {ty}"));
                ok = false;
            }
        }
        if ok { Ty::Bool } else { Ty::Any }
    }

    /// `target.field`: a record type must have the field (D8).
    fn field(&mut self, target: &Ty, field: &str) -> Ty {
        match target.operand() {
            Ty::Record(fields) => match field_type(fields, field) {
                Some(ty) => ty.clone(),
                None => {
                    self.error(format!("record has no field '{field}'"));
                    Ty::Any
                }
            },
            Ty::Any => Ty::Any,
            _ => {
                self.error(format!("cannot access field '{field}' on {target}"));
                Ty::Any
            }
        }
    }

    /// `target[index]`: only lists can be indexed, and only by an int.
    fn index(&mut self, target: &Ty, index: &Ty) -> Ty {
        let element = match target.operand() {
            Ty::List(element) => Some((**element).clone()),
            Ty::Any => Some(Ty::Any),
            _ => {
                self.error(format!(
                    "cannot index into {target}; only lists can be indexed"
                ));
                None
            }
        };
        if !fits(index, &Ty::Int) {
            self.error(format!("list index must be an int, got {index}"));
            return Ty::Any;
        }
        element.unwrap_or(Ty::Any)
    }

    /// `value?` (D11) unwraps a Result. At the top level an error stops the
    /// script, and an unannotated function returns it, so both are fine; a
    /// function annotated with a return type must return a Result whose
    /// error type the propagated error fits.
    fn try_op(&mut self, ty: &Ty) -> Ty {
        let (ok, err) = match ty.operand() {
            Ty::Result(ok, err) => ((**ok).clone(), (**err).clone()),
            Ty::Any => (Ty::Any, Ty::Any),
            _ => {
                self.error(format!("'?' can only be used on a Result value, got {ty}"));
                return Ty::Any;
            }
        };
        let Some((name, returns)) = self.declared_return() else {
            return ok;
        };
        match returns.operand() {
            Ty::Any => ok,
            Ty::Result(_, accepts) => {
                if self.expect(&err, accepts, || {
                    format!("{name}(): error passed on by '?'")
                }) {
                    ok
                } else {
                    Ty::Any
                }
            }
            _ => {
                self.error(format!(
                    "{name}(): '?' can only be used in a function that returns a Result, not {returns}"
                ));
                Ty::Any
            }
        }
    }

    /// A call. Only a plain name can be called; anything else (such as the
    /// module call `strings.upper(x)`) isn't resolved yet, so it's `any`.
    fn call(&mut self, callee: &Expr, args: &[Expr]) -> Ty {
        let args: Vec<Ty> = args.iter().map(|arg| self.expr(arg)).collect();
        let Expr::Ident(name) = callee else {
            return Ty::Any;
        };
        if let Some(ty) = self.builtin_call(name, &args) {
            return ty;
        }
        match self.functions.get(name).cloned() {
            Some(signature) => self.user_call(name, &signature, &args),
            None => Ty::Any,
        }
    }

    /// A call to a built-in function, or `None` if `name` isn't one. Like at
    /// runtime, a builtin wins over a user `fn` of the same name. Misuse is
    /// reported only where the runtime would certainly reject it, with the
    /// runtime's message.
    fn builtin_call(&mut self, name: &str, args: &[Ty]) -> Option<Ty> {
        let (params, returns, misuse) = match name {
            "print" => return Some(Ty::Null),
            "read_file" => (
                vec![Ty::Str],
                Ty::result(Ty::Str, Ty::Str),
                "read_file(path) expects a single string argument",
            ),
            "write_file" => (
                vec![Ty::Str, Ty::Str],
                Ty::result(Ty::Null, Ty::Str),
                "write_file(path, contents) expects two string arguments",
            ),
            // An empty list of anything works, so only the list-ness counts.
            "histogram" => (
                vec![Ty::list(Ty::Any), Ty::Str],
                Ty::Str,
                "histogram(rows, column) expects a list of records and a column name string",
            ),
            _ => return None,
        };
        let usable = args.len() == params.len()
            && args
                .iter()
                .zip(&params)
                .all(|(arg, param)| fits(arg, param));
        if usable {
            Some(returns)
        } else {
            self.error(misuse.to_string());
            Some(Ty::Any)
        }
    }

    /// A call to a user `fn`: the arity, then each argument against its
    /// parameter, worded like the runtime's checks.
    fn user_call(&mut self, name: &str, signature: &Signature, args: &[Ty]) -> Ty {
        if args.len() != signature.params.len() {
            self.error(format!(
                "function '{name}' expects {} argument(s), got {}",
                signature.params.len(),
                args.len()
            ));
            return Ty::Any;
        }
        let mut all_fit = true;
        for ((param, expected), actual) in signature.params.iter().zip(args) {
            all_fit &= self.expect(actual, expected, || format!("{name}(): argument '{param}'"));
        }
        match &signature.returns {
            Some(returns) if all_fit => returns.clone(),
            _ => Ty::Any,
        }
    }

    /// The type an annotation means, reporting it (and using `any`) if it's
    /// malformed.
    fn annotation(&mut self, te: &TypeExpr) -> Ty {
        resolve(te).unwrap_or_else(|why| {
            self.bad_annotation(&why);
            Ty::Any
        })
    }

    fn bad_annotation(&mut self, why: &str) {
        self.error(format!("bad type annotation: {why}"));
    }

    /// Reports `actual` not fitting where `expected` is required, worded like
    /// the runtime's boundary checks: "<place> expects T, got S". Returns
    /// whether it fits.
    fn expect(&mut self, actual: &Ty, expected: &Ty, place: impl FnOnce() -> String) -> bool {
        let fit = fits(actual, expected);
        if !fit {
            self.error(format!("{} expects {expected}, got {actual}", place()));
        }
        fit
    }

    fn error(&mut self, message: String) {
        self.errors.push(CheckError {
            line: self.line,
            message,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn parse(src: &str) -> Vec<Stmt> {
        let (tokens, spans) = Lexer::new(src).tokenize_with_spans().unwrap();
        Parser::with_spans(tokens, spans).parse_program().unwrap()
    }

    /// Every error in `src`, as (line, message).
    fn errors(src: &str) -> Vec<(usize, String)> {
        errors_in(&mut TypeChecker::new(), src)
    }

    fn errors_in(checker: &mut TypeChecker, src: &str) -> Vec<(usize, String)> {
        checker
            .check(&parse(src))
            .into_iter()
            .map(|e| (e.line, e.message))
            .collect()
    }

    #[track_caller]
    fn assert_ok(src: &str) {
        assert_eq!(errors(src), vec![], "in:\n{src}");
    }

    /// `src` has exactly one error: `message`, on `line`.
    #[track_caller]
    fn assert_error(src: &str, line: usize, message: &str) {
        assert_eq!(errors(src), vec![(line, message.to_string())], "in:\n{src}");
    }

    // --- var: inference (D2) and annotations (D3) ---

    #[test]
    fn var_keeps_its_inferred_type() {
        assert_ok("var x = 1\nx = 2\nx = -x * 3");
        assert_error(
            "var x = 1\nx = \"now a string\"",
            2,
            "assignment to 'x' expects int, got string",
        );
        assert_error(
            "var s = \"a\"\ns = s + \"b\"\ns = true",
            3,
            "assignment to 's' expects string, got bool",
        );
    }

    #[test]
    fn var_annotation_must_fit() {
        assert_ok("var a: string = \"x\"\nvar b: bool = 1 < 2\nvar c: List<string> = [\"a\"]");
        assert_error("var n: int = \"one\"", 1, "var 'n' expects int, got string");
        assert_error(
            "var r: { name: string } = { age: 1 }",
            1,
            "var 'r' expects { name: string }, got { age: int }",
        );
        // The annotation, not the value, is the variable's type from then on.
        assert_error(
            "var total: float = 0\ntotal = 2.5\ntotal = \"x\"",
            3,
            "assignment to 'total' expects float, got string",
        );
    }

    #[test]
    fn int_widens_to_float_but_never_back() {
        assert_ok(
            r#"var f: float = 1
var g = 1.5
g = 2
fn half(x: float) -> float {
    return x / 2
}
fn one() -> float {
    return 1
}
var h = half(3)
var xs: List<float> = [1, 2]
var p: { x: float } = { x: 1 }
var r: Result<float, string> = Ok(1)"#,
        );
        assert_error("var n: int = 1.5", 1, "var 'n' expects int, got float");
        assert_error(
            "var n = 1\nn = 2.5",
            2,
            "assignment to 'n' expects int, got float",
        );
        assert_error(
            "fn f(n: int) -> int {\n    return n\n}\nf(1.5)",
            4,
            "f(): argument 'n' expects int, got float",
        );
    }

    #[test]
    fn null_and_empty_list_vars_are_unconstrained() {
        assert_ok("var x = null\nx = 1\nx = \"s\"");
        assert_ok("var xs = []\nxs = [1]\nxs = [\"a\"]");
        assert_ok("var a: any = 1\na = \"s\"\na = null");
        assert_ok("var p = print(1)\np = 2");
        // Nor does a null inside a list, record or Result.
        assert_ok("var xs = [null]\nxs = [1]");
        assert_ok("var r = { a: null }\nr = { a: \"s\" }");
        assert_ok("var r = Ok(null)\nr = Ok(5)");
        assert_ok("var xs = [1, null]\nxs = [2, null]");
    }

    #[test]
    fn redeclaring_a_var_gives_it_the_new_type() {
        assert_ok("var x = 1\nvar x = \"s\"\nx = \"t\"");
        assert_ok("fn f(n: int) {\n    var n = \"s\"\n    n = \"t\"\n}");
    }

    #[test]
    fn block_scopes_shadow_and_end() {
        assert_ok("var x = 1\nif true {\n    var x = \"s\"\n    x = \"t\"\n}\nx = 2");
        assert_error(
            "var x = 1\nwhile false {\n    var x = \"s\"\n}\nx = \"u\"",
            5,
            "assignment to 'x' expects int, got string",
        );
        // A variable declared in a block is unknown after it, so `any`.
        assert_ok("if true {\n    var y = 1\n}\ny = \"s\"");
    }

    #[test]
    fn unknown_names_are_any() {
        assert_ok("var a: int = nope\nundeclared = 5\nvar b = mystery + 1\nb = \"s\"");
    }

    // --- null (slice 3 leniency until narrowing) ---

    #[test]
    fn null_never_fits_a_non_nullable_type() {
        assert_error(
            "var s: string = null",
            1,
            "var 's' expects string, got null",
        );
        assert_error(
            "fn f(n: int) -> int {\n    return n\n}\nf(null)",
            4,
            "f(): argument 'n' expects int, got null",
        );
        assert_error(
            "fn f() -> int {\n    return\n}",
            2,
            "f(): return value expects int, got null",
        );
        assert_ok(
            "var s: string? = null\ns = \"a\"\ns = null\nvar n: null = null\nvar r: Result<null, string> = Ok(null)",
        );
    }

    #[test]
    fn nullable_values_are_used_like_their_type_until_narrowing() {
        assert_ok(
            r#"fn next(x: int?) -> int {
    if x != null {
        return x + 1
    }
    return 0
}
fn shout(s: string?) -> string {
    return s + "!"
}
var b: bool? = true
if b and !b {
    print(1)
}
var r: { a: int }? = null
var xs: List<int>? = null
for x in xs {
    print(x * 2)
}
var first: int = xs[0]
var a: int = r.a
var n: int? = 1
var less = n < 2
var neg = -n
var res: Result<int, string>? = null
var v: int = res?"#,
        );
    }

    // --- lists (D9) and records (D8) ---

    #[test]
    fn list_literals_infer_their_element_type() {
        assert_ok(
            r#"var a: List<int> = [1, 2]
var b: List<float> = [1, 2.5]
var c: List<int?> = [1, null]
var d: List<float?> = [null, 1, 2.5]
var e: List<List<int>> = [[1], [2]]
var f: List<{ n: int }> = [{ n: 1 }, { n: 2 }]"#,
        );
        assert_error(
            "var a = [1, 2]\na = [\"x\"]",
            2,
            "assignment to 'a' expects List<int>, got List<string>",
        );
        assert_error(
            "var c = [1, null]\nc = [\"x\"]",
            2,
            "assignment to 'c' expects List<int?>, got List<string>",
        );
        assert_error(
            "var b = [1, 2.5]\nvar n: List<int> = b",
            2,
            "var 'n' expects List<int>, got List<float>",
        );
    }

    #[test]
    fn mixed_lists_are_list_of_any() {
        assert_ok(
            r#"var d = [1, "a"]
d = [true]
var e = [[1], ["a"]]
e = [true]
var x: any = 1
var f = [x, 1]
f = ["s"]
var g = [{ a: 1 }, { b: 2 }]
g = [1]"#,
        );
    }

    #[test]
    fn records_have_their_fields() {
        assert_ok(
            r#"var p = { name: "Ann", age: 34 }
var n: string = p.name
var a: int = p.age + 1
var nested = { inner: { x: 1.5 } }
var x: float = nested.inner.x"#,
        );
        assert_error(
            "var c = { name: \"Ann\", balance: 1.5 }\nprint(c.blance)",
            2,
            "record has no field 'blance'",
        );
        assert_error("var n = 1\nprint(n.x)", 2, "cannot access field 'x' on int");
    }

    #[test]
    fn records_are_structural() {
        let f = "fn name_of(p: { name: string }) -> string {\n    return p.name\n}\n";
        assert_ok(&format!("{f}name_of({{ name: \"a\", age: 1 }})"));
        assert_error(
            &format!("{f}name_of({{ age: 1 }})"),
            4,
            "name_of(): argument 'p' expects { name: string }, got { age: int }",
        );
        assert_error(
            &format!("{f}name_of({{ name: 1 }})"),
            4,
            "name_of(): argument 'p' expects { name: string }, got { name: int }",
        );
    }

    // --- functions and calls ---

    #[test]
    fn calls_check_arity_and_argument_types() {
        let f = "fn add(a: int, b: int) -> int {\n    return a + b\n}\n";
        assert_ok(&format!("{f}var n: int = add(1, 2)"));
        assert_error(
            &format!("{f}add(1)"),
            4,
            "function 'add' expects 2 argument(s), got 1",
        );
        assert_error(
            &format!("{f}add(1, \"2\")"),
            4,
            "add(): argument 'b' expects int, got string",
        );
        assert_error(
            &format!("{f}var s: string = add(1, 2)"),
            4,
            "var 's' expects string, got int",
        );
    }

    #[test]
    fn a_bad_call_is_any_so_errors_do_not_cascade() {
        assert_error(
            "fn f(n: int) -> int {\n    return n\n}\nvar s: string = f(\"a\")",
            4,
            "f(): argument 'n' expects int, got string",
        );
        // `a` is `any` after its error, and `* 2` adds nothing to the first.
        assert_eq!(
            errors("var a = 1 + \"x\"\na = \"s\"\nvar b = (1 + \"x\") * 2"),
            vec![
                (1, "'+' is not defined for int and string".to_string()),
                (3, "'+' is not defined for int and string".to_string()),
            ]
        );
    }

    #[test]
    fn return_values_must_fit_the_annotation() {
        assert_error(
            "fn d(n: int) -> string {\n    return n\n}",
            2,
            "d(): return value expects string, got int",
        );
        // No annotation: anything goes, and callers see `any`.
        assert_ok("fn f() {\n    return 1\n}\nvar s: string = f()\nfn g() {\n    return\n}");
        // Falling off the end isn't analysed.
        assert_ok("fn h() -> int {\n    print(1)\n}");
    }

    #[test]
    fn functions_can_be_called_before_their_declaration_and_recursively() {
        let fact = "fn fact(n: int) -> int {\n    if n <= 1 {\n        return 1\n    }\n    return n * fact(n - 1)\n}";
        assert_ok(&format!("print(fact(5))\n{fact}"));
        assert_error(
            &format!("var s: string = fact(5)\n{fact}"),
            1,
            "var 's' expects string, got int",
        );
    }

    #[test]
    fn any_parameters_accept_and_produce_anything() {
        assert_ok(
            r#"fn f(x: any) -> int {
    return x + 1
}
f("s")
f(null)
fn g(x: any) -> string {
    return x
}"#,
        );
    }

    #[test]
    fn parameters_keep_their_type_inside_the_body() {
        assert_error(
            "fn f(n: int) {\n    n = \"s\"\n}",
            2,
            "assignment to 'n' expects int, got string",
        );
    }

    #[test]
    fn functions_see_top_level_variable_types() {
        assert_ok("var rate = 2\nfn apply(n: int) -> int {\n    return n * rate\n}");
        assert_error(
            "var name = \"x\"\nfn f() -> int {\n    return name\n}",
            3,
            "f(): return value expects int, got string",
        );
    }

    #[test]
    fn builtins_have_signatures() {
        assert_ok(
            r#"print()
print(1, "a", [1], null)
var r: Result<string, string> = read_file("a")
var w: Result<null, string> = write_file("a", "b")
var h: string = histogram([], "c")
var path: string? = "p"
read_file(path)"#,
        );
        assert_error(
            "read_file(1)",
            1,
            "read_file(path) expects a single string argument",
        );
        assert_error(
            "read_file(null)",
            1,
            "read_file(path) expects a single string argument",
        );
        assert_error(
            "write_file(\"a\")",
            1,
            "write_file(path, contents) expects two string arguments",
        );
        assert_error(
            "histogram(1, \"c\")",
            1,
            "histogram(rows, column) expects a list of records and a column name string",
        );
    }

    #[test]
    fn builtins_win_over_user_functions_of_the_same_name() {
        assert_ok("fn print(x: int) {\n}\nprint(\"s\")");
    }

    #[test]
    fn module_and_other_non_name_calls_are_any() {
        assert_ok(
            "import \"std/strings\"\nvar n: int = strings.upper(\"a\")\nvar u = strings.upper(\"a\")\nu = 5",
        );
    }

    // --- operators ---

    #[test]
    fn arithmetic_types() {
        assert_ok(
            r#"var i: int = 7 / 2
var m: int = 7 % 2
var f: float = 7.0 / 2
var g: float = 7 % 2.5
var s: string = "a" + "b"
var n: float = -1.5"#,
        );
        assert_error("var i: int = 1 + 2.5", 1, "var 'i' expects int, got float");
    }

    #[test]
    fn operators_on_the_wrong_types_are_reported() {
        for (src, message) in [
            ("1 + \"a\"", "'+' is not defined for int and string"),
            ("\"a\" - \"b\"", "'-' is not defined for string and string"),
            ("null + 1", "'+' is not defined for null and int"),
            ("true < false", "'<' is not defined for bool and bool"),
            (
                "[1] < [2]",
                "'<' is not defined for List<int> and List<int>",
            ),
            ("1 < \"a\"", "'<' is not defined for int and string"),
            (
                "Ok(1) >= Ok(2)",
                "'>=' is not defined for Result<int, any> and Result<int, any>",
            ),
            ("-\"a\"", "unary '-' is not defined for string"),
            ("!1", "unary '!' is not defined for int"),
            ("1 and true", "'and' needs a bool on the left, got int"),
            (
                "true or \"x\"",
                "'or' needs a bool on the right, got string",
            ),
        ] {
            assert_error(&format!("print({src})"), 1, message);
        }
    }

    #[test]
    fn operators_with_any_or_valid_operands_are_fine() {
        assert_ok(
            r#"var x: any = 1
print(x + 1, x - "a", x < 2, -x, !x, x and true)
var less: bool = "a" < "b"
var mixed: bool = 1 < 2.5
var both: bool = true and !false"#,
        );
    }

    #[test]
    fn equality_between_types_that_can_never_be_equal() {
        assert_error(
            "print(1 == \"1\")",
            1,
            "'==' between int and string is always false",
        );
        assert_error(
            "print(1 != \"1\")",
            1,
            "'!=' between int and string is always true",
        );
        assert_error(
            "print(true == 1)",
            1,
            "'==' between bool and int is always false",
        );
        assert_error(
            "print([1] == \"a\")",
            1,
            "'==' between List<int> and string is always false",
        );
        assert_error(
            "var a: Result<int, int> = Ok(1)\nvar b: Result<string, string> = Ok(\"\")\nprint(a == b)",
            3,
            "'==' between Result<int, int> and Result<string, string> is always false",
        );
    }

    #[test]
    fn equality_that_can_be_true_is_fine() {
        assert_ok(
            r#"var n = 1
var s: string? = null
var x: any = "a"
print(n == 1.0, n == null, null == null, s == "a", s == 1, x == 1)
print([1] == [2.5], { a: 1 } == { b: 2 }, Ok(1) == Err("x"))
var ints: List<int> = []
var strs: List<string> = []
print(ints == strs)
var a: Result<int, string> = Ok(1)
var b: Result<string, string> = Err("e")
print(a == b)"#,
        );
    }

    // --- conditions, `for`, indexing ---

    #[test]
    fn conditions_must_be_bools() {
        assert_error("if 1 {\n}", 1, "condition must be a bool, got int");
        assert_error(
            "while \"x\" {\n}",
            1,
            "condition must be a bool, got string",
        );
        assert_error("if null {\n}", 1, "condition must be a bool, got null");
        assert_ok("var x: any = 1\nif x {\n}\nvar b: bool? = null\nwhile b {\n}");
    }

    #[test]
    fn for_needs_a_list_and_types_its_variable() {
        assert_ok("for n in [1, 2] {\n    var m: int = n\n}");
        assert_ok("var x: any = 1\nfor y in x {\n    y = \"s\"\n}");
        assert_error(
            "for s in [\"a\"] {\n    var m: int = s\n}",
            2,
            "var 'm' expects int, got string",
        );
        assert_error("for x in 5 {\n}", 1, "'for ... in' expects a list, got int");
    }

    #[test]
    fn indexing() {
        assert_ok("var xs = [1, 2]\nvar n: int = xs[0]\nvar x: any = 0\nprint(xs[x], x[0])");
        assert_error(
            "var xs = [1]\nvar s: string = xs[0]",
            2,
            "var 's' expects string, got int",
        );
        assert_error(
            "var xs = [1]\nprint(xs[\"a\"])",
            2,
            "list index must be an int, got string",
        );
        assert_error(
            "print(\"abc\"[0])",
            1,
            "cannot index into string; only lists can be indexed",
        );
        assert_error(
            "print({ a: 1 }[0])",
            1,
            "cannot index into { a: int }; only lists can be indexed",
        );
    }

    // --- Result, Ok, Err, `?` (D11) ---

    #[test]
    fn ok_and_err_build_results() {
        let f = "fn check(n: int) -> Result<int, string> {\n    if n < 0 {\n        return Err(\"negative\")\n    }\n";
        assert_ok(&format!("{f}    return Ok(n)\n}}"));
        assert_error(
            &format!("{f}    return Ok(\"s\")\n}}"),
            5,
            "check(): return value expects Result<int, string>, got Result<string, any>",
        );
    }

    #[test]
    fn question_mark_unwraps_a_result() {
        assert_ok("var s: string = read_file(\"a\")?\nvar t = read_file(\"a\")? + \"x\"");
        assert_error(
            "var n: int = read_file(\"a\")?",
            1,
            "var 'n' expects int, got string",
        );
        assert_error(
            "var n = 1\nvar m = n?",
            2,
            "'?' can only be used on a Result value, got int",
        );
    }

    #[test]
    fn question_mark_needs_a_compatible_function() {
        assert_ok(
            r#"fn a() {
    var s = read_file("a")?
}
fn b() -> any {
    return read_file("a")?
}
fn c(path: string) -> Result<null, string> {
    write_file(path, "x")?
    var x: any = 1
    x?
    return Ok(null)
}
fn d() -> Result<string, string>? {
    return Ok(read_file("a")?)
}"#,
        );
        assert_error(
            "fn f() -> int {\n    var s = read_file(\"a\")?\n    return 1\n}",
            2,
            "f(): '?' can only be used in a function that returns a Result, not int",
        );
        assert_error(
            "fn f() -> Result<int, int> {\n    var s = read_file(\"a\")?\n    return Ok(1)\n}",
            2,
            "f(): error passed on by '?' expects int, got string",
        );
    }

    // --- databases (slice 4 will type them) ---

    #[test]
    fn query_results_and_row_names_are_any() {
        assert_ok(
            r#"var limit = 1
var age = "not the column"
var rows = select name from t where age > limit and name == "x"
for r in rows {
    print(r.anything + 1)
}
rows = [1]
var d = describe t
d = [true]
var label = "x"
update t set balance = label + 1 where label > 2
delete from t where nmae == 1
insert into t { name: label }"#,
        );
    }

    #[test]
    fn expressions_in_queries_and_writes_are_still_checked() {
        assert_error(
            "insert into t { a: 1 + \"x\" }",
            1,
            "'+' is not defined for int and string",
        );
        assert_error(
            "var r = select a from t where 1",
            1,
            "condition must be a bool, got int",
        );
    }

    // --- annotations ---

    #[test]
    fn malformed_annotations_are_reported_once_and_are_any() {
        assert_error(
            "var x: strng = 1\nx = \"a\"",
            1,
            "bad type annotation: unknown type 'strng'",
        );
        assert_error(
            "fn f(n: List<int, int>) -> int {\n    return n\n}\nf(1)\nf(\"s\")",
            1,
            "bad type annotation: 'List' takes 1 type argument, got 2",
        );
        assert_eq!(
            errors("fn f(a: strng, b: Result<int>) -> int<int> {\n}"),
            vec![
                (1, "bad type annotation: unknown type 'strng'".to_string()),
                (
                    1,
                    "bad type annotation: 'Result' takes 2 type arguments, got 1".to_string()
                ),
                (
                    1,
                    "bad type annotation: 'int' takes no type arguments".to_string()
                ),
            ]
        );
    }

    #[test]
    fn nullable_any_and_null_add_nothing() {
        assert_ok("var a: any? = 1\na = \"s\"\nvar n: null? = null");
        assert_error("var n: null? = 1", 1, "var 'n' expects null, got int");
    }

    // --- reporting ---

    #[test]
    fn every_independent_error_is_reported_in_source_order() {
        let src = r#"fn f(n: int) -> int {
    return "s"
}
var a = 1 + "x"
f("s")
var b: int = "s"
g()
fn g() -> int {
    if 1 {
    }
    return 0
}"#;
        assert_eq!(
            errors(src),
            vec![
                (2, "f(): return value expects int, got string".to_string()),
                (4, "'+' is not defined for int and string".to_string()),
                (5, "f(): argument 'n' expects int, got string".to_string()),
                (6, "var 'b' expects int, got string".to_string()),
                (9, "condition must be a bool, got int".to_string()),
            ]
        );
    }

    // --- the persistent environment (REPL) ---

    #[test]
    fn the_environment_persists_across_checks() {
        let mut checker = TypeChecker::new();
        assert_eq!(errors_in(&mut checker, "var x = 1"), vec![]);
        assert_eq!(
            errors_in(&mut checker, "fn f() -> int {\n    return x\n}"),
            vec![]
        );
        assert_eq!(
            errors_in(&mut checker, "x = \"s\""),
            vec![(1, "assignment to 'x' expects int, got string".to_string())]
        );
        assert_eq!(
            errors_in(&mut checker, "var s: string = f()"),
            vec![(1, "var 's' expects string, got int".to_string())]
        );
        // A later entry can redeclare both.
        assert_eq!(
            errors_in(
                &mut checker,
                "var x = \"s\"\nfn f() -> string {\n    return x\n}"
            ),
            vec![]
        );
        assert_eq!(
            errors_in(&mut checker, "var s: string = f()\nx = \"t\""),
            vec![]
        );
    }

    #[test]
    fn a_failed_check_leaves_the_environment_unchanged() {
        let mut checker = TypeChecker::new();
        assert_eq!(
            errors_in(
                &mut checker,
                "var x = 1\nfn f(n: int) -> int {\n    return n\n}"
            ),
            vec![]
        );
        let failed = errors_in(
            &mut checker,
            "var x = \"now\"\nvar y = 1\nfn f(s: string) -> string {\n    return s\n}\nfn g() {\n}\nprint(1 + \"a\")",
        );
        assert_eq!(failed.len(), 1, "{failed:?}");
        // `x` is still an int, `f` still takes an int, and `y` and `g` don't
        // exist (so they're `any`, and calling `g` with arguments is fine).
        assert_eq!(
            errors_in(&mut checker, "x = \"s\""),
            vec![(1, "assignment to 'x' expects int, got string".to_string())]
        );
        assert_eq!(
            errors_in(&mut checker, "var n: int = f(1)\ny = \"s\"\ng(1, 2)"),
            vec![]
        );
    }

    #[test]
    fn every_example_program_type_checks() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "foxy") {
                let src = std::fs::read_to_string(&path).unwrap();
                assert_eq!(errors(&src), vec![], "{}", path.display());
                checked += 1;
            }
        }
        assert!(checked > 0, "no examples found in {}", dir.display());
    }
}
