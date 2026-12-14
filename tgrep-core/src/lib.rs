#![deny(unnameable_test_items)]
// Library diagnostics must go through `diagnostic!`; see its documentation.
#![cfg_attr(not(test), deny(clippy::print_stderr))]

/// Writes one diagnostic line to stderr and ignores write failures.
///
/// `eprintln!` panics when stderr is a closed pipe, which is what a shared
/// daemon sees after the process that spawned it exits. Daemon and index code
/// must not lose a worker, a job or a `Drop` cleanup because nobody reads its
/// diagnostics.
#[macro_export]
macro_rules! diagnostic {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr().lock(), $($arg)*);
    }};
}

pub mod builder;
pub mod encoding;
pub mod error;
pub(crate) mod external;
pub mod filetypes;
pub mod generations;
pub mod git_index;
pub mod gitignore;
pub mod hybrid;
pub mod live;
pub mod managed;
pub mod meta;
pub(crate) mod ondisk;
mod output;
pub mod path_index;
pub mod query;
pub mod reader;
pub mod rooted;
pub mod shared;
pub mod trigram;
pub mod visibility;
pub mod walker;
pub mod worktrees;

pub use error::{Error, Result};
pub use ondisk::PostingEntry;
