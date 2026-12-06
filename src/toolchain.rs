//! External tools and temporary files.
//!
//! Everything a back end can not do in-process lives here: writing the emitted
//! form to disk, running the assembler and linker it names, and cleaning up.
//!
//! Final artifacts are written to a temporary file next to `<out>` and renamed
//! into place only after the tool succeeds. A failed build therefore leaves an
//! existing executable untouched, and a successful one appears atomically.

use crate::backend::{Backend, Emitted, Tool};
use crate::{Error, Result};

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Turn a back end's output into `out`.
///
/// `keep_asm` only affects [`Emitted::Assembly`]: the text is written next to
/// the executable as `<out>.s` and kept instead of being assembled from a
/// temporary file.
pub fn build(backend: &dyn Backend, emitted: &Emitted, out: &Path, keep_asm: bool) -> Result<()> {
    match emitted {
        Emitted::Binary(bytes) => write_atomic(out, bytes, true),
        Emitted::Object(bytes) => {
            let mut temps = Cleanup::new();
            let object = write_temp(bytes, "o")?;
            temps.track(object.clone());
            link_atomic(&backend.toolchain().link, &object, out)
        }
        Emitted::Assembly(text) => {
            let mut temps = Cleanup::new();

            let assembly = if keep_asm {
                let path = asm_sidecar(out);
                write_atomic(&path, text.as_bytes(), false)?;
                path
            } else {
                let path = write_temp(text.as_bytes(), "s")?;
                temps.track(path.clone());
                path
            };

            let object = write_temp(&[], "o")?;
            temps.track(object.clone());

            let tools = backend.toolchain();
            run(&tools.assemble, &assembly, &object)?;
            link_atomic(&tools.link, &object, out)
        }
    }
}

/// Link into a sibling temporary file, then rename it over `out`.
///
/// The temporary is created with `create_new`, so a pre-existing symlink in a
/// shared directory can not redirect the linker's output.
fn link_atomic(tool: &Tool, object: &Path, out: &Path) -> Result<()> {
    let (temporary, file) = create_temp_in(parent_dir(out), "tmp")?;
    drop(file);

    let mut temps = Cleanup::new();
    temps.track(temporary.clone());

    run(tool, object, &temporary)?;
    make_executable(&temporary)?;
    rename(&temporary, out)
}

/// Write `bytes` to a sibling temporary file, then rename it over `out`.
fn write_atomic(out: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let (temporary, mut file) = create_temp_in(parent_dir(out), "tmp")?;

    let mut temps = Cleanup::new();
    temps.track(temporary.clone());

    file.write_all(bytes).map_err(|source| Error::Io {
        path: temporary.clone(),
        source,
    })?;
    if executable {
        set_file_mode(&file, 0o755, &temporary)?;
    }
    drop(file);
    rename(&temporary, out)
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).map_err(|source| Error::Io {
        path: to.to_path_buf(),
        source,
    })
}

/// `<out>.s`, next to the executable.
fn asm_sidecar(out: &Path) -> PathBuf {
    let mut path: OsString = out.as_os_str().to_owned();
    path.push(".s");
    PathBuf::from(path)
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Write `bytes` to a uniquely named file in the system temporary directory.
fn write_temp(bytes: &[u8], extension: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir();
    let (path, mut file) = create_temp_in(&dir, extension)?;
    if let Err(source) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(Error::Io { path, source });
    }
    Ok(path)
}

/// Create a new file in `dir`, retrying on the astronomically unlikely name
/// collision. `create_new` means an existing path (including a symlink) is
/// never followed or overwritten.
fn create_temp_in(dir: &Path, extension: &str) -> Result<(PathBuf, File)> {
    for _ in 0..64 {
        let path = unique_path(dir, extension);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(Error::Io { path, source }),
        }
    }

    Err(Error::Io {
        path: dir.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create a unique temporary file",
        ),
    })
}

/// A unique name in `dir`: process id, wall clock and an in-process counter.
fn unique_path(dir: &Path, extension: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        ".brainfuck-{}-{stamp}-{serial}.{extension}",
        std::process::id()
    ))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    let permissions = fs::Permissions::from_mode(0o755);
    fs::set_permissions(path, permissions).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_file_mode(file: &File, mode: u32, path: &Path) -> Result<()> {
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })
}

#[cfg(not(unix))]
fn set_file_mode(_file: &File, _mode: u32, _path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Run `tool` as `tool.flags... -o <output> <input>`.
fn run(tool: &Tool, input: &Path, output: &Path) -> Result<()> {
    let result = Command::new(tool.program)
        .args(tool.flags)
        .arg("-o")
        .arg(output)
        .arg(input)
        .output()
        .map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                Error::MissingTool(tool.program)
            } else {
                Error::Io {
                    path: PathBuf::from(tool.program),
                    source,
                }
            }
        })?;

    if result.status.success() {
        return Ok(());
    }

    Err(Error::ToolFailed {
        program: tool.program,
        stderr: String::from_utf8_lossy(&result.stderr)
            .trim_end()
            .to_string(),
    })
}

/// Deletes the intermediate files it tracks, whether or not the build worked.
struct Cleanup(Vec<PathBuf>);

impl Cleanup {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn track(&mut self, path: PathBuf) {
        self.0.push(path);
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch(tag: &str) -> PathBuf {
        let serial = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "brainfuck-toolchain-{}-{serial}-{tag}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn atomic_write_replaces_the_destination_without_leaving_temps() {
        let dir = scratch("write");
        let out = dir.join("prog");
        fs::write(&out, b"old").unwrap();

        write_atomic(&out, b"new", false).unwrap();

        assert_eq!(fs::read(&out).unwrap(), b"new");
        assert_eq!(leftovers(&dir, &["prog"]), Vec::<String>::new());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_link_keeps_the_previous_output() {
        let dir = scratch("link-failure");
        let out = dir.join("prog");
        let object = dir.join("prog.o");
        fs::write(&out, b"working binary").unwrap();
        fs::write(&object, b"").unwrap();

        let tool = Tool {
            program: "sh",
            flags: &["-c", "exit 7"],
        };
        let result = link_atomic(&tool, &object, &out);

        assert!(result.is_err());
        assert_eq!(
            fs::read(&out).unwrap(),
            b"working binary",
            "a failed rebuild must not clobber the old executable"
        );
        assert_eq!(leftovers(&dir, &["prog", "prog.o"]), Vec::<String>::new());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_output_is_executable() {
        let dir = scratch("binary-mode");
        let out = dir.join("prog");

        write_atomic(&out, b"\x7fELF", true).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&out).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0, "binary output must be executable");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn leftovers(dir: &Path, keep: &[&str]) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !keep.contains(&name.as_str()))
            .collect();
        names.sort_unstable();
        names
    }
}
