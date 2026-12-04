# Contributing to Foxy

Foxy is very early (pre-alpha): the kernel, a SQLite-backed data engine, DBF import, and a browser grid work, but nothing is stable. Expect churn.

## Building

```
cargo build
cargo test
```

## Before opening a PR

```
cargo fmt
cargo clippy -- -D warnings
cargo test
cargo run -- fmt --check examples   # if you touched .foxy files
```

CI runs all of these; a red build won't be merged.

## Scope right now

[Milestone 1](README.md#milestone-1--the-kernel-weeks-5-12) (the kernel) is done,
Milestone 2 (the data engine) is done apart from column-type checking, and Milestone 3's
`browse` grid works. The biggest open item is the typing spec from
[Milestone 0](README.md#milestone-0--foundations-weeks-1-4): column-type checking and
static types are blocked on it. Please don't send PRs that reach ahead into Den
(Milestone 4) or later yet: syntax and semantics are still being decided, and getting
locked in too early is expensive to undo.

## Syntax decisions

Anything touching Foxy's grammar or keywords is a design decision, not just an
implementation detail. Open an issue to discuss before writing the parser code for it.
