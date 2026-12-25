//! Tells a program that could not start from one that started and then failed.
//!
//! Two sources can prove that a program never ran: the kernel, which refuses
//! to execute the file, and the dynamic loader, which gives up before it hands
//! over control. Everything else, such as an unknown option, a crash, or a
//! wrapper script whose own command is missing, happens in a program that did
//! start, and is not reported here. One case cannot be told apart: a library
//! that lacks a function can stop a program at its first use of it. A program
//! that ends so before it wrote anything counts as one that did not start.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;
use std::process::ExitStatus;

/// How much of a program's error output [`from_exit`] needs. The loader writes
/// first, so later output only has to be drained.
pub(crate) const OUTPUT_LIMIT: usize = 4096;

/// Longest reason shown to the user.
const REASON_LIMIT: usize = 160;

/// Enough of a file for its type, its script interpreter, and the program
/// headers, which linkers place directly behind the ELF header.
const HEADER_LIMIT: u64 = 8192;

/// What glibc says when a program needs a newer processor.
#[cfg_attr(not(unix), allow(dead_code))]
const OLD_PROCESSOR: &str = "CPU ISA level is lower than required";

/// Which part of the system could not start a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// This system does not execute the file at all: it is built for another
    /// one, or executing it is not allowed.
    System,
    /// The loader or interpreter that the file names is missing.
    Interpreter,
    /// The loader misses a library, or a newer version of one.
    Library,
}

/// Why a program cannot start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFailure {
    /// Which part of the system could not start it.
    pub kind: Kind,
    /// What failed, as one short line for the user.
    pub reason: String,
}

impl StartFailure {
    /// Makes foreign text safe to show and to store as one line.
    fn new(kind: Kind, reason: &str) -> Self {
        Self {
            kind,
            reason: reason
                .chars()
                .filter(|character| !character.is_control())
                .take(REASON_LIMIT)
                .collect::<String>()
                .trim()
                .to_owned(),
        }
    }

    fn wrong_system(cause: &str) -> Self {
        Self::new(
            Kind::System,
            &format!("wrong architecture or file format: {cause}"),
        )
    }
}

/// Explains an error from executing `program`, unless the error can also mean
/// something else, such as a lack of memory or processes.
#[cfg(unix)]
pub(crate) fn from_exec_error(program: &Path, error: &io::Error) -> Option<StartFailure> {
    let code = error.raw_os_error()?;
    // The file has to be there still: security software may have taken it.
    let header = read_header(program)?;
    match code {
        libc::ENOENT => Some(StartFailure::new(
            Kind::Interpreter,
            &match interpreter(&header) {
                Some(path) => format!("it needs {path}, which is missing here"),
                None => "the loader or interpreter that it needs is missing here".to_owned(),
            },
        )),
        // The kernel also rejects a script without a `#!` line, which every
        // shell runs all the same.
        libc::ENOEXEC if is_binary(&header) => Some(StartFailure::wrong_system(&error.to_string())),
        libc::EACCES => Some(StartFailure::new(
            Kind::System,
            &format!("executing it is not allowed: {error}"),
        )),
        #[cfg(any(target_os = "linux", target_os = "android"))]
        libc::ELIBBAD => Some(StartFailure::wrong_system(&error.to_string())),
        #[cfg(target_os = "macos")]
        libc::EBADARCH | libc::EBADEXEC | libc::EBADMACHO => {
            Some(StartFailure::wrong_system(&error.to_string()))
        }
        _ => None,
    }
}

#[cfg(not(unix))]
pub(crate) fn from_exec_error(_program: &Path, _error: &io::Error) -> Option<StartFailure> {
    None
}

/// Explains why the dynamic loader gave up on `program`, from the start of its
/// output. `program` must be the path that it was started with.
#[cfg(unix)]
pub(crate) fn from_exit(
    program: &Path,
    status: ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
) -> Option<StartFailure> {
    use std::os::unix::process::ExitStatusExt as _;

    // Loaders write only errors, so any other output comes from the program.
    if status.success() || !stdout.is_empty() {
        return None;
    }
    let header = read_header(program)?;
    // A script can pass on such a message from a program that it runs. The
    // script itself did start.
    if !is_binary(&header) {
        return None;
    }
    let name = program.to_string_lossy();
    let output = String::from_utf8_lossy(stderr);
    let line = output
        .lines()
        .find(|line| !is_loader_warning(&name, line))?;
    if status.code() == Some(255) && emulator_misses_loader(&header, line) {
        return Some(StartFailure::wrong_system(line));
    }
    if status.code() == Some(127) && line == format!("{name}: {OLD_PROCESSOR}") {
        return Some(StartFailure::wrong_system(OLD_PROCESSOR));
    }
    let aborted = status.signal() == Some(libc::SIGABRT);
    loader_message(&name, status.code(), aborted, line)
        .map(|message| StartFailure::new(Kind::Library, message))
}

#[cfg(not(unix))]
pub(crate) fn from_exit(
    _program: &Path,
    _status: ExitStatus,
    _stdout: &[u8],
    _stderr: &[u8],
) -> Option<StartFailure> {
    None
}

/// Whether a loader wrote `line` about something that does not stop it, such as
/// a stale `LD_PRELOAD`. The reason of a failure can follow such lines.
#[cfg_attr(not(unix), allow(dead_code))]
fn is_loader_warning(program: &str, line: &str) -> bool {
    line.starts_with("ERROR: ld.so: object ")
        || line.starts_with("WARNING: linker: ")
        || (line.starts_with(program) && line.contains(": no version information available ("))
}

/// Whether `line` is from QEMU, which Linux can be set up to use for programs
/// of other processors, and says that the loader of `header`'s file is missing.
#[cfg_attr(not(unix), allow(dead_code))]
fn emulator_misses_loader(header: &[u8], line: &str) -> bool {
    line.strip_prefix("qemu-")
        .and_then(|rest| rest.split_once(": Could not open '"))
        .and_then(|(_, rest)| rest.split_once('\''))
        .is_some_and(|(path, _)| elf_interpreter(header) == Some(path.as_bytes()))
}

/// Returns the part of a loader's message that names the problem.
///
/// Every form is tied to the exit of that loader and, where the loader names
/// it, to the path of the program, so the message of some other program that a
/// running program started does not match.
#[cfg_attr(not(unix), allow(dead_code))]
fn loader_message<'a>(
    program: &str,
    code: Option<i32>,
    aborted: bool,
    line: &'a str,
) -> Option<&'a str> {
    // glibc: a missing library, or a library too old for the program.
    if let Some(rest) = line
        .strip_prefix(program)
        .and_then(|rest| rest.strip_prefix(": "))
    {
        if code == Some(127) {
            if let Some(symbol) = rest.strip_prefix("symbol lookup error: ") {
                return Some(
                    symbol
                        .strip_prefix(program)
                        .and_then(|rest| rest.strip_prefix(": "))
                        .unwrap_or(symbol),
                );
            }
            return rest
                .starts_with("error while loading shared libraries: ")
                .then_some(rest);
        }
        if code == Some(1) && rest.contains(": version `") {
            // What requires the version is the program itself or a library of
            // the release, both named by their temporary path.
            return rest.split_once(" (required by ").map(|(rest, _)| rest);
        }
        return None;
    }
    // musl names what it was loading: the program, or one of its libraries.
    // Another name is a helper of a program that did start.
    let loading = |name: &str| name == program || name.contains(".so");
    if code == Some(127) {
        if let Some((message, name)) = line
            .strip_suffix(')')
            .filter(|line| line.starts_with("Error loading shared library "))
            .and_then(|line| line.split_once(" (needed by "))
        {
            return loading(name).then_some(message);
        }
        let (name, message) = line.strip_prefix("Error relocating ")?.split_once(": ")?;
        return loading(name).then_some(message);
    }
    // Android.
    let quoted = format!("\"{program}\": ");
    if code == Some(1) || aborted {
        if let Some(rest) = line
            .strip_prefix("CANNOT LINK EXECUTABLE ")
            .or_else(|| line.strip_prefix("error: "))
            .and_then(|rest| rest.strip_prefix(&quoted))
            .or_else(|| {
                line.strip_prefix(&quoted)
                    .and_then(|rest| rest.strip_prefix("error: "))
            })
        {
            return Some(rest);
        }
    }
    // macOS writes `dyld[PID]: `, and before version 12 `dyld: `. Its other
    // messages, such as on lazy binding, can come from a running program.
    if aborted {
        let rest = line.strip_prefix("dyld")?;
        let message = match rest.strip_prefix('[') {
            Some(rest) => rest.split_once("]: ").map(|(_, rest)| rest),
            None => rest.strip_prefix(": "),
        }?;
        return ["Library not loaded: ", "Symbol not found: "]
            .iter()
            .any(|start| message.starts_with(start))
            .then_some(message);
    }
    None
}

fn read_header(program: &Path) -> Option<Vec<u8>> {
    let mut header = Vec::new();
    File::open(program)
        .ok()?
        .take(HEADER_LIMIT)
        .read_to_end(&mut header)
        .ok()?;
    Some(header)
}

/// Whether a file is a compiled program (of any system) rather than text for a
/// shell. Shells decide the same way: by a zero byte in the first line. A file
/// that is both, for every system at once, counts as text.
fn is_binary(header: &[u8]) -> bool {
    !header.starts_with(b"#!")
        && header
            .iter()
            .take_while(|byte| **byte != b'\n')
            .take(128)
            .any(|byte| *byte == 0)
}

/// Returns the program that has to exist before `header`'s file can start: the
/// interpreter of a script or the loader of an ELF program.
fn interpreter(header: &[u8]) -> Option<String> {
    let path = match header.strip_prefix(b"#!") {
        Some(line) => line
            .split(|byte| *byte == b'\n')
            .next()?
            .split(|byte| matches!(byte, b' ' | b'\t'))
            .find(|word| !word.is_empty())?,
        None => elf_interpreter(header)?,
    };
    // A carriage return makes a name wrong that would look right when shown.
    std::str::from_utf8(path)
        .ok()
        .filter(|path| !path.is_empty() && !path.chars().any(char::is_control))
        .map(str::to_owned)
}

/// Reads `PT_INTERP` of a 64-bit little-endian ELF file, the only kind that
/// the supported systems use. Others get a message without the path.
fn elf_interpreter(header: &[u8]) -> Option<&[u8]> {
    const PT_INTERP: usize = 3;
    let field = |at: usize, size: usize| -> Option<usize> {
        let bytes = header.get(at..at.checked_add(size)?)?;
        let value = bytes
            .iter()
            .rev()
            .fold(0_u64, |value, byte| value << 8 | u64::from(*byte));
        usize::try_from(value).ok()
    };
    if !header.starts_with(b"\x7fELF\x02\x01") {
        return None;
    }
    let (table, entry_size, entries) = (field(32, 8)?, field(54, 2)?, field(56, 2)?);
    (0..entries)
        .map_while(|index| table.checked_add(index * entry_size))
        .take_while(|entry| *entry < header.len())
        .find(|entry| field(*entry, 4) == Some(PT_INTERP))
        .and_then(|entry| {
            let start = field(entry.checked_add(8)?, 8)?;
            let size = field(entry.checked_add(32)?, 8)?;
            header.get(start..start.checked_add(size)?)
        })?
        .split(|byte| *byte == 0)
        .next()
}

#[cfg(test)]
mod tests {
    use super::{
        Kind, StartFailure, elf_interpreter, emulator_misses_loader, interpreter, is_binary,
        is_loader_warning, loader_message,
    };

    const PROGRAM: &str = "/bin/.tool.tmp";

    #[test]
    fn loader_messages_name_the_problem_without_the_temporary_path() {
        for (code, aborted, line, expected) in [
            (
                Some(127),
                false,
                "/bin/.tool.tmp: error while loading shared libraries: libx.so.1: cannot open shared object file: No such file or directory",
                "error while loading shared libraries: libx.so.1: cannot open shared object file: No such file or directory",
            ),
            (
                Some(1),
                false,
                "/bin/.tool.tmp: /lib64/libc.so.6: version `GLIBC_2.39' not found (required by /bin/.tool.tmp)",
                "/lib64/libc.so.6: version `GLIBC_2.39' not found",
            ),
            (
                Some(127),
                false,
                "Error loading shared library libx.so.1: No such file or directory (needed by /bin/.tool.tmp)",
                "Error loading shared library libx.so.1: No such file or directory",
            ),
            (
                Some(127),
                false,
                "Error relocating /bin/.tool.tmp: __strdup: symbol not found",
                "__strdup: symbol not found",
            ),
            (
                Some(127),
                false,
                "Error loading shared library liby.so: No such file or directory (needed by /lib/libx.so.1)",
                "Error loading shared library liby.so: No such file or directory",
            ),
            (
                Some(127),
                false,
                "/bin/.tool.tmp: symbol lookup error: /bin/.tool.tmp: undefined symbol: answer",
                "undefined symbol: answer",
            ),
            (
                Some(127),
                false,
                "/bin/.tool.tmp: symbol lookup error: /lib/libx.so.1: undefined symbol: answer",
                "/lib/libx.so.1: undefined symbol: answer",
            ),
            (
                Some(1),
                false,
                "CANNOT LINK EXECUTABLE \"/bin/.tool.tmp\": library \"libx.so\" not found: needed by main executable",
                "library \"libx.so\" not found: needed by main executable",
            ),
            (
                None,
                true,
                "error: \"/bin/.tool.tmp\": executable's TLS segment is underaligned",
                "executable's TLS segment is underaligned",
            ),
            (
                Some(1),
                false,
                "\"/bin/.tool.tmp\": error: Android 5.0 and later only support position-independent executables (-fPIE).",
                "Android 5.0 and later only support position-independent executables (-fPIE).",
            ),
            (
                None,
                true,
                "dyld[4711]: Library not loaded: @rpath/libx.dylib",
                "Library not loaded: @rpath/libx.dylib",
            ),
            (
                None,
                true,
                "dyld: Symbol not found: _x",
                "Symbol not found: _x",
            ),
        ] {
            assert_eq!(
                loader_message(PROGRAM, code, aborted, line),
                Some(expected),
                "{line}"
            );
        }
    }

    #[test]
    fn a_program_that_reports_its_own_or_a_foreign_problem_did_start() {
        for (code, aborted, line) in [
            (Some(2), false, "/bin/.tool.tmp: unknown option --version"),
            (Some(127), false, "/bin/.tool.tmp: helper: not found"),
            // Another program's loader failed, not this one's.
            (
                Some(127),
                false,
                "/lib/helper: error while loading shared libraries: libx.so.1: cannot open",
            ),
            (
                Some(1),
                false,
                "/lib/helper: /lib64/libc.so.6: version `GLIBC_2.39' not found (required by /lib/helper)",
            ),
            (
                Some(1),
                false,
                "CANNOT LINK EXECUTABLE \"/lib/helper\": library \"libx.so\" not found",
            ),
            // The words are right, but the exit is not the loader's.
            (
                Some(1),
                false,
                "/bin/.tool.tmp: error while loading shared libraries: libx.so.1: cannot open",
            ),
            (
                Some(1),
                false,
                "Error loading shared library libx.so.1: No such file (needed by /bin/.tool.tmp)",
            ),
            (
                Some(127),
                false,
                "Error loading shared library libx.so.1: No such file (needed by /lib/helper)",
            ),
            (
                Some(127),
                false,
                "Error relocating /lib/helper: answer: symbol not found",
            ),
            (
                None,
                true,
                "dyld: lazy symbol binding failed: Symbol not found: _x",
            ),
            (None, true, "dyld[4711]: missing symbol called"),
            (
                Some(134),
                false,
                "dyld[4711]: Library not loaded: libx.dylib",
            ),
            (
                Some(1),
                false,
                "/bin/.tool.tmp: plugin: version `2' not found",
            ),
            (None, true, "thread 'main' panicked at src/main.rs:1:1:"),
            (Some(1), false, ""),
        ] {
            assert_eq!(loader_message(PROGRAM, code, aborted, line), None, "{line}");
        }
    }

    #[test]
    fn interpreters_are_read_from_scripts_and_elf_files() {
        for (header, expected) in [
            (
                b"#!/opt/python/bin/python3 -I\nprint(1)\n".as_slice(),
                Some("/opt/python/bin/python3"),
            ),
            (b"#! /bin/sh\n", Some("/bin/sh")),
            (b"#!\n", None),
            (b"#!/bin/sh\r\n", None),
            (b"echo hello\n", None),
            (b"", None),
        ] {
            assert_eq!(interpreter(header).as_deref(), expected);
        }

        let elf = elf_with_interpreter(b"/lib64/ld-linux-x86-64.so.2\0");
        assert_eq!(
            interpreter(&elf).as_deref(),
            Some("/lib64/ld-linux-x86-64.so.2")
        );
        // Every cut and every damaged offset must end in "unknown".
        for end in 0..elf.len() {
            assert_eq!(elf_interpreter(&elf[..end]), None, "cut at {end}");
        }
        for at in [32, 54, 56, 64 + 8, 64 + 32] {
            let mut damaged = elf.clone();
            damaged[at..at + 2].fill(0xff);
            damaged[at + 7] = 0xff;
            let _ = elf_interpreter(&damaged);
        }
    }

    fn elf_with_interpreter(path: &[u8]) -> Vec<u8> {
        let mut elf = vec![0_u8; 64 + 56];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[32] = 64; // program header table
        elf[54] = 56; // size of one entry
        elf[56] = 1; // entries
        elf[64] = 3; // PT_INTERP
        elf[64 + 8] = 64 + 56; // offset of the path
        elf[64 + 32] = u8::try_from(path.len()).unwrap();
        elf.extend_from_slice(path);
        elf
    }

    #[test]
    fn only_compiled_programs_count_as_binary() {
        assert!(is_binary(b"\x7fELF\x02\x01\x01\0"));
        assert!(is_binary(b"\xcf\xfa\xed\xfe\x07\0\0\x01"));
        for text in [
            b"#!/bin/sh\0".as_slice(),
            b"echo hello\n",
            b"",
            // Starts with the name of a format, but shells run it.
            b"MZqFpD='\n\0\0\0'\n",
        ] {
            assert!(!is_binary(text));
        }
    }

    #[test]
    fn foreign_text_becomes_one_short_line() {
        let reason = |text: &str| StartFailure::new(Kind::Library, text).reason;
        assert_eq!(reason(" a\x1b[31mb\tc\r"), "a[31mbc");
        assert_eq!(
            reason(&"é".repeat(1000)).chars().count(),
            super::REASON_LIMIT
        );
    }

    #[test]
    #[cfg(unix)]
    fn an_exit_counts_only_for_a_compiled_program_without_output() {
        use std::os::unix::process::ExitStatusExt as _;

        let compiled = std::env::current_exe().unwrap();
        let script = crate::test_support::temp_dir("start-failure").join("script");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let exit = |program: &std::path::Path, code: i32, stdout: &str| {
            let stderr = format!(
                "ERROR: ld.so: object 'x.so' from LD_PRELOAD cannot be preloaded: ignored.\n\
                 {}: error while loading shared libraries: liby.so: cannot open\n",
                program.display()
            );
            let status = std::process::ExitStatus::from_raw(code << 8);
            super::from_exit(program, status, stdout.as_bytes(), stderr.as_bytes())
        };
        assert_eq!(
            exit(&compiled, 127, ""),
            Some(StartFailure::new(
                Kind::Library,
                "error while loading shared libraries: liby.so: cannot open"
            ))
        );
        let old_processor = format!(
            "{}: CPU ISA level is lower than required\n",
            compiled.display()
        );
        assert_eq!(
            super::from_exit(
                &compiled,
                std::process::ExitStatus::from_raw(127 << 8),
                b"",
                old_processor.as_bytes()
            )
            .map(|failure| failure.kind),
            Some(Kind::System)
        );
        assert_eq!(exit(&compiled, 127, "tool 2.0\n"), None);
        assert_eq!(exit(&compiled, 0, ""), None);
        assert_eq!(exit(&script, 127, ""), None);
    }

    #[test]
    fn warnings_of_the_loader_are_told_from_its_failures() {
        for line in [
            "ERROR: ld.so: object '/lib/x.so' from LD_PRELOAD cannot be preloaded (cannot open shared object file): ignored.",
            "WARNING: linker: /bin/.tool.tmp: unsupported flags DT_FLAGS_1=0x8000001",
            "/bin/.tool.tmp: /lib/libx.so: no version information available (required by /bin/.tool.tmp)",
        ] {
            assert!(is_loader_warning(PROGRAM, line), "{line}");
        }
        assert!(!is_loader_warning(
            PROGRAM,
            "/bin/.tool.tmp: error while loading shared libraries: libx.so.1: cannot open"
        ));
    }

    #[test]
    fn an_emulator_that_misses_the_loader_means_another_processor() {
        let elf = elf_with_interpreter(b"/lib/ld-linux-aarch64.so.1\0");
        for (line, expected) in [
            (
                "qemu-aarch64: Could not open '/lib/ld-linux-aarch64.so.1': No such file or directory",
                true,
            ),
            (
                "qemu-aarch64: Could not open '/lib/other.so.1': No such file or directory",
                false,
            ),
            ("qemu-aarch64: unknown option", false),
            ("Could not open '/lib/ld-linux-aarch64.so.1'", false),
        ] {
            assert_eq!(emulator_misses_loader(&elf, line), expected, "{line}");
        }
    }
}
