//! `foxy fmt`: the one canonical layout for Foxy source (design doc, 2.3).
//!
//! The formatter works on the token stream (with comments kept), not the
//! AST, so comments survive exactly where they were written. It rewrites
//! *spacing and indentation only*; it never joins or splits lines, so the
//! line structure is always the author's.
//!
//! The canonical style is what `examples/` already use:
//! - 4-space indentation per open `{`; a line starting with `}` dedents.
//! - One space around binary operators, `=`, `->`, and after `,` and `:`.
//! - No space inside `()` or `[]`, before `,` `:` `)` `]` `?`, around `.`,
//!   after a unary `-`/`!`, between a callee and its `(`, or around the
//!   `<`/`>` of a type like `Result<int, string>`.
//! - `{ a: 1 }` gets a space inside the braces; empty braces are `{}`.
//! - At most one blank line in a row, none right after `{` or right before
//!   `}`, none at the start or end of the file; the file ends in one newline.
//! - Literals are written canonically (`1.50` becomes `1.5`, `1.0` stays `1.0`).
//!
//! Safety net: input that doesn't parse is refused (like `gofmt`), and the
//! output is re-parsed and must produce the identical AST and keep every
//! comment, otherwise formatting fails instead of corrupting the file.

use crate::ast::Stmt;
use crate::lexer::{Lexer, Token};
use crate::parser::Parser;
use crate::value::{format_float, quote_str};

const INDENT: &str = "    ";

/// Formats Foxy source text, returning the canonical form.
pub fn format_source(src: &str) -> Result<String, String> {
    parse(src).map_err(|e| format!("cannot format, source does not parse: {e}"))?;
    let before = shape(src)?;
    let tokens = Lexer::with_comments(src)
        .tokenize()
        .map_err(|e| format!("cannot format, lex error: {e}"))?;

    let formatted = render(&tokens);

    // Never hand back something that means a different program.
    let after = shape(&formatted).map_err(|e| {
        format!("formatter bug: output no longer parses ({e}); file left unchanged")
    })?;
    if before != after {
        return Err(
            "formatter bug: output parses to a different program; file left unchanged".into(),
        );
    }
    let comments = |toks: &[Token]| {
        toks.iter()
            .filter_map(|t| match t {
                Token::Comment(c) => Some(c.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let after_tokens = Lexer::with_comments(&formatted)
        .tokenize()
        .map_err(|e| format!("formatter bug: output no longer lexes ({e}); file left unchanged"))?;
    if comments(&tokens) != comments(&after_tokens) {
        return Err("formatter bug: comments changed; file left unchanged".into());
    }

    Ok(formatted)
}

fn parse(src: &str) -> Result<Vec<Stmt>, String> {
    let (tokens, spans) = Lexer::new(src)
        .tokenize_with_spans()
        .map_err(|e| e.to_string())?;
    Parser::with_spans(tokens, spans).parse_program()
}

/// The program's structure with every line number left at 0, so collapsing
/// blank lines (which moves statements) doesn't count as a change of meaning.
fn shape(src: &str) -> Result<Vec<Stmt>, String> {
    let tokens = Lexer::new(src).tokenize().map_err(|e| e.to_string())?;
    Parser::new(tokens).parse_program()
}

fn render(tokens: &[Token]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    // Previous token on the current line; `None` at the start of a line.
    let mut prev: Option<&Token> = None;
    // Whether `prev` was a unary `-` (no space follows it).
    let mut prev_unary = false;
    let mut depth: usize = 0;
    let mut blank_pending = false;
    // Where types are written, `<`/`>` are generic brackets, not comparisons,
    // and `{` opens a record type, not a block.
    let mut types = TypeContext::default();

    for tok in tokens {
        match tok {
            Token::Eof => break,
            Token::Newline => {
                if line.is_empty() {
                    // An empty source line. Only matters between two
                    // non-blank lines, which is decided when the next one starts.
                    blank_pending = !lines.is_empty();
                } else {
                    lines.push(std::mem::take(&mut line));
                }
                prev = None;
                prev_unary = false;
                continue;
            }
            _ => {}
        }

        match prev {
            None => {
                // First token of a line: settle blank lines and indentation.
                let closes = *tok == Token::RBrace;
                let after_open = lines.last().is_some_and(|l| l.ends_with('{'));
                if blank_pending && !closes && !after_open {
                    lines.push(String::new());
                }
                blank_pending = false;
                let level = if closes {
                    depth.saturating_sub(1)
                } else {
                    depth
                };
                line.push_str(&INDENT.repeat(level));
            }
            Some(p) if needs_space(p, prev_unary, tok, types.active()) => line.push(' '),
            Some(_) => {}
        }

        line.push_str(&token_text(tok));

        // Record-type braces sit on one line and are never blocks, so only
        // block braces change the indentation depth.
        match types.step(prev, tok) {
            Brace::Type => {}
            Brace::Open => depth += 1,
            Brace::Close => depth = depth.saturating_sub(1),
        }
        prev_unary = matches!(tok, Token::Minus) && is_unary_position(prev);
        prev = Some(tok);
    }
    if !line.is_empty() {
        lines.push(line);
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Tracks whether the formatter is inside a type: a `fn` signature (from
/// `fn` to the `{` that opens its body) or a `var` annotation (from the `:`
/// after `var NAME` to the `=`), including record types nested in either.
#[derive(Default)]
struct TypeContext {
    in_signature: bool,
    /// 0: not in a `var`; 1: just saw `var`; 2: saw `var NAME`; 3: in its type.
    var_stage: u8,
    /// How many record-type `{` are open.
    record_depth: usize,
}

enum Brace {
    /// Not a brace, or the brace of a record type.
    Type,
    Open,
    Close,
}

impl TypeContext {
    fn active(&self) -> bool {
        self.in_signature || self.var_stage == 3
    }

    /// Advances past `tok` (`prev` is the token before it on this line) and
    /// says whether it was a block brace.
    fn step(&mut self, prev: Option<&Token>, tok: &Token) -> Brace {
        match (self.var_stage, tok) {
            (_, Token::Var) => self.var_stage = 1,
            (1, Token::Ident(_)) => self.var_stage = 2,
            (2, Token::Colon) => self.var_stage = 3,
            (3, Token::Equals) => self.var_stage = 0,
            (3, _) => {}
            _ => self.var_stage = 0,
        }
        match tok {
            Token::Fn => self.in_signature = true,
            // A `{` where a type is expected starts a record type.
            Token::LBrace
                if self.active()
                    && matches!(
                        prev,
                        Some(Token::Colon | Token::Comma | Token::Lt | Token::Arrow)
                    ) =>
            {
                self.record_depth += 1;
                return Brace::Type;
            }
            Token::RBrace if self.record_depth > 0 => {
                self.record_depth -= 1;
                return Brace::Type;
            }
            Token::LBrace => {
                self.in_signature = false;
                return Brace::Open;
            }
            Token::RBrace => return Brace::Close,
            _ => {}
        }
        Brace::Type
    }
}

/// A `-` is unary unless it follows something that ends an operand.
fn is_unary_position(prev: Option<&Token>) -> bool {
    !matches!(
        prev,
        Some(
            Token::Ident(_)
                | Token::Int(_)
                | Token::Float(_)
                | Token::Str(_)
                | Token::True
                | Token::False
                | Token::Null
                | Token::RParen
                | Token::RBracket
                | Token::RBrace
                | Token::Question
        )
    )
}

fn needs_space(prev: &Token, prev_unary: bool, cur: &Token, in_type: bool) -> bool {
    use Token::*;
    if prev_unary || matches!(prev, Bang | LParen | LBracket | Dot) {
        return false;
    }
    if matches!(cur, Comma | Colon | RParen | RBracket | Dot | Question) {
        return false;
    }
    // Callee followed by its argument list: `f(x)`, `Ok(x)`, `g()(x)`.
    if *cur == LParen && matches!(prev, Ident(_) | Ok | Err | RParen | RBracket) {
        return false;
    }
    // Indexing: `rows[0]`, `f()[1]`, `grid[0][1]`. (After an operator or a
    // keyword, `[` starts a list literal and keeps its space: `x = [1]`.)
    if *cur == LBracket && matches!(prev, Ident(_) | RParen | RBracket) {
        return false;
    }
    if in_type && (matches!(cur, Lt | Gt) || *prev == Lt) {
        return false;
    }
    if *prev == LBrace && *cur == RBrace {
        return false;
    }
    true
}

fn token_text(tok: &Token) -> String {
    use Token::*;
    let s = match tok {
        Ident(name) => return name.clone(),
        Int(n) => return n.to_string(),
        Float(n) => return format_float(*n),
        Str(s) => return quote_str(s),
        Comment(c) => return c.clone(),
        Var => "var",
        Fn => "fn",
        Return => "return",
        Select => "select",
        From => "from",
        Where => "where",
        If => "if",
        Else => "else",
        While => "while",
        For => "for",
        In => "in",
        Import => "import",
        Open => "open",
        Insert => "insert",
        Update => "update",
        Delete => "delete",
        Describe => "describe",
        Browse => "browse",
        And => "and",
        Or => "or",
        True => "true",
        False => "false",
        Null => "null",
        ResultType => "Result",
        Ok => "Ok",
        Err => "Err",
        Equals => "=",
        Arrow => "->",
        Plus => "+",
        Minus => "-",
        Star => "*",
        Slash => "/",
        Percent => "%",
        EqEq => "==",
        NotEq => "!=",
        Lt => "<",
        LtEq => "<=",
        Gt => ">",
        GtEq => ">=",
        Bang => "!",
        Question => "?",
        Comma => ",",
        Colon => ":",
        Dot => ".",
        LParen => "(",
        RParen => ")",
        LBrace => "{",
        RBrace => "}",
        LBracket => "[",
        RBracket => "]",
        Newline => "\n",
        Eof => "",
    };
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(src: &str) -> String {
        format_source(src).expect("should format")
    }

    #[test]
    fn normalizes_operator_and_punctuation_spacing() {
        assert_eq!(
            fmt("var   x=1+2*-3\nvar y = foo ( x,[1 ,2] ) ?\nvar z=!done"),
            "var x = 1 + 2 * -3\nvar y = foo(x, [1, 2])?\nvar z = !done\n"
        );
    }

    #[test]
    fn indexing_is_tight_but_list_literals_keep_their_space() {
        assert_eq!(
            fmt(
                "var a = rows [0] .name\nvar b = f() [1]\nvar c = [1]\nfor x in [1, 2] {\nprint(x)\n}"
            ),
            "var a = rows[0].name\nvar b = f()[1]\nvar c = [1]\nfor x in [1, 2] {\n    print(x)\n}\n"
        );
    }

    #[test]
    fn formats_data_statements() {
        assert_eq!(
            fmt(
                "open   \"shop.db\"\ninsert into customers {name:\"Fay\",age:40}\nupdate customers set age=age+1 where name==\"Bo\" and age>1\ndelete from customers where age<18 or age>99\ndescribe customers"
            ),
            "open \"shop.db\"\ninsert into customers { name: \"Fay\", age: 40 }\nupdate customers set age = age + 1 where name == \"Bo\" and age > 1\ndelete from customers where age < 18 or age > 99\ndescribe customers\n"
        );
    }

    #[test]
    fn binary_minus_after_an_operand_keeps_its_spaces() {
        assert_eq!(
            fmt("var x = a-1\nvar y = f(a)-b"),
            "var x = a - 1\nvar y = f(a) - b\n"
        );
    }

    #[test]
    fn reindents_blocks_and_else_chains() {
        let src = "fn f(n: int) -> int {\nif n<0 {\n  return -1\n}   else if n==0{\n\t\treturn 0\n} else {\nreturn 1\n}\n}";
        assert_eq!(
            fmt(src),
            "fn f(n: int) -> int {\n    if n < 0 {\n        return -1\n    } else if n == 0 {\n        return 0\n    } else {\n        return 1\n    }\n}\n"
        );
    }

    #[test]
    fn generic_types_are_tight_but_comparisons_are_spaced() {
        assert_eq!(
            fmt(
                "fn f(xs: List < int >) -> Result < List<int> , string > {\nreturn Ok(xs)\n}\nvar b = 1<2"
            ),
            "fn f(xs: List<int>) -> Result<List<int>, string> {\n    return Ok(xs)\n}\nvar b = 1 < 2\n"
        );
    }

    #[test]
    fn formats_type_annotations_everywhere_types_appear() {
        assert_eq!(
            fmt(
                "var total : float=0\nvar best:string ?=null\nvar xs: List < int? > = [ ]\nvar r: Result<null,string> = Ok(null)"
            ),
            "var total: float = 0\nvar best: string? = null\nvar xs: List<int?> = []\nvar r: Result<null, string> = Ok(null)\n"
        );
    }

    #[test]
    fn record_types_are_not_blocks() {
        let src = "fn names(rows: List<{name:string,age:int?}>) -> {count:int} {\nvar e: {} = {}\nreturn {count: 0}\n}\nvar after = 1 < 2";
        assert_eq!(
            fmt(src),
            "fn names(rows: List<{ name: string, age: int? }>) -> { count: int } {\n    var e: {} = {}\n    return { count: 0 }\n}\nvar after = 1 < 2\n"
        );
    }

    #[test]
    fn try_operator_stays_tight_mid_expression() {
        assert_eq!(
            fmt("var x = f() ? + 1\ng( f()? .name )"),
            "var x = f()? + 1\ng(f()?.name)\n"
        );
    }

    #[test]
    fn records_get_inner_spaces_and_empty_braces_stay_tight() {
        assert_eq!(
            fmt("var p = {name:\"Al\",age:30}\nvar e = {  }\nprint({a:1})"),
            "var p = { name: \"Al\", age: 30 }\nvar e = {}\nprint({ a: 1 })\n"
        );
    }

    #[test]
    fn collapses_and_trims_blank_lines() {
        assert_eq!(
            fmt("\n\nvar a = 1\n\n\n\nvar b = 2\nfn f() {\n\n    var c = 3\n\n}\n\n\n"),
            "var a = 1\n\nvar b = 2\nfn f() {\n    var c = 3\n}\n"
        );
    }

    #[test]
    fn keeps_comments_and_indents_them() {
        let src =
            "// header\nfn f() {\n// inside\n  var x = 1   // trailing\n  /* block */ var y = 2\n}";
        assert_eq!(
            fmt(src),
            "// header\nfn f() {\n    // inside\n    var x = 1 // trailing\n    /* block */ var y = 2\n}\n"
        );
    }

    #[test]
    fn writes_literals_canonically() {
        assert_eq!(
            fmt("var a = 1.50\nvar b = 2.0\nvar s = \"tab\\there \\\"q\\\" \\\\\""),
            "var a = 1.5\nvar b = 2.0\nvar s = \"tab\\there \\\"q\\\" \\\\\"\n"
        );
    }

    #[test]
    fn handles_crlf_input() {
        assert_eq!(fmt("var a = 1\r\nvar b = 2\r\n"), "var a = 1\nvar b = 2\n");
    }

    #[test]
    fn refuses_source_that_does_not_parse() {
        let err = format_source("var x = (1 +\n").unwrap_err();
        assert!(err.contains("does not parse"), "{err}");
    }

    #[test]
    fn is_idempotent_and_leaves_every_example_unchanged() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "foxy") {
                let src = std::fs::read_to_string(&path)
                    .unwrap()
                    .replace("\r\n", "\n");
                let once = fmt(&src);
                assert_eq!(once, src, "{} is not canonically formatted", path.display());
                assert_eq!(fmt(&once), once, "{} is not idempotent", path.display());
            }
        }
    }
}
