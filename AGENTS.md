# Project: ast-trim (AST-Aware Context Compressor & MCP Server)

## Tech Stack & Commands
- **Language:** Rust (Edition 2024, MSRV 1.88+)
- **Check:** `cargo check --all-targets`
- **Lint (Strict):** `cargo clippy --all-targets -- -D warnings`
- **Format:** `cargo fmt --all -- --check`
- **Test:** `cargo test --all-targets`
- **Bench:** `cargo bench --no-run`

## Rust Quality Standards (Non-Negotiable)
### DOs
- Define domain-specific error enums with `thiserror` in `src/error.rs` and propagate with `?`.
- Prefer zero-copy borrowing (`&str`, `&[u8]`, `Cow<'_, str>`) over owned allocations.
- Write unit tests and `proptest` property-based tests for core parsing/graph logic.
- Keep modules small, cohesive, and well-documented with `///` doc comments on public APIs.
- Run `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` before every commit.

### DON'Ts
- **ZERO `.unwrap()` or `.expect()` in `src/`.** (Allowed strictly inside `#[cfg(test)]` modules).
- **NO unnecessary `.clone()`** on hot paths to silence the borrow checker. Justify any clone with a comment.
- **NO `unsafe` blocks** anywhere in the repository.
- **NO committing directly to `main`.** All work must go through feature branches and Pull Requests.
- **NO skipping the `code-reviewer` subagent** before opening or merging a PR.

## Git & GitHub CLI (`gh`) Workflow
- Branch naming: `feat/<task-id>-<short-slug>`, `fix/<short-slug>`, or `chore/<short-slug>`.
- Commit format: Conventional Commits (`feat(parser): add rust signature extraction`, `test(graph): add proptest cycle invariants`).
- Always ensure `git status` is clean before switching branches.
- PRs must be created via `gh pr create` with a summary, verification checklist, and benchmark/test results.