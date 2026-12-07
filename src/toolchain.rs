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
    trim_section_headers(&temporary)?;
    make_executable(&temporary)?;
    rename(&temporary, out)
}

/// Drop the ELF64 section-header table, which the kernel loader never reads.
///
/// `ld -s --nmagic` still leaves `e_shoff`, `e_shnum`, `e_shstrndx` and the
/// `.shstrtab` bytes in the file. Zeroing the header fields and truncating
/// after the last `PT_LOAD` segment removes them without changing a single
/// loaded byte. Anything that is not a little-endian ELF64 with a loadable
/// segment (an archive, a script, a foreign object) is left untouched.
#[cfg(unix)]
fn trim_section_headers(path: &Path) -> Result<()> {
    use std::os::unix::fs::FileExt;

    let io = |source| Error::Io {
        path: path.to_path_buf(),
        source,
    };

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io)?;

    let mut header = [0u8; 64];
    file.read_exact_at(&mut header, 0).map_err(io)?;

    // ELF magic, ELFCLASS64, ELFDATA2LSB.
    if header[0..4] != *b"\x7fELF" || header[4] != 2 || header[5] != 1 {
        return Ok(());
    }

    let u16_at = |offset: usize| u16::from_le_bytes([header[offset], header[offset + 1]]);
    let u64_at = |offset: usize| {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&header[offset..offset + 8]);
        u64::from_le_bytes(bytes)
    };

    let e_phoff = u64_at(0x20);
    let e_phentsize = usize::from(u16_at(0x36));
    let e_phnum = usize::from(u16_at(0x38));

    // A program header is 56 bytes in ELF64; `p_filesz` ends at 40, so anything
    // smaller can not be a usable header table.
    if e_phentsize < 40 {
        return Ok(());
    }

    let mut end: Option<u64> = None;
    let mut program_header = vec![0u8; e_phentsize];
    for index in 0..e_phnum {
        let offset = e_phoff + (index as u64) * (e_phentsize as u64);
        file.read_exact_at(&mut program_header, offset)
            .map_err(io)?;

        let p_type = u32::from_le_bytes(program_header[0..4].try_into().unwrap());
        if p_type != 1 {
            // PT_LOAD only.
            continue;
        }

        let p_offset = u64::from_le_bytes(program_header[8..16].try_into().unwrap());
        let p_filesz = u64::from_le_bytes(program_header[32..40].try_into().unwrap());
        if let Some(segment_end) = p_offset.checked_add(p_filesz) {
            end = Some(end.map_or(segment_end, |current| current.max(segment_end)));
        }
    }

    let Some(end) = end else {
        return Ok(());
    };

    // e_shoff (8 bytes at 0x28), e_shnum (2 at 0x3c), e_shstrndx (2 at 0x3e).
    file.write_all_at(&[0u8; 8], 0x28).map_err(io)?;
    file.write_all_at(&[0u8; 4], 0x3c).map_err(io)?;
    file.set_len(end).map_err(io)?;
    Ok(())
}

/// Non-Unix hosts have no `read_exact_at`/`write_all_at` and never run `ld`,
/// so leave the file alone.
#[cfg(not(unix))]
fn trim_section_headers(_path: &Path) -> Result<()> {
    Ok(())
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

    #[test]
    fn trimming_drops_the_section_table_and_the_bytes_after_it() {
        let dir = scratch("trim-fixture");
        let path = dir.join("fixture");

        // A 64-byte ELF64 header, one 56-byte PT_LOAD program header covering
        // bytes 0..120, then dummy section-table bytes that should disappear.
        let mut elf = vec![0u8; 300];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // ELFCLASS64
        elf[5] = 1; // ELFDATA2LSB
        elf[0x20..0x28].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        elf[0x28..0x30].copy_from_slice(&200u64.to_le_bytes()); // e_shoff
        elf[0x36..0x38].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        elf[0x3c..0x3e].copy_from_slice(&2u16.to_le_bytes()); // e_shnum
        elf[0x3e..0x40].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx
        elf[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        elf[64 + 8..64 + 16].copy_from_slice(&0u64.to_le_bytes()); // p_offset
        elf[64 + 32..64 + 40].copy_from_slice(&120u64.to_le_bytes()); // p_filesz

        fs::write(&path, &elf).unwrap();
        trim_section_headers(&path).unwrap();

        let trimmed = fs::read(&path).unwrap();
        assert_eq!(trimmed.len(), 120, "file ends after the last PT_LOAD byte");
        assert_eq!(trimmed[0x28..0x30], [0u8; 8], "e_shoff is cleared");
        assert_eq!(trimmed[0x3c..0x3e], [0u8; 2], "e_shnum is cleared");
        assert_eq!(trimmed[0x3e..0x40], [0u8; 2], "e_shstrndx is cleared");
        assert_eq!(
            &trimmed[..0x28],
            &elf[..0x28],
            "header before e_shoff is intact"
        );
        assert_eq!(
            &trimmed[0x30..0x3c],
            &elf[0x30..0x3c],
            "program-header fields are intact"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linked_output_has_no_section_headers_and_still_runs() {
        if !tools_available() {
            eprintln!("skipping: `as`/`ld` not found");
            return;
        }

        let dir = scratch("trim-linked");
        let out = dir.join("prog");
        let request = crate::pipeline::Request {
            source: "+.".to_owned(),
            config: crate::config::Config::default(),
            out: out.clone(),
            keep_asm: false,
        };
        crate::pipeline::compile(&request).expect("compile a tiny program");

        let elf = fs::read(&out).unwrap();
        assert_eq!(elf[0x3c..0x3e], [0u8; 2], "e_shnum is zero");
        assert_eq!(elf[0x28..0x30], [0u8; 8], "e_shoff is zero");
        assert_eq!(elf[0x3e..0x40], [0u8; 2], "e_shstrndx is zero");

        let result = Command::new(&out).output().expect("run compiled program");
        assert!(result.status.success(), "program exited with {result:?}");
        assert_eq!(result.stdout, [1], "`+.` writes one byte of value 1");

        let _ = fs::remove_dir_all(&dir);
    }

    fn tools_available() -> bool {
        ["as", "ld"].iter().all(|tool| {
            Command::new(tool)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        })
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
