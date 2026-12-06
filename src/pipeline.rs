//! The compilation pipeline: source -> IR -> emitted form -> executable.
//!
//! This module only wires the stages together. It knows which back end to use
//! and that a toolchain turns the emitted form into a file; it knows nothing
//! about Brainfuck or x86-64 itself.

use crate::backend::{Backend, Module, X86_64};
use crate::config::Config;
use crate::{Error, Result, ir, toolchain};

use std::fs;
use std::path::PathBuf;

/// A validated compilation request: what to compile, how, and where.
#[derive(Debug)]
pub struct Request {
    /// Brainfuck source, already loaded from a file or stdin when asked for.
    pub source: String,
    pub config: Config,
    /// Where to write the executable.
    pub out: PathBuf,
    /// Keep the generated assembly next to the executable.
    pub keep_asm: bool,
}

/// Everything the caller needs to report a successful compilation.
#[derive(Debug)]
pub struct Report {
    /// Number of IR operations the program was reduced to.
    pub ops: usize,
    /// Size of the produced executable, in bytes.
    pub size: u64,
}

/// Compile `request` into an executable at `request.out`.
pub fn compile(request: &Request) -> Result<Report> {
    request.config.validate().map_err(Error::Config)?;

    let ops = ir::build(&request.source, &request.config)?;

    // Target selection lives here. With one back end a constant is enough; a
    // `--target` flag would choose among implementations of `Backend` here.
    let backend: &dyn Backend = &X86_64;
    let module = Module {
        ops: &ops,
        source: &request.source,
    };

    let emitted = backend.emit(&module, &request.config);
    toolchain::build(backend, &emitted, &request.out, request.keep_asm)?;

    let size = fs::metadata(&request.out)
        .map(|meta| meta.len())
        .unwrap_or(0);

    Ok(Report {
        ops: ir::count(&ops),
        size,
    })
}
