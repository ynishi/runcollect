# runcollect

Collect and attribute agent work facts for `runchart` and public IC dashboards.

`runcollect` joins token accounting entries (from `tokenprobe`), Git/GitHub
delivery and primary-source judgement facts (CI outcomes, review rounds, and
post-merge rework), and timestamped process events into normalized `WorkUnit`
records. It exports `runchart`-compatible `trials` / `judgements` inputs and
allowlist-filtered, leak-checked JSON snapshots for public dashboards.

One run can collect several repositories, and gives each call of the ledgers to at
most one work unit over all of them:

```sh
runcollect collect --repos repos.json --ledger rows.jsonl --prices prices.json --out out
runcollect doctor --in out
runcollect snapshot --in out --repo-name acme/demo --allow-repo acme/demo --out demo.json
```

What was not observed (a CI result, a cost, the end of a rework window) is absent in
the output, and never counted as a success or as `0`. The crate documentation has the
file formats, the snapshot fields and where costs are rounded.

## Crates

| crate | role |
|---|---|
| `runcollect` | Umbrella: the name users depend on and the `runcollect` command (`cargo install runcollect`). Re-exports the core and holds `infra` (adapters with real I/O); the command and what only it needs are behind the default `cli` feature, so a library user writes `default-features = false`. |
| `runcollect-core` | Core (SDK): `domain` (pure rules and types), `app` (use cases and their ports). |

The core is written in [rsfx](https://crates.io/crates/rsfx), under
`crates/runcollect-core/rsfx/`; `just rsfx-gen` makes its `src/lib.rs`, which is
committed and not edited by hand. rsfx checks the direction of the layers and what
each may do, and `arch-lint.toml` (run with `cargo test`) checks the generated code.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
