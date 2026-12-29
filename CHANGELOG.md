# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `collect --repos <file>` collects several repositories at once and gives each
  row at most one work unit over all of them. `--ledger` can be repeated.
- `export`, `snapshot` and `doctor` take `--repo-name` to choose a repository of
  the bundle. `doctor` without it reports on the whole bundle, with the rows that
  are shown for no repository by why.
- `collect --untagged-by-time` places rows with no `#repo` tag by time.
- The price table can have a `version`, written to the snapshot as
  `prices_version`, and a model a `cache_write_1h` price for cache written for an
  hour.
- The crate doc says where costs are rounded.
- Management accounting, beside `collect`: `intake` keeps what git, GitHub and the
  ledgers say as facts, and only adds to them; `accounts` draws up from them what
  each pull request cost, by account and by what came of it.
- What an object, an outcome, a measure and the cost of a call are is registered
  in a file of items, with versions, and is not in the code.
- A call is placed by a commit, a number, or the worktree or branch of the work it
  was for: that of a tag `#worktree:<name>` or `#branch:<name>` a person or an agent
  gave, else what `tokenprobe` says in `work` of a row, else where the call was
  made. The repository is that of a tag `#repo:<owner/name>` a person or an agent
  gave, else the one `work` names beside the worktree or the branch. One for
  several pull requests is shared by them and never split.
- A valuation says which line of cost of a ledger is read, or gives what was
  charged for a period (`--charges`) to its calls or settles it apart.
- `accounts --records` writes the outcomes as records of `runchart`: what each cost,
  what of that was lost, and its verdicts.
- `accounts` writes a `summary`: the cost, the loss and what was kept, added up by
  what came of the work, by repository and by use, the late losses by what caused
  them, and the share of the cost that is for an object. Each object has its own
  sums. A ratio of two amounts has its `share`. A reader has nothing to add up.
- `accounts` writes `periods`: by day, week and month, what was used, which outcomes
  counted and became final with what they cost, and what was lost late.
  `--utc-offset` says where a day begins.

### Fixed

- A commit with no CI run, or only runs that were cancelled, skipped or the like,
  is no longer counted as a CI success or failure. The failure of one workflow is
  no longer hidden by the success of another.
- Output of `gh` that cannot be read is an error instead of "no run".
- A work unit whose rework window has not ended is no longer counted as one
  without rework.
- A row or a work unit with no cost no longer has a cost of 0, and a written cost
  of 0 is no longer replaced by the price table.
- Work units of two repositories with the same key are no longer taken for one.
- A snapshot has only the process events of its repository.
- Tags written as objects, as `tokenprobe rows` writes them, are read instead of
  dropped.
- An `#issue:<n>` or `#pr:<n>` tag is no longer assumed to number work of the
  repository being collected.
- A `#commit:<hash>` tag also matches the work of a commit with a number in its
  subject.
- Every tag of a row is tried, not only the first that makes a key.
- A fix is no longer taken as rework of work that comes after it in the log when
  both have the same second.
- A second fix of the same work is no longer taken as rework of an older work
  unit.
- A number of tokens that cannot be read is an error instead of 0, and a row whose
  token fields are all absent or `null` has no cost instead of a cost of 0.
- A price holds for its model with or without a date at the end (`-` and 8
  digits). It was also used for any other model whose name begins the same.
- `sk-` inside a word, as in `task-runner`, is no longer taken for a secret key.
- An id of a call that is not a string is an error. The row was read as one with
  no id, so the same call could be counted twice.
- A row with a field `end`, in a ledger with no header, is no longer skipped.
- `snapshot --events` with a file that does not exist is an error instead of a
  snapshot with no events.
- A repository with no `origin`, given as `.` or `..`, is named after its
  directory instead of `unknown`. With no name to use, `--repo-name` is needed.

### Changed

- A row with no `#repo` tag that no other mark places stays unallocated, and is
  not in the snapshot. It was placed by time; `--untagged-by-time` does that.
- The snapshot has `"v": 2`: new counts of rows, of rows with no cost and of
  observed CI results and rework windows, and `null` for what is absent. In
  `trials`, `merged_at` and `lead_time_secs` of an unmerged unit,
  `ci_first_pass` and `allocated_cost_micros` can be `null`.
- The bundle has `"v": 2`. A bundle of an earlier version is an error: run
  `collect` again.
- The `runchart` records have no `ci_first_pass` or `no_rework` judgement, no
  `cost` and no `duration` where there is none.
- `doctor` without `--repo-name` prints another JSON shape, and
  `conservation_ok` is gone: totals are computed from the rows.
- A price table in which a model lacks `input`, `output`, `cache_read` or
  `cache_write`, or has a negative price, is an error. So is an unknown field of a
  model, such as a misspelt price.
- A price table whose `version` is empty is an error.
- A cost that is negative or not a number is an error, and so is the same call
  twice in the ledgers.
- `--allow-repo` and the other repository names are compared without regard to
  case.
- Up to 1000 workflow runs are read instead of 100.
- Library: repository names are `RepoName`. `AttributionMethod` and the
  `work_unit_key` and `method` of `AttributedRow` are replaced by `Placement`,
  and `cost_micros` is an `Option`. `AttributionLedger` has only `rows`;
  `check_conservation` is replaced by `total_rows`. `GitSource` reads `RepoWork`
  per repository. `collect` gives `CollectedFacts`, which replaces
  `CollectedBundle`, and `select_repo` the `RepoView` that `export_runchart`,
  `publish_snapshot` and `diagnose_repo` take. `RunchartJudgement` is one lens.
  `GitCliSource` and `JsonlTokenSource` take lists. The rules on commits, CI runs
  and prices are in the new modules `work` and `price`; `PriceTable::from_file`
  and `from_json_str` are now `infra::read_price_table` and `parse_price_table`.
  The JSON of `format_runchart_json` has `"v": 2`.
- A `#repo:<owner/name>` tag narrows attribution by time to the work of that
  repository.
- Repository names in tags are compared without regard to case.
- `UnattributedRow::explicit_work_unit` is replaced by `marks`.
- Removed `attribute_row`; use `attribute_row_with_lookback`.
- `#issue:<n>` and `#pr:<n>` need a `#repo:<owner/name>` tag on the same row.
- A ledger is rejected when its `tokenprobe_rows` header has a version other
  than 1 or appears twice, when it has a header and no `end` line or lines after
  it, or when `tags` has another shape than an array of strings or tag objects.
- Removed `JsonlTokenSource::with_repo`.
