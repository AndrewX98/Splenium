//! Target back ends.
//!
//! A back end turns IR into something the driver can assemble and link. Adding
//! a target (C, aarch64, a direct ELF writer) means adding a module here and
//! implementing [`Backend`]; the pipeline, toolchain driver and tests stay put.

pub mod x86_64;

mod trace;

pub use x86_64::X86_64;

use crate::config::Config;
use crate::ir::Op;

/// What a back end produces.
pub enum Emitted {
    /// Assembly text for an external assembler.
    Assembly(String),
    /// A finished object file, ready to link.
    Object(Vec<u8>),
    /// A finished executable, written straight to the output path.
    Binary(Vec<u8>),
}

/// One external tool invocation.
///
/// Both `as` and `ld` want the shape `flags... -o <output> <input>`, which is
/// all the driver needs to know about either of them.
pub struct Tool {
    pub program: &'static str,
    pub flags: &'static [&'static str],
}

/// The external tools a back end needs to produce an executable.
pub struct Toolchain {
    /// Turns [`Emitted::Assembly`] into an object file.
    pub assemble: Tool,
    /// Links the object file into the final executable.
    pub link: Tool,
}

/// Everything a back end needs in order to emit a program.
pub struct Module<'a> {
    /// The optimized operation stream.
    pub ops: &'a [Op],
    /// The original source text. Only the `-g` tracer reads it, to show the
    /// command that is running.
    pub source: &'a str,
}

/// A code generator for one target.
pub trait Backend {
    /// Human-readable target name.
    fn name(&self) -> &'static str;

    /// Tools needed for this target's output.
    fn toolchain(&self) -> Toolchain;

    /// Lower a whole program to its emitted form.
    fn emit(&self, module: &Module<'_>, cfg: &Config) -> Emitted;
}
