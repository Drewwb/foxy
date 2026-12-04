#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    VarDecl {
        name: String,
        /// `var x: T = ...`; `None` means the type is inferred (typing spec D2, D3).
        type_expr: Option<TypeExpr>,
        value: Expr,
        /// Source line where the statement starts (0 if unknown).
        line: usize,
    },
    Assign {
        name: String,
        value: Expr,
        /// Source line where the statement starts (0 if unknown).
        line: usize,
    },
    FnDecl {
        name: String,
        params: Vec<Param>,
        return_type: Option<TypeExpr>,
        body: Vec<Stmt>,
        /// Source line where the statement starts (0 if unknown).
        line: usize,
    },
    If {
        condition: Expr,
        then_branch: Vec<Stmt>,
        /// `else if` chains desugar to a single `Stmt::If` inside this vec.
        else_branch: Option<Vec<Stmt>>,
        /// Source line where the statement starts (0 if unknown).
        line: usize,
    },
    While {
        condition: Expr,
        body: Vec<Stmt>,
        /// Source line where the statement starts (0 if unknown).
        line: usize,
    },
    For {
        var_name: String,
        iterable: Expr,
        body: Vec<Stmt>,
        /// Source line where the statement starts (0 if unknown).
        line: usize,
    },
    Return {
        value: Option<Expr>,
        /// Source line where the statement starts (0 if unknown).
        line: usize,
    },
    Import(String),
    /// `open "path.db"` -- opens a SQLite database for later `select`s.
    Open(String),
    /// `insert into TABLE expr` -- `expr` must evaluate to a record.
    Insert {
        table: String,
        record: Expr,
        /// Source line, for check-time errors (0 if unknown).
        line: usize,
    },
    /// `update TABLE set col = expr, ... where expr`. `where` is required.
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        where_clause: Expr,
        line: usize,
    },
    /// `delete from TABLE where expr`. `where` is required.
    Delete {
        table: String,
        where_clause: Expr,
        line: usize,
    },
    /// `browse NAME` -- opens a table (editable) or a list of records
    /// (read-only) as a grid in the browser, and waits until the user is done.
    Browse {
        name: String,
        line: usize,
    },
    ExprStmt {
        expr: Expr,
        /// Source line where the statement starts (0 if unknown).
        line: usize,
    },
}

impl Stmt {
    /// The source line this statement starts on (0 if unknown).
    pub fn line(&self) -> usize {
        match self {
            Stmt::VarDecl { line, .. }
            | Stmt::Assign { line, .. }
            | Stmt::FnDecl { line, .. }
            | Stmt::If { line, .. }
            | Stmt::While { line, .. }
            | Stmt::For { line, .. }
            | Stmt::Return { line, .. }
            | Stmt::Insert { line, .. }
            | Stmt::Update { line, .. }
            | Stmt::Delete { line, .. }
            | Stmt::Browse { line, .. }
            | Stmt::ExprStmt { line, .. } => *line,
            Stmt::Import(_) | Stmt::Open(_) => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub name: String,
    pub type_expr: TypeExpr,
}

/// A type as written in source (docs/typing.md).
#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    /// A name plus optional generic arguments: `int`, `any`, `null`,
    /// `List<int>`, `Result<string, string>`.
    Named { name: String, args: Vec<TypeExpr> },
    /// A structural record type, `{ name: string, age: int }` (typing spec D8).
    Record(Vec<(String, TypeExpr)>),
    /// `T?`: a `T` or `null` (typing spec D6).
    Nullable(Box<TypeExpr>),
}

impl TypeExpr {
    /// A type with no generic arguments, such as `int`.
    pub fn named(name: &str) -> Self {
        TypeExpr::Named {
            name: name.to_string(),
            args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    Null,
    Ident(String),
    List(Vec<Expr>),
    Record(Vec<(String, Expr)>),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// `left and right` / `left or right`. Kept apart from `Binary` because
    /// they short-circuit: the right side runs only if it can change the answer.
    Logical {
        op: LogicalOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    FieldAccess {
        target: Box<Expr>,
        field: String,
    },
    /// `target[index]` -- list indexing, zero-based.
    Index {
        target: Box<Expr>,
        index: Box<Expr>,
    },
    /// Postfix `?` error-propagation operator.
    Try(Box<Expr>),
    Ok(Box<Expr>),
    Err(Box<Expr>),
    Select {
        columns: Vec<String>,
        table: String,
        where_clause: Option<Box<Expr>>,
        /// Source line, for check-time errors (0 if unknown).
        line: usize,
    },
    /// `describe name` -- the columns of a table or a list of records, as
    /// records with `column`, `type`, and `nulls`.
    Describe {
        name: String,
        line: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LogicalOp {
    And,
    Or,
}
