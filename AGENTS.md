# runcollect — pointers for coding agents

- What the project is and promises, and the crate layout: [README.md](README.md)
- Disclosure policy — read before anything ships:
  [PUBLIC_DEVELOPMENT.md](PUBLIC_DEVELOPMENT.md)
- Issue, branch, commit and PR conventions:
  [CONTRIBUTING.md](CONTRIBUTING.md)
- Security reports: [SECURITY.md](SECURITY.md)
- Findings, requirements, decisions and verifications: whyshelf, under
  `books/` (declared in `.whyshelf/books.toml`, approvals in
  `.whyshelf/ledger/`). A change goes through them in the order
  [BOOKS.md](BOOKS.md#the-books) gives, and who approves is
  [there](BOOKS.md#approval); the implementing agent never does.
- Documentation lives in RustDoc only (`cargo doc`), with no `docs/`
  directory: concepts, design, flow diagrams, configuration and file formats,
  command usage and known limits are in the crate and module docs. Code
  documentation outranks stale issue text.
  [CONTRIBUTING.md](CONTRIBUTING.md#documentation) says what goes where.
- The core is written in `crates/runcollect-core/rsfx/`; `just rsfx-gen`
  makes its `src/lib.rs`. Never edit that file by hand, and commit both.
  [CONTRIBUTING.md](CONTRIBUTING.md#the-core-is-written-in-rsfx) says more.
- Never work on `main`; one branch per issue, cut from `origin/main` after a
  fetch. `just worktree-new <type> <slug>` from the main checkout does that and
  runs `just branch-check`.
- `just check` is green. It formats all the code first (`cargo fmt --all`);
  commit what it changed, never undo it. [CONTRIBUTING.md](CONTRIBUTING.md#verification) says
  what it covers.
- Snapshots are insta, benchmarks are Criterion (`just bench`), coverage is
  `just coverage`. They are already here: never write a snapshot comparison, a
  timing loop or a coverage script of your own.
  [CONTRIBUTING.md](CONTRIBUTING.md#test-tools) has the table.
- Review a change locally before it goes up — by a person or an AI agent — and
  say in the PR body who or what reviewed it.
  [CONTRIBUTING.md](CONTRIBUTING.md#working-with-coding-agents--the-recommended-pattern)
  lists the questions a review answers.
