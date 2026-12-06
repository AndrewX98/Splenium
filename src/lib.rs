//! BrainFuck — a Brainfuck compiler for x86-64 Linux.
//!
//! Takes Brainfuck source, emits x86-64 assembly, assembles it with `as` and
//! links a freestanding static executable with `ld`.
//!
//! The crate is a library so the stages can be tested and reused directly;
//! `main.rs` is a thin wrapper over [`cli`] and [`pipeline`].
//!
//! ```text
//! cli        command line -> pipeline::Request
//! pipeline   Request -> IR -> backend -> toolchain -> executable
//! ir         parse -> lower -> optimization passes
//! backend    target-specific emitters (x86-64 today)
//! toolchain  as/ld invocation, temp files, cleanup
//! interp     reference interpreter, used as a test oracle
//! config     runtime semantics and optimization level, shared by all stages
//! ```
//!
//! Extension points, in rough order of how often they are needed:
//!
//! * **a new optimization** — implement [`ir::Pass`] and add it to
//!   [`ir::passes`];
//! * **a new target** — implement [`backend::Backend`] and select it in
//!   [`pipeline::compile`];
//! * **different runtime semantics** — construct a non-default
//!   [`config::Semantics`] and pass it in; nothing reads a tape size constant
//!   of its own.

pub mod backend;
pub mod cli;
pub mod config;
pub mod interp;
pub mod ir;
pub mod pipeline;
pub mod toolchain;

pub use config::{Config, OptLevel, Semantics};
pub use pipeline::{Report, Request, compile};

use std::fmt;
use std::path::PathBuf;

/// Anything that can stop a compilation.
#[derive(Debug)]
pub enum Error {
    /// The source does not parse.
    Parse(ir::ParseError),
    /// The configuration can not be emitted (e.g. a tape size that is not a
    /// power of two).
    Config(String),
    /// Reading or writing a file failed.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// An external tool is not installed.
    MissingTool(&'static str),
    /// An external tool ran but failed.
    ToolFailed {
        program: &'static str,
        stderr: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Parse(err) => err.fmt(f),
            Error::Config(message) => f.write_str(message),
            Error::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Error::MissingTool(program) => {
                write!(
                    f,
                    "`{program}` not found; install binutils to link the output"
                )
            }
            Error::ToolFailed { program, stderr } => {
                write!(f, "`{program}` failed:\n{stderr}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Parse(err) => Some(err),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<ir::ParseError> for Error {
    fn from(err: ir::ParseError) -> Self {
        Error::Parse(err)
    }
}

/// Shorthand for the crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_render_as_actionable_messages() {
        let parse = Error::from(ir::ParseError::UnmatchedOpen(3));
        assert!(parse.to_string().contains("unmatched '[' at byte offset 3"));

        let deep = Error::from(ir::ParseError::TooDeep(7));
        assert!(deep.to_string().contains("nesting"), "{deep}");
        assert!(deep.to_string().contains('7'), "{deep}");

        let long = Error::from(ir::ParseError::SourceTooLong);
        assert!(long.to_string().contains("4 GiB"), "{long}");

        assert!(
            Error::MissingTool("as")
                .to_string()
                .contains("install binutils")
        );

        let failed = Error::ToolFailed {
            program: "ld",
            stderr: "boom".to_owned(),
        };
        assert_eq!(failed.to_string(), "`ld` failed:\nboom");
    }
}
