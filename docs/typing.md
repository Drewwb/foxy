# Foxy Typing Spec — v0.1 (draft)

Status: **signed off (Drew, Dec 2026): all fourteen recommendations (D1–D14, option A) approved as written.** This is the Milestone 0 exit criterion "typing spec v0.1". It covers the type system philosophy, schema types, and `null`, as the design doc asks (Part 1.6, Part 2.4). Column-type checking, the last open Milestone 2 item, is built on it.

Every decision is numbered **D1–D14**, with the alternatives that were considered. The table at the end lists them all. Implementation follows the slices under "Implementation plan"; the "What happens today" section describes the language before slice 1.

## Goals and non-goals

From the design doc:

- **Gradual typing:** dynamic-feeling in the REPL, strict where it counts.
- **Schema types:** the checker knows your table's shape, so a typo'd column *or a wrong type* fails before anything runs.
- **One kind of nothing:** sound, boring, predictable `null`.

The guiding rule is the same one `foxy check` already follows for names: **the checker never rejects a correct program.** When it can't know a type, it says nothing, and the runtime still catches the mistake.

Not in v0.1: user-defined generics, user-defined named types (structs, enums), interfaces/traits, a date/time type (still deferred to the data engine), and module types (no module resolution yet).

## What happens today (verified Dec 2026)

Type annotations are parsed and then **ignored**:

| Program | Today |
|---|---|
| `fn d(n: int) -> int { return n }` called as `d("hello")` | runs, returns `"hello"` |
| `fn d(n: int) -> string { return n }` | runs, returns `1` |
| `var x = 1` then `x = "now a string"` | allowed |
| `[1, "a", null]` | allowed |
| `1 == "1"` | `false`, silently |
| `"a" < "b"` | runtime error: `Lt is not defined for a and b` |
| `null < 1`, `null + 1` | runtime error |
| `select a from rows where a > 1`, some `a` is `null` | **the whole query fails**: `Gt is not defined for null and 1` |
| `if null { ... }` | runtime error: condition must be a bool |
| `r.b` where record `r` has no `b` | runtime error |
| a function using a top-level `var` | runtime error: `undefined variable` |

Runtime checks that already exist, and stay: conditions and `and`/`or` operands must be `bool`, arithmetic is only for numbers, integer overflow is an error, and int/float mix promotes to float.

## The types

| Type | Values | Notes |
|---|---|---|
| `int` | 64-bit integers | overflow is an error |
| `float` | 64-bit floats | |
| `string` | text | |
| `bool` | `true`, `false` | |
| `null` | `null` | the only value of its type (D12) |
| `T?` | a `T` or `null` | "nullable T" (D6) |
| `List<T>` | lists whose elements are all `T` | |
| `{ name: string, age: int }` | records with at least these fields | structural (D8) |
| `Result<T, E>` | `Ok(T)` or `Err(E)` | |
| `any` | anything | what the checker uses when it doesn't know; also writable (D1) |

## Decisions

### D1. Gradual typing: where types are checked

**Recommendation (A):** one static checker, extending today's `foxy check`. It runs before every `foxy run` and on every REPL entry, so the REPL and scripts have the same rules (design doc 1.3: shared engine and semantics).

- Anything without a known type is `any`: unannotated parameters, an untyped `var x = null`, values from an unreadable database. `any` is never a check error; mistakes involving it are caught at runtime.
- Annotated code is checked: argument types at calls, return types, and operators.
- A later `foxy build` (Milestone 5) can add a strict mode that requires annotations on every `fn` signature. Not in v0.1.

Alternatives: (B) types are checked only at runtime, with no static pass. Simpler, but loses the design doc's "typo'd column fails at check time" for types. (C) Fully static, with annotations required everywhere. Loses the REPL feel.

### D2. `var` infers its type, and keeps it

**Recommendation (A):** `var x = 1` makes `x` an `int` for its whole life; `x = "now a string"` is a check error. `var x = null` and `var x = []` infer `any` and `List<any>`, so they're unconstrained unless annotated (D3).

Alternative: (B) a `var` can change type on reassignment, as it does today. Easier for quick scripts, but most type bugs in scripts look exactly like that.

### D3. Optional annotation on `var`

**Recommendation (A):** allow `var total: float = 0` and `var best: string? = null`.

Grammar change: `var_decl ::= "var" IDENT (":" type)? "=" expr`. It's the only way to give `var x = null` a useful type, and it matches parameter syntax.

Alternative: (B) no annotations on `var`, inference only. This is the grammar v0.1 rule, but then a variable that starts as `null` can never be typed.

### D4. Annotations are also enforced at runtime, at function boundaries

**Recommendation (A):** when a function is called, each argument is checked against its parameter's type; when it returns, the value is checked against the return type. A mismatch is a runtime error naming the function and parameter, such as `d(): argument 'n' expects int, got string`. This catches what the checker can't see, because values typed `any` can be wrong at runtime. It's also what makes the checker trustworthy: an `int` parameter really holds an int.

Cost: one cheap tag comparison per argument. Lists and records are checked shallowly (it's a list, it's a record that has these fields); element types aren't walked. (One exception, added while building slice 3: an annotation that mentions `float` walks the value to convert nested ints, per D5. See slice 2's notes below.)

Alternative: (B) erase annotations at runtime, like TypeScript. Faster, but then annotations are only a hint.

### D5. Numbers

**Recommendation (A):** an `int` is accepted wherever a `float` is expected, everywhere: arguments, returns, `var` annotations, `float` columns. A `float` is never silently turned into an `int`. Arithmetic stays as it is today: int op int is int (`7 / 2 == 3`), and any float operand makes the result float.

Alternative: (B) no implicit widening, so you write `to_float(n)`. Purer, but tedious with SQLite, which hands back whole-number reals as ints in some columns.

### D6. `null`, and how it behaves in data (the important one)

Every type excludes `null` unless it's written `T?`. A `NOT NULL` column is `T`; any other column is `T?` (D7). Equality with `null` is always allowed (`x == null`, `x != null`).

The open question is what `age > 18` means when `age` is `null`. Today it's a runtime error that fails the whole query, which means any `where` on a nullable column is a crash waiting for the first `NULL` row.

**Recommendation (A), checker-enforced null handling:**

- **Check time:** ordering (`<`, `>`, ...) and arithmetic on a `T?` are errors unless the value has been **narrowed**. Narrowing happens when it's tested first in the same condition or an enclosing `if`, for example `where age != null and age > 18`, or `if x != null { ... }`. The error message says exactly that: `age may be null here; test 'age != null' first`.
- **Runtime:** unchanged. It's still an error, and the checker makes sure correct programs never hit it.
- Values typed `any` aren't checked statically, so a `null` there is still a runtime error. That's the gradual-typing trade.

Alternatives:

- **(B) Comparisons with `null` are false.** `age > 18` is simply `false` for a null age, so the row isn't selected. It's easy, and it gives what people expect from `where`. But `!(age > 18)` is then `true` for a null age, so `where !(age > 18)` selects null rows while SQL's would not. That's a quiet surprise, and the design doc says "predictable".
- **(C) SQL three-valued logic** (`true`, `false`, `unknown`). It matches SQL exactly, but adds a third truth value to every `if` and `while` in the language. Too much for "one kind of nothing".

A related nicety, *not* proposed for v0.1: a default operator such as `age ?? 0`. It would need new syntax next to the `?` try operator; revisit once real scripts show whether narrowing alone is too verbose.

### D7. Schema types: how a table's columns get Foxy types

The checker already reads the schema of the database named by the nearest `open "path"` above each query. It now also reads each column's declared type and `NOT NULL`.

**Recommendation (A)**, using SQLite's own type-affinity rules on the declared type, so Foxy agrees with what SQLite actually stores:

| Declared type contains | Foxy type | Example declarations |
|---|---|---|
| `INT` | `int` | `INTEGER`, `BIGINT`, `INT` |
| `CHAR`, `CLOB`, `TEXT` | `string` | `TEXT`, `VARCHAR(40)` |
| `REAL`, `FLOA`, `DOUB` | `float` | `REAL`, `DOUBLE` |
| `BOOL` (checked first) | `bool` | `BOOLEAN`; values are read back from 1/0 as `true`/`false` (a runtime change) |
| `DATE`, `TIME` (checked first) | `string` | `DATE`, `DATETIME`; text until there is a date type |
| `NUMERIC`, `DECIMAL`, anything else, or no type | `any` | may hold ints or floats, so the checker doesn't guess |
| `BLOB` | `any` | still rejected at runtime: Foxy has no binary type |

- `NOT NULL` makes it `T`; otherwise `T?`. An `INTEGER PRIMARY KEY` is the rowid and is never null.
- `foxy import` needs two small changes so imported tables get real types instead of `any` or the wrong type:
  - **Numeric fields:** use the field's decimal count, so 0 decimals declares `INTEGER` and anything else declares `REAL`. Today it declares `NUMERIC`. The `dbase` crate keeps the decimal count private, so the importer reads it from the field descriptor in the file header (byte 17 of each 32-byte descriptor).
  - **Logical fields:** declare `BOOLEAN`. Today it declares `INTEGER`, which would type them as `int`.
- If the database can't be opened at check time, everything from it is `any`, as names are today.
- The schema can change between check and run. Writes are still validated at runtime (today's behaviour), so that's safe.

With schema types, the checker can report:

- `where age > "18"`: comparing `int` with `string`.
- `insert into customers { name: "Fay", age: "forty" }`: `age` expects `int`.
- `insert into customers { age: 40 }`: missing `name`, which is `NOT NULL` with no default.
- `update customers set balance = null where true`: `balance` is `NOT NULL`.
- `where city > "M"` when `city` is nullable: `city` may be null (D6).

**`select` results** have type `List<{ ...selected columns... }>`, using the column types above. So `for c in select name, balance from customers { ... }` knows `c.balance` is a `float`, and `c.blance` is a check error. Querying a list variable ("query a query") uses that list's record type when it's known, and `any` fields otherwise.

Alternative: (B) map every declared type to `any`, and check names only, as today. That's no work, but the Milestone 2 exit criterion "column names and types are validated" stays open.

### D8. Records are structural

**Recommendation (A):** a record type is written as its fields, `{ name: string, age: int }`, and that's legal anywhere a type is (a grammar addition in type position). A value fits if it has **at least** those fields with those types, so extra fields are fine. That's what lets a `select name, age, city` result go to a function that takes `List<{ name: string }>`.

- Reading a field the type doesn't have is a check error (`c.blance`).
- For records of type `any`, a missing field stays a runtime error, as today.

Alternative: (B) exact records, with no extra fields allowed. Stricter, but you'd re-`select` just to drop a column before every function call.

### D9. Lists are homogeneous

**Recommendation (A):** `List<T>`, with element types inferred from literals:

- all `int`: `List<int>`
- `int` and `float` mixed: `List<float>` (D5)
- any `null` mixed in: `List<T?>`
- anything else, such as `[1, "a"]`: `List<any>`. Not an error, just unchecked (gradual).
- `[]`: `List<any>`, unless annotated (D3).

Alternative: (B) a mixed literal is a check error. Stricter, but it rejects programs that run fine.

### D10. Scoping: what a function can see

From the Dec 2026 review: today a function sees only its parameters and locals, so `var rate = 2` followed by `fn apply(n: int) -> int { return n * rate }` fails at runtime.

**Recommendation (A):** functions can **read and assign top-level variables**. There are two scopes: the script's top level, and the function's own locals (plus block scopes, as today).

- Using a top-level variable before its `var` has run is still a runtime error. Where it's knowable, the checker reports it (`rate` used before it's declared).
- **Nested `fn` stays unsupported in v0.1** (today's clear error). Closures, meaning a function inside a function that captures its locals, are a separate decision, made when something needs them.

Alternatives: (B) functions can read top-level variables but not assign them. Safer, but a running counter or cache in a script then needs a workaround. (C) Keep today's rule: no access, so everything is passed as an argument. Pure, but it surprises everyone coming from FoxPro or Python.

### D11. `?` binds tightly

**Recommendation (A):** move `?` to postfix precedence, alongside calls, `.`, and `[i]`. Then `var x = f()? + 1` and `g(f()?)` work, which matches Rust (the model for `Result` and `?`).

Grammar change: `try_expr` goes away, and `call ::= primary ("(" args? ")" | "." IDENT | "[" expr "]" | "?")*`.

Typing: `?` needs a `Result`. Inside a function annotated to return `Result<_, E>`, the error type must fit `E`. At the top level of a script, `?` keeps today's behaviour, stopping the script with the error, which is handy for scripts. In a function with a non-`Result` annotated return type, it's a check error.

Alternative: (B) keep `?` as the loosest operator. No grammar change, but `f()? + 1` stays a parse error.

### D12. `null` as a type

**Recommendation (A):** `null` is allowed in type position, so `Result<null, string>` is "succeeds with nothing or fails with a message". This closes the known gap in grammar v0.1 (the `file_io.foxy` workaround). There's no separate `Unit` or `void` type, because one kind of nothing covers it. A function with no return annotation that falls off the end returns `null`, as it does today.

Alternative: (B) a `Unit` type name. Familiar from other languages, but it's a second kind of nothing.

### D13. Comparisons and equality

**Recommendation (A):**

- `==` / `!=` between types that can never be equal is a **check error** when both types are known. Example: `age == "18"` (`int` vs `string`) is almost always a bug. With `any` it's allowed and returns `false` at runtime, as today. `int` vs `float` compares numerically, as today.
- `<`, `<=`, `>`, `>=` work on two numbers **or two strings**. Strings compare in plain code-point order, so `where name < "M"` works. Today string ordering is a runtime error, a gap for data work. Locale-aware sorting is out of scope.
- `bool`, lists, records, and `Result` are not ordered (a check error, and a runtime error).

Alternative: (B) mismatched `==` stays silently `false`. No surprises for existing scripts, but it hides real bugs.

### D14. How types are written

**Recommendation (A):** keep today's names: lowercase scalars (`int float string bool null any`) and capitalized built-in generics (`List<T>`, `Result<T, E>`). Runtime type names in error messages and `describe` change to match annotations. Today a field holding a list or a record is described as `list` / `record`; that becomes `List<...>` / `{...}`. The nullable `T?` reuses the `?` character, but only in type position, so it can't be confused with the `?` try operator.

Alternative: (B) all lowercase (`list<T>`, `result<T, E>`). That's consistent, but `Result`, `Ok`, and `Err` are already reserved, capitalized keywords.

## Operator typing summary (with the recommendations)

| Operator | Operands | Result |
|---|---|---|
| `+` | int,int / numbers / string,string | int / float / string |
| `-` `*` `/` `%` | int,int / numbers | int / float |
| unary `-` | int / float | same |
| `!`, `and`, `or` | bool | bool |
| `==` `!=` | any two types that could be equal (D13) | bool |
| `<` `<=` `>` `>=` | two numbers, or two strings | bool |
| `e?` | `Result<T, E>` | `T` |
| `e[i]` | `List<T>`, int | `T` (out of range is a runtime error) |
| `e.f` | record with field `f` | that field's type |

Any operand of type `T?` must be narrowed first (D6), except for `==` and `!=`.

## Implementation plan (after sign-off)

In slices, pausing after each one so you can try it:

1. **Types in the syntax:** `T?`, `null`, record types, and `any` in type position; `var x: T = ...`; and `?` precedence (D3, D8, D11, D12). Parser and formatter only, no behaviour change. **Done (Dec 2026).** Annotations are parsed but not yet enforced; that starts in slice 2.
2. **Runtime boundary checks (D4)** and string ordering (D13). Small and immediately useful. **Done (Dec 2026)**, with these details settled while building it:
   - **What counts as a boundary:** function arguments and return values (D4), plus `var x: T = ...`, and reassigning a variable or parameter that has a declared type. Without that, `var total: float = 0` then `total = 5` would store an `int`, and `total / 2` would silently become integer division, contradicting D5.
   - **Conversion:** an `int` crossing into a `float` becomes a float (D5), however deeply it's nested: `Ok(4)` returned as `Result<float, string>`, the elements of a `List<float>`, a `{ price: float }` field. Without that, the checker's `float` would be wrong at runtime and `/` would silently be integer division. This conversion is the one place a value is walked, and only when the annotation mentions `float`. Nested values are still converted, not checked: a `"a"` inside a `List<float>` is left for the static checker.
   - **Unannotated variables** aren't checked at runtime. Their inferred type (D2) is the static checker's job.
   - **Bad annotations:** an unknown type name (`strng`) or a wrong number of type arguments (`List<int, int>`) is an error when a value crosses that annotation, even a `null` into `strng?`.
   - **Messages:** `d(): argument 'n' expects int, got string`, `d(): return value expects int, got null`, `var 'x' expects ...`, `assignment to 'x' expects ...`. Operator errors name the operator and the types, as in `'<' is not defined for string and int`.
   - **Runtime type names (D14):** lists and records are described as `List<...>` and `{...}`. In errors, a record shows its fields, as in `{ name, age }`.
3. **Static checker core:** a type for every expression, `var` inference, calls and returns, operators, and equality mismatches (D1, D2, D5, D9, D13). **Done (Dec 2026)**, in `src/typeck.rs`, run by `foxy check`, before every `foxy run`, and on every REPL entry (an entry with a type error doesn't run). Details settled while building it:
   - **Until null narrowing (slice 5),** a `T?` is used like a `T`, so `if x != null { x + 1 }` isn't rejected. Only the type `null` itself is kept out of a non-nullable slot (`var s: string = null`).
   - **Until schema types (slice 4),** query results are `List<any>`, and every name in a `where` or `set` expression is `any`, since it may be a column.
   - **`null` in an inferred type means `any`:** `var x = null`, `var xs = [null]` and `var r = Ok(null)` don't fix what can be stored later.
   - **Equality (D13):** any two lists may be equal (both may be empty), and two Results may be if their `Ok` types or their `Err` types may be.
   - **`and` / `or`** need bools on both sides, even where the right side would never run.
   - **Messages** reuse the runtime's wording for the same mistake, with types in place of values: `assignment to 'x' expects int, got string`, `'+' is not defined for string and int`, `condition must be a bool, got int`, `'==' between int and string is always false`.
   - **Tests:** besides unit tests, `tests/typeck_corpus/` holds programs written from this spec alone: valid ones must check clean and run, invalid ones must be rejected on exactly their marked lines.
4. **Schema types (D7):** column types and nullability from SQLite, plus `select` result types, `insert`/`update` value checks, and the `foxy import` INTEGER/REAL change. **This finishes Milestone 2.**
5. **Null narrowing (D6)** in `if`, `while`, `and`, and `where`.
6. **Scoping (D10)**, with use-before-declare reporting.

## Sign-off table

| # | Decision | Recommended |
|---|---|---|
| D1 | One static checker, gradual (`any` never errors); same rules in REPL and scripts | A |
| D2 | `var` infers its type and keeps it | A |
| D3 | Optional `var x: T = ...` | A |
| D4 | Annotations also enforced at runtime at function boundaries | A |
| D5 | `int` widens to `float`, never the reverse | A |
| D6 | `null` in data: checker requires narrowing (`x != null and ...`); runtime stays an error | A |
| D7 | Column types from SQLite affinity + `NOT NULL`; `NUMERIC` → `any`; importer declares INTEGER/REAL/BOOLEAN | A |
| D8 | Structural records; extra fields allowed | A |
| D9 | Homogeneous `List<T>`; mixed literals are `List<any>` | A |
| D10 | Functions read/assign top-level variables; no nested `fn` yet | A |
| D11 | `?` binds tightly, like calls | A |
| D12 | `null` allowed as a type; no `Unit` | A |
| D13 | Known-mismatched `==` is a check error; strings are orderable | A |
| D14 | Keep `int`/`List<T>`/`Result<T, E>` naming; `T?` for nullable | A |
