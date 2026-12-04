use crate::ast::{BinOp, Expr, LogicalOp, Param, Stmt, TypeExpr, UnaryOp};
use crate::lexer::{Span, Token};

pub struct Parser {
    tokens: Vec<Token>,
    /// Start position of each token, parallel to `tokens`. Empty when the
    /// parser was built from bare tokens, in which case errors carry no
    /// location and queries/writes record line 0.
    spans: Vec<Span>,
    pos: usize,
}

pub type ParseResult<T> = Result<T, String>;

impl Parser {
    pub fn new(tokens: Vec<Token>) -> Self {
        Parser {
            tokens,
            spans: Vec::new(),
            pos: 0,
        }
    }

    /// A parser that knows where each token is: errors are prefixed with
    /// `line:col`, and queries/writes record their source line for the
    /// checker. Takes the output of
    /// [`crate::lexer::Lexer::tokenize_with_spans`].
    pub fn with_spans(tokens: Vec<Token>, spans: Vec<Span>) -> Self {
        debug_assert_eq!(tokens.len(), spans.len());
        Parser {
            tokens,
            spans,
            pos: 0,
        }
    }

    /// Source line of the current token, or 0 if spans weren't given.
    fn line(&self) -> usize {
        self.spans.get(self.pos).map_or(0, |s| s.line)
    }

    pub fn parse_program(&mut self) -> ParseResult<Vec<Stmt>> {
        self.parse_program_inner()
            .map_err(|msg| match self.spans.get(self.pos) {
                Some(Span { line, col }) => format!("{line}:{col}: {msg}"),
                None => msg,
            })
    }

    fn parse_program_inner(&mut self) -> ParseResult<Vec<Stmt>> {
        let mut stmts = Vec::new();
        self.skip_newlines();
        while !self.check(&Token::Eof) {
            stmts.push(self.parse_stmt()?);
            self.end_of_statement()?;
        }
        Ok(stmts)
    }

    // --- statements ---

    fn parse_stmt(&mut self) -> ParseResult<Stmt> {
        match self.peek() {
            Token::Var => self.parse_var_decl(),
            Token::Fn => self.parse_fn_decl(),
            Token::If => self.parse_if_stmt(),
            Token::While => self.parse_while_stmt(),
            Token::For => self.parse_for_stmt(),
            Token::Return => self.parse_return(),
            Token::Import => self.parse_import(),
            Token::Open => self.parse_open(),
            Token::Insert => self.parse_insert(),
            Token::Update => self.parse_update(),
            Token::Delete => self.parse_delete(),
            Token::Browse => self.parse_browse(),
            Token::Ident(_) if self.peek_at(1) == &Token::Equals => self.parse_assign(),
            _ => {
                let line = self.line();
                let expr = self.parse_expr()?;
                Ok(Stmt::ExprStmt { expr, line })
            }
        }
    }

    /// `"var" IDENT (":" type)? "=" expr` (typing spec D3).
    fn parse_var_decl(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::Var)?;
        let name = self.expect_ident()?;
        let type_expr = if self.check(&Token::Colon) {
            self.advance();
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(Token::Equals)?;
        let value = self.parse_expr()?;
        Ok(Stmt::VarDecl {
            name,
            type_expr,
            value,
            line,
        })
    }

    /// Reassignment of an existing binding: `IDENT "=" expr`. Distinct from
    /// `var_decl`, which introduces a new binding. No general lvalues yet
    /// (no `record.field = ...`) -- only bare identifiers.
    fn parse_assign(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        let name = self.expect_ident()?;
        self.expect(Token::Equals)?;
        let value = self.parse_expr()?;
        Ok(Stmt::Assign { name, value, line })
    }

    fn parse_fn_decl(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::Fn)?;
        let name = self.expect_ident()?;
        self.expect(Token::LParen)?;
        let mut params = Vec::new();
        if !self.check(&Token::RParen) {
            loop {
                let pname = self.expect_ident()?;
                self.expect(Token::Colon)?;
                let type_expr = self.parse_type()?;
                params.push(Param {
                    name: pname,
                    type_expr,
                });
                if self.check(&Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        self.expect(Token::RParen)?;

        let return_type = if self.check(&Token::Arrow) {
            self.advance();
            Some(self.parse_type()?)
        } else {
            None
        };

        let body = self.parse_block()?;

        Ok(Stmt::FnDecl {
            name,
            params,
            return_type,
            body,
            line,
        })
    }

    /// ```text
    /// type       ::= base_type "?"?
    /// base_type  ::= (IDENT | "Result" | "null") ("<" type ("," type)* ">")?
    ///              | "{" (IDENT ":" type ("," IDENT ":" type)*)? "}"
    /// ```
    /// `any` is an ordinary name. Which names exist is the checker's job,
    /// not the parser's.
    fn parse_type(&mut self) -> ParseResult<TypeExpr> {
        let base = if self.check(&Token::LBrace) {
            self.parse_record_type()?
        } else {
            let name = match self.peek().clone() {
                Token::Ident(name) => {
                    self.advance();
                    name
                }
                Token::ResultType => {
                    self.advance();
                    "Result".to_string()
                }
                // `null` is a type as well as a value (typing spec D12).
                Token::Null => {
                    self.advance();
                    "null".to_string()
                }
                other => return Err(format!("expected type name, found {other:?}")),
            };

            let mut args = Vec::new();
            if self.check(&Token::Lt) {
                self.advance();
                args.push(self.parse_type()?);
                while self.check(&Token::Comma) {
                    self.advance();
                    args.push(self.parse_type()?);
                }
                self.expect(Token::Gt)?;
            }
            TypeExpr::Named { name, args }
        };

        if self.check(&Token::Question) {
            self.advance();
            if self.check(&Token::Question) {
                return Err("a type can only be made nullable once ('T?', not 'T??')".to_string());
            }
            return Ok(TypeExpr::Nullable(Box::new(base)));
        }
        Ok(base)
    }

    /// `{ name: string, age: int }` (typing spec D8).
    fn parse_record_type(&mut self) -> ParseResult<TypeExpr> {
        self.expect(Token::LBrace)?;
        let mut fields = Vec::new();
        if !self.check(&Token::RBrace) {
            loop {
                let name = self.expect_ident()?;
                if fields.iter().any(|(f, _)| *f == name) {
                    return Err(format!("field '{name}' appears twice in a record type"));
                }
                self.expect(Token::Colon)?;
                fields.push((name, self.parse_type()?));
                if self.check(&Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        self.expect(Token::RBrace)?;
        Ok(TypeExpr::Record(fields))
    }

    fn parse_if_stmt(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::If)?;
        let condition = self.parse_expr()?;
        let then_branch = self.parse_block()?;

        let else_branch = if self.check(&Token::Else) {
            self.advance();
            if self.check(&Token::If) {
                Some(vec![self.parse_if_stmt()?])
            } else {
                Some(self.parse_block()?)
            }
        } else {
            None
        };

        Ok(Stmt::If {
            condition,
            then_branch,
            else_branch,
            line,
        })
    }

    fn parse_while_stmt(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::While)?;
        let condition = self.parse_expr()?;
        let body = self.parse_block()?;
        Ok(Stmt::While {
            condition,
            body,
            line,
        })
    }

    fn parse_for_stmt(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::For)?;
        let var_name = self.expect_ident()?;
        self.expect(Token::In)?;
        let iterable = self.parse_expr()?;
        let body = self.parse_block()?;
        Ok(Stmt::For {
            var_name,
            iterable,
            body,
            line,
        })
    }

    fn parse_return(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::Return)?;
        let value = if self.starts_expr() {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Stmt::Return { value, line })
    }

    fn parse_import(&mut self) -> ParseResult<Stmt> {
        self.expect(Token::Import)?;
        match self.peek().clone() {
            Token::Str(path) => {
                self.advance();
                Ok(Stmt::Import(path))
            }
            other => Err(format!(
                "expected a string path after 'import', found {other:?}"
            )),
        }
    }

    /// `open "path.db"`. The path must be a string literal for now.
    fn parse_open(&mut self) -> ParseResult<Stmt> {
        self.expect(Token::Open)?;
        match self.peek().clone() {
            Token::Str(path) => {
                self.advance();
                Ok(Stmt::Open(path))
            }
            other => Err(format!(
                "expected a string path after 'open', found {other:?}"
            )),
        }
    }

    /// `insert into TABLE expr`. `into` is a contextual word, not a keyword,
    /// so it stays usable as an ordinary name elsewhere.
    fn parse_insert(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::Insert)?;
        self.expect_word("into")?;
        let table = self.expect_ident()?;
        let record = self.parse_expr()?;
        Ok(Stmt::Insert {
            table,
            record,
            line,
        })
    }

    /// `update TABLE set col = expr ("," col = expr)* where expr`. `set` is
    /// contextual, like `into`.
    fn parse_update(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::Update)?;
        let table = self.expect_ident()?;
        self.expect_word("set")?;
        let mut assignments = Vec::new();
        loop {
            let column = self.expect_ident()?;
            self.expect(Token::Equals)?;
            assignments.push((column, self.parse_expr()?));
            if self.check(&Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        let where_clause = self.parse_required_where("update")?;
        Ok(Stmt::Update {
            table,
            assignments,
            where_clause,
            line,
        })
    }

    /// `delete from TABLE where expr`.
    fn parse_delete(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::Delete)?;
        self.expect(Token::From)?;
        let table = self.expect_ident()?;
        let where_clause = self.parse_required_where("delete")?;
        Ok(Stmt::Delete {
            table,
            where_clause,
            line,
        })
    }

    /// `browse NAME`: a table, or a variable holding a list of records.
    fn parse_browse(&mut self) -> ParseResult<Stmt> {
        let line = self.line();
        self.expect(Token::Browse)?;
        let name = self.expect_ident()?;
        Ok(Stmt::Browse { name, line })
    }

    /// `update` and `delete` must say which rows they touch, so a forgotten
    /// `where` can't silently change or wipe a whole table.
    fn parse_required_where(&mut self, statement: &str) -> ParseResult<Expr> {
        if !self.check(&Token::Where) {
            return Err(format!(
                "`{statement}` needs a `where` clause; use `where true` to affect every row"
            ));
        }
        self.advance();
        self.parse_expr()
    }

    fn starts_expr(&self) -> bool {
        !matches!(self.peek(), Token::Newline | Token::RBrace | Token::Eof)
    }

    fn parse_block(&mut self) -> ParseResult<Vec<Stmt>> {
        self.expect(Token::LBrace)?;
        self.skip_newlines();
        let mut stmts = Vec::new();
        while !self.check(&Token::RBrace) {
            stmts.push(self.parse_stmt()?);
            self.end_of_statement()?;
        }
        self.expect(Token::RBrace)?;
        Ok(stmts)
    }

    /// A statement must end at a newline, EOF, or a block-closing `}`.
    fn end_of_statement(&mut self) -> ParseResult<()> {
        match self.peek() {
            Token::Newline => {
                self.skip_newlines();
                Ok(())
            }
            Token::Eof | Token::RBrace => Ok(()),
            other => Err(format!("expected end of statement, found {other:?}")),
        }
    }

    fn skip_newlines(&mut self) {
        while self.check(&Token::Newline) {
            self.advance();
        }
    }

    // --- expressions (precedence climbing) ---

    fn parse_expr(&mut self) -> ParseResult<Expr> {
        self.parse_or()
    }

    /// `or` binds loosest, then `and`, then comparisons: `a or b and c`
    /// means `a or (b and c)`. Both are left-associative.
    fn parse_or(&mut self) -> ParseResult<Expr> {
        let mut left = self.parse_and()?;
        while self.check(&Token::Or) {
            self.advance();
            let right = self.parse_and()?;
            left = Expr::Logical {
                op: LogicalOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> ParseResult<Expr> {
        let mut left = self.parse_comparison()?;
        while self.check(&Token::And) {
            self.advance();
            let right = self.parse_comparison()?;
            left = Expr::Logical {
                op: LogicalOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_comparison(&mut self) -> ParseResult<Expr> {
        let mut left = self.parse_additive()?;
        loop {
            let op = match self.peek() {
                Token::EqEq => BinOp::Eq,
                Token::NotEq => BinOp::NotEq,
                Token::Lt => BinOp::Lt,
                Token::LtEq => BinOp::LtEq,
                Token::Gt => BinOp::Gt,
                Token::GtEq => BinOp::GtEq,
                _ => break,
            };
            self.advance();
            let right = self.parse_additive()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> ParseResult<Expr> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek() {
                Token::Plus => BinOp::Add,
                Token::Minus => BinOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> ParseResult<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Token::Star => BinOp::Mul,
                Token::Slash => BinOp::Div,
                Token::Percent => BinOp::Mod,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> ParseResult<Expr> {
        let op = match self.peek() {
            Token::Minus => Some(UnaryOp::Neg),
            Token::Bang => Some(UnaryOp::Not),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            let expr = self.parse_call()?;
            Ok(Expr::Unary {
                op,
                expr: Box::new(expr),
            })
        } else {
            self.parse_call()
        }
    }

    fn parse_call(&mut self) -> ParseResult<Expr> {
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek() {
                Token::LParen => {
                    self.advance();
                    let mut args = Vec::new();
                    if !self.check(&Token::RParen) {
                        args.push(self.parse_expr()?);
                        while self.check(&Token::Comma) {
                            self.advance();
                            args.push(self.parse_expr()?);
                        }
                    }
                    self.expect(Token::RParen)?;
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                    };
                }
                Token::Dot => {
                    self.advance();
                    let field = self.expect_ident()?;
                    expr = Expr::FieldAccess {
                        target: Box::new(expr),
                        field,
                    };
                }
                Token::LBracket => {
                    self.advance();
                    let index = self.parse_expr()?;
                    self.expect(Token::RBracket)?;
                    expr = Expr::Index {
                        target: Box::new(expr),
                        index: Box::new(index),
                    };
                }
                // Postfix `?` binds like a call (typing spec D11), so
                // `f()? + 1` and `g(f()?)` both work.
                Token::Question => {
                    self.advance();
                    expr = Expr::Try(Box::new(expr));
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> ParseResult<Expr> {
        match self.peek().clone() {
            Token::Int(n) => {
                self.advance();
                Ok(Expr::Int(n))
            }
            Token::Float(f) => {
                self.advance();
                Ok(Expr::Float(f))
            }
            Token::Str(s) => {
                self.advance();
                Ok(Expr::Str(s))
            }
            Token::True => {
                self.advance();
                Ok(Expr::Bool(true))
            }
            Token::False => {
                self.advance();
                Ok(Expr::Bool(false))
            }
            Token::Null => {
                self.advance();
                Ok(Expr::Null)
            }
            Token::Ident(name) => {
                self.advance();
                Ok(Expr::Ident(name))
            }
            Token::LParen => {
                self.advance();
                let inner = self.parse_expr()?;
                self.expect(Token::RParen)?;
                Ok(inner)
            }
            Token::LBracket => self.parse_list_lit(),
            Token::LBrace => self.parse_record_lit(),
            Token::Select => self.parse_select(),
            Token::Describe => {
                let line = self.line();
                self.advance();
                let name = self.expect_ident()?;
                Ok(Expr::Describe { name, line })
            }
            Token::Ok => {
                self.advance();
                self.expect(Token::LParen)?;
                let inner = self.parse_expr()?;
                self.expect(Token::RParen)?;
                Ok(Expr::Ok(Box::new(inner)))
            }
            Token::Err => {
                self.advance();
                self.expect(Token::LParen)?;
                let inner = self.parse_expr()?;
                self.expect(Token::RParen)?;
                Ok(Expr::Err(Box::new(inner)))
            }
            other => Err(format!("unexpected token in expression: {other:?}")),
        }
    }

    fn parse_list_lit(&mut self) -> ParseResult<Expr> {
        self.expect(Token::LBracket)?;
        let mut elements = Vec::new();
        if !self.check(&Token::RBracket) {
            elements.push(self.parse_expr()?);
            while self.check(&Token::Comma) {
                self.advance();
                elements.push(self.parse_expr()?);
            }
        }
        self.expect(Token::RBracket)?;
        Ok(Expr::List(elements))
    }

    fn parse_record_lit(&mut self) -> ParseResult<Expr> {
        self.expect(Token::LBrace)?;
        let mut fields = Vec::new();
        if !self.check(&Token::RBrace) {
            fields.push(self.parse_record_field()?);
            while self.check(&Token::Comma) {
                self.advance();
                fields.push(self.parse_record_field()?);
            }
        }
        self.expect(Token::RBrace)?;
        Ok(Expr::Record(fields))
    }

    fn parse_record_field(&mut self) -> ParseResult<(String, Expr)> {
        let name = self.expect_ident()?;
        self.expect(Token::Colon)?;
        let value = self.parse_expr()?;
        Ok((name, value))
    }

    fn parse_select(&mut self) -> ParseResult<Expr> {
        let line = self.line();
        self.expect(Token::Select)?;
        let mut columns = vec![self.expect_ident()?];
        while self.check(&Token::Comma) {
            self.advance();
            columns.push(self.expect_ident()?);
        }
        self.expect(Token::From)?;
        let table = self.expect_ident()?;
        let where_clause = if self.check(&Token::Where) {
            self.advance();
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        Ok(Expr::Select {
            columns,
            table,
            where_clause,
            line,
        })
    }

    // --- token helpers ---

    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn peek_at(&self, offset: usize) -> &Token {
        &self.tokens[(self.pos + offset).min(self.tokens.len() - 1)]
    }

    fn advance(&mut self) -> Token {
        let tok = self.tokens[self.pos].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        tok
    }

    fn check(&self, tok: &Token) -> bool {
        self.peek() == tok
    }

    fn expect(&mut self, tok: Token) -> ParseResult<()> {
        if self.check(&tok) {
            self.advance();
            Ok(())
        } else {
            Err(format!("expected {tok:?}, found {:?}", self.peek()))
        }
    }

    /// Expects an identifier with exactly this spelling (a contextual word).
    fn expect_word(&mut self, word: &str) -> ParseResult<()> {
        match self.peek() {
            Token::Ident(name) if name == word => {
                self.advance();
                Ok(())
            }
            other => Err(format!("expected '{word}', found {other:?}")),
        }
    }

    fn expect_ident(&mut self) -> ParseResult<String> {
        match self.peek().clone() {
            Token::Ident(name) => {
                self.advance();
                Ok(name)
            }
            other => Err(format!("expected identifier, found {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;

    fn parse(src: &str) -> Vec<Stmt> {
        let tokens = Lexer::new(src).tokenize().expect("lex should succeed");
        Parser::new(tokens)
            .parse_program()
            .expect("parse should succeed")
    }

    fn parse_err(src: &str) -> String {
        let tokens = Lexer::new(src).tokenize().expect("lex should succeed");
        Parser::new(tokens)
            .parse_program()
            .expect_err("parse should fail")
    }

    fn simple_type(name: &str) -> TypeExpr {
        TypeExpr::named(name)
    }

    fn generic(name: &str, args: Vec<TypeExpr>) -> TypeExpr {
        TypeExpr::Named {
            name: name.to_string(),
            args,
        }
    }

    fn var_type(src: &str) -> Option<TypeExpr> {
        match parse(src).into_iter().next() {
            Some(Stmt::VarDecl { type_expr, .. }) => type_expr,
            other => panic!("expected a var declaration, got {other:?}"),
        }
    }

    #[test]
    fn var_takes_an_optional_type_annotation() {
        assert_eq!(var_type("var x = 1"), None);
        assert_eq!(var_type("var total: float = 0"), Some(simple_type("float")));
        assert_eq!(
            var_type("var best: string? = null"),
            Some(TypeExpr::Nullable(Box::new(simple_type("string"))))
        );
    }

    #[test]
    fn parses_null_any_nullable_and_nested_generic_types() {
        assert_eq!(
            var_type("var r: Result<null, string> = Ok(null)"),
            Some(generic(
                "Result",
                vec![simple_type("null"), simple_type("string")]
            ))
        );
        assert_eq!(var_type("var a: any = 1"), Some(simple_type("any")));
        assert_eq!(
            var_type("var xs: List<int?>? = null"),
            Some(TypeExpr::Nullable(Box::new(generic(
                "List",
                vec![TypeExpr::Nullable(Box::new(simple_type("int")))]
            ))))
        );
    }

    #[test]
    fn parses_record_types_in_params_returns_and_vars() {
        let stmts = parse(
            "fn names(rows: List<{ name: string, age: int? }>) -> { count: int } {\n    return { count: 0 }\n}",
        );
        let Stmt::FnDecl {
            params,
            return_type,
            body,
            ..
        } = &stmts[0]
        else {
            panic!("expected FnDecl");
        };
        assert_eq!(
            params[0].type_expr,
            generic(
                "List",
                vec![TypeExpr::Record(vec![
                    ("name".into(), simple_type("string")),
                    (
                        "age".into(),
                        TypeExpr::Nullable(Box::new(simple_type("int")))
                    ),
                ])]
            )
        );
        assert_eq!(
            *return_type,
            Some(TypeExpr::Record(vec![("count".into(), simple_type("int"))]))
        );
        // The `{` after the return type is still the body.
        assert_eq!(body.len(), 1);
        assert_eq!(var_type("var e: {} = {}"), Some(TypeExpr::Record(vec![])));
    }

    #[test]
    fn rejects_malformed_types() {
        assert!(parse_err("var x: int?? = 1").contains("nullable once"));
        assert!(parse_err("var r: { a: int, a: string } = { a: 1 }").contains("twice"));
        assert!(parse_err("var x: = 1").contains("expected type name"));
    }

    #[test]
    fn try_operator_binds_like_a_call() {
        // `f()? + 1` is `(f()?) + 1`, not a parse error.
        assert_eq!(
            parse("var x = f()? + 1"),
            vec![Stmt::VarDecl {
                name: "x".into(),
                type_expr: None,
                value: Expr::Binary {
                    op: BinOp::Add,
                    left: Box::new(Expr::Try(Box::new(Expr::Call {
                        callee: Box::new(Expr::Ident("f".into())),
                        args: vec![],
                    }))),
                    right: Box::new(Expr::Int(1)),
                },
                line: 0,
            }]
        );
        // Inside arguments, and chained with field access.
        let Stmt::ExprStmt {
            expr: Expr::Call { args, .. },
            ..
        } = &parse("g(f()?.name)")[0]
        else {
            panic!("expected a call");
        };
        assert!(matches!(
            &args[0],
            Expr::FieldAccess { target, .. } if matches!(**target, Expr::Try(_))
        ));
        // Unary minus applies to the unwrapped value: -(f()?).
        assert!(matches!(
            &parse("var y = -f()?")[0],
            Stmt::VarDecl { value: Expr::Unary { expr, .. }, .. } if matches!(**expr, Expr::Try(_))
        ));
    }

    #[test]
    fn parses_var_decl_with_int() {
        assert_eq!(
            parse("var age = 30"),
            vec![Stmt::VarDecl {
                name: "age".into(),
                type_expr: None,
                value: Expr::Int(30),
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_reassignment_distinct_from_var_decl() {
        assert_eq!(
            parse("var total = 0\ntotal = total + 1"),
            vec![
                Stmt::VarDecl {
                    name: "total".into(),
                    type_expr: None,
                    value: Expr::Int(0),
                    line: 0,
                },
                Stmt::Assign {
                    name: "total".into(),
                    value: Expr::Binary {
                        op: BinOp::Add,
                        left: Box::new(Expr::Ident("total".into())),
                        right: Box::new(Expr::Int(1)),
                    },
                    line: 0,
                },
            ]
        );
    }

    #[test]
    fn bare_ident_expression_statement_is_not_mistaken_for_assignment() {
        // `foo()` starts with an Ident but isn't `IDENT "=" ...` -- must stay an expr_stmt.
        assert_eq!(
            parse("foo()"),
            vec![Stmt::ExprStmt {
                expr: Expr::Call {
                    callee: Box::new(Expr::Ident("foo".into())),
                    args: vec![],
                },
                line: 0
            }]
        );
    }

    #[test]
    fn parses_var_decl_with_float() {
        assert_eq!(
            parse("var pi = 3.5"),
            vec![Stmt::VarDecl {
                name: "pi".into(),
                type_expr: None,
                value: Expr::Float(3.5),
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_bool_and_null_literals() {
        assert_eq!(
            parse("var a = true\nvar b = false\nvar c = null"),
            vec![
                Stmt::VarDecl {
                    name: "a".into(),
                    type_expr: None,
                    value: Expr::Bool(true),
                    line: 0,
                },
                Stmt::VarDecl {
                    name: "b".into(),
                    type_expr: None,
                    value: Expr::Bool(false),
                    line: 0,
                },
                Stmt::VarDecl {
                    name: "c".into(),
                    type_expr: None,
                    value: Expr::Null,
                    line: 0,
                },
            ]
        );
    }

    #[test]
    fn parses_list_literal() {
        assert_eq!(
            parse("var tags = [1, 2, 3]"),
            vec![Stmt::VarDecl {
                name: "tags".into(),
                type_expr: None,
                value: Expr::List(vec![Expr::Int(1), Expr::Int(2), Expr::Int(3)]),
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_record_literal() {
        assert_eq!(
            parse(r#"var p = { name: "Alice", age: 30 }"#),
            vec![Stmt::VarDecl {
                name: "p".into(),
                type_expr: None,
                value: Expr::Record(vec![
                    ("name".into(), Expr::Str("Alice".into())),
                    ("age".into(), Expr::Int(30)),
                ]),
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_unary_operators() {
        assert_eq!(
            parse("var a = -x\nvar b = !ok"),
            vec![
                Stmt::VarDecl {
                    name: "a".into(),
                    type_expr: None,
                    value: Expr::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(Expr::Ident("x".into())),
                    },
                    line: 0,
                },
                Stmt::VarDecl {
                    name: "b".into(),
                    type_expr: None,
                    value: Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(Expr::Ident("ok".into())),
                    },
                    line: 0,
                },
            ]
        );
    }

    #[test]
    fn respects_operator_precedence() {
        // 1 + 2 * 3 == 7, not 9 -- multiplicative binds tighter than additive.
        let stmts = parse("var x = 1 + 2 * 3");
        assert_eq!(
            stmts,
            vec![Stmt::VarDecl {
                name: "x".into(),
                type_expr: None,
                value: Expr::Binary {
                    op: BinOp::Add,
                    left: Box::new(Expr::Int(1)),
                    right: Box::new(Expr::Binary {
                        op: BinOp::Mul,
                        left: Box::new(Expr::Int(2)),
                        right: Box::new(Expr::Int(3)),
                    }),
                },
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_modulo_at_multiplicative_precedence() {
        // 10 - 4 % 3 == 10 - 1 == 9, not (10 - 4) % 3 == 2.
        let stmts = parse("var x = 10 - 4 % 3");
        assert_eq!(
            stmts,
            vec![Stmt::VarDecl {
                name: "x".into(),
                type_expr: None,
                value: Expr::Binary {
                    op: BinOp::Sub,
                    left: Box::new(Expr::Int(10)),
                    right: Box::new(Expr::Binary {
                        op: BinOp::Mod,
                        left: Box::new(Expr::Int(4)),
                        right: Box::new(Expr::Int(3)),
                    }),
                },
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_call_and_field_access_chain() {
        // strings.upper(person) -- field access binds, then the result is called.
        let stmts = parse("var x = strings.upper(person)");
        assert_eq!(
            stmts,
            vec![Stmt::VarDecl {
                name: "x".into(),
                type_expr: None,
                value: Expr::Call {
                    callee: Box::new(Expr::FieldAccess {
                        target: Box::new(Expr::Ident("strings".into())),
                        field: "upper".into(),
                    }),
                    args: vec![Expr::Ident("person".into())],
                },
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_fn_decl_with_params_and_return_type() {
        let stmts = parse(
            r#"fn greet(person: string) -> string {
    return "Hello, " + person
}"#,
        );
        assert_eq!(
            stmts,
            vec![Stmt::FnDecl {
                name: "greet".into(),
                params: vec![Param {
                    name: "person".into(),
                    type_expr: simple_type("string"),
                }],
                return_type: Some(simple_type("string")),
                body: vec![Stmt::Return {
                    value: Some(Expr::Binary {
                        op: BinOp::Add,
                        left: Box::new(Expr::Str("Hello, ".into())),
                        right: Box::new(Expr::Ident("person".into())),
                    }),
                    line: 0
                }],
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_generic_return_type() {
        let stmts = parse(
            r#"fn classify(age: int) -> Result<string, string> {
    return Ok("adult")
}"#,
        );
        let Stmt::FnDecl { return_type, .. } = &stmts[0] else {
            panic!("expected FnDecl");
        };
        assert_eq!(
            *return_type,
            Some(generic(
                "Result",
                vec![simple_type("string"), simple_type("string")]
            ))
        );
    }

    #[test]
    fn parses_bare_return() {
        assert_eq!(
            parse("fn noop() {\n    return\n}"),
            vec![Stmt::FnDecl {
                name: "noop".into(),
                params: vec![],
                return_type: None,
                body: vec![Stmt::Return {
                    value: None,
                    line: 0
                }],
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_if_else() {
        let stmts = parse(
            r#"if age >= 18 {
    var x = 1
} else {
    var x = 2
}"#,
        );
        assert_eq!(
            stmts,
            vec![Stmt::If {
                condition: Expr::Binary {
                    op: BinOp::GtEq,
                    left: Box::new(Expr::Ident("age".into())),
                    right: Box::new(Expr::Int(18)),
                },
                then_branch: vec![Stmt::VarDecl {
                    name: "x".into(),
                    type_expr: None,
                    value: Expr::Int(1),
                    line: 0,
                }],
                else_branch: Some(vec![Stmt::VarDecl {
                    name: "x".into(),
                    type_expr: None,
                    value: Expr::Int(2),
                    line: 0,
                }]),
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_else_if_chain_as_nested_if() {
        let stmts = parse(
            r#"if a {
    var x = 1
} else if b {
    var x = 2
} else {
    var x = 3
}"#,
        );
        let Stmt::If { else_branch, .. } = &stmts[0] else {
            panic!("expected If");
        };
        let else_branch = else_branch.as_ref().expect("expected else branch");
        assert_eq!(else_branch.len(), 1);
        assert!(matches!(else_branch[0], Stmt::If { .. }));
    }

    #[test]
    fn parses_while_loop() {
        assert_eq!(
            parse("while x < 10 {\n    var x = 1\n}"),
            vec![Stmt::While {
                condition: Expr::Binary {
                    op: BinOp::Lt,
                    left: Box::new(Expr::Ident("x".into())),
                    right: Box::new(Expr::Int(10)),
                },
                body: vec![Stmt::VarDecl {
                    name: "x".into(),
                    type_expr: None,
                    value: Expr::Int(1),
                    line: 0,
                }],
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_for_in_loop() {
        assert_eq!(
            parse("for row in customers {\n    var x = 1\n}"),
            vec![Stmt::For {
                var_name: "row".into(),
                iterable: Expr::Ident("customers".into()),
                body: vec![Stmt::VarDecl {
                    name: "x".into(),
                    type_expr: None,
                    value: Expr::Int(1),
                    line: 0,
                }],
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_import() {
        assert_eq!(
            parse(r#"import "std/strings""#),
            vec![Stmt::Import("std/strings".into())]
        );
    }

    #[test]
    fn parses_open() {
        assert_eq!(
            parse(r#"open "shop.db""#),
            vec![Stmt::Open("shop.db".into())]
        );
    }

    #[test]
    fn parses_chained_indexing_and_field_access() {
        let stmts = parse("rows[i + 1].name");
        let Stmt::ExprStmt {
            expr: Expr::FieldAccess { target, field },
            ..
        } = &stmts[0]
        else {
            panic!("expected field access, got {stmts:?}");
        };
        assert_eq!(field, "name");
        assert!(matches!(**target, Expr::Index { .. }));
    }

    #[test]
    fn spans_record_where_queries_and_writes_start() {
        let src = "var a = 1\n\nvar r = select name from t\ndelete from t where true";
        let (tokens, spans) = Lexer::new(src).tokenize_with_spans().unwrap();
        let stmts = Parser::with_spans(tokens, spans).parse_program().unwrap();
        assert!(matches!(
            &stmts[1],
            Stmt::VarDecl {
                value: Expr::Select { line: 3, .. },
                ..
            }
        ));
        assert!(matches!(&stmts[2], Stmt::Delete { line: 4, .. }));
    }

    #[test]
    fn parses_describe() {
        assert_eq!(
            parse("describe customers"),
            vec![Stmt::ExprStmt {
                expr: Expr::Describe {
                    name: "customers".into(),
                    line: 0
                },
                line: 0
            }]
        );
    }

    #[test]
    fn parses_browse_with_its_line() {
        let (tokens, spans) = Lexer::new("var a = 1\nbrowse customers")
            .tokenize_with_spans()
            .unwrap();
        let stmts = Parser::with_spans(tokens, spans).parse_program().unwrap();
        assert_eq!(
            stmts[1],
            Stmt::Browse {
                name: "customers".into(),
                line: 2
            }
        );
        assert!(parse_err("browse \"customers\"").contains("identifier"));
    }

    #[test]
    fn parses_insert_update_delete() {
        let stmts = parse(
            "insert into customers { name: \"Fay\" }\n\
             update customers set age = age + 1, name = \"B\" where age < 18\n\
             delete from customers where age < 18",
        );
        assert!(
            matches!(&stmts[0], Stmt::Insert { table, record: Expr::Record(_), .. } if table == "customers")
        );
        match &stmts[1] {
            Stmt::Update {
                table, assignments, ..
            } => {
                assert_eq!(table, "customers");
                let cols: Vec<&str> = assignments.iter().map(|(c, _)| c.as_str()).collect();
                assert_eq!(cols, ["age", "name"]);
            }
            other => panic!("expected update, got {other:?}"),
        }
        assert!(matches!(&stmts[2], Stmt::Delete { table, .. } if table == "customers"));
    }

    #[test]
    fn update_and_delete_require_where() {
        for src in ["update customers set age = 1", "delete from customers"] {
            let tokens = Lexer::new(src).tokenize().expect("lex should succeed");
            let err = Parser::new(tokens).parse_program().unwrap_err();
            assert!(err.contains("needs a `where` clause"), "{err}");
        }
    }

    #[test]
    fn into_and_set_are_still_ordinary_names() {
        let stmts = parse("var set = 1\nvar into = set");
        assert_eq!(stmts.len(), 2);
    }

    #[test]
    fn open_requires_a_string_path() {
        let tokens = Lexer::new("open shop")
            .tokenize()
            .expect("lex should succeed");
        assert!(Parser::new(tokens).parse_program().is_err());
    }

    #[test]
    fn parses_select_with_and_without_where() {
        assert_eq!(
            parse("var r = select name from customers"),
            vec![Stmt::VarDecl {
                name: "r".into(),
                type_expr: None,
                value: Expr::Select {
                    columns: vec!["name".into()],
                    table: "customers".into(),
                    where_clause: None,
                    line: 0,
                },
                line: 0,
            }]
        );

        assert_eq!(
            parse("var r = select name, age from customers where age >= 18"),
            vec![Stmt::VarDecl {
                name: "r".into(),
                type_expr: None,
                value: Expr::Select {
                    columns: vec!["name".into(), "age".into()],
                    table: "customers".into(),
                    where_clause: Some(Box::new(Expr::Binary {
                        op: BinOp::GtEq,
                        left: Box::new(Expr::Ident("age".into())),
                        right: Box::new(Expr::Int(18)),
                    })),
                    line: 0,
                },
                line: 0,
            }]
        );
    }

    #[test]
    fn parses_ok_err_and_try_operator() {
        assert_eq!(
            parse("var a = Ok(1)\nvar b = Err(\"bad\")\nvar c = risky()?"),
            vec![
                Stmt::VarDecl {
                    name: "a".into(),
                    type_expr: None,
                    value: Expr::Ok(Box::new(Expr::Int(1))),
                    line: 0,
                },
                Stmt::VarDecl {
                    name: "b".into(),
                    type_expr: None,
                    value: Expr::Err(Box::new(Expr::Str("bad".into()))),
                    line: 0,
                },
                Stmt::VarDecl {
                    name: "c".into(),
                    type_expr: None,
                    value: Expr::Try(Box::new(Expr::Call {
                        callee: Box::new(Expr::Ident("risky".into())),
                        args: vec![],
                    })),
                    line: 0,
                },
            ]
        );
    }

    #[test]
    fn reports_error_on_missing_from() {
        let err = parse_err("var x = select name customers");
        assert!(err.contains("From"));
    }

    #[test]
    fn reports_error_on_unclosed_block() {
        let err = parse_err("fn f() {\n    var x = 1\n");
        assert!(err.contains("RBrace") || err.contains("Eof"));
    }

    #[test]
    fn errors_carry_line_and_column_when_spans_are_available() {
        let (tokens, spans) = Lexer::new("var x = 1\nvar y = (x +\n")
            .tokenize_with_spans()
            .unwrap();
        let err = Parser::with_spans(tokens, spans)
            .parse_program()
            .unwrap_err();
        // Fails on the newline that ends line 2 mid-expression.
        assert!(err.starts_with("2:13: "), "{err}");
    }

    #[test]
    fn parses_full_kitchen_sink_example() {
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/kitchen_sink.foxy"
        ))
        .expect("kitchen sink example should exist");
        let stmts = parse(&src);
        assert_eq!(stmts.len(), 10);
        assert!(matches!(stmts[0], Stmt::Import(_)));
        assert!(matches!(
            &stmts[8],
            Stmt::VarDecl {
                value: Expr::Try(_),
                ..
            }
        ));
        assert!(matches!(
            &stmts[9],
            Stmt::VarDecl {
                value: Expr::Select { .. },
                ..
            }
        ));
    }
}
