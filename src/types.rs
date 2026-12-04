//! Runtime type checks at boundaries (typing spec D4, docs/typing.md).
//!
//! When a value crosses an annotation (a function argument, a function's
//! return, or a `var x: T = ...`), it's checked against the annotated type.
//! The check is *shallow*: a `List<int>` must be a list, but its elements
//! aren't walked; a `{ name: string }` must be a record with a `name` field,
//! but the field's value isn't checked. The static checker (slice 3) is what
//! looks deeper.
//!
//! An `int` is accepted wherever a `float` is expected, and is converted to
//! a float as it crosses (typing spec D5). So inside `fn half(x: float)`, `x`
//! really is a float, and `x / 2` is float division even for `half(3)`. That
//! goes for ints nested where the annotation says `float` too (`List<float>`,
//! `Result<float, string>`, `{ price: float }`), so the static checker's
//! `float` is always true at runtime. This is the one place a value is
//! walked, and only when the annotation mentions `float`.

use std::fmt;

use crate::ast::TypeExpr;
use crate::value::Value;

/// Why a value didn't fit an annotation.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeError {
    /// The annotation itself is malformed: an unknown type name, or the
    /// wrong number of type arguments (`List<int, int>`).
    BadType(String),
    /// The value doesn't have the annotated type.
    Mismatch,
}

/// A value that didn't fit, handed back with the reason so the caller can
/// say what it was without copying every value up front.
#[derive(Debug)]
pub struct Rejected {
    pub error: TypeError,
    pub value: Value,
}

/// Checks `value` against `ty`, returning it (an `int` converted to `float`
/// where a `float` is expected) or why it doesn't fit. A malformed
/// annotation is reported whatever the value, even one nested where the
/// shallow check wouldn't look (`List<strng>`, or `strng?` holding `null`).
pub fn conform(ty: &TypeExpr, value: Value) -> Result<Value, Rejected> {
    if let Err(error) = validate(ty) {
        return Err(Rejected { error, value });
    }
    conform_shallow(ty, value)
        .map(|value| widen(ty, value))
        .map_err(|value| Rejected {
            error: TypeError::Mismatch,
            value,
        })
}

/// Checks every name and type-argument count in `ty`.
pub fn validate(ty: &TypeExpr) -> Result<(), TypeError> {
    match ty {
        TypeExpr::Named { name, args } => {
            check_arity(name, args.len())?;
            args.iter().try_for_each(validate)
        }
        TypeExpr::Record(fields) => fields.iter().try_for_each(|(_, t)| validate(t)),
        TypeExpr::Nullable(inner) => validate(inner),
    }
}

/// `Err` hands the value back unchanged.
fn conform_shallow(ty: &TypeExpr, value: Value) -> Result<Value, Value> {
    match ty {
        TypeExpr::Nullable(inner) => match value {
            Value::Null => Ok(Value::Null),
            other => conform_shallow(inner, other),
        },
        TypeExpr::Record(fields) => match &value {
            Value::Record(have) if fields.iter().all(|(f, _)| have.iter().any(|(h, _)| h == f)) => {
                Ok(value)
            }
            _ => Err(value),
        },
        TypeExpr::Named { name, .. } => match (name.as_str(), value) {
            ("any", v) => Ok(v),
            ("int", v @ Value::Int(_)) => Ok(v),
            ("float", v @ (Value::Float(_) | Value::Int(_))) => Ok(v),
            ("string", v @ Value::Str(_)) => Ok(v),
            ("bool", v @ Value::Bool(_)) => Ok(v),
            ("null", v @ Value::Null) => Ok(v),
            ("List", v @ Value::List(_)) => Ok(v),
            ("Result", v @ Value::Result(_)) => Ok(v),
            (_, v) => Err(v),
        },
    }
}

/// Converts every int that `ty` says is a `float` (D5), however deeply it's
/// nested. Only conversion: an element or field of the wrong type is left as
/// it is, since checks stay shallow. Annotations without `float` in them
/// return the value untouched, without walking it. `ty` must already have
/// passed [`validate`], so `List` and `Result` have their type arguments.
fn widen(ty: &TypeExpr, value: Value) -> Value {
    if !mentions_float(ty) {
        return value;
    }
    match (ty, value) {
        (TypeExpr::Nullable(inner), value) => widen(inner, value),
        (TypeExpr::Named { name, .. }, Value::Int(n)) if name == "float" => Value::Float(n as f64),
        (TypeExpr::Named { name, args }, Value::List(items)) if name == "List" => {
            Value::List(items.into_iter().map(|v| widen(&args[0], v)).collect())
        }
        (TypeExpr::Named { name, args }, Value::Result(result)) if name == "Result" => {
            Value::Result(match result {
                Ok(v) => Ok(Box::new(widen(&args[0], *v))),
                Err(v) => Err(Box::new(widen(&args[1], *v))),
            })
        }
        (TypeExpr::Record(fields), Value::Record(have)) => Value::Record(
            have.into_iter()
                .map(|(name, v)| {
                    let v = match fields.iter().find(|(f, _)| *f == name) {
                        Some((_, ty)) => widen(ty, v),
                        None => v,
                    };
                    (name, v)
                })
                .collect(),
        ),
        (_, value) => value,
    }
}

/// Whether `float` appears anywhere in `ty`.
fn mentions_float(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Named { name, args } => name == "float" || args.iter().any(mentions_float),
        TypeExpr::Record(fields) => fields.iter().any(|(_, t)| mentions_float(t)),
        TypeExpr::Nullable(inner) => mentions_float(inner),
    }
}

/// How many type arguments each built-in type name takes. Unknown names are
/// an error: a typo like `strng` should never silently mean "anything".
fn check_arity(name: &str, given: usize) -> Result<(), TypeError> {
    let expected = match name {
        "int" | "float" | "string" | "bool" | "null" | "any" => 0,
        "List" => 1,
        "Result" => 2,
        _ => return Err(TypeError::BadType(format!("unknown type '{name}'"))),
    };
    if given == expected {
        Ok(())
    } else if expected == 0 {
        Err(TypeError::BadType(format!(
            "'{name}' takes no type arguments"
        )))
    } else {
        Err(TypeError::BadType(format!(
            "'{name}' takes {expected} type argument{}, got {given}",
            if expected == 1 { "" } else { "s" }
        )))
    }
}

/// Types print the way they're written in source: `int`, `List<int?>`,
/// `Result<null, string>`, `{ name: string, age: int }`.
impl fmt::Display for TypeExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TypeExpr::Named { name, args } => {
                write!(f, "{name}")?;
                if !args.is_empty() {
                    write!(f, "<")?;
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{arg}")?;
                    }
                    write!(f, ">")?;
                }
                Ok(())
            }
            TypeExpr::Record(fields) if fields.is_empty() => write!(f, "{{}}"),
            TypeExpr::Record(fields) => {
                write!(f, "{{ ")?;
                for (i, (name, ty)) in fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{name}: {ty}")?;
                }
                write!(f, " }}")
            }
            TypeExpr::Nullable(inner) => write!(f, "{inner}?"),
        }
    }
}

/// What a value is, for "expects X, got Y" messages. Records show their
/// field names (`{ name, age }`), since that's what a record-type mismatch
/// is about.
pub fn describe(value: &Value) -> String {
    match value {
        Value::Record(fields) if fields.is_empty() => "{}".to_string(),
        Value::Record(fields) => {
            let names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
            format!("{{ {} }}", names.join(", "))
        }
        other => other.type_name().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Stmt;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    /// The type written in `var x: <src> = 0`.
    fn ty(src: &str) -> TypeExpr {
        let program = Parser::new(Lexer::new(&format!("var x: {src} = 0")).tokenize().unwrap())
            .parse_program()
            .unwrap();
        match program.into_iter().next() {
            Some(Stmt::VarDecl {
                type_expr: Some(t), ..
            }) => t,
            other => panic!("expected an annotated var, got {other:?}"),
        }
    }

    /// `conform`, keeping only the reason on failure.
    fn check(ty: &TypeExpr, value: Value) -> Result<Value, TypeError> {
        conform(ty, value).map_err(|r| r.error)
    }

    fn rec(fields: &[(&str, Value)]) -> Value {
        Value::Record(
            fields
                .iter()
                .map(|(n, v)| (n.to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn scalars_match_exactly() {
        assert_eq!(check(&ty("int"), Value::Int(1)), Ok(Value::Int(1)));
        assert_eq!(
            check(&ty("string"), Value::Str("a".into())),
            Ok(Value::Str("a".into()))
        );
        assert_eq!(check(&ty("bool"), Value::Bool(true)), Ok(Value::Bool(true)));
        assert_eq!(check(&ty("null"), Value::Null), Ok(Value::Null));
        assert_eq!(
            check(&ty("int"), Value::Str("1".into())),
            Err(TypeError::Mismatch)
        );
        assert_eq!(
            check(&ty("int"), Value::Float(1.0)),
            Err(TypeError::Mismatch)
        );
        assert_eq!(check(&ty("string"), Value::Null), Err(TypeError::Mismatch));
    }

    #[test]
    fn int_widens_to_float_and_is_converted() {
        assert_eq!(check(&ty("float"), Value::Int(3)), Ok(Value::Float(3.0)));
        assert_eq!(check(&ty("float?"), Value::Int(3)), Ok(Value::Float(3.0)));
        assert_eq!(
            check(&ty("float"), Value::Float(0.5)),
            Ok(Value::Float(0.5))
        );
    }

    #[test]
    fn nested_ints_widen_wherever_the_annotation_says_float() {
        assert_eq!(
            check(
                &ty("List<float>"),
                Value::List(vec![Value::Int(4), Value::Float(0.5)])
            ),
            Ok(Value::List(vec![Value::Float(4.0), Value::Float(0.5)]))
        );
        let ok = |v| Value::Result(Ok(Box::new(v)));
        let err = |v| Value::Result(Err(Box::new(v)));
        assert_eq!(
            check(&ty("Result<float, string>"), ok(Value::Int(4))),
            Ok(ok(Value::Float(4.0)))
        );
        assert_eq!(
            check(&ty("Result<null, float>"), err(Value::Int(4))),
            Ok(err(Value::Float(4.0)))
        );
        // Only the annotated fields; extra fields are left as they are.
        assert_eq!(
            check(
                &ty("{ price: float }"),
                rec(&[("price", Value::Int(4)), ("qty", Value::Int(2))])
            ),
            Ok(rec(&[("price", Value::Float(4.0)), ("qty", Value::Int(2))]))
        );
        assert_eq!(
            check(
                &ty("List<{ price: float? }>?"),
                Value::List(vec![
                    rec(&[("price", Value::Int(1))]),
                    rec(&[("price", Value::Null)])
                ])
            ),
            Ok(Value::List(vec![
                rec(&[("price", Value::Float(1.0))]),
                rec(&[("price", Value::Null)])
            ]))
        );
    }

    #[test]
    fn widening_converts_but_never_checks_nested_values() {
        // Element checks stay shallow (D4): a wrong element is left alone.
        let mixed = Value::List(vec![Value::Int(1), Value::Str("a".into())]);
        assert_eq!(
            check(&ty("List<float>"), mixed),
            Ok(Value::List(vec![Value::Float(1.0), Value::Str("a".into())]))
        );
        // Without `float` in the annotation, ints stay ints.
        let ints = Value::List(vec![Value::Int(1)]);
        assert_eq!(check(&ty("List<int>"), ints.clone()), Ok(ints.clone()));
        assert_eq!(check(&ty("List<any>"), ints.clone()), Ok(ints));
    }

    #[test]
    fn nullable_accepts_null_and_the_inner_type() {
        assert_eq!(check(&ty("int?"), Value::Null), Ok(Value::Null));
        assert_eq!(check(&ty("int?"), Value::Int(1)), Ok(Value::Int(1)));
        assert_eq!(
            check(&ty("int?"), Value::Bool(true)),
            Err(TypeError::Mismatch)
        );
    }

    #[test]
    fn any_accepts_everything() {
        for v in [Value::Null, Value::Int(1), Value::List(vec![]), rec(&[])] {
            assert_eq!(check(&ty("any"), v.clone()), Ok(v));
        }
    }

    #[test]
    fn lists_and_results_are_checked_shallowly() {
        // Elements aren't walked: that's the static checker's job.
        let mixed = Value::List(vec![Value::Str("a".into())]);
        assert_eq!(check(&ty("List<int>"), mixed.clone()), Ok(mixed));
        let err = Value::Result(Err(Box::new(Value::Int(1))));
        assert_eq!(check(&ty("Result<string, string>"), err.clone()), Ok(err));
        assert_eq!(
            check(&ty("List<int>"), Value::Int(1)),
            Err(TypeError::Mismatch)
        );
    }

    #[test]
    fn records_need_at_least_the_named_fields() {
        let ann = rec(&[("name", Value::Str("Ann".into())), ("age", Value::Int(34))]);
        assert_eq!(check(&ty("{ name: string }"), ann.clone()), Ok(ann.clone()));
        assert_eq!(check(&ty("{}"), ann.clone()), Ok(ann.clone()));
        assert_eq!(
            check(&ty("{ name: string, city: string }"), ann),
            Err(TypeError::Mismatch)
        );
        assert_eq!(
            check(&ty("{ name: string }"), Value::Int(1)),
            Err(TypeError::Mismatch)
        );
    }

    #[test]
    fn malformed_annotations_are_errors_not_mismatches() {
        assert_eq!(
            check(&ty("strng"), Value::Int(1)),
            Err(TypeError::BadType("unknown type 'strng'".into()))
        );
        assert_eq!(
            check(&ty("List<int, int>"), Value::List(vec![])),
            Err(TypeError::BadType(
                "'List' takes 1 type argument, got 2".into()
            ))
        );
        assert_eq!(
            check(&ty("Result<int>"), Value::Null),
            Err(TypeError::BadType(
                "'Result' takes 2 type arguments, got 1".into()
            ))
        );
        assert_eq!(
            check(&ty("int<string>"), Value::Int(1)),
            Err(TypeError::BadType("'int' takes no type arguments".into()))
        );
        // Bad names are reported even where the shallow check doesn't look.
        for (src, v) in [
            ("strng?", Value::Null),
            ("List<strng>", Value::List(vec![])),
            ("{ a: strng }", rec(&[("a", Value::Int(1))])),
            (
                "Result<int, strng>",
                Value::Result(Ok(Box::new(Value::Int(1)))),
            ),
        ] {
            assert_eq!(
                check(&ty(src), v),
                Err(TypeError::BadType("unknown type 'strng'".into())),
                "{src}"
            );
        }
    }

    #[test]
    fn types_display_as_written() {
        for src in [
            "int",
            "string?",
            "List<int?>",
            "Result<null, string>",
            "{ name: string, age: int? }",
            "List<{ name: string }>?",
            "{}",
        ] {
            assert_eq!(ty(src).to_string(), src);
        }
    }

    #[test]
    fn describes_values_for_error_messages() {
        assert_eq!(describe(&Value::Str("x".into())), "string");
        assert_eq!(
            describe(&rec(&[("a", Value::Int(1)), ("b", Value::Null)])),
            "{ a, b }"
        );
        assert_eq!(describe(&Value::List(vec![])), "List<...>");
    }
}
