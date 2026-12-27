//! Adapters implementing the ports of [`runcollect_core::app`] with real I/O.
//!
//! Covers reading `tokenprobe` JSONL ledgers, querying Git/GitHub delivery and
//! review metadata, persisting process events, writing `runchart` inputs, and
//! running fail-closed leak checks before writing public snapshot JSON.
//!
//! External formats and errors are translated at this boundary so that
//! `runcollect-core` never sees raw I/O types or external error formats.
