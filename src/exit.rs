//! How a command line that failed ends: one table of exit codes for every
//! command.

use std::process::ExitCode;

/// The code a failed command line ends with. Each error type gives its own in
/// a `match` with no catch-all arm, so a new failure compiles only once it
/// has one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Exit {
    Failed = 1,
    Missing = 2,
    Refused = 3,
    Denied = 4,
}

impl Exit {
    pub const ALL: [Self; 4] = [Self::Failed, Self::Missing, Self::Refused, Self::Denied];

    /// What the code tells a script, as `--help` and the README print it.
    #[must_use]
    pub const fn meaning(self) -> &'static str {
        match self {
            Self::Failed => "it failed on the way: git, the system, the output or the MCP server",
            Self::Missing => {
                "something it names is not there: a file, a folder, a symbol, a definition, \
                 a heading or lines of a file, a revision"
            }
            Self::Refused => {
                "it cannot be taken as written: an unknown flag, a malformed value, \
                 flags that exclude each other, a file for a folder or a folder for a file"
            }
            Self::Denied => "something it names may not be read",
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(exit as u8)
    }
}
