
# The code is always formatted, as Go code is by gofmt: `check` formats all of it
# and then runs `gates`. CI and `pre-push` run `ci`, which writes nothing and
# fails on code that was committed unformatted. A gate added to `gates` is
# picked up by all three without a second edit.

set shell := ["bash", "-euo", "pipefail", "-c"]

# The one place the whyshelf version is pinned; CI reads it from here.
whyshelf_version := "0.5.0"

# The one place the rsfx version is pinned.
rsfx_version := "0.2.1"

default:
    @just --list

# Run this while working: format everything, then every gate.
check: fmt gates

# Everything that does not depend on the branch's history; writes nothing.
gates: rust-fmt-check rsfx-check rust-clippy rust-test rust-doc deny books-check

# What CI runs: `gates`, then the branch's ties to documents and an issue.
ci: gates books-gate

# Format all the code in place.
fmt:
    cargo fmt --all

rust-fmt-check:
    cargo fmt --all -- --check

rust-clippy:
    cargo clippy --workspace --all-targets -- -D warnings

rust-test:
    cargo test --workspace

# The rustdoc is the documentation, so a warning in it (a broken link) fails.
rust-doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

deny:
    cargo deny check

# The core is written in `crates/*/rsfx/`; the `src/lib.rs` of that crate is made
# from it. This emits into the build output directory, with the rsfx of the
# pinned version installed there on the first run.
[private]
rsfx-emit:
    #!/usr/bin/env bash
    set -euo pipefail
    tool="target/rsfx-tool/{{rsfx_version}}"
    rsfx="$tool/bin/rsfx"
    if [ ! -x "$rsfx" ]; then
        cargo install rsfx --version {{rsfx_version}} --locked --root "$tool"
    fi
    for source in crates/*/rsfx/lib.rsfx; do
        crate="${source%/rsfx/lib.rsfx}"
        work="target/rsfx-work/${crate##*/}"
        mkdir -p "$work"
        args=(--manifest-path "$crate/Cargo.toml" --work-dir "$work")
        "$rsfx" check "${args[@]}" "$source"
        "$rsfx" test "${args[@]}" "$source"
        "$rsfx" emit-rust "${args[@]}" "$source" >"$work/lib.rs"
        rustfmt --edition 2024 "$work/lib.rs"
    done

# Write the core's `src/lib.rs` from its `rsfx/` sources.
rsfx-gen: rsfx-emit
    #!/usr/bin/env bash
    set -euo pipefail
    for source in crates/*/rsfx/lib.rsfx; do
        crate="${source%/rsfx/lib.rsfx}"
        mkdir -p "$crate/src"
        cp "target/rsfx-work/${crate##*/}/lib.rs" "$crate/src/lib.rs"
    done

# Fails when a core's `src/lib.rs` is not what its `rsfx/` sources make. That file
# is committed because cargo and docs.rs build the crate from it without rsfx.
rsfx-check: rsfx-emit
    #!/usr/bin/env bash
    set -euo pipefail
    for source in crates/*/rsfx/lib.rsfx; do
        crate="${source%/rsfx/lib.rsfx}"
        if ! diff -u "$crate/src/lib.rs" "target/rsfx-work/${crate##*/}/lib.rs"; then
            echo "rsfx-check: $crate/src/lib.rs is not what $crate/rsfx/ makes; edit rsfx/ and run 'just rsfx-gen'" >&2
            exit 1
        fi
    done

# Benchmarks (Criterion, `benches/`). Not part of `check`: a run takes minutes.
bench:
    cargo bench --workspace

# Line coverage of the tests; needs cargo-llvm-cov. Not part of `check`. It
# fails with "no coverage data found" until a test runs some code of the crate.
coverage:
    cargo llvm-cov --workspace

# The shelf is sound and in form; an approval gone stale is not asked here.
books-check:
    bash scripts/books-gate.sh check {{whyshelf_version}}

# The branch is tied to approved documents and to an open issue; needs `gh` signed in.
books-gate:
    bash scripts/books-gate.sh branch {{whyshelf_version}}

# One worktree per issue, cut from a freshly fetched origin/main.
worktree-new type slug:
    git fetch origin
    git worktree add .worktrees/{{slug}} -b {{type}}/{{slug}} origin/main
    cd .worktrees/{{slug}} && just branch-check

# Refuses main, and a branch that does not contain origin/main.
branch-check:
    #!/usr/bin/env bash
    set -euo pipefail
    branch="$(git rev-parse --abbrev-ref HEAD)"
    if [ "$branch" = "main" ]; then
        echo "branch-check: on main; cut a branch with 'just worktree-new'" >&2
        exit 1
    fi
    if git rev-parse --verify --quiet origin/main >/dev/null; then
        git merge-base --is-ancestor origin/main HEAD || {
            echo "branch-check: $branch does not contain origin/main; rebase or recut" >&2
            exit 1
        }
    fi
    echo "branch-check: $branch ok"

# Commit messages on this branch carry no AI attribution (CONTRIBUTING.md).
commit-msg-check:
    #!/usr/bin/env bash
    set -euo pipefail
    range="origin/main..HEAD"
    git rev-parse --verify --quiet origin/main >/dev/null || range="HEAD"
    if git log --format=%B "$range" | grep -inE '^(co-authored-by|signed-off-by):|generated with'; then
        echo "commit-msg-check: attribution lines found in $range" >&2
        exit 1
    fi
    echo "commit-msg-check: $range ok"

# The gate before a hand-over: run it after the last commit, over the tree
# that is actually handed over.
pre-push: branch-check commit-msg-check ci


