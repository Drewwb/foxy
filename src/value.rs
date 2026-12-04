#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    Null,
    List(Vec<Value>),
    Record(Vec<(String, Value)>),
    /// The runtime form of `Result<T, E>` -- `Ok(x)`/`Err(x)` construct this directly.
    Result(Result<Box<Value>, Box<Value>>),
}

/// Renders a float so it always reads as a float: `3.0`, not `3`. Rust's
/// `Display` for `f64` never uses exponent notation, so the result is also
/// valid Foxy float-literal syntax for every finite value.
pub fn format_float(n: f64) -> String {
    let s = n.to_string();
    if n.is_finite() && !s.contains('.') {
        format!("{s}.0")
    } else {
        s
    }
}

/// Renders a string as a Foxy string literal, quoted and escaped.
pub fn quote_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl Value {
    /// The Foxy type name of this value, as written in type annotations.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "string",
            Value::Bool(_) => "bool",
            Value::Null => "null",
            Value::List(_) => "List<...>",
            Value::Record(_) => "{...}",
            Value::Result(_) => "Result",
        }
    }

    /// How a value looks *inside* a list, record or Result: strings are
    /// quoted so `["a, b", "c"]` can't be mistaken for three elements.
    fn fmt_nested(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Str(s) => write!(f, "{}", quote_str(s)),
            other => write!(f, "{other}"),
        }
    }
}

/// How a value prints (`print`, the REPL). A top-level string prints raw,
/// the way `print("hi")` should; everything nested is shown as it would be
/// written in source.
impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(n) => write!(f, "{}", format_float(*n)),
            Value::Str(s) => write!(f, "{s}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Null => write!(f, "null"),
            Value::List(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    item.fmt_nested(f)?;
                }
                write!(f, "]")
            }
            Value::Record(fields) if fields.is_empty() => write!(f, "{{}}"),
            Value::Record(fields) => {
                write!(f, "{{ ")?;
                for (i, (name, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{name}: ")?;
                    value.fmt_nested(f)?;
                }
                write!(f, " }}")
            }
            Value::Result(Ok(v)) => {
                write!(f, "Ok(")?;
                v.fmt_nested(f)?;
                write!(f, ")")
            }
            Value::Result(Err(v)) => {
                write!(f, "Err(")?;
                v.fmt_nested(f)?;
                write!(f, ")")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_always_show_a_decimal_point() {
        assert_eq!(Value::Float(3.0).to_string(), "3.0");
        assert_eq!(Value::Float(-0.5).to_string(), "-0.5");
        assert_eq!(Value::Float(1e20).to_string(), "100000000000000000000.0");
    }

    #[test]
    fn top_level_strings_print_raw_but_nested_strings_are_quoted() {
        assert_eq!(Value::Str("a, b".into()).to_string(), "a, b");
        let list = Value::List(vec![Value::Str("a, b".into()), Value::Str("c".into())]);
        assert_eq!(list.to_string(), r#"["a, b", "c"]"#);
        let rec = Value::Record(vec![("name".into(), Value::Str("Al \"Fox\"".into()))]);
        assert_eq!(rec.to_string(), r#"{ name: "Al \"Fox\"" }"#);
        let res = Value::Result(Err(Box::new(Value::Str("nope".into()))));
        assert_eq!(res.to_string(), r#"Err("nope")"#);
    }

    #[test]
    fn empty_record_prints_as_braces() {
        assert_eq!(Value::Record(vec![]).to_string(), "{}");
    }
}
