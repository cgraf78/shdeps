//! Host subprocess helpers used by install and status code.
//!
//! Process execution is deliberately isolated from higher-level dependency
//! logic. Shelling out is one of the easiest places to accidentally make warm
//! `shdeps` runs feel heavy, hang on an interactive tool, or diverge from the
//! Bash reference's `command -v` behavior. Keeping the rules here gives
//! `list`, `check`, package installs, and future cache probes the same answers.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::cancellation::{self, Isolation};
use crate::start_failure::{self, StartFailure};
use crate::tool_version;

pub(crate) const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const PACKAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Wait-loop poll interval for timed subprocesses.
///
/// Every timed spawn pays up to one interval of pure reaping latency: a child
/// that exits just after a `try_wait` miss is only reaped after the next
/// sleep. Warm `list`/`update` runs issue hundreds of sub-10ms probes
/// (`--version` checks, `uname`, `dpkg-query`), so a 10ms interval added ~10ms
/// of dead wait to nearly every one. 1ms keeps CPU overhead negligible (one
/// extra context switch per millisecond of child runtime) while cutting that
/// latency by 10x. Timeout semantics are unchanged: the deadline is still only
/// observed at or after its `Instant`, so kills never fire early.
const WAIT_POLL: Duration = Duration::from_millis(1);
const STOPPED_OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
enum TimedIsolation {
    DetachedSession,
    ParentSession,
}

/// Captured subprocess output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Whether the command exited successfully.
    pub success: bool,
    /// Whether the helper killed the process after the requested timeout.
    pub timed_out: bool,
    /// Captured stdout decoded lossily as UTF-8.
    pub stdout: String,
    /// Captured stderr decoded lossily as UTF-8.
    pub stderr: String,
}

impl Output {
    /// What is left of a command that was stopped at its limit.
    fn stopped() -> Self {
        Self {
            success: false,
            timed_out: true,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn combined(&self) -> String {
        let mut output = self.stdout.clone();
        output.push_str(&self.stderr);
        output
    }
}

/// Tells a shdeps call inside a hook that its update is attended. Hooks run in
/// their own session, so they never have the update's terminal themselves.
pub(crate) const HOOK_ATTENDED_ENV: &str = "SHDEPS_HOOK_ATTENDED";

/// How long Santa may take to answer; it usually takes a third of a second.
const SANTA_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the host let a program start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// It started. How it ended does not matter.
    Allowed,
    /// The host killed it (`SIGKILL`) or did not permit the launch (`EPERM`).
    Refused,
    /// It cannot start here at all: the kernel does not execute the file, or
    /// its loader gave up before the program ran.
    Impossible(StartFailure),
}

/// What the host's security software says about starting a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It would let the program start.
    Allows,
    /// It would refuse to start it.
    Refuses,
    /// Nobody could be asked, or the answer is not clear.
    Silent,
}

/// Subprocess abstraction for deterministic tests.
///
/// The production implementation uses the real host. Tests use a fake runner
/// so they do not mutate global `PATH`, depend on whatever package manager is
/// installed on the developer machine, or risk hanging on real commands.
pub trait Runner {
    /// Returns whether `command` is executable according to shell lookup rules.
    fn exists(&self, command: &str) -> bool;

    /// Returns the executable path used for shell lookup, when known.
    ///
    /// Most tests only care about present-vs-missing behavior, so the default
    /// implementation derives a stable synthetic path from `exists()`. The
    /// production runner overrides this with the real PATH result so cache keys
    /// notice command replacements even when the command name stays the same.
    fn path(&self, command: &str) -> Option<PathBuf> {
        self.exists(command).then(|| PathBuf::from(command))
    }

    /// Runs `program` with `args`, optionally enforcing `timeout`.
    fn run(&self, program: &str, args: &[&str], timeout: Option<Duration>) -> io::Result<Output>;

    /// Runs Git for a transfer: without a limit as long as it gets on, and able
    /// to ask the user in a terminal. One that stands still for `patience` is
    /// stopped and comes back as `timed_out`.
    fn run_transfer(&self, args: &[&str], patience: Duration) -> io::Result<Output> {
        let _ = patience;
        self.run("git", args, None)
    }

    /// Starts `program` once, discarding its output, to learn whether it can
    /// start here. Fakes allow everything unless a test models a failure.
    fn launch(&self, _program: &Path, _args: &[&str], _timeout: Duration) -> io::Result<Launch> {
        Ok(Launch::Allowed)
    }

    /// Asks the host's security software whether it would let `program` start.
    /// Asking starts nothing and shows the user nothing.
    fn verdict(&self, _program: &Path) -> Verdict {
        Verdict::Silent
    }

    /// Returns whether a user can react to this run (see
    /// `controlling_terminal`).
    fn attended(&self) -> bool {
        false
    }

    /// Runs an absolute program from an absolute working directory with only
    /// the explicitly supplied environment and a mandatory timeout.
    ///
    /// This capability is intentionally fail-closed. Security-sensitive
    /// callers use it when inherited process state could select configuration,
    /// credentials, hooks, or helper programs. Ordinary fake runners must not
    /// silently degrade that boundary to `run`; they opt in only when their
    /// tests model the complete clean execution request.
    fn run_env_clear(
        &self,
        _program: &Path,
        _cwd: &Path,
        _args: &[OsString],
        _env: &BTreeMap<OsString, OsString>,
        _timeout: Duration,
    ) -> io::Result<Output> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "runner does not support environment-cleared commands",
        ))
    }
}

/// Real host subprocess runner.
#[derive(Debug, Clone, Copy, Default)]
pub struct Process;

impl Runner for Process {
    fn exists(&self, command: &str) -> bool {
        command_exists(command)
    }

    fn path(&self, command: &str) -> Option<PathBuf> {
        command_path(command)
    }

    fn run(&self, program: &str, args: &[&str], timeout: Option<Duration>) -> io::Result<Output> {
        run(program, args, timeout)
    }

    #[cfg(unix)]
    fn run_transfer(&self, args: &[&str], patience: Duration) -> io::Result<Output> {
        let mut command = Command::new("git");
        command.args(args);
        cancellation::check()?;
        let output = cancellation::output_unless_still(command, patience)?;
        Ok(output.map_or_else(Output::stopped, convert_output))
    }

    fn launch(&self, program: &Path, args: &[&str], timeout: Duration) -> io::Result<Launch> {
        launch(program, args, timeout)
    }

    fn verdict(&self, program: &Path) -> Verdict {
        santa_tool().map_or(Verdict::Silent, |tool| {
            santa_verdict(&tool, program, SANTA_TIMEOUT)
        })
    }

    fn attended(&self) -> bool {
        std::env::var_os(HOOK_ATTENDED_ENV).is_some_and(|value| value == "1")
            || controlling_terminal()
    }

    fn run_env_clear(
        &self,
        program: &Path,
        cwd: &Path,
        args: &[OsString],
        env: &BTreeMap<OsString, OsString>,
        timeout: Duration,
    ) -> io::Result<Output> {
        run_env_clear(program, cwd, args, env, timeout)
    }
}

/// Reports whether this process has a controlling terminal.
///
/// `sudo` reads passwords from `/dev/tty`, so without one an interactive
/// `sudo` cannot prompt at all: it fails and, on audited hosts, still logs a
/// failed authentication. Cron, systemd timers, CI, and agent tool shells run
/// without one even when stdin or stdout is redirected to something else.
///
/// This is a conservative test: sudo reads a typed password through
/// `/dev/tty`, so without one it cannot prompt on Linux or macOS. It can
/// still authenticate without a terminal through an askpass helper or a
/// non-typing PAM module (for example Touch ID); those runs defer instead.
pub(crate) fn controlling_terminal() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_ok()
}

/// Detects the active package manager using the Bash reference order.
#[must_use]
pub fn detect_package_manager(runner: &impl Runner) -> String {
    if runner.exists("brew")
        && runner
            // Bound `uname -s` to a short timeout. In container/VM
            // environments with broken syscall emulation, `uname` has
            // been observed to hang indefinitely; without a deadline,
            // the entire `shdeps list`/`update` warm path would block
            // on a probe that should answer in microseconds. The
            // SIGTERM-then-SIGKILL helper still gives the child a tiny
            // chance to exit cleanly.
            .run("uname", &["-s"], Some(VERSION_PROBE_TIMEOUT))
            .ok()
            .is_some_and(|output| output.success && output.stdout.trim() == "Darwin")
    {
        return "brew".to_owned();
    }

    for (command, manager) in [
        ("apt-get", "apt"),
        ("dnf", "dnf"),
        ("pacman", "pacman"),
        ("zypper", "zypper"),
        ("apk", "apk"),
    ] {
        if runner.exists(command) {
            return manager.to_owned();
        }
    }

    String::new()
}

/// Returns whether a dependency is installed, using batch package data first.
///
/// Command lookup wins first because many package names differ from their
/// executable names. Package-manager ownership is only consulted as a fallback
/// so font packages and similar no-binary deps can still report installed.
///
/// `shdeps list` already pays for one manager-wide package-version snapshot on
/// platforms where the Bash reference knows how to parse it. Reusing that map
/// avoids a slow per-package `dpkg -s`/`rpm -q`/`pacman -Q` fallback whenever a
/// dependency has no command or the command name differs from the package name.
/// The final subprocess fallback is preserved for managers without batch data
/// and for stale snapshots.
#[must_use]
pub fn dep_exists_with_versions(
    runner: &impl Runner,
    command: &str,
    package_name: &str,
    pkg_mgr: &str,
    package_versions: &BTreeMap<String, String>,
) -> bool {
    if !command.is_empty() {
        if runner.exists(command) {
            return true;
        }

        // Git discovers subcommands through its exec path, so `git-foo` may be
        // valid even when it is not directly visible in PATH. The Bash helper
        // probes `git foo --version`; preserving that avoids false negatives
        // for git extension packages.
        if let Some(subcommand) = command.strip_prefix("git-") {
            if runner
                .run(
                    "git",
                    &[subcommand, "--version"],
                    Some(VERSION_PROBE_TIMEOUT),
                )
                .ok()
                .is_some_and(|output| output.success)
            {
                return true;
            }
        }
    }

    if package_versions.contains_key(package_name) {
        return true;
    }

    package_installed(runner, package_name, pkg_mgr)
}

/// Extracts an installed command version using bounded version probes.
#[must_use]
pub fn dep_version(runner: &impl Runner, command: &str) -> Option<String> {
    probe_version(runner, command, false)
}

/// Probes the owned executable successfully before relying on it as usable.
///
/// Display probes accept nonzero output for tools such as OpenSSH. A retained
/// install needs stronger evidence, and must not accidentally probe a different
/// command that shadows the owned path on PATH.
pub(crate) fn verified_version(runner: &impl Runner, command: &Path) -> Option<String> {
    probe_version(runner, command.to_str()?, true)
}

/// Returns the arguments that make `command` print its version, in the order
/// to try them.
pub(crate) fn version_args(command: &str) -> &'static [&'static str] {
    // Restic exposes a version subcommand in place of the usual flags.
    // Match its basename so the owned executable uses the same probe.
    if Path::new(command)
        .file_name()
        .is_some_and(|name| name == "restic")
    {
        &["version"]
    } else {
        &["--version", "-V"]
    }
}

/// Shares version extraction while keeping display and usability contracts
/// distinct. Only successful, non-timeout output can prove usability.
fn probe_version(runner: &impl Runner, command: &str, require_success: bool) -> Option<String> {
    if command.is_empty() {
        return None;
    }

    let mut probes = Vec::new();
    if let Some(subcommand) = command
        .strip_prefix("git-")
        .filter(|_| !runner.exists(command))
    {
        if let Ok(output) = runner.run(
            "git",
            &[subcommand, "--version"],
            Some(VERSION_PROBE_TIMEOUT),
        ) {
            if !require_success || (output.success && !output.timed_out) {
                let combined = output.combined();
                if let Some(version) = record_version_probe(&mut probes, combined) {
                    return Some(version);
                }
            }
        }
    }

    for &arg in version_args(command) {
        if let Ok(output) = runner.run(command, &[arg], Some(VERSION_PROBE_TIMEOUT)) {
            if require_success && (!output.success || output.timed_out) {
                continue;
            }
            let combined = output.combined();
            if let Some(version) = record_version_probe(&mut probes, combined) {
                return Some(version);
            }
        }
    }

    let probe_refs = probes.iter().map(String::as_str).collect::<Vec<_>>();
    tool_version::extract(&probe_refs, command)
}

fn record_version_probe(probes: &mut Vec<String>, output: String) -> Option<String> {
    if tool_version::failed_to_load(&output) {
        return None;
    }

    if let Some(version) = tool_version::extract_dotted(&output) {
        return Some(version);
    }
    probes.push(output);
    None
}

/// Returns whether a package manager reports `package_name` as installed.
#[must_use]
pub fn package_installed(runner: &impl Runner, package_name: &str, pkg_mgr: &str) -> bool {
    if package_name.is_empty() {
        return false;
    }

    if pkg_mgr == "apt" {
        return runner
            .run(
                "dpkg-query",
                &["-W", "-f=${Status}\n", package_name],
                Some(PACKAGE_PROBE_TIMEOUT),
            )
            .ok()
            .is_some_and(|output| output.success && apt_status_installed(output.stdout.trim()));
    }

    let probe = match pkg_mgr {
        "brew" => Some(("brew", vec!["list", "--versions", package_name])),
        "dnf" | "zypper" => Some(("rpm", vec!["-q", package_name])),
        "pacman" => Some(("pacman", vec!["-Q", package_name])),
        "apk" => Some(("apk", vec!["info", "-e", package_name])),
        _ => None,
    };

    let Some((program, args)) = probe else {
        return false;
    };
    runner
        .run(program, &args, Some(PACKAGE_PROBE_TIMEOUT))
        .ok()
        .is_some_and(|output| output.success)
}

/// Loads installed package versions with one manager-specific batch query.
#[must_use]
pub fn package_versions(runner: &impl Runner, pkg_mgr: &str) -> BTreeMap<String, String> {
    let output = match pkg_mgr {
        "brew" => runner.run(
            "brew",
            &["list", "--formula", "--versions"],
            Some(PACKAGE_PROBE_TIMEOUT),
        ),
        "apt" => runner.run(
            "dpkg-query",
            &["-W", "-f=${Status}\t${Package}\t${Version}\n"],
            Some(PACKAGE_PROBE_TIMEOUT),
        ),
        "dnf" => runner.run(
            "rpm",
            &["-qa", "--qf", "%{NAME}\t%{VERSION}\n"],
            Some(PACKAGE_PROBE_TIMEOUT),
        ),
        "pacman" => runner.run("pacman", &["-Q"], Some(PACKAGE_PROBE_TIMEOUT)),
        // Bash loads package versions only for these managers today. Keeping
        // zypper/apk empty avoids pretending we have parity for output formats
        // the reference never parses.
        _ => return BTreeMap::new(),
    };

    let Ok(output) = output else {
        return BTreeMap::new();
    };
    if !output.success && (pkg_mgr != "brew" || output.stdout.trim().is_empty()) {
        return BTreeMap::new();
    }

    parse_package_versions(pkg_mgr, &output.stdout)
}

/// Returns one installed package's version without loading the manager's full inventory.
#[must_use]
pub fn package_version(runner: &impl Runner, package_name: &str, pkg_mgr: &str) -> Option<String> {
    if package_name.is_empty() {
        return None;
    }

    let output = match pkg_mgr {
        "brew" => runner.run(
            "brew",
            &["list", "--versions", package_name],
            Some(PACKAGE_PROBE_TIMEOUT),
        ),
        "apt" => runner.run(
            "dpkg-query",
            &["-W", "-f=${Status}\t${Package}\t${Version}\n", package_name],
            Some(PACKAGE_PROBE_TIMEOUT),
        ),
        "dnf" => runner.run(
            "rpm",
            &["-q", "--qf", "%{NAME}\t%{VERSION}\n", package_name],
            Some(PACKAGE_PROBE_TIMEOUT),
        ),
        "pacman" => runner.run("pacman", &["-Q", package_name], Some(PACKAGE_PROBE_TIMEOUT)),
        _ => return None,
    };

    let output = output.ok()?;
    if !output.success {
        return None;
    }

    parse_package_versions(pkg_mgr, &output.stdout)
        .into_values()
        .next()
}

/// Returns whether `path` is an executable regular file.
#[must_use]
pub fn executable_path(path: &Path) -> bool {
    is_executable(path)
}

fn run(program: &str, args: &[&str], timeout: Option<Duration>) -> io::Result<Output> {
    let mut command = Command::new(program);
    command.args(args);
    run_command(command, timeout)
}

/// The command line tool of Santa, which decides on some Macs which programs
/// may start.
fn santa_tool() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    // Scheduled runs often have a short PATH.
    command_path("santactl")
        .or_else(|| Some(PathBuf::from("/usr/local/bin/santactl")))
        .filter(|tool| executable_path(tool))
}

/// What Santa's `tool` expects to happen to `program`. Only what it says within
/// `timeout` counts: one that hangs, fails, or says something new before that
/// gives no answer.
fn santa_verdict(tool: &Path, program: &Path, timeout: Duration) -> Verdict {
    let (Some(tool), Some(program)) = (tool.to_str(), program.to_str()) else {
        return Verdict::Silent;
    };
    let args = ["fileinfo", "--key", "Expected Decision", program];
    let Ok(output) = run(tool, &args, Some(timeout)) else {
        return Verdict::Silent;
    };
    let decision = output.stdout.trim_start();
    let starts = |words: [&str; 2]| words.iter().any(|word| decision.starts_with(word));
    if starts(["Blocked", "Blocklist"]) {
        Verdict::Refuses
    } else if starts(["Allowed", "Allowlist"]) {
        Verdict::Allows
    } else {
        Verdict::Silent
    }
}

fn launch(program: &Path, args: &[&str], timeout: Duration) -> io::Result<Launch> {
    let deadline = Instant::now() + timeout;
    let child = match spawn_launch(program, args, deadline) {
        Ok(child) => child,
        Err(error) => {
            // A signal that arrived first is not an answer. An error that does
            // not prove anything about the program, such as a lack of
            // processes, is no reason to hold it back: the caller installs as
            // it always did.
            cancellation::check()?;
            return Ok(if refused_launch(&error) {
                Launch::Refused
            } else {
                start_failure::from_exec_error(program, &error)
                    .map_or(Launch::Allowed, Launch::Impossible)
            });
        }
    };
    Ok(match watch_launch(child, deadline) {
        Ok(Some(end)) if killed(end.status) => Launch::Refused,
        Ok(Some(end)) => start_failure::from_exit(program, end.status, &end.stdout, &end.stderr)
            .map_or(Launch::Allowed, Launch::Impossible),
        Ok(None) => Launch::Allowed,
        Err(_) => {
            // The program did start; only its supervision failed.
            cancellation::check()?;
            Launch::Allowed
        }
    })
}

/// How a launched program ended, with the start of what it wrote.
struct LaunchEnd {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn spawn_launch(
    program: &Path,
    args: &[&str],
    deadline: Instant,
) -> io::Result<cancellation::OwnedChild> {
    loop {
        cancellation::check()?;
        // Each spawn adds its own child setup to the command, so a retry needs
        // a new one.
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match cancellation::spawn_owned_without_shell(&mut command, Isolation::DetachedSession) {
            // A child that another worker is just forking can hold the staged
            // file's write descriptor until it execs.
            Err(error)
                if error.kind() == io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                thread::sleep(WAIT_POLL);
            }
            result => return result,
        }
    }
}

/// Waits for a launched program, or returns `None` when it was still running at
/// `deadline` and had to be stopped.
fn watch_launch(
    mut child: cancellation::OwnedChild,
    deadline: Instant,
) -> io::Result<Option<LaunchEnd>> {
    let mut stdout = OutputStart::new(child.take_stdout())?;
    let mut stderr = OutputStart::new(child.take_stderr())?;
    loop {
        // Keep reading what is not needed too, so that a talkative program
        // does not block on a full pipe and look like one that hangs.
        stdout.read_available();
        stderr.read_available();
        if let Some(status) = child.wait_if_exited_and_tree_drained()? {
            stdout.read_available();
            stderr.read_available();
            return Ok(Some(LaunchEnd {
                status,
                stdout: stdout.bytes,
                stderr: stderr.bytes,
            }));
        }
        if cancellation::received_signal().is_some() || Instant::now() >= deadline {
            child.stop(cancellation::TERMINATE_SIGNAL)?;
            cancellation::check()?;
            return Ok(None);
        }
        thread::sleep(WAIT_POLL);
    }
}

/// Collects the first bytes of a child's output stream from a supervision loop,
/// without a reader thread that a leftover writer could block.
struct OutputStart<P> {
    pipe: Option<P>,
    bytes: Vec<u8>,
}

#[cfg(unix)]
trait OutputPipe: Read + std::os::fd::AsRawFd {}
#[cfg(unix)]
impl<P: Read + std::os::fd::AsRawFd> OutputPipe for P {}
#[cfg(not(unix))]
trait OutputPipe: Read {}
#[cfg(not(unix))]
impl<P: Read> OutputPipe for P {}

impl<P: OutputPipe> OutputStart<P> {
    fn new(pipe: Option<P>) -> io::Result<Self> {
        #[cfg(unix)]
        if let Some(pipe) = &pipe {
            cancellation::set_nonblocking(pipe)?;
        }
        Ok(Self {
            // Without nonblocking reads, closing the pipe is the only choice
            // that cannot hang.
            pipe: pipe.filter(|_| cfg!(unix)),
            bytes: Vec::new(),
        })
    }

    fn read_available(&mut self) {
        let mut buffer = [0_u8; 8192];
        // Bounded, so that endless output cannot outrun the caller's deadline.
        for _ in 0..64 {
            let Some(pipe) = &mut self.pipe else { return };
            match pipe.read(&mut buffer) {
                Ok(count) if count > 0 => {
                    let missing = start_failure::OUTPUT_LIMIT - self.bytes.len();
                    self.bytes.extend_from_slice(&buffer[..count.min(missing)]);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Ok(_) | Err(_) => self.pipe = None,
            }
        }
    }
}

#[cfg(unix)]
fn refused_launch(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn refused_launch(_error: &io::Error) -> bool {
    false
}

#[cfg(unix)]
fn killed(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt as _;

    status.signal() == Some(libc::SIGKILL)
}

#[cfg(not(unix))]
fn killed(_status: std::process::ExitStatus) -> bool {
    false
}

/// Runs a bounded command in a new process group without leaving the caller's
/// session, so terminal-scoped credentials remain visible.
pub(crate) fn run_in_current_session(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> io::Result<Output> {
    let mut command = Command::new(program);
    command.args(args);
    run_command_with_isolation(command, Some(timeout), TimedIsolation::ParentSession, true)
}

fn run_env_clear(
    program: &Path,
    cwd: &Path,
    args: &[OsString],
    env: &BTreeMap<OsString, OsString>,
    timeout: Duration,
) -> io::Result<Output> {
    if !program.is_absolute() || !cwd.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "environment-cleared commands require absolute program and working-directory paths",
        ));
    }

    let mut command = Command::new(program);
    command.current_dir(cwd).args(args).env_clear().envs(env);
    run_command_with_isolation(
        command,
        Some(timeout),
        TimedIsolation::DetachedSession,
        true,
    )
}

fn run_command(command: Command, timeout: Option<Duration>) -> io::Result<Output> {
    run_command_with_isolation(command, timeout, TimedIsolation::DetachedSession, true)
}

fn run_command_with_isolation(
    mut command: Command,
    timeout: Option<Duration>,
    isolation: TimedIsolation,
    attribute_descendants: bool,
) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    cancellation::check()?;
    if timeout.is_none() {
        return if attribute_descendants {
            cancellation::output(command, None)
        } else {
            cancellation::output_without_attribution(command, None)
        }
        .map(convert_output);
    }
    let isolation = match timeout {
        Some(_) => match isolation {
            TimedIsolation::DetachedSession => Isolation::DetachedSession,
            TimedIsolation::ParentSession => Isolation::ParentSession,
        },
        // Unbounded commands historically inherited the foreground session and
        // process group. Keep that TTY/sudo behavior while retaining the exact
        // child PID for signal forwarding and reaping.
        None => Isolation::ExactChild,
    };
    let mut child = cancellation::spawn_owned(&mut command, isolation, attribute_descendants)?;
    // Drain both pipes while the child runs. Waiting for exit first can
    // deadlock once either pipe fills: the producer blocks on write while the
    // parent waits for a status that the blocked producer cannot reach.
    let stdout = child
        .take_stdout()
        .expect("piped child stdout must be available");
    let stderr = child
        .take_stderr()
        .expect("piped child stderr must be available");
    let (stdout_reader, stderr_reader) = cancellation::spawn_output_readers(
        &mut child,
        Box::new(move || read_pipe(stdout)),
        Box::new(move || read_pipe(stderr)),
    )?;
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let mut leader_exited = false;
    let mut timed_out = false;
    let mut interrupted = false;
    let status = loop {
        if cancellation::received_signal().is_some() {
            interrupted = true;
            break Some(child.stop(cancellation::TERMINATE_SIGNAL)?);
        }
        let output_drained = stdout_reader.is_finished() && stderr_reader.is_finished();
        if output_drained {
            if let Some(status) = child.wait_if_exited_and_tree_drained()? {
                break Some(status);
            }
        } else if !leader_exited {
            leader_exited = child.exited()?;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            // Version probes are intentionally best-effort. Send SIGTERM
            // first so the complete owned boundary can run cleanup handlers,
            // then escalate to SIGKILL within the shared bounded grace.
            timed_out = true;
            break Some(child.stop(cancellation::TERMINATE_SIGNAL)?);
        }
        thread::sleep(WAIT_POLL);
    };
    let (stdout, stderr) = if interrupted || timed_out {
        let drain_deadline = Instant::now() + STOPPED_OUTPUT_DRAIN_GRACE;
        while !(stdout_reader.is_finished() && stderr_reader.is_finished())
            && Instant::now() < drain_deadline
        {
            thread::sleep(WAIT_POLL);
        }
        let stdout = if stdout_reader.is_finished() {
            join_pipe_reader(stdout_reader, "stdout")
        } else {
            cancellation::unfinished_output_reader("stdout")
        };
        let stderr = if stderr_reader.is_finished() {
            join_pipe_reader(stderr_reader, "stderr")
        } else {
            cancellation::unfinished_output_reader("stderr")
        };
        (stdout?, stderr?)
    } else {
        let stdout = join_pipe_reader(stdout_reader, "stdout");
        let stderr = join_pipe_reader(stderr_reader, "stderr");
        (stdout?, stderr?)
    };
    if interrupted || cancellation::received_signal().is_some() {
        return Err(io::Error::other("interrupted by signal"));
    }
    let status = status.expect("normal completion retains child status");
    Ok(Output {
        success: status.success(),
        timed_out,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

fn read_pipe(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn join_pipe_reader(
    reader: thread::JoinHandle<io::Result<Vec<u8>>>,
    stream: &str,
) -> io::Result<Vec<u8>> {
    cancellation::join_output_reader(reader, stream)
}

fn convert_output(output: std::process::Output) -> Output {
    Output {
        success: output.status.success(),
        timed_out: false,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn parse_package_versions(pkg_mgr: &str, output: &str) -> BTreeMap<String, String> {
    let mut versions = BTreeMap::new();
    for line in output.lines() {
        let parsed = match pkg_mgr {
            "brew" | "pacman" => parse_space_version_line(line),
            "apt" => parse_apt_version_line(line),
            "dnf" => parse_tab_version_line(line),
            _ => None,
        };
        if let Some((name, version)) = parsed {
            versions.insert(name.to_owned(), version.to_owned());
        }
    }
    versions
}

fn parse_apt_version_line(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.splitn(3, '\t');
    let status = fields.next()?;
    let name = fields.next()?;
    let version = fields.next()?;
    (apt_status_installed(status) && !name.is_empty() && !version.is_empty())
        .then_some((name, version))
}

fn apt_status_installed(status: &str) -> bool {
    let mut fields = status.split_whitespace();
    fields.next().is_some()
        && fields.next() == Some("ok")
        && fields.next() == Some("installed")
        && fields.next().is_none()
}

fn parse_space_version_line(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.split_whitespace();
    let name = fields.next()?;
    let version = fields.next()?;
    Some((name, version))
}

fn parse_tab_version_line(line: &str) -> Option<(&str, &str)> {
    line.split_once('\t')
        .filter(|(name, version)| !name.is_empty() && !version.is_empty())
}

fn command_exists(command: &str) -> bool {
    command_path(command).is_some()
}

fn command_path(command: &str) -> Option<PathBuf> {
    if command.is_empty() {
        return None;
    }
    if command.contains('/') {
        return is_executable(Path::new(command)).then(|| PathBuf::from(command));
    }

    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(command))
        .find(|path| is_executable(path))
}

/// Whether `path` is an executable regular file, the test every command
/// lookup here applies.
pub(crate) fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() == 0 {
        // A zero-byte executable is crash data-loss damage, not a command:
        // it would silently succeed doing nothing.
        return false;
    }

    #[cfg(unix)]
    {
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        path.extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "exe" | "cmd" | "bat"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::path::Path;
    #[cfg(unix)]
    use std::process::Command;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use super::{
        Output, Process, Runner, command_path, dep_exists_with_versions, dep_version,
        detect_package_manager, package_installed, package_version, package_versions,
        verified_version,
    };

    #[derive(Debug, Default)]
    struct FakeRunner {
        commands: BTreeSet<String>,
        outputs: BTreeMap<(String, Vec<String>), Output>,
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl FakeRunner {
        fn with_command(mut self, command: &str) -> Self {
            self.commands.insert(command.to_owned());
            self
        }

        fn with_output<const N: usize>(
            mut self,
            program: &str,
            args: [&str; N],
            success: bool,
            stdout: &str,
            stderr: &str,
        ) -> Self {
            self.outputs.insert(
                (
                    program.to_owned(),
                    args.into_iter().map(str::to_owned).collect(),
                ),
                Output {
                    success,
                    timed_out: false,
                    stdout: stdout.to_owned(),
                    stderr: stderr.to_owned(),
                },
            );
            self
        }

        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Runner for FakeRunner {
        fn exists(&self, command: &str) -> bool {
            self.commands.contains(command)
        }

        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout: Option<Duration>,
        ) -> io::Result<Output> {
            self.calls.lock().unwrap().push((
                program.to_owned(),
                args.iter().copied().map(str::to_owned).collect(),
            ));
            self.outputs
                .get(&(
                    program.to_owned(),
                    args.iter().copied().map(str::to_owned).collect(),
                ))
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing fake command"))
        }
    }

    #[test]
    fn environment_cleared_execution_fails_closed_for_runners_without_support() {
        let error = FakeRunner::default()
            .run_env_clear(
                Path::new("/absolute/program"),
                Path::new("/absolute/workdir"),
                &[],
                &BTreeMap::new(),
                Duration::from_secs(1),
            )
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("environment-cleared"));
    }

    #[test]
    fn process_environment_cleared_execution_keeps_only_explicit_and_boundary_environment() {
        let program = command_path("env").expect("test host must provide env");
        let cwd = crate::test_support::temp_dir("shdeps-process-clean-env");
        let environment =
            BTreeMap::from([(OsString::from("SHDEPS_EXPLICIT"), OsString::from("present"))]);

        let output = Process
            .run_env_clear(&program, &cwd, &[], &environment, Duration::from_secs(2))
            .unwrap();

        assert!(output.success, "{}", output.stderr);
        let lines = output.stdout.lines().collect::<Vec<_>>();
        assert!(lines.contains(&"SHDEPS_EXPLICIT=present"));
        assert!(lines.iter().any(|line| {
            line.strip_prefix("SHDEPS_INTERNAL_PROCESS_BOUNDARIES=")
                .is_some_and(|value| !value.is_empty())
        }));
        assert_eq!(
            lines.len(),
            2,
            "clean execution may add only the private ownership marker"
        );
    }

    #[test]
    fn process_environment_cleared_execution_uses_requested_working_directory() {
        let program = command_path("pwd").expect("test host must provide pwd");
        // macOS commonly spells temporary paths through `/var`, while a
        // process with no inherited `PWD` reports the physical `/private/var`
        // path. Canonicalize the fixture so the assertion checks the requested
        // directory rather than an OS path alias.
        let cwd =
            fs::canonicalize(crate::test_support::temp_dir("shdeps-process-clean-cwd")).unwrap();

        let output = Process
            .run_env_clear(
                &program,
                &cwd,
                &[],
                &BTreeMap::new(),
                Duration::from_secs(2),
            )
            .unwrap();

        assert!(output.success, "{}", output.stderr);
        assert_eq!(Path::new(output.stdout.trim()), cwd);
    }

    #[test]
    fn process_environment_cleared_execution_drains_large_stdout_and_stderr() {
        let program = command_path("sh").expect("test host must provide sh");
        let cwd = crate::test_support::temp_dir("shdeps-process-large-output");
        let stdout_chunk = "a".repeat(1024);
        let stderr_chunk = "b".repeat(1024);
        let script = format!(
            "i=0; while [ \"$i\" -lt 2048 ]; do \
             printf '%s' '{stdout_chunk}'; \
             printf '%s' '{stderr_chunk}' >&2; \
             i=$((i + 1)); done"
        );

        let output = Process
            .run_env_clear(
                &program,
                &cwd,
                &[OsString::from("-c"), OsString::from(script)],
                &BTreeMap::new(),
                Duration::from_secs(10),
            )
            .unwrap();

        assert!(
            output.success,
            "large producer timed out: {}",
            output.stderr
        );
        assert!(!output.timed_out);
        assert_eq!(output.stdout.len(), 2 * 1024 * 1024);
        assert_eq!(output.stderr.len(), 2 * 1024 * 1024);
        assert!(output.stdout.bytes().all(|byte| byte == b'a'));
        assert!(output.stderr.bytes().all(|byte| byte == b'b'));
    }

    #[test]
    fn process_environment_cleared_execution_rejects_relative_paths() {
        let cwd = crate::test_support::temp_dir("shdeps-process-clean-relative");
        let environment = BTreeMap::<OsString, OsString>::new();

        let relative_program = Process
            .run_env_clear(
                Path::new("env"),
                &cwd,
                &[],
                &environment,
                Duration::from_secs(1),
            )
            .unwrap_err();
        let relative_cwd = Process
            .run_env_clear(
                Path::new("/absolute/program"),
                Path::new("relative/workdir"),
                &[],
                &environment,
                Duration::from_secs(1),
            )
            .unwrap_err();

        assert_eq!(relative_program.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(relative_cwd.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn detect_package_manager_bounds_uname_with_timeout() {
        // Container/VM environments with broken syscall emulation can
        // hang `uname` indefinitely. The detector must pass a finite
        // timeout to its only blocking probe so the warm path cannot
        // wedge on a misbehaving environment.
        use std::sync::Mutex;
        struct RecordingRunner {
            timeouts: Mutex<Vec<Option<Duration>>>,
        }
        impl Runner for RecordingRunner {
            fn exists(&self, command: &str) -> bool {
                command == "brew"
            }
            fn run(
                &self,
                _program: &str,
                _args: &[&str],
                timeout: Option<Duration>,
            ) -> io::Result<Output> {
                self.timeouts.lock().unwrap().push(timeout);
                Ok(Output {
                    success: true,
                    timed_out: false,
                    stdout: "Linux\n".to_owned(),
                    stderr: String::new(),
                })
            }
        }
        let runner = RecordingRunner {
            timeouts: Mutex::new(Vec::new()),
        };
        let _ = detect_package_manager(&runner);
        let observed = runner.timeouts.lock().unwrap().clone();
        assert!(
            observed
                .iter()
                .all(|timeout| timeout.is_some_and(|duration| duration > Duration::ZERO)),
            "uname probes must be passed a positive timeout: {observed:?}"
        );
    }

    #[test]
    fn detects_package_manager_in_bash_order() {
        let runner = FakeRunner::default()
            .with_command("brew")
            .with_command("apt-get")
            .with_output("uname", ["-s"], true, "Darwin\n", "");
        assert_eq!(detect_package_manager(&runner), "brew");

        let runner = FakeRunner::default()
            .with_command("brew")
            .with_command("apt-get")
            .with_output("uname", ["-s"], true, "Linux\n", "");
        assert_eq!(detect_package_manager(&runner), "apt");
    }

    #[test]
    fn dependency_exists_prefers_command_before_package_probe() {
        let runner = FakeRunner::default().with_command("bat").with_output(
            "dpkg-query",
            ["-W", "-f=${Status}\n", "bat"],
            false,
            "",
            "missing",
        );

        assert!(dep_exists_with_versions(
            &runner,
            "bat",
            "bat",
            "apt",
            &BTreeMap::new()
        ));
    }

    #[test]
    fn dependency_exists_supports_git_subcommand_probe() {
        let runner = FakeRunner::default().with_output(
            "git",
            ["foo", "--version"],
            true,
            "git-foo 1.2.3",
            "",
        );

        assert!(dep_exists_with_versions(
            &runner,
            "git-foo",
            "",
            "",
            &BTreeMap::new()
        ));
    }

    #[test]
    fn package_installed_preserves_bash_manager_coverage() {
        let runner = FakeRunner::default()
            .with_output(
                "dpkg-query",
                ["-W", "-f=${Status}\n", "font"],
                true,
                "install ok installed\n",
                "",
            )
            .with_output(
                "dpkg-query",
                ["-W", "-f=${Status}\n", "held"],
                true,
                "hold ok installed\n",
                "",
            )
            .with_output("rpm", ["-q", "font"], true, "font-1.0", "")
            .with_output("apk", ["info", "-e", "font"], true, "font", "");

        assert!(package_installed(&runner, "font", "apt"));
        assert!(package_installed(&runner, "held", "apt"));
        assert!(package_installed(&runner, "font", "zypper"));
        assert!(package_installed(&runner, "font", "apk"));
    }

    #[test]
    fn package_installed_rejects_apt_residual_config_state() {
        let runner = FakeRunner::default().with_output(
            "dpkg-query",
            ["-W", "-f=${Status}\n", "font"],
            true,
            "deinstall ok config-files\n",
            "",
        );

        assert!(!package_installed(&runner, "font", "apt"));
    }

    #[test]
    fn package_installed_uses_small_brew_version_probe() {
        let runner = FakeRunner::default().with_output(
            "brew",
            ["list", "--versions", "bash-completion@2"],
            true,
            "bash-completion@2 2.17.0\n",
            "",
        );

        assert!(package_installed(&runner, "bash-completion@2", "brew"));
    }

    #[test]
    fn package_installed_uses_bounded_probe_timeout() {
        let runner = TimeoutRecordingRunner::default();

        assert!(package_installed(&runner, "font", "apt"));

        assert_eq!(
            runner.timeouts(),
            vec![Some(super::PACKAGE_PROBE_TIMEOUT)],
            "package ownership probes must not run unbounded"
        );
    }

    #[test]
    fn package_versions_parse_manager_batch_outputs() {
        let runner = FakeRunner::default()
            .with_output(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                true,
                "install ok installed\tbat\t1.2.3-1\n\
                 hold ok installed\theld\t4.0\n\
                 deinstall ok config-files\tremoved\t2.0\n\
                 install ok installed\tfd-find\t8.7.0\n",
                "",
            )
            .with_output(
                "brew",
                ["list", "--formula", "--versions"],
                true,
                "fzf 0.62.0 0.61.3\nripgrep 14.1.1\n",
                "",
            );

        let apt = package_versions(&runner, "apt");
        assert_eq!(apt.get("bat").map(String::as_str), Some("1.2.3-1"));
        assert_eq!(apt.get("fd-find").map(String::as_str), Some("8.7.0"));
        assert_eq!(apt.get("held").map(String::as_str), Some("4.0"));
        assert!(!apt.contains_key("removed"));

        let brew = package_versions(&runner, "brew");
        assert_eq!(brew.get("fzf").map(String::as_str), Some("0.62.0"));
        assert_eq!(brew.get("ripgrep").map(String::as_str), Some("14.1.1"));
    }

    #[test]
    fn package_version_uses_one_targeted_manager_query() {
        let runner = FakeRunner::default()
            .with_output(
                "dpkg-query",
                [
                    "-W",
                    "-f=${Status}\t${Package}\t${Version}\n",
                    "font-package",
                ],
                true,
                "install ok installed\tfont-package\t9.8.7\n",
                "",
            )
            .with_output(
                "rpm",
                ["-q", "--qf", "%{NAME}\t%{VERSION}\n", "font-package"],
                true,
                "font-package\t9.8.7\n",
                "",
            )
            .with_output(
                "pacman",
                ["-Q", "font-package"],
                true,
                "font-package 9.8.7\n",
                "",
            )
            .with_output(
                "brew",
                ["list", "--versions", "font-package"],
                true,
                "font-package 9.8.7\n",
                "",
            );

        for manager in ["apt", "dnf", "pacman", "brew"] {
            assert_eq!(
                package_version(&runner, "font-package", manager).as_deref(),
                Some("9.8.7")
            );
        }
        assert_eq!(runner.calls().len(), 4);
    }

    #[test]
    fn package_versions_keep_brew_stdout_when_snapshot_reports_cask_error() {
        let runner = FakeRunner::default().with_output(
            "brew",
            ["list", "--formula", "--versions"],
            false,
            "fzf 0.62.0\nripgrep 14.1.1\n",
            "Error: Refusing to load cask example from untrusted tap.\n",
        );

        let brew = package_versions(&runner, "brew");

        assert_eq!(brew.get("fzf").map(String::as_str), Some("0.62.0"));
        assert_eq!(brew.get("ripgrep").map(String::as_str), Some("14.1.1"));
    }

    #[test]
    fn package_versions_uses_bounded_probe_timeout() {
        let runner = TimeoutRecordingRunner::default();

        let versions = package_versions(&runner, "apt");

        assert_eq!(versions.get("tool").map(String::as_str), Some("1.0"));
        assert_eq!(
            runner.timeouts(),
            vec![Some(super::PACKAGE_PROBE_TIMEOUT)],
            "batch package snapshots must not run unbounded"
        );
    }

    #[test]
    fn package_versions_stay_empty_for_unparsed_managers() {
        let runner = FakeRunner::default().with_output(
            "apk",
            ["info", "-vv"],
            true,
            "tool-1.2.3 description\n",
            "",
        );

        assert!(package_versions(&runner, "apk").is_empty());
        assert!(package_versions(&runner, "").is_empty());
    }

    #[test]
    fn dep_version_merges_stderr_and_accepts_nonzero_output() {
        let runner = FakeRunner::default().with_output(
            "ssh",
            ["--version"],
            false,
            "",
            "OpenSSH_10.2p1, LibreSSL 3.3.6\n",
        );

        assert_eq!(dep_version(&runner, "ssh").as_deref(), Some("10.2p1"));
    }

    #[test]
    fn dep_version_uses_restic_version_subcommand() {
        let runner = FakeRunner::default().with_output(
            "restic",
            ["version"],
            true,
            "restic 0.20.0 compiled with go1.27.4 on linux/amd64\n",
            "",
        );

        assert_eq!(dep_version(&runner, "restic").as_deref(), Some("0.20.0"));
        assert_eq!(
            runner.calls(),
            [("restic".to_owned(), vec!["version".to_owned()])]
        );
    }

    #[test]
    fn verified_version_probes_owned_restic_path_by_basename() {
        let command = "/managed/bin/restic";
        let runner = FakeRunner::default().with_output(
            command,
            ["version"],
            true,
            "restic 0.20.0 compiled with go1.27.4 on linux/amd64\n",
            "",
        );

        assert_eq!(
            verified_version(&runner, Path::new(command)).as_deref(),
            Some("0.20.0")
        );
        assert_eq!(
            runner.calls(),
            [(command.to_owned(), vec!["version".to_owned()])]
        );
    }

    #[test]
    fn dep_version_does_not_try_a_version_subcommand_for_other_basenames() {
        let command = "/managed/restic/wrapped-restic";
        let runner = FakeRunner::default().with_output(
            command,
            ["version"],
            true,
            "wrapped-restic 0.20.0\n",
            "",
        );

        assert_eq!(dep_version(&runner, command), None);
        assert_eq!(
            runner.calls(),
            [
                (command.to_owned(), vec!["--version".to_owned()]),
                (command.to_owned(), vec!["-V".to_owned()]),
            ]
        );
    }

    #[test]
    fn dep_version_stops_after_first_dotted_version() {
        let runner = FakeRunner::default()
            .with_output("tool", ["--version"], true, "tool 1.2.3\n", "")
            .with_output("tool", ["-V"], true, "tool 9.9.9\n", "");

        assert_eq!(dep_version(&runner, "tool").as_deref(), Some("1.2.3"));
        assert_eq!(
            runner.calls(),
            vec![("tool".to_owned(), vec!["--version".to_owned()])],
            "a definitive first probe must not launch the fallback process"
        );
    }

    #[test]
    fn dep_version_keeps_fallback_probe_for_integer_only_output() {
        let runner = FakeRunner::default()
            .with_output("tool", ["--version"], true, "tool version 12\n", "")
            .with_output("tool", ["-V"], true, "tool 1.2.3\n", "");

        assert_eq!(dep_version(&runner, "tool").as_deref(), Some("1.2.3"));
        assert_eq!(runner.calls().len(), 2);
    }

    #[test]
    fn dep_version_does_not_mistake_fallback_punctuation_for_dotted_version() {
        let runner = FakeRunner::default()
            .with_output("tool", ["--version"], true, "tool version 12-beta.1\n", "")
            .with_output("tool", ["-V"], true, "tool 1.2.3\n", "");

        assert_eq!(dep_version(&runner, "tool").as_deref(), Some("1.2.3"));
        assert_eq!(runner.calls().len(), 2);
    }

    #[test]
    fn dep_version_skips_dynamic_loader_output() {
        let runner = FakeRunner::default().with_output(
            "bad",
            ["--version"],
            false,
            "",
            "bad: /lib64/libc.so.6: version `GLIBC_2.39' not found\n",
        );

        assert_eq!(dep_version(&runner, "bad"), None);
    }

    #[cfg(unix)]
    #[test]
    fn timed_run_kills_grandchildren_that_keep_pipes_open() {
        let dir = crate::test_support::temp_dir("shdeps-timed-run-pipe-grandchild");
        let finished = dir.join("grandchild-finished");
        let output = super::run(
            "sh",
            &[
                "-c",
                "(sleep 60; : >\"$1\") & printf ready; wait",
                "sh",
                finished.to_str().unwrap(),
            ],
            Some(Duration::from_millis(100)),
        )
        .unwrap();

        assert!(output.timed_out);
        // The grandchild writes its marker only after outliving its 60s
        // sleep. Its absence once the run returns proves cleanup killed it
        // instead of joining it, without a load-sensitive elapsed bound.
        assert!(
            !finished.exists(),
            "timeout cleanup waited for a pipe-holding grandchild"
        );
    }

    #[cfg(unix)]
    #[test]
    fn current_session_timed_run_kills_pipe_holding_grandchild_after_leader_exits() {
        let dir = crate::test_support::temp_dir("shdeps-current-session-pipe-grandchild");
        let finished = dir.join("grandchild-finished");
        let output = super::run_in_current_session(
            "sh",
            &[
                "-c",
                "(sleep 60; : >\"$1\") & printf ready; exit 1",
                "sh",
                finished.to_str().unwrap(),
            ],
            Duration::from_millis(100),
        )
        .unwrap();

        assert!(output.timed_out);
        assert!(!output.success);
        assert_eq!(output.stdout, "ready");
        // As above: the marker exists only if the grandchild outlived its
        // 60s sleep, so its absence proves a kill rather than a join.
        assert!(
            !finished.exists(),
            "timeout cleanup joined a pipe-holding grandchild"
        );
    }

    // A descendant without a readable boundary marker still holds the
    // lifetime lease and stays in the leader's process group: its environment
    // may read empty (permanently via `env -i`; transiently for any
    // descendant inside `execve`) or simply lack the marker. Leader exit must
    // attribute it through that topology and kill it at the deadline instead
    // of failing the completion proof with an open-lease error.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn current_session_timed_run_kills_markerless_group_members() {
        for (environment, published) in [("", ""), ("KEEP=1", "KEEP=1 ")] {
            // The leader exits only once the grandchild's final environment
            // is published, so the leader-exit observation always meets the
            // markerless row.
            let script = r#"env -i $1 sleep 30 & pid=$!
while [ "$(tr '\000' ' ' < "/proc/$pid/environ")" != "$2" ]; do :; done
printf %s "$pid"; exit 1"#;
            let output = super::run_in_current_session(
                "sh",
                &["-c", script, "sh", environment, published],
                Duration::from_secs(1),
            )
            .unwrap_or_else(|error| panic!("environment {environment:?}: {error}"));

            assert!(output.timed_out, "environment {environment:?}: {output:?}");
            assert!(!output.success);
            let grandchild = output.stdout.parse::<u32>().unwrap();
            let state = std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                .ok()
                .and_then(|stat| {
                    stat.rsplit_once(") ")
                        .and_then(|(_, rest)| rest.chars().next())
                });
            assert!(
                matches!(state, None | Some('Z' | 'X')),
                "environment {environment:?}: the markerless grandchild must not survive \
                 cleanup: state={state:?}"
            );
        }
    }

    /// A fetch from a remote behind a stand-in for `ssh`, whose shell code is
    /// `transport`. It gets the folder of the test as `$dir`.
    #[cfg(unix)]
    fn fetch_through(name: &str, transport: &str) -> (std::path::PathBuf, Output, Duration) {
        let dir = crate::test_support::temp_dir(name);
        let path = dir.display();
        let script = dir.join("ssh");
        std::fs::write(
            &script,
            format!("dir='{path}'\necho $$ >\"$dir/pid\"\n{transport}\n"),
        )
        .unwrap();
        let git = |args: &[&str]| {
            let output = super::run("git", args, Some(Duration::from_secs(60))).unwrap();
            assert!(output.success, "git {args:?}: {output:?}");
        };
        let (source, work) = (format!("{path}/source"), format!("{path}/work"));
        git(&["init", "--quiet", "-b", "main", &source]);
        // Bytes that do not get smaller when Git packs them.
        let mut state = 1_u32;
        let noise: Vec<u8> = std::iter::repeat_with(|| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        // Not every system tells of a smaller file before it is complete.
        .take(800_000)
        .collect();
        std::fs::write(dir.join("source/large"), noise).unwrap();
        git(&["-C", &source, "add", "large"]);
        let who = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
        git(&[
            &["-C", &source][..],
            &who,
            &["commit", "--quiet", "-m", "one"],
        ]
        .concat());
        git(&["init", "--quiet", "-b", "main", &work]);
        let url = format!("ssh://example.invalid{source}");
        git(&["-C", &work, "remote", "add", "origin", &url]);
        let ssh = format!("/bin/sh '{}'", script.display());
        git(&["-C", &work, "config", "core.sshCommand", &ssh]);
        git(&["-C", &work, "config", "ssh.variant", "ssh"]);
        let started = Instant::now();
        let output = Process
            .run_transfer(&["-C", &work, "fetch", "--quiet"], Duration::from_secs(2))
            .unwrap();
        (dir, output, started.elapsed())
    }

    #[cfg(unix)]
    fn runs(pid_file: &Path) -> bool {
        let pid = std::fs::read_to_string(pid_file).unwrap();
        let state = state_of(pid.trim());
        // One that has ended can wait to be collected (`Z`).
        !matches!(state, None | Some(b'Z' | b'X'))
    }

    /// The signal that ends a helper has been sent when the command returns, but
    /// on a busy machine it can take a moment.
    #[cfg(unix)]
    fn assert_ended(pid_file: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while runs(pid_file) {
            assert!(Instant::now() < deadline, "the connection still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The letter that `ps` shows, which not every Linux has installed.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn state_of(pid: &str) -> Option<u8> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(") ")?.1.bytes().next()
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    fn state_of(pid: &str) -> Option<u8> {
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        output.stdout.trim_ascii().first().copied()
    }

    #[test]
    #[cfg(unix)]
    fn a_transfer_that_stands_still_is_stopped_with_its_connection() {
        let (dir, output, took) = fetch_through("transfer-still", "exec sleep 300");
        assert!(output.timed_out && !output.success, "{output:?}");
        assert!(took >= Duration::from_secs(2));
        assert_ended(&dir.join("pid"));
    }

    #[test]
    #[cfg(unix)]
    fn a_connection_that_ignores_the_request_to_end_is_stopped_all_the_same() {
        let (dir, output, took) = fetch_through(
            "transfer-stubborn",
            "trap '' TERM HUP; while :; do sleep 0.1; done",
        );
        assert!(output.timed_out, "{output:?}");
        assert!(took < Duration::from_secs(30), "waited for {took:?}");
        assert_ended(&dir.join("pid"));
    }

    #[test]
    #[cfg(unix)]
    fn a_slow_transfer_takes_longer_than_the_limit_and_finishes() {
        let (dir, output, took) = fetch_through(
            "transfer-slow",
            "for command; do :; done\n\
             sh -c \"$command\" | while count=$(dd bs=60000 count=1 2>/dev/null | tee /dev/fd/3 | wc -c)\n\
             [ \"$count\" -gt 0 ]; do sleep 0.2; done 3>&1",
        );
        assert!(output.success && !output.timed_out, "{output:?}");
        assert!(took > Duration::from_secs(2), "too fast to prove anything");
        let work = dir.join("work");
        let fetched = ["-C", work.to_str().unwrap(), "rev-parse", "origin/main"];
        assert!(super::run("git", &fetched, None).unwrap().success);
    }

    #[test]
    #[cfg(unix)]
    fn a_connection_gets_time_to_tidy_up_even_when_it_was_suspended() {
        for (name, suspend) in [
            ("transfer-tidy", ""),
            ("transfer-tidy-job", "kill -STOP $$"),
        ] {
            let (dir, output, _) = fetch_through(
                name,
                &format!(
                    "trap 'sleep 0.3; echo >\"$dir/tidied\"; exit' TERM\n\
                     {suspend}\n\
                     while :; do sleep 0.1; done"
                ),
            );
            assert!(output.timed_out, "{output:?}");
            assert!(dir.join("tidied").exists(), "{name}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn stopping_a_transfer_on_a_terminal_is_no_interruption_by_the_user() {
        const MARK: &str = "SHDEPS_TEST_TRANSFER_ON_A_TERMINAL";
        if std::env::var_os(MARK).is_none() {
            crate::test_support::run_on_a_terminal(
                "process::tests::stopping_a_transfer_on_a_terminal_is_no_interruption_by_the_user",
                MARK,
            );
            return;
        }
        assert!(super::controlling_terminal());
        let _signals = crate::cancellation::Signals::install().unwrap();
        let (_, output, _) = fetch_through("transfer-terminal", "exec sleep 300");
        assert!(output.timed_out, "{output:?}");
        // The other tools of the run still get their turn.
        crate::cancellation::check().unwrap();
        assert!(super::run("true", &[], None).unwrap().success);
    }

    #[test]
    #[cfg(unix)]
    fn a_question_on_the_terminal_keeps_a_transfer() {
        const MARK: &str = "SHDEPS_TEST_QUESTION_ON_A_TERMINAL";
        if std::env::var_os(MARK).is_none() {
            crate::test_support::run_on_a_terminal(
                "process::tests::a_question_on_the_terminal_keeps_a_transfer",
                MARK,
            );
            return;
        }
        let (_, output, took) = fetch_through(
            "transfer-question",
            "exec 9</dev/tty\nsleep 5\nexec 9<&-\nexit 7",
        );
        assert!(!output.timed_out, "ended after {took:?} during a question");
        assert!(took >= Duration::from_secs(5));
    }

    #[test]
    #[cfg(unix)]
    fn a_connection_that_nobody_knows_does_not_hide_why_a_transfer_was_stopped() {
        const MARK: &str = "SHDEPS_TEST_TRANSFER_BESIDE_ANOTHER";
        if std::env::var_os(MARK).is_none() {
            crate::test_support::run_signal_boundary_subprocess(
                "process::tests::a_connection_that_nobody_knows_does_not_hide_why_a_transfer_was_stopped",
                MARK,
            );
            return;
        }
        let _signals = crate::cancellation::Signals::install().unwrap();
        // With two commands at work, a process without the mark of either could
        // be of each. `ssh` loses it when it writes its title over it.
        let mut other = crate::cancellation::spawn_owned(
            Command::new("sleep").arg("60"),
            crate::cancellation::Isolation::ExactChild,
            true,
        )
        .unwrap();
        let (dir, output, _) = fetch_through(
            "transfer-stranger",
            "python3 -c 'import os, sys\n\
             if os.fork(): os._exit(0)\n\
             os.setsid()\n\
             open(sys.argv[1], \"w\").write(str(os.getpid()))\n\
             os.closerange(3, 1024)\n\
             os.execve(\"/bin/sleep\", [\"sleep\", \"60\"], {})' \"$dir/shared\"\n\
             while [ ! -s \"$dir/shared\" ]; do sleep 0.05; done\n\
             exec sleep 300",
        );
        let survived = runs(&dir.join("shared"));
        let went_on = !other.exited().unwrap_or(false);
        let pid = std::fs::read_to_string(dir.join("shared")).unwrap();
        // SAFETY: this signals the process that the test started.
        unsafe { libc::kill(pid.parse().unwrap(), libc::SIGKILL) };
        let _ = other.stop(libc::SIGKILL);
        assert!(output.timed_out, "{output:?}");
        assert_ended(&dir.join("pid"));
        assert!(survived, "the shared connection was stopped too");
        assert!(went_on, "the other command was stopped");
    }

    #[test]
    #[cfg(unix)]
    fn stopping_a_transfer_leaves_a_connection_that_others_share() {
        // With `ControlMaster auto` the first `ssh` starts a process in the
        // background, over which other transfers run too. It can keep the
        // error output that it began with, but no other file.
        let (dir, output, _) = fetch_through(
            "transfer-shared",
            "python3 -c 'import os, sys, time\n\
             os.closerange(3, 1024)\n\
             if os.fork(): os._exit(0)\n\
             os.setsid()\n\
             null = os.open(os.devnull, os.O_RDWR)\n\
             for fd in range(2): os.dup2(null, fd)\n\
             open(sys.argv[1], \"w\").write(str(os.getpid()))\n\
             time.sleep(60)' \"$dir/shared\"\n\
             while [ ! -s \"$dir/shared\" ]; do sleep 0.05; done\n\
             exec sleep 300",
        );
        assert!(output.timed_out, "{output:?}");
        assert_ended(&dir.join("pid"));
        let shared = dir.join("shared");
        let survived = runs(&shared);
        let pid = std::fs::read_to_string(&shared).unwrap().parse().unwrap();
        // SAFETY: this signals the process that the test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(survived, "the shared connection was stopped too");
    }

    #[test]
    fn timed_run_waits_for_silent_descendant_completion() {
        let dir = crate::test_support::temp_dir("timed-silent-descendant");
        let done = dir.join("done");
        let output = super::run(
            "sh",
            &[
                "-c",
                "(sleep 1; printf done >\"$1\") </dev/null >/dev/null 2>&1 & exit 0",
                "sh",
                done.to_str().unwrap(),
            ],
            Some(Duration::from_secs(10)),
        )
        .unwrap();
        assert!(output.success);
        assert!(
            done.exists(),
            "timed command returned before its silent descendant completed"
        );
    }

    #[test]
    fn timed_run_stops_silent_descendant_at_deadline() {
        let output = super::run(
            "sh",
            &["-c", "sleep 300 </dev/null >/dev/null 2>&1 & exit 0"],
            Some(Duration::from_millis(100)),
        )
        .unwrap();
        assert!(
            output.timed_out,
            "silent descendant escaped timeout: {output:?}"
        );
    }

    #[test]
    fn timed_run_reports_fast_success_with_captured_output() {
        let output = super::run(
            "sh",
            &["-c", "printf out; printf err >&2"],
            Some(Duration::from_secs(10)),
        )
        .unwrap();

        assert!(output.success);
        assert!(!output.timed_out);
        assert_eq!(output.stdout, "out");
        assert_eq!(output.stderr, "err");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn launch_waits_for_a_program_that_is_still_open_for_writing() {
        // Linux refuses to run a native file while any process can write it.
        // A shell script has no such rule, so copy a real program.
        let program = crate::test_support::temp_dir("launch-busy").join("sh");
        std::fs::copy("/bin/sh", &program).unwrap();
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&program)
            .unwrap();
        // The limit passes while the file is busy: no answer about the host.
        assert_eq!(
            super::launch(&program, &["-c", "kill -KILL $$"], Duration::ZERO).unwrap(),
            super::Launch::Allowed
        );
        let released = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(writer);
        });
        let long = Duration::from_secs(60);
        for (script, expected) in [
            ("exit 0", super::Launch::Allowed),
            ("kill -KILL $$", super::Launch::Refused),
        ] {
            assert_eq!(
                super::launch(&program, &["-c", script], long).unwrap(),
                expected,
                "{script}"
            );
        }
        released.join().unwrap();
    }

    #[test]
    fn only_a_clear_answer_of_santa_counts() {
        use super::Verdict::{Allows, Refuses, Silent};

        let dir = crate::test_support::temp_dir("santa-answer");
        let tool = dir.join("santactl");
        let program = Path::new("/some where/new tool");
        let long = Duration::from_secs(60);
        for (script, expected) in [
            ("echo 'Blocked (Unknown)'", Refuses),
            ("echo 'Blocklist'", Refuses),
            ("echo 'Allowed by rule'", Allows),
            ("echo 'Allowlist'", Allows),
            ("echo 'Not blocked'", Silent),
            ("echo 'Unknown'", Silent),
            ("echo 'Analyzing'", Silent),
            ("echo", Silent),
            ("exit 1", Silent),
            // The question is about this file, whatever its name.
            (
                "[ \"$*\" = 'fileinfo --key Expected Decision /some where/new tool' ] && [ $# = 4 ] && echo Blocked",
                Refuses,
            ),
        ] {
            crate::test_support::write_executable(&tool, format!("#!/bin/sh\n{script}\n"));
            assert_eq!(
                super::santa_verdict(&tool, program, long),
                expected,
                "{script}"
            );
        }
        assert_eq!(
            super::santa_verdict(&dir.join("missing"), program, long),
            Silent
        );
        // The limit is what ends this one: its answer would come later.
        crate::test_support::write_executable(&tool, "#!/bin/sh\nsleep 5\necho Blocked\n");
        assert_eq!(
            super::santa_verdict(&tool, program, Duration::from_millis(50)),
            Silent
        );
    }

    #[test]
    fn launch_reports_a_refusal_only_when_the_host_kills_the_program() {
        let sh = Path::new("/bin/sh");
        let long = Duration::from_secs(60);
        for (script, expected) in [
            ("kill -KILL $$", super::Launch::Refused),
            ("exit 0", super::Launch::Allowed),
            ("exit 137", super::Launch::Allowed),
            ("kill -ABRT $$", super::Launch::Allowed),
            ("kill -TERM $$", super::Launch::Allowed),
        ] {
            assert_eq!(
                super::launch(sh, &["-c", script], long).unwrap(),
                expected,
                "{script}"
            );
        }
        // Our own limit ends this one, so the host did not refuse it.
        assert_eq!(
            super::launch(sh, &["-c", "exec sleep 60"], Duration::ZERO).unwrap(),
            super::Launch::Allowed
        );
        assert_eq!(
            super::launch(Path::new("/nonexistent/tool"), &[], long).unwrap(),
            super::Launch::Allowed
        );
        let error = std::io::Error::from_raw_os_error;
        assert!(super::refused_launch(&error(libc::EPERM)));
        assert!(!super::refused_launch(&error(libc::EACCES)));
    }

    const LONG: Duration = Duration::from_secs(60);

    /// Returns why `program` cannot start, or `None` when it did.
    fn launch_failure(program: &Path) -> Option<String> {
        match super::launch(program, &["--version"], LONG).unwrap() {
            super::Launch::Allowed => None,
            super::Launch::Impossible(failure) => Some(failure.reason),
            super::Launch::Refused => panic!("{} was refused", program.display()),
        }
    }

    #[test]
    #[cfg(unix)]
    fn launch_reports_a_file_that_the_kernel_cannot_execute() {
        let dir = crate::test_support::temp_dir("launch-impossible");
        let foreign = [b"\x7fELF".as_slice(), &[0; 256]].concat();
        for (name, content, mode, expected) in [
            (
                "no-interpreter",
                b"#!/nonexistent/python3 -I\n".as_slice(),
                0o755,
                Some("it needs /nonexistent/python3, which is missing here"),
            ),
            // A shell must not get to read a program for another system.
            (
                "foreign",
                &foreign,
                0o755,
                Some("wrong architecture or file format"),
            ),
            (
                "not-executable",
                b"#!/bin/sh\n",
                0o644,
                Some("executing it is not allowed"),
            ),
            // Shells run a script without a first line for the kernel.
            ("plain-script", b"exit 0\n", 0o755, None),
            ("empty", b"", 0o755, None),
            // The interpreter starts, and reports what it is missing.
            (
                "env-script",
                b"#!/usr/bin/env nonexistent-python3\n",
                0o755,
                None,
            ),
            (
                "own-message",
                b"#!/bin/sh\necho \"$0: error while loading shared libraries: x\" >&2; exit 127\n",
                0o755,
                None,
            ),
        ] {
            let program = dir.join(name);
            std::fs::write(&program, content).unwrap();
            std::fs::set_permissions(&program, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .unwrap();
            let failure = launch_failure(&program);
            match expected {
                Some(part) => assert!(
                    failure.as_ref().is_some_and(|reason| reason.contains(part)),
                    "{name}: {failure:?}"
                ),
                None => assert_eq!(failure, None, "{name}"),
            }
        }
    }

    /// Runs the C compiler that also links these tests.
    #[cfg(unix)]
    fn compile(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("cc")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("the linker of the Rust toolchain is `cc`");
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn launch_reports_a_missing_library_but_not_that_of_another_program() {
        let dir = crate::test_support::temp_dir("launch-library");
        std::fs::write(dir.join("lib.c"), "int answer(void) { return 0; }\n").unwrap();
        std::fs::write(
            dir.join("tool.c"),
            "int answer(void);\nint main(void) { return answer(); }\n",
        )
        .unwrap();
        let library = dir.join("libshdepstest.so");
        let name = library.to_str().unwrap();
        // An absolute name makes the program find it exactly here.
        let naming = if cfg!(target_os = "macos") {
            format!("-Wl,-install_name,{name}")
        } else {
            format!("-Wl,-soname,{name}")
        };
        compile(&dir, &["-shared", "-fPIC", &naming, "-o", name, "lib.c"]);
        compile(&dir, &["-o", "tool", "tool.c", name]);
        let tool = dir.join("tool");
        assert_eq!(launch_failure(&tool), None);

        // A library that lacks what the program needs from it.
        std::fs::remove_file(&library).unwrap();
        std::fs::write(dir.join("other.c"), "int other(void) { return 0; }\n").unwrap();
        compile(&dir, &["-shared", "-fPIC", &naming, "-o", name, "other.c"]);
        let reason = launch_failure(&tool).expect("the function is gone");
        assert!(reason.contains("answer"), "{reason}");

        std::fs::remove_file(&library).unwrap();
        let reason = launch_failure(&tool).expect("the library is gone");
        assert!(reason.contains("libshdepstest.so"), "{reason}");
        assert!(!reason.contains("needed by"), "{reason}");
        // The wrapper itself starts, and passes on the exit status.
        let wrapper = dir.join("wrapper");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\n'{}'\nexit $?\n", tool.display()),
        )
        .unwrap();
        std::fs::set_permissions(
            &wrapper,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(launch_failure(&wrapper), None);
    }

    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn launch_reports_a_library_that_is_too_old() {
        // The same check that fails for a C library older than the program's.
        let dir = crate::test_support::temp_dir("launch-old-library");
        std::fs::write(dir.join("lib.c"), "int answer(void) { return 0; }\n").unwrap();
        std::fs::write(
            dir.join("tool.c"),
            "int answer(void);\nint main(void) { return answer(); }\n",
        )
        .unwrap();
        let library = dir.join("libshdepstest.so");
        let name = library.to_str().unwrap();
        let build = |version: &str| {
            std::fs::write(
                dir.join("versions"),
                format!("{version} {{ global: answer; }};\n"),
            )
            .unwrap();
            let soname = format!("-Wl,-soname,{name}");
            compile(
                &dir,
                &[
                    "-shared",
                    "-fPIC",
                    &soname,
                    "-Wl,--version-script,versions",
                    "-o",
                    name,
                    "lib.c",
                ],
            );
        };
        build("TEST_2");
        compile(&dir, &["-o", "tool", "tool.c", name]);
        let tool = dir.join("tool");
        assert_eq!(launch_failure(&tool), None);

        std::fs::remove_file(&library).unwrap();
        build("TEST_1");

        assert_eq!(
            launch_failure(&tool),
            Some(format!("{name}: version `TEST_2' not found"))
        );
    }

    #[test]
    #[cfg(unix)]
    fn launch_drains_output_and_passes_the_environment() {
        let status = |script: &str| {
            let deadline = std::time::Instant::now() + LONG;
            let child = super::spawn_launch(Path::new("/bin/sh"), &["-c", script], deadline);
            let end = super::watch_launch(child.unwrap(), deadline)
                .unwrap()
                .expect("the program ends by itself");
            assert!(end.stdout.is_empty());
            (end.status, end.stderr)
        };
        // Far more than a pipe holds.
        let (exit, stderr) = status(
            "i=0; while [ $i -lt 4000 ]; do \
             echo 0123456789012345678901234567890123456789012345678901234567890123; \
             i=$((i + 1)); done >&2; exit 3",
        );
        assert_eq!(exit.code(), Some(3));
        assert_eq!(stderr.len(), crate::start_failure::OUTPUT_LIMIT);
        assert!(stderr.starts_with(b"0123456789"));

        let (exit, stderr) = status("printf '%s' \"$PATH\" >&2");
        assert!(exit.success());
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            std::env::var("PATH").unwrap()
        );
        // The marker by which a supervisor finds what the program leaves behind.
        let (_, stderr) = status(&format!(
            "printf '%s' \"${}\" >&2",
            crate::cancellation::BOUNDARY_ENV
        ));
        assert!(!stderr.is_empty());
    }

    #[test]
    fn timed_run_preserves_nonzero_exit_without_timeout_flag() {
        let output = super::run("sh", &["-c", "exit 3"], Some(Duration::from_secs(10))).unwrap();

        assert!(!output.success);
        assert!(!output.timed_out);
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn untimed_run_captures_output_without_timeout_flag() {
        let output = super::run("sh", &["-c", "printf out; printf err >&2; exit 3"], None).unwrap();

        assert!(!output.success);
        assert!(!output.timed_out);
        assert_eq!(output.stdout, "out");
        assert_eq!(output.stderr, "err");
    }

    #[test]
    fn timed_run_marks_timeout_and_kills_slow_child() {
        let started = std::time::Instant::now();
        let output =
            super::run("sh", &["-c", "sleep 30"], Some(Duration::from_millis(100))).unwrap();

        assert!(output.timed_out);
        assert!(!output.success);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a sleeping child must be reaped near the deadline, not after 30s"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timed_run_sigkills_child_that_ignores_sigterm() {
        let started = std::time::Instant::now();
        let output = super::run(
            "sh",
            &["-c", "trap '' TERM; sleep 30"],
            Some(Duration::from_millis(100)),
        )
        .unwrap();

        assert!(output.timed_out);
        assert!(!output.success);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "SIGTERM-ignoring child must still be reaped via SIGKILL"
        );
    }

    #[test]
    fn timed_run_preserves_partial_output_on_timeout() {
        let output = super::run(
            "sh",
            &["-c", "printf partial; sleep 30"],
            Some(Duration::from_millis(100)),
        )
        .unwrap();

        assert!(output.timed_out);
        assert!(!output.success);
        assert_eq!(output.stdout, "partial");
    }

    #[test]
    fn timed_run_completes_many_fast_probes_without_hang() {
        // Loose liveness smoke for the wait loop: twenty trivial probes must
        // finish in seconds, not minutes. This guards against a stuck or
        // spin-waiting reaper, not against millisecond regressions (see the
        // poll-interval assertion below for that).
        let started = std::time::Instant::now();
        for _ in 0..20 {
            let output = super::run("sh", &["-c", "true"], Some(Duration::from_secs(10))).unwrap();
            assert!(output.success);
            assert!(!output.timed_out);
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "twenty fast probes took too long; the wait loop may be stuck"
        );
    }

    #[test]
    fn wait_poll_interval_stays_at_most_one_millisecond() {
        // Perf regression guard: the wait-loop poll interval is the per-spawn
        // latency floor for every timed subprocess. A 10ms interval silently
        // added ~10ms of dead wait to each of the hundreds of fast probes on
        // warm runs. Assert on the interval itself rather than wall-clock
        // timing so the test is deterministic on loaded CI machines.
        assert!(
            super::WAIT_POLL <= Duration::from_millis(1),
            "WAIT_POLL regressed to {:?}; warm runs pay this per timed spawn",
            super::WAIT_POLL
        );
    }

    #[derive(Debug, Default)]
    struct TimeoutRecordingRunner {
        timeouts: std::sync::Mutex<Vec<Option<Duration>>>,
    }

    impl TimeoutRecordingRunner {
        fn timeouts(&self) -> Vec<Option<Duration>> {
            self.timeouts.lock().unwrap().clone()
        }
    }

    impl Runner for TimeoutRecordingRunner {
        fn exists(&self, _command: &str) -> bool {
            false
        }

        fn run(
            &self,
            program: &str,
            args: &[&str],
            timeout: Option<Duration>,
        ) -> io::Result<Output> {
            self.timeouts.lock().unwrap().push(timeout);
            let stdout = if program == "dpkg-query" && args.get(1) == Some(&"-f=${Status}\n") {
                "install ok installed\n"
            } else if program == "dpkg-query" {
                "install ok installed\ttool\t1.0\n"
            } else {
                ""
            };
            Ok(Output {
                success: true,
                timed_out: false,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            })
        }
    }
}
