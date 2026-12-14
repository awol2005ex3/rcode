//! Benchmark evaluation module.
//!
//! Three cooperating pieces:
//! - `dataset`: import an `.xlsx` dataset (first sheet, header row) into the
//!   workspace DB as cases with a prompt, expected answer and judge mode.
//! - `runner`: execute a dataset against fresh sessions that snapshot the
//!   current model / role / MCP / skill configuration, judge every answer and
//!   persist per-case results.
//! - `export`: render one run (or a multi-run comparison) as a styled `.xlsx`.

pub mod dataset;
pub mod export;
pub mod judge;
pub mod runner;
