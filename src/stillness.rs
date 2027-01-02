//! Ends a Git transfer that stands still, and never one that is only slow.
//!
//! A remote can accept a connection and then say nothing more, and Git waits
//! for it forever. A plain deadline cannot tell that from a large clone over a
//! bad line. So this looks at the processes of the command now and then. Any of
//! these counts as a sign that it gets on:
//!
//! - a process of Git took in or passed on data. Only those of Git count: `ssh`
//!   also reads the answers to its keepalives, which arrive from a server whose
//!   Git hangs;
//! - its processes calculate, as while Git resolves the deltas of a large pack;
//! - one of them asks the user something on the terminal.
//!
//! The limit is a number of looks in a row without a sign, not a time on the
//! clock: a job that the user stopped, or a computer that slept, must not find
//! its time used up. Where the processes cannot be read there is no limit.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::cancellation::command_processes;

/// Looks in a row without a sign that end a transfer.
const LOOKS: u32 = 60;
/// Memory that a process of Git has to gain to count as having received data.
const MEMORY_SIGN: u64 = 64 * 1024;
/// Calculating for a shorter time than this between two looks says nothing: a
/// waiting Git wakes up twenty times a second.
const LEAST_WORK: Duration = Duration::from_millis(20);

/// What one process has done so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Work {
    git: bool,
    /// Bytes that it read and wrote.
    bytes: u64,
    /// Its memory, because the system does not count every byte: what comes
    /// from a connection is missing on macOS, and on Linux what Git's helper
    /// for https receives. Git keeps a large file, and the list of branches, in
    /// memory until they are complete.
    memory: u64,
    cpu: Duration,
}

/// Watches one command; see the module's documentation.
#[derive(Debug)]
pub(crate) struct Stillness {
    every: Duration,
    next: Instant,
    /// Whether the command can ask the user something.
    asks: bool,
    still: u32,
    work: BTreeMap<u32, Work>,
    over: bool,
}

impl Stillness {
    /// A watch that ends a command after `patience` without a sign. `asks` says
    /// that it shares the terminal of shdeps.
    pub(crate) fn new(patience: Duration, asks: bool) -> Self {
        let every = patience / LOOKS;
        Stillness {
            every,
            next: Instant::now() + every,
            asks,
            still: 0,
            work: BTreeMap::new(),
            over: false,
        }
    }

    /// Whether the command that `leader` belongs to stands still. Cheap to ask
    /// again and again: it looks at the processes only when a look is due.
    pub(crate) fn ends(&mut self, leader: u32) -> bool {
        if !self.over && Instant::now() >= self.next {
            if let Some(processes) = command_processes(leader) {
                let asked = self.asks && processes.iter().any(|(pid, _)| asks_user(*pid));
                let work = processes
                    .into_iter()
                    .filter_map(|(pid, git)| Some((pid, work_of(pid, git)?)))
                    .collect();
                self.note(work, asked);
            }
            self.next = Instant::now() + self.every;
        }
        self.over
    }

    /// Whether [`Self::ends`] has said so. A command that ended by itself
    /// before that was in time.
    #[cfg(test)]
    pub(crate) fn ended(&self) -> bool {
        self.over
    }

    /// Take in what one look found.
    fn note(&mut self, work: BTreeMap<u32, Work>, asked: bool) {
        // Without any process of Git there is nothing to judge by.
        if !work.values().any(|work| work.git) {
            return;
        }
        let first = self.work.is_empty();
        let sign = asked || self.moved(&work);
        for (pid, mut now) in work {
            if let Some(before) = self.work.get(&pid).filter(|_| !sign) {
                now.memory = before.memory;
            }
            self.work.insert(pid, now);
        }
        if sign {
            self.still = 0;
        } else if !first {
            self.still += 1;
            self.over = self.still >= LOOKS;
        }
    }

    /// Whether `now` shows a sign against the look before. A process that is
    /// new, or has ended, is none.
    fn moved(&self, now: &BTreeMap<u32, Work>) -> bool {
        let known = || {
            now.iter()
                .filter_map(|(pid, now)| Some((self.work.get(pid)?, now)))
        };
        let received = known().any(|(before, now)| {
            now.git && (now.bytes > before.bytes || now.memory > before.memory + MEMORY_SIGN)
        });
        let worked: Duration = known()
            .map(|(before, now)| now.cpu.saturating_sub(before.cpu))
            .sum();
        received || worked >= self.every / 20 + LEAST_WORK
    }
}

/// What `pid` has done so far, `None` when it cannot be read.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn work_of(pid: u32, git: bool) -> Option<Work> {
    let io = std::fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    let count = |key: &str| -> Option<u64> {
        let line = io.lines().find_map(|line| line.strip_prefix(key))?;
        line.trim().parse().ok()
    };
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name before the last `)` can hold anything. Of the fields after it,
    // the 12th and 13th are the time in the program and in the kernel.
    let mut ticks = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .skip(11)
        .map(str::parse::<u64>);
    let ticks = ticks.next()?.ok()? + ticks.next()?.ok()?;
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf takes a constant and no pointers.
    let system = |name| u64::try_from(unsafe { libc::sysconf(name) }).ok();
    let per_second = system(libc::_SC_CLK_TCK)?;
    Some(Work {
        git,
        bytes: count("rchar:")? + count("wchar:")?,
        memory: pages * system(libc::_SC_PAGESIZE)?,
        cpu: Duration::from_millis(ticks * 1000 / per_second.max(1)),
    })
}

/// What `pid` has done so far, `None` when it cannot be read.
///
/// macOS counts the bytes that a process writes to files, where Git puts most
/// of what it receives, but not those that it reads from a connection.
#[cfg(target_os = "macos")]
// The `libc` crate refers to another crate for the unit of these times, which
// is not worth one more dependency.
#[allow(deprecated)]
fn work_of(pid: u32, git: bool) -> Option<Work> {
    // SAFETY: both calls only fill the zeroed structures they are handed.
    let (usage, base) = unsafe {
        let mut usage: libc::rusage_info_v4 = std::mem::zeroed();
        let mut base: libc::mach_timebase_info = std::mem::zeroed();
        let read = libc::proc_pid_rusage(
            libc::c_int::try_from(pid).ok()?,
            libc::RUSAGE_INFO_V4,
            std::ptr::addr_of_mut!(usage).cast(),
        );
        if read != 0 || libc::mach_timebase_info(&mut base) != 0 {
            return None;
        }
        (usage, base)
    };
    let ticks = u128::from(usage.ri_user_time) + u128::from(usage.ri_system_time);
    let nanoseconds = ticks * u128::from(base.numer) / u128::from(base.denom.max(1));
    Some(Work {
        git,
        bytes: usage.ri_logical_writes,
        memory: usage.ri_phys_footprint,
        cpu: Duration::from_nanos(u64::try_from(nanoseconds).ok()?),
    })
}

/// Unknown elsewhere, so that no transfer is ended there.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn work_of(_pid: u32, _git: bool) -> Option<Work> {
    None
}

const TERMINAL: &[u8] = b"/dev/tty";

/// Whether `pid` asks the user something on the terminal.
///
/// SSH, its helper for security keys, and Git open `/dev/tty` for a question
/// and close it after the answer. A process can also have inherited it, which
/// says nothing: as one of its standard streams, or under a number under which
/// shdeps itself has it open. Nothing tells that a security key waits for a touch,
/// but the key itself gives up long before a transfer is ended.
fn asks_user(pid: u32) -> bool {
    open_terminals(pid)
        .into_iter()
        .any(|fd| fd > 2 && !open_terminals(std::process::id()).contains(&fd))
}

/// The numbers under which `pid` has `/dev/tty` open.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_terminals(pid: u32) -> Vec<i32> {
    use std::os::unix::ffi::OsStrExt as _;

    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            std::fs::read_link(entry.path())
                .is_ok_and(|target| target.as_os_str().as_bytes() == TERMINAL)
        })
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

/// The numbers under which `pid` has `/dev/tty` open.
#[cfg(target_os = "macos")]
fn open_terminals(pid: u32) -> Vec<i32> {
    // Stable parts of `sys/proc_info.h` that libc does not have: the flavor and
    // the size of `vnode_fdinfowithpath`, which ends with the path.
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
    const PATH_BYTES: usize = 1024;
    const INFO_BYTES: usize = 24 + 152 + PATH_BYTES;

    let Ok(pid) = libc::c_int::try_from(pid) else {
        return Vec::new();
    };
    let size = std::mem::size_of::<libc::proc_fdinfo>();
    // SAFETY: proc_fdinfo is plain data, for which zeros are valid.
    let mut fds: Vec<libc::proc_fdinfo> = vec![unsafe { std::mem::zeroed() }; 1024];
    // SAFETY: the buffer has the size that is passed with it.
    let filled = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            (fds.len() * size) as libc::c_int,
        )
    };
    fds.truncate(usize::try_from(filled).unwrap_or(0) / size);
    fds.into_iter()
        .map(|fd| fd.proc_fd)
        .filter(|fd| {
            let mut info = [0u8; INFO_BYTES];
            // SAFETY: the buffer has the size that is passed with it.
            let filled = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    *fd,
                    PROC_PIDFDVNODEPATHINFO,
                    info.as_mut_ptr().cast(),
                    INFO_BYTES as libc::c_int,
                )
            };
            let path = &info[INFO_BYTES - PATH_BYTES..];
            filled == INFO_BYTES as libc::c_int
                && path.split(|byte| *byte == 0).next() == Some(TERMINAL)
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn open_terminals(_pid: u32) -> Vec<i32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancellation::{Isolation, OwnedChild, spawn_owned};
    use std::io::{PipeWriter, Write as _};
    use std::path::Path;
    use std::process::{Command, Stdio};

    const GIT: u32 = 10;
    const SSH: u32 = 11;

    fn watch() -> Stillness {
        Stillness::new(Duration::from_secs(600), true)
    }

    fn git(bytes: u64, memory: u64, cpu_ms: u64) -> Work {
        Work {
            git: true,
            bytes,
            memory,
            cpu: Duration::from_millis(cpu_ms),
        }
    }

    fn ssh(bytes: u64) -> Work {
        Work {
            git: false,
            ..git(bytes, 0, 0)
        }
    }

    /// The look that ends the transfer, within `looks`; `at` gives what look
    /// number N finds.
    fn ended_at(looks: u64, at: impl Fn(u64) -> Vec<(u32, Work)>) -> Option<u64> {
        let mut watch = watch();
        (0..looks).find(|look| {
            watch.note(at(*look).into_iter().collect(), false);
            watch.ended()
        })
    }

    #[test]
    fn a_silent_remote_ends_after_sixty_looks_without_a_sign() {
        // The first look only says where the command starts from.
        assert_eq!(ended_at(100, |_| vec![(GIT, git(500, 0, 3))]), Some(60));
    }

    #[test]
    fn answers_to_the_keepalives_of_ssh_are_no_sign() {
        let looks = |look| vec![(GIT, git(500, 0, 0)), (SSH, ssh(28 * look))];
        assert_eq!(ended_at(100, looks), Some(60));
    }

    #[test]
    fn a_waiting_git_that_wakes_up_again_and_again_is_no_sign() {
        // Measured: below 1 ms in a second, and a look comes every ten.
        assert_eq!(
            ended_at(100, |look| vec![(GIT, git(500, 0, 10 * look))]),
            Some(60)
        );
    }

    #[test]
    fn the_slowest_line_never_ends_a_transfer() {
        // One packet just before the time is up, again and again.
        let looks = |look: u64| vec![(GIT, git(look / 59, 0, 0))];
        assert_eq!(ended_at(1000, looks), None);
    }

    #[test]
    fn calculating_without_any_data_never_ends_a_transfer() {
        assert_eq!(
            ended_at(1000, |look| vec![(GIT, git(500, 0, 600 * look))]),
            None
        );
    }

    #[test]
    fn a_file_that_grows_in_memory_is_a_sign_beside_a_larger_process_that_ended() {
        let looks = |look: u64| {
            let mut found = vec![(GIT, git(500, 2048 * look, 0))];
            if look < 5 {
                found.push((SSH, git(0, 40 * 1024 * 1024, 0)));
            }
            found
        };
        assert_eq!(ended_at(1000, looks), None);
    }

    #[test]
    fn a_question_to_the_user_has_no_limit_and_the_count_starts_again_after_it() {
        let mut watch = watch();
        let look = || BTreeMap::from([(GIT, git(500, 0, 0))]);
        for asked in [false, true, false] {
            for _ in 0..59 {
                watch.note(look(), asked);
                assert!(!watch.ended());
            }
        }
        watch.note(look(), false);
        assert!(watch.ended());
    }

    #[test]
    fn without_a_readable_process_of_git_there_is_no_limit() {
        assert_eq!(ended_at(1000, |_| vec![(SSH, ssh(0))]), None);
        assert_eq!(ended_at(1000, |_| Vec::new()), None);
    }

    #[test]
    fn one_look_after_a_long_pause_counts_once() {
        // Ctrl-Z, or a computer that slept: the clock went on.
        let mut watch = Stillness::new(Duration::from_secs(600), false);
        watch.next = Instant::now();
        assert!(!watch.ends(std::process::id()));
        assert!(watch.next > Instant::now() + Duration::from_secs(5));
        assert!(!watch.ends(std::process::id()));
        assert_eq!(watch.still, 0);
    }

    /// Start shell code that reads what is written to the returned pipe. Started
    /// in another way, it would be a stranger to the tests beside this one, which
    /// look at all children of the process. It is ended with the test.
    fn start(code: &str, argument: &Path) -> (OwnedChild, PipeWriter) {
        let (input, writer) = std::io::pipe().expect("pipe");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", code]).arg(argument).stdin(input);
        let child = spawn_owned(&mut command, Isolation::DetachedSession, true).expect("sh");
        (child, writer)
    }

    fn wait_for(what: &str, mut found: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !found() {
            assert!(Instant::now() < deadline, "no sign of {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_kernel_tells_what_a_process_has_done() {
        let scope = crate::test_support::temp_dir("stillness-work");
        let code = "while read -r _; do i=0; while [ $i -lt 20000 ]; do i=$((i+1)); echo 123456789; done >\"$0\"; done";
        let (command, mut input) = start(code, &scope.join("file"));
        let pid = command.leader();
        wait_for("the process", || work_of(pid, true).is_some());
        let before = work_of(pid, true).expect("readable");
        input.write_all(b"go\n").expect("start it");
        wait_for("its bytes and its time", || {
            let now = work_of(pid, true).expect("readable");
            now.bytes >= before.bytes + 100_000 && now.cpu > before.cpu
        });
        assert!(
            work_of(pid, true).expect("readable").cpu < Duration::from_secs(20),
            "the unit of time is wrong"
        );
    }

    #[test]
    fn the_helpers_of_helpers_belong_to_a_command() {
        // As `git fetch` starts `git-remote-https`, and that one more. All end
        // with their input.
        let script = "sh -c 'sh -c \"read -r _; true\"; true'; true";
        let (command, _input) = start(script, Path::new("sh"));
        let leader = command.leader();
        wait_for("all three", || {
            command_processes(leader).is_some_and(|found| found.len() == 3)
        });
    }

    #[test]
    fn the_kernel_tells_when_a_process_keeps_more_in_memory() {
        let now = || work_of(std::process::id(), true).expect("readable").memory;
        // Other tests of this process can give memory back at the same time.
        wait_for("its memory", || {
            let before = now();
            let received = std::hint::black_box(vec![1_u8; 32 << 20]);
            let grew = now() > before + MEMORY_SIGN;
            drop(received);
            grew
        });
    }

    /// Run `script` in a session of its own with a terminal.
    fn on_terminal(script: &str) -> (crate::cancellation::OwnedChild, std::os::fd::OwnedFd) {
        let (master, slave) = crate::test_support::open_terminal();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdout(Stdio::null());
        let child = crate::cancellation::spawn_on_terminal(&mut command, slave).expect("sh");
        (child, master)
    }

    #[test]
    fn a_process_that_opened_the_terminal_asks_the_user() {
        // The shell reads the answer itself, like `ssh` does.
        let (asking, master) = on_terminal("exec 7</dev/tty; read -r _ <&7; exec 7<&-; sleep 60");
        let pid = asking.leader();
        wait_for("the question", || asks_user(pid));
        let mut master = std::fs::File::from(master);
        std::io::Write::write_all(&mut master, b"yes\n").expect("answer");
        wait_for("the end of the question", || !asks_user(pid));
    }

    #[test]
    fn standard_streams_from_the_terminal_ask_nothing() {
        let (child, _master) = on_terminal("exec </dev/tty 2>/dev/tty; sleep 60; true");
        let pid = child.leader();
        wait_for("its streams", || open_terminals(pid).contains(&0));
        assert!(!asks_user(pid));
    }
}
