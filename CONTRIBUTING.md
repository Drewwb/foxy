# Contributing to Foxy

Foxy is very early (pre-alpha). The kernel (lexer, parser, tree-walking interpreter, REPL, formatter) works; there's no data engine yet. Expect churn.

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

[Milestone 1](README.md#milestone-1--the-kernel-weeks-5-12) (the kernel) is done. Before
Milestone 2 starts, the open [Milestone 0](README.md#milestone-0--foundations-weeks-1-4)
design items need closing, mainly the typing spec. Please don't send PRs that reach ahead
into the data engine (Milestone 2) or later milestones yet: syntax and semantics are still
being decided, and getting locked in too early is expensive to undo.

## Syntax decisions

Anything touching Foxy's grammar or keywords is a design decision, not just an
implementation detail. Open an issue to discuss before writing the parser code for it.
