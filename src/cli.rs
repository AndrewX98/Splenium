//! Command line parsing and source loading.
//!
//! Everything about *how* a request is expressed lives here; `pipeline` only
//! deals with the compilation itself.

use crate::OptLevel;
use crate::config::{Config, Semantics, Trace};
use crate::pipeline::Request;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::PathBuf;

pub const USAGE: &str = "\
BrainFuck - compile Brainfuck to a native x86-64 executable

USAGE:
    BrainFuck <code> <out> [-O0|-O1|-O2] [-g] [-S]

ARGS:
    <code>    Brainfuck source. Quote it for the shell, pass @file.bf to read a
              file, or - to read stdin.
    <out>     Path of the executable to produce.

OPTIONS:
    -O0               Disable optimization: one instruction per command
    -O1               Enable optimization (default)
    -O2               Optimize harder: a larger whole-program folding budget
    -g, --debug       Build in a tracer: the generated program prints its tape,
                      pointer and current source command to stderr.
                      Implies -O0 unless an explicit -O flag is given.
    --trace-window=N  Show N tape cells per snapshot (default 8; must be a power
                      of two from 4 to 64, so 4/8/16/32/64)
    --trace-limit=N   Stop tracing after N trace points (default 10000, implies -g)
    --tape-cells=N    Tape size in cells (a power of two up to 65536; default 65536)
    -S, --keep-asm    Also write the generated assembly to <out>.s
    -h, --help        Show this help

EXAMPLES:
    BrainFuck '++++++++[>++++++++<-]>+.' hello
    ./hello

    BrainFuck ',[.,]' cat && echo 'hello' | ./cat

    BrainFuck '+>+<-.' trace -g   # watch the pointer move, on stderr

SEMANTICS:
    8-bit wrapping cells, 65536-cell circular tape, ',' yields 0 at EOF.
";

/// What the process should do, as decided by the command line.
#[derive(Debug)]
pub enum Command {
    /// Print [`USAGE`] and exit successfully.
    Help,
    /// Compile a program.
    Run(Request),
}

pub fn parse<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = OsString>,
{
    // Decided per argument, so the borrow of `arg` is gone by the time a
    // positional argument is moved into the list.
    enum Flag {
        Help,
        KeepAsm,
        Debug,
        Level(OptLevel),
        TraceLimit(u64),
        TraceWindow(u32),
        TapeCells(u32),
        Positional,
    }

    let mut positional: Vec<OsString> = Vec::new();
    let mut keep_asm = false;
    let mut opt_level: Option<OptLevel> = None;
    let mut trace: Option<Trace> = None;
    let mut tape_cells = Semantics::default().tape_cells;
    let mut literal = false;

    for arg in args {
        if literal {
            positional.push(arg);
            continue;
        }
        if arg.to_str() == Some("--") {
            literal = true;
            continue;
        }

        let flag = match arg.to_str() {
            Some("-h" | "--help") => Flag::Help,
            Some("-S" | "--keep-asm") => Flag::KeepAsm,
            Some("-g" | "--debug") => Flag::Debug,
            Some(text) => match OptLevel::from_flag(text) {
                Some(level) => Flag::Level(level),
                None if text.starts_with("-O") => {
                    return Err(format!(
                        "unknown optimization level `{text}` (expected -O0, -O1 or -O2)"
                    ));
                }
                None => match text.strip_prefix("--trace-limit=") {
                    Some(rest) => Flag::TraceLimit(parse_number(rest, "--trace-limit")?),
                    None => match text.strip_prefix("--trace-window=") {
                        Some(rest) => Flag::TraceWindow(parse_window(rest)?),
                        None => match text.strip_prefix("--tape-cells=") {
                            Some(rest) => Flag::TapeCells(parse_tape_cells(rest)?),
                            None => Flag::Positional,
                        },
                    },
                },
            },
            None => Flag::Positional,
        };

        match flag {
            Flag::Help => return Ok(Command::Help),
            Flag::KeepAsm => keep_asm = true,
            Flag::Debug => {
                trace.get_or_insert_with(Trace::default);
            }
            Flag::Level(level) => opt_level = Some(level),
            Flag::TraceLimit(limit) => trace.get_or_insert_with(Trace::default).limit = limit,
            Flag::TraceWindow(window) => trace.get_or_insert_with(Trace::default).window = window,
            Flag::TapeCells(cells) => tape_cells = cells,
            Flag::Positional => positional.push(arg),
        }
    }

    if positional.len() != 2 {
        return Err(format!(
            "expected 2 arguments, got {} (try --help)",
            positional.len()
        ));
    }

    // `<out>` is second, so pop it first.
    let out = PathBuf::from(positional.pop().expect("length checked above"));
    let source_arg = positional.pop().expect("length checked above");
    let source = load_source(&source_arg)?;

    // Debugging wants one step per source command, so `-g` turns optimization
    // off unless the caller asked for a level explicitly.
    let opt_level = opt_level.unwrap_or(if trace.is_some() {
        OptLevel::O0
    } else {
        OptLevel::default()
    });

    let config = Config {
        semantics: Semantics {
            tape_cells,
            ..Semantics::default()
        },
        opt_level,
        trace,
    };
    // Catch impossible combinations (a 4-cell tape with an 8-cell trace window,
    // for example) before the pipeline starts writing files.
    config.validate()?;

    Ok(Command::Run(Request {
        source,
        config,
        out,
        keep_asm,
    }))
}

/// A plain decimal flag value.
fn parse_number(rest: &str, flag: &str) -> Result<u64, String> {
    rest.parse()
        .map_err(|_| format!("{flag} needs a number, got `{rest}`"))
}

/// Tape size: a power of two the back end can mask, at most 65,536 cells.
fn parse_tape_cells(rest: &str) -> Result<u32, String> {
    let cells: u32 = rest
        .parse()
        .map_err(|_| format!("--tape-cells needs a number, got `{rest}`"))?;

    if !cells.is_power_of_two() || cells > 65_536 {
        return Err(format!(
            "--tape-cells must be a power of two from 1 to 65536, got {cells}"
        ));
    }
    Ok(cells)
}

/// A trace window width: a power of two, so the window is found by masking.
fn parse_window(rest: &str) -> Result<u32, String> {
    let window: u32 = rest
        .parse()
        .map_err(|_| format!("--trace-window needs a number, got `{rest}`"))?;

    if !window.is_power_of_two() || !(4..=64).contains(&window) {
        return Err(format!(
            "--trace-window must be a power of two from 4 to 64, got {window}"
        ));
    }
    Ok(window)
}

/// Read `-` (stdin), `@path` (file) or inline source.
///
/// Files and stdin are byte-oriented: any byte that is not a command is a
/// comment, and that includes bytes that are not valid UTF-8. Lossy conversion
/// is safe because valid commands are ASCII (0x00–0x7F) and an invalid UTF-8
/// sequence can only consume continuation bytes (0x80–0xBF), which are
/// comments, so no command byte is ever swallowed. Inline source comes from an
/// `OsStr` and must already be valid UTF-8 on this platform.
fn load_source(arg: &OsStr) -> Result<String, String> {
    if arg.to_str() == Some("-") {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|err| format!("failed to read stdin: {err}"))?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }

    if let Some(path) = arg.to_str().and_then(|arg| arg.strip_prefix('@')) {
        let bytes = fs::read(path).map_err(|err| format!("{path}: {err}"))?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }

    arg.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "inline source must be valid UTF-8; use @file for a path".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(OsString::from))
    }

    fn request(args: &[&str]) -> Request {
        let Ok(Command::Run(request)) = parse_args(args) else {
            panic!("expected a run command");
        };
        request
    }

    #[test]
    fn parses_two_positional_arguments() {
        let request = request(&["+.", "prog"]);
        assert_eq!(request.source, "+.");
        assert_eq!(request.out, PathBuf::from("prog"));
        assert!(!request.keep_asm);
        assert_eq!(request.config.opt_level, OptLevel::O1);
        assert_eq!(request.config.semantics, Semantics::default());
    }

    #[test]
    fn flags_may_appear_anywhere() {
        let request = request(&["+.", "-S", "prog"]);
        assert_eq!(request.source, "+.");
        assert_eq!(request.out, PathBuf::from("prog"));
        assert!(request.keep_asm);
    }

    #[test]
    fn optimization_flags_select_a_level() {
        assert_eq!(
            request(&["-O0", "+.", "prog"]).config.opt_level,
            OptLevel::O0
        );
        assert_eq!(
            request(&["+.", "prog", "-O1"]).config.opt_level,
            OptLevel::O1
        );
        assert_eq!(
            request(&["+.", "prog", "-O2"]).config.opt_level,
            OptLevel::O2
        );
        // The last flag wins, like every other compiler.
        assert_eq!(
            request(&["-O0", "+.", "prog", "-O1"]).config.opt_level,
            OptLevel::O1
        );
    }

    #[test]
    fn debug_flags_configure_tracing() {
        let traced = request(&["+.", "prog", "-g"]).config;
        assert_eq!(traced.trace, Some(Trace::default()));
        assert_eq!(
            traced.opt_level,
            OptLevel::O0,
            "-g defaults to an unoptimized build, one step per command"
        );

        let limited = request(&["+.", "prog", "--trace-limit=25"]).config;
        assert_eq!(
            limited.trace,
            Some(Trace {
                limit: 25,
                ..Trace::default()
            })
        );
        assert_eq!(limited.opt_level, OptLevel::O0);

        assert_eq!(request(&["+.", "prog"]).config.trace, None);
    }

    #[test]
    fn trace_window_is_configurable() {
        let wide = request(&["+.", "prog", "-g", "--trace-window=16"]).config;
        assert_eq!(wide.trace.unwrap().window, 16);
        assert_eq!(wide.trace.unwrap().row_columns(), 88);

        // Flags combine, in any order.
        let both = request(&["+.", "prog", "--trace-window=32", "--trace-limit=7"]).config;
        assert_eq!(both.trace.unwrap().window, 32);
        assert_eq!(both.trace.unwrap().limit, 7);

        assert_eq!(
            request(&["+.", "prog", "-g"]).config.trace.unwrap().window,
            8,
            "default window"
        );
    }

    #[test]
    fn rejects_impossible_trace_windows() {
        for bad in ["3", "0", "12", "128", "lots"] {
            let args = ["+.", "prog", &format!("--trace-window={bad}")];
            let error = parse_args(&args).unwrap_err();
            assert!(error.contains("--trace-window"), "{bad}: {error}");
        }
    }

    #[test]
    fn an_explicit_optimization_level_wins_over_the_debug_default() {
        for args in [
            &["+.", "prog", "-g", "-O1"][..],
            &["-O1", "-g", "+.", "prog"][..],
            &["+.", "-g", "prog", "-O1"][..],
        ] {
            assert_eq!(
                request(args).config.opt_level,
                OptLevel::O1,
                "flags {args:?}"
            );
        }

        assert_eq!(
            request(&["+.", "prog", "-g", "-O0"]).config.opt_level,
            OptLevel::O0
        );
    }

    #[test]
    fn tape_size_is_configurable_and_validated() {
        let small = request(&["+.", "prog", "--tape-cells=16"]).config;
        assert_eq!(small.semantics.tape_cells, 16);
        assert_eq!(small.semantics.tape_mask(), 15);

        for bad in ["0", "3", "1000", "131072", "lots"] {
            let args = ["+.", "prog", &format!("--tape-cells={bad}")];
            let error = parse_args(&args).unwrap_err();
            assert!(error.contains("--tape-cells"), "{bad}: {error}");
        }

        // A trace window has to divide the tape, and parse validates that early.
        let error = parse_args(&["+.", "prog", "--tape-cells=4", "-g"]).unwrap_err();
        assert!(error.contains("multiple of the trace window"), "{error}");
    }

    #[test]
    fn rejects_unknown_optimization_levels() {
        let error = parse_args(&["-O3", "+.", "prog"]).unwrap_err();
        assert!(
            error.contains("unknown optimization level `-O3`"),
            "{error}"
        );
        let error = parse_args(&["+.", "prog", "-O9"]).unwrap_err();
        assert!(
            error.contains("unknown optimization level `-O9`"),
            "{error}"
        );
    }

    #[test]
    fn double_dash_stops_flag_parsing() {
        let request = request(&["--", "-.", "-out"]);
        assert_eq!(request.source, "-.");
        assert_eq!(request.out, PathBuf::from("-out"));
    }

    #[test]
    fn rejects_a_malformed_trace_limit() {
        let error = parse_args(&["+.", "prog", "--trace-limit=lots"]).unwrap_err();
        assert!(error.contains("--trace-limit needs a number"), "{error}");
    }

    #[test]
    fn help_wins_over_everything() {
        assert!(matches!(parse_args(&["--help"]), Ok(Command::Help)));
        assert!(matches!(parse_args(&["a", "b", "-h"]), Ok(Command::Help)));
    }

    #[test]
    fn rejects_the_wrong_number_of_arguments() {
        assert!(parse_args(&[]).unwrap_err().contains("got 0"));
        assert!(parse_args(&["+."]).unwrap_err().contains("got 1"));
        assert!(parse_args(&["+.", "a", "b"]).unwrap_err().contains("got 3"));
    }

    #[test]
    fn reads_a_source_file() {
        let path = std::env::temp_dir().join(format!("brainfuck-cli-{}.bf", std::process::id()));
        std::fs::write(&path, "+++.").unwrap();

        let arg = format!("@{}", path.display());
        let loaded = load_source(OsStr::new(&arg)).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(loaded, "+++.");
    }

    #[test]
    fn reports_missing_source_files() {
        let error = load_source(OsStr::new("@/nonexistent/program.bf")).unwrap_err();
        assert!(error.contains("/nonexistent/program.bf"));
    }
}
