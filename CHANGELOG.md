# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- Tags written as objects, as `tokenprobe rows` writes them, are read instead of
  dropped.
- An `#issue:<n>` or `#pr:<n>` tag is no longer assumed to number work of the
  repository being collected.
- A `#commit:<hash>` tag also matches the work of a commit with a number in its
  subject.
- Every tag of a row is tried, not only the first that makes a key.

### Changed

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
