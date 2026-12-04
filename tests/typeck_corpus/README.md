# Static type checker corpus (typing slice 3)

An independent set of Foxy programs for checking the slice-3 static type checker (`docs/typing.md`, D1–D14). It was written from the spec, not from the checker's code.

## `valid/`

Realistic little scripts that are type-correct. Each one must:

1. produce **no** check errors, and
2. run to completion with exit code 0 under `foxy run`.

They focus on the places where a naive checker would wrongly reject a correct program: int-to-float widening, `any` values, `var x = null` / `var x = []`, redeclaration, mixed list literals, nullable values used after a `!= null` test, structural records with extra fields, `Result` / `?`, recursion and forward calls, block scoping.

## `invalid/`

Small programs where specific lines must be rejected. Every line ending in an error marker must produce at least one check error on that line, and every other line must produce none:

- `// error`: some error on this line.
- `// error: <text>`: some error on this line whose message contains `<text>` (case-sensitive), such as a type name, an identifier like `'blance'`, or an operator like `'+'`.

Each offending statement fits on one line, because errors are reported at the first line of their statement. For an `if` / `while` / `for` / `fn` header, the marker goes on the header line. The unmarked lines in invalid files are there to catch false positives.

Nothing here depends on deferred work: null narrowing (slice 5), schema/column types (slice 4), or use-before-declare/scoping (slice 6).

Run it with `cargo test --test typeck_corpus` (`tests/typeck_corpus.rs`).
