//! Compile-time policy: what a program means and how hard we optimise it.
//!
//! Everything that more than one stage has to agree on lives here, so a second
//! back end (or a future option that changes the tape) can not silently
//! disagree with the optimizer or the test oracle.

use std::fmt;

/// The runtime model every stage must share: the tape, the I/O buffers and the
/// value `,` leaves behind at end of input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Semantics {
    /// Number of cells on the tape. Must be a power of two, so pointer moves are
    /// masked rather than branched, and at most 65,536 (offsets are stored in a
    /// `u16`).
    pub tape_cells: u32,
    /// Size of the input and output buffers, in bytes.
    pub io_buffer_bytes: usize,
    /// Value stored by `,` when stdin is exhausted.
    pub eof_value: u8,
}

impl Default for Semantics {
    fn default() -> Self {
        Self {
            tape_cells: 65_536,
            io_buffer_bytes: 65_536,
            eof_value: 0,
        }
    }
}

impl Semantics {
    /// Mask that wraps a pointer offset onto the tape: `tape_cells - 1`.
    pub const fn tape_mask(&self) -> u32 {
        self.tape_cells - 1
    }

    /// Reject configurations the back end can not emit.
    pub fn validate(&self) -> Result<(), String> {
        if !self.tape_cells.is_power_of_two() {
            return Err(format!(
                "tape size {} is not a power of two",
                self.tape_cells
            ));
        }
        if self.tape_cells > 65_536 {
            return Err(format!(
                "tape size {} exceeds the 65536-cell limit",
                self.tape_cells
            ));
        }
        Ok(())
    }
}

/// How much optimization to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptLevel {
    /// No optimization: every source command becomes its own IR operation and
    /// no pass runs. Useful for reading the generated assembly.
    O0,
    /// Run fusion, loop folding, the IR peephole and bounded whole-program
    /// partial evaluation (the default).
    #[default]
    O1,
    /// As [`OptLevel::O1`], but with a much larger partial-evaluation budget and
    /// wall-clock deadline, for programs whose whole computation can be run at
    /// compile time.
    O2,
}

impl OptLevel {
    /// Recognise a `-O<n>` command line flag.
    pub const fn from_flag(flag: &str) -> Option<Self> {
        match flag.as_bytes() {
            b"-O0" => Some(Self::O0),
            b"-O1" => Some(Self::O1),
            b"-O2" => Some(Self::O2),
            _ => None,
        }
    }
}

impl fmt::Display for OptLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::O0 => f.write_str("-O0"),
            Self::O1 => f.write_str("-O1"),
            Self::O2 => f.write_str("-O2"),
        }
    }
}

/// Instruction tracing for the generated program.
///
/// When present, the back end instruments the binary it emits: after every
/// operation the program prints the tape window around the pointer, so the
/// debug view describes what the *compiled* code does, with no interpreter
/// involved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trace {
    /// Maximum number of trace points. A tight loop can otherwise emit
    /// gigabytes of output, so tracing stops after this many and says so once.
    pub limit: u64,
    /// Number of tape cells shown per snapshot. Must be a power of two, so the
    /// window can be found by masking the pointer.
    pub window: u32,
}

impl Default for Trace {
    fn default() -> Self {
        Self {
            limit: 10_000,
            window: 8,
        }
    }
}

impl Trace {
    /// Width of a tape row in columns: eight for the index prefix, then five
    /// per cell (a space, three digits, a space).
    pub const fn row_columns(&self) -> usize {
        8 + 5 * self.window as usize
    }
}

/// Everything that changes the code we generate, independent of where it goes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Config {
    pub semantics: Semantics,
    pub opt_level: OptLevel,
    /// `Some` when the generated program should trace to stderr.
    pub trace: Option<Trace>,
}

impl Config {
    /// Reject configurations the back end can not emit.
    ///
    /// The command line validates its own flags before building a `Config`;
    /// this is the check for callers of the library, so an impossible
    /// combination can not reach code generation.
    pub fn validate(&self) -> Result<(), String> {
        self.semantics.validate()?;

        if self.semantics.io_buffer_bytes == 0 {
            return Err("I/O buffer size must be at least one byte".to_owned());
        }
        if self.semantics.io_buffer_bytes > u32::MAX as usize {
            return Err(format!(
                "I/O buffer size {} exceeds the 32-bit read/write count limit",
                self.semantics.io_buffer_bytes
            ));
        }

        if let Some(trace) = self.trace {
            if !trace.window.is_power_of_two() || !(4..=64).contains(&trace.window) {
                return Err(format!(
                    "trace window must be a power of two from 4 to 64, got {}",
                    trace.window
                ));
            }
            if !self.semantics.tape_cells.is_multiple_of(trace.window) {
                return Err(format!(
                    "tape size {} must be a multiple of the trace window {}",
                    self.semantics.tape_cells, trace.window
                ));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mask_covers_the_tape() {
        let semantics = Semantics::default();
        assert_eq!(semantics.tape_mask(), 65_535);
        assert!(semantics.validate().is_ok());
    }

    #[test]
    fn rejects_tape_sizes_it_can_not_mask() {
        let semantics = Semantics {
            tape_cells: 1000,
            ..Semantics::default()
        };
        assert!(semantics.validate().is_err());

        let too_big = Semantics {
            tape_cells: 131_072,
            ..Semantics::default()
        };
        assert!(too_big.validate().is_err());
    }

    #[test]
    fn tracing_is_off_by_default() {
        assert_eq!(Config::default().trace, None);
        assert_eq!(Trace::default().limit, 10_000);
        assert_eq!(Trace::default().window, 8);
        assert_eq!(Trace::default().row_columns(), 48);
    }

    #[test]
    fn rejects_io_buffers_the_backend_can_not_emit() {
        let empty = Config {
            semantics: Semantics {
                io_buffer_bytes: 0,
                ..Semantics::default()
            },
            ..Config::default()
        };
        assert!(empty.validate().is_err());

        let huge = Config {
            semantics: Semantics {
                io_buffer_bytes: u32::MAX as usize + 1,
                ..Semantics::default()
            },
            ..Config::default()
        };
        assert!(huge.validate().is_err());
    }

    #[test]
    fn rejects_trace_windows_the_backend_can_not_emit() {
        let window = |window| Config {
            trace: Some(Trace {
                window,
                ..Trace::default()
            }),
            ..Config::default()
        };

        for bad in [0, 3, 128] {
            assert!(window(bad).validate().is_err(), "window {bad}");
        }
        assert!(window(8).validate().is_ok());

        // The tracer masks the pointer down to a page, so the tape has to be a
        // whole number of pages.
        let tiny_tape = Config {
            semantics: Semantics {
                tape_cells: 4,
                ..Semantics::default()
            },
            ..window(8)
        };
        assert!(tiny_tape.validate().is_err());
    }

    #[test]
    fn parses_optimization_flags() {
        assert_eq!(OptLevel::from_flag("-O0"), Some(OptLevel::O0));
        assert_eq!(OptLevel::from_flag("-O1"), Some(OptLevel::O1));
        assert_eq!(OptLevel::from_flag("-O2"), Some(OptLevel::O2));
        assert_eq!(OptLevel::from_flag("-O3"), None);
        assert_eq!(OptLevel::from_flag("+."), None);
        assert_eq!(OptLevel::default(), OptLevel::O1);
        assert_eq!(OptLevel::O2.to_string(), "-O2");
    }
}
