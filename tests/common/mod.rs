//! Helpers shared by the integration tests.
//!
//! Every file in `tests/` is compiled as its own crate, so shared code lives in
//! a `common` module instead of being duplicated. Not every test binary uses
//! every helper, hence the `dead_code` allowance.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The compiler binary cargo built for this test run.
pub const COMPILER: &str = env!("CARGO_BIN_EXE_BrainFuck");

/// Upper bound for how long a compiled program may run in a test.
const RUN_TIMEOUT: Duration = Duration::from_secs(30);

/// Temporary directory that cleans itself up.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "brainfuck-test-{}-{unique}-{tag}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether `as`/`ld` are installed; without them no program can be linked.
pub fn toolchain_available() -> bool {
    ["as", "ld"].iter().all(|tool| {
        Command::new(tool)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// Compile `code` into `dir/prog` and return the executable path.
pub fn compile_in(dir: &Scratch, code: &str) -> PathBuf {
    compile_with(dir, "prog", code, &[])
}

/// Compile `code` into `dir/<name>` with extra compiler flags.
pub fn compile_with(dir: &Scratch, name: &str, code: &str, flags: &[&str]) -> PathBuf {
    let exe = dir.join(name);
    let output = Command::new(COMPILER)
        .arg(code)
        .arg(&exe)
        .args(flags)
        .output()
        .expect("run the compiler");

    assert!(
        output.status.success(),
        "compilation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(exe.is_file(), "no executable produced");
    exe
}

/// Run a compiled program, returning (stdout, stderr, exit code).
///
/// Output is drained on separate threads so that programs writing more than a
/// pipe buffer cannot deadlock, and the child is killed if it runs away (which
/// a Brainfuck program legitimately can).
pub fn run(exe: &Path, stdin: &[u8]) -> (Vec<u8>, String, i32) {
    use std::io::{Read, Write};

    let mut child = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn compiled program");

    let mut sink = child.stdin.take().expect("stdin piped");
    let input = stdin.to_vec();
    std::thread::spawn(move || {
        let _ = sink.write_all(&input);
    });

    let mut stdout = child.stdout.take().expect("stdout piped");
    let mut stderr = child.stderr.take().expect("stderr piped");
    let stdout_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        buffer
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr.read_to_end(&mut buffer);
        buffer
    });

    let deadline = Instant::now() + RUN_TIMEOUT;
    let status = loop {
        match child.try_wait().expect("poll compiled program") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("compiled program did not finish within {RUN_TIMEOUT:?}");
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };

    let stdout = stdout_reader.join().expect("stdout reader");
    let stderr = stderr_reader.join().expect("stderr reader");
    (
        stdout,
        String::from_utf8_lossy(&stderr).into_owned(),
        status.code().unwrap_or(-1),
    )
}
