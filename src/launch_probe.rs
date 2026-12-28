//! Checks that a new binary can start on this host before it replaces a
//! working one.
//!
//! Endpoint security can refuse to start a binary it has not seen until its
//! owner approves it. Publishing such a binary would take away a tool that
//! still works, so installers start the staged copy once and keep the old
//! version when the host refuses. Where approvals are by content hash rather
//! than path, approving the staged copy also covers the published one.
//!
//! The start also opens the dialog in which the user approves the binary. When
//! nobody watches the update, that dialog only interrupts somebody's work. So
//! an unattended run first asks the security software, where that can answer
//! without a start (see `Runner::verdict`), and starts nothing that it refuses.
//!
//! What it refuses is kept (see [`Record`]), so that every later run can ask
//! again without another download. Once the answer changes, the release is
//! downloaded, checked, and tried like any other. The kept program is only there
//! to ask about: nothing ever starts or installs it.
//!
//! A binary can also be unable to start at all: built for another system or for
//! a newer C library, or in need of a loader or library that is missing here
//! (see `start_failure`). Then the old version stays too, unless the program
//! that would be replaced fails in the same way. Then there is nothing to
//! protect, or something else makes both work, such as a launcher that sets the
//! library path. No launcher can help a program for another system, so a
//! different kind of failure does not count.
//!
//! Nothing else counts. A staged binary that starts and then fails, crashes,
//! or does not know the probe argument is installed as before.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::Result;
use crate::cancellation;
use crate::checksum;
use crate::process::{Launch, Runner, Verdict};
use crate::{stamp, state};

/// Security software may inspect a binary before its first start, so this is
/// longer than the ordinary version probe.
const TIMEOUT: Duration = Duration::from_secs(10);

/// How long unattended runs leave a release alone when nobody can tell without
/// a start whether it would work by now. Each attempt downloads the asset, and
/// may open an approval dialog on the user's screen.
const UNATTENDED_RETRY_SECS: u64 = 6 * 60 * 60;

/// Larger programs are not kept, since every run reads them into memory.
const MAX_PROGRAM_BYTES: u64 = 1 << 30;

/// Tells a release that a hook installs that the user asked for a
/// reinstallation, which skips this check. The public `SHDEPS_REINSTALL` is
/// not set for hooks, because it would also change what else they do.
pub(crate) const HOOK_REINSTALL_ENV: &str = "SHDEPS_HOOK_REINSTALL";

/// Why a new binary must not replace the working one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Obstacle {
    /// The host refused to start it, usually until its user approves it.
    Refused {
        /// SHA-256 of the refused executable, for its approval.
        sha256: String,
        /// How the user can approve it and what happens then.
        approval: Approval,
    },
    /// It can never start on this host.
    CannotStart {
        /// What failed, as one line for the user.
        reason: String,
    },
}

/// What is known about the approval of a refused program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// Nobody can be asked about it, so the user has to update again.
    Unnoticed,
    /// The next update learns of it by itself.
    Noticed,
    /// Likewise, and this run has opened the dialog for it.
    NoticedInDialog,
}

/// Starts `new` once and returns what speaks against installing it.
///
/// `old` is the program that it would replace, if there is one. `args` must be a
/// call that the tool is already expected to survive, such as the version probe
/// that shdeps runs on every release-managed command. A refused program is kept in
/// `record`, if there is one, and tried again if its approval has just arrived.
pub(crate) fn obstacle(
    runner: &impl Runner,
    new: &Path,
    old: Option<&Path>,
    args: &[&str],
    record: Option<&Record>,
) -> Result<Option<Obstacle>> {
    // Security software may take the file away together with the process.
    let program = fs::read(new)?;
    let ask_first = !runner.attended();
    let refuses = |program: &Path| ask_first && runner.verdict(program) == Verdict::Refuses;
    let launch = |program: &Path, refused: bool| {
        if refused {
            return Ok(Launch::Refused);
        }
        runner.launch(program, args, TIMEOUT)
    };
    let sha256 = checksum::sha256_hex(&program);
    let refused = refuses(new);
    let mut launched = launch(new, refused)?;
    let mut approval = Approval::Unnoticed;
    if let (Launch::Refused, Some(record)) = (&launched, record) {
        let said = if refused {
            Verdict::Refuses
        } else {
            runner.verdict(new)
        };
        let known = record.keep(new, said, &program, &sha256, runner);
        // A signal also ends a question, which is no answer to remember.
        cancellation::check()?;
        match known {
            Some(known) => approval = known,
            None => launched = launch(new, refuses(new))?,
        }
    }
    Ok(match launched {
        Launch::Allowed => None,
        Launch::Refused => Some(Obstacle::Refused { sha256, approval }),
        Launch::Impossible(failure) => match old {
            None => None,
            Some(old) => match launch(old, refuses(old))? {
                Launch::Impossible(same) if same.kind == failure.kind => None,
                _ => Some(Obstacle::CannotStart {
                    reason: failure.reason,
                }),
            },
        },
    })
}

/// Explains an obstacle and what the user can do about it. `retry` completes
/// "then ...".
pub(crate) fn detail(kept: &str, tag: &str, obstacle: &Obstacle, retry: &str) -> String {
    match obstacle {
        Obstacle::Refused {
            sha256,
            approval: Approval::Unnoticed,
        } => format!(
            "keeping {kept}; this system refused to start {tag}; \
             approve SHA-256 {sha256} in its security software, then {retry}"
        ),
        Obstacle::Refused {
            sha256,
            approval: Approval::Noticed,
        } => format!(
            "keeping {kept}; {tag} waits for your approval in Santa (SHA-256 {sha256}); \
             after that, the next update installs it by itself"
        ),
        Obstacle::Refused {
            sha256,
            approval: Approval::NoticedInDialog,
        } => format!(
            "keeping {kept}; {tag} waits: approve it in the Santa window (SHA-256 {sha256}); \
             the next update installs it by itself"
        ),
        Obstacle::CannotStart { reason } => {
            format!("keeping {kept}; {tag} cannot start on this system: {reason}")
        }
    }
}

/// What unattended runs remember of the last obstacle to a tool's release.
#[derive(Debug, Clone)]
pub struct Record {
    stamp: PathBuf,
    /// The refused program, which is never started. It is named like a stamp so
    /// that whatever removes a tool's stamps removes it too.
    program: PathBuf,
}

/// The lines of a record's stamp.
struct Remembered {
    tag: String,
    at: u64,
    obstacle: Obstacle,
}

impl Record {
    /// Returns the record of `name`, which need not exist.
    #[must_use]
    pub fn new(state_dir: &Path, name: &str) -> Self {
        Self {
            stamp: stamp::remote_path(state_dir, name, "refused"),
            program: stamp::remote_path(state_dir, name, "refused-program"),
        }
    }

    /// Returns an earlier obstacle to `tag` that an unattended run should not
    /// meet again yet. Attended runs always try again.
    pub(crate) fn recent(&self, tag: &str, now: u64, runner: &impl Runner) -> Option<Obstacle> {
        let remembered = self.read()?;
        if remembered.tag != tag || runner.attended() {
            return None;
        }
        let mut obstacle = remembered.obstacle;
        if let Obstacle::Refused { sha256, approval } = &mut obstacle {
            match self.ask(sha256, runner) {
                Verdict::Allows => return None,
                Verdict::Refuses => {
                    *approval = Approval::Noticed;
                    return Some(obstacle);
                }
                Verdict::Silent => {}
            }
        }
        // A record from the future means that the clock moved; try again.
        let age = now.checked_sub(remembered.at)?;
        (age < UNATTENDED_RETRY_SECS).then_some(obstacle)
    }

    /// Returns whether the program that waits here was approved, and drops the
    /// record then: one approval is a reason for one attempt, whatever becomes
    /// of it.
    pub(crate) fn take_approved(&self, runner: &impl Runner) -> bool {
        let approved = self.read().is_some_and(|remembered| {
            matches!(&remembered.obstacle, Obstacle::Refused { sha256, .. }
                if self.ask(sha256, runner) == Verdict::Allows)
        });
        if approved {
            self.forget();
        }
        approved
    }

    /// Asks about the kept program, if there is one and it still is the one with
    /// this digest.
    fn ask(&self, sha256: &str, runner: &impl Runner) -> Verdict {
        match state::read_private_bounded(&self.program, MAX_PROGRAM_BYTES) {
            Ok(program) if checksum::sha256_hex(&program) == sha256 => {
                runner.verdict(&self.program)
            }
            _ => Verdict::Silent,
        }
    }

    fn read(&self) -> Option<Remembered> {
        let content = fs::read_to_string(&self.stamp).ok()?;
        let mut lines = content.lines();
        let (tag, sha256, at) = (lines.next()?, lines.next()?, lines.next()?);
        Some(Remembered {
            tag: tag.to_owned(),
            at: at.parse().ok()?,
            obstacle: match lines.next() {
                Some(reason) => Obstacle::CannotStart {
                    reason: reason.to_owned(),
                },
                None => Obstacle::Refused {
                    sha256: sha256.to_owned(),
                    approval: Approval::Unnoticed,
                },
            },
        })
    }

    /// Keeps the refused `program`, whose file is `new`, if a later run can learn
    /// of its approval from it. `said` is the last answer about that file. Returns
    /// `None` when it is approved by now.
    fn keep(
        &self,
        new: &Path,
        said: Verdict,
        program: &[u8],
        sha256: &str,
        runner: &impl Runner,
    ) -> Option<Approval> {
        match said {
            Verdict::Allows => return None,
            Verdict::Silent => return Some(Approval::Unnoticed),
            Verdict::Refuses => {}
        }
        if program.len() as u64 > MAX_PROGRAM_BYTES
            || state::write_private(&self.program, program).is_err()
        {
            return Some(Approval::Unnoticed);
        }
        // The answer can depend on more than the content. A copy that is allowed
        // while the original still is not would send every run into the same
        // refusal.
        if self.ask(sha256, runner) == Verdict::Allows {
            return (runner.verdict(new) != Verdict::Allows).then_some(Approval::Unnoticed);
        }
        Some(if runner.attended() {
            Approval::NoticedInDialog
        } else {
            Approval::Noticed
        })
    }

    /// Remembers what a run met. Best effort: without a record the next run only
    /// tries again, while an error here would hide the obstacle.
    ///
    /// The fourth line, the reason of a [`Obstacle::CannotStart`], is newer than
    /// the others. Its second line holds a placeholder, which an older shdeps
    /// would show as the digest.
    pub(crate) fn remember(&self, tag: &str, obstacle: &Obstacle, now: u64) {
        let content = match obstacle {
            Obstacle::Refused { sha256, .. } => format!("{tag}\n{sha256}\n{now}\n"),
            Obstacle::CannotStart { reason } => format!("{tag}\n-\n{now}\n{reason}\n"),
        };
        let _ = state::write_atomic(&self.stamp, &content);
        if !matches!(
            obstacle,
            Obstacle::Refused {
                approval: Approval::Noticed | Approval::NoticedInDialog,
                ..
            }
        ) {
            let _ = fs::remove_file(&self.program);
        }
    }

    /// Drops the record once the newest release is installed. Best effort: what
    /// stays only names a tag that is no longer the newest.
    pub(crate) fn forget(&self) {
        for path in [&self.stamp, &self.program] {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;
    use std::time::Duration;

    use super::{Approval, Obstacle, Record, UNATTENDED_RETRY_SECS, detail, obstacle};
    use crate::process::{Launch, Output, Runner, Verdict};
    use crate::start_failure::{Kind, StartFailure};

    /// A host on which nothing starts, but whose security software can answer:
    /// one answer after the other, and the last one for good.
    struct Host {
        attended: bool,
        says: Vec<Verdict>,
        asked: std::cell::RefCell<Vec<Vec<u8>>>,
    }

    impl Host {
        fn new(says: Verdict) -> Self {
            Self {
                attended: false,
                says: vec![says],
                asked: std::cell::RefCell::default(),
            }
        }
    }

    impl Runner for Host {
        fn exists(&self, _command: &str) -> bool {
            false
        }

        fn run(&self, _: &str, _: &[&str], _: Option<Duration>) -> io::Result<Output> {
            unreachable!("a record never runs anything")
        }

        fn launch(&self, _: &Path, _: &[&str], _: Duration) -> io::Result<Launch> {
            unreachable!("a record never starts anything")
        }

        fn attended(&self) -> bool {
            self.attended
        }

        fn verdict(&self, program: &Path) -> Verdict {
            let mut asked = self.asked.borrow_mut();
            let answer = self.says[asked.len().min(self.says.len() - 1)];
            asked.push(std::fs::read(program).unwrap());
            answer
        }
    }

    const PROGRAM: &[u8] = b"\x7fnew program\0\xff";

    fn refused(approval: Approval) -> Obstacle {
        Obstacle::Refused {
            sha256: crate::checksum::sha256_hex(PROGRAM),
            approval,
        }
    }

    fn cannot_start() -> Obstacle {
        Obstacle::CannotStart {
            reason: "it needs /lib/ld.so, which is missing here".to_owned(),
        }
    }

    /// Lets `record` keep the refused program.
    fn keep(record: &Record, host: &Host) -> Option<Approval> {
        let new = crate::test_support::temp_dir("refused-original").join("new");
        std::fs::write(&new, PROGRAM).unwrap();
        let sha256 = crate::checksum::sha256_hex(PROGRAM);
        record.keep(&new, host.verdict(&new), PROGRAM, &sha256, host)
    }

    /// A record of `v2` from second 1000 with the program that was refused.
    fn waiting(name: &str) -> Record {
        let record = Record::new(&crate::test_support::temp_dir(name), "owner/tool");
        let approval = keep(&record, &Host::new(Verdict::Refuses));
        assert_eq!(approval, Some(Approval::Noticed));
        record.remember("v2", &refused(Approval::Noticed), 1_000);
        record
    }

    const LATER: u64 = 1_000 + 100 * UNATTENDED_RETRY_SECS;

    #[test]
    fn an_obstacle_nobody_can_ask_about_applies_to_the_same_tag_for_a_while_when_unattended() {
        let record = Record::new(&crate::test_support::temp_dir("refusal-record"), "tool");
        let unattended = Host::new(Verdict::Allows);
        assert_eq!(record.recent("v2", 1_000, &unattended), None);

        for recorded in [cannot_start(), refused(Approval::Unnoticed)] {
            // What an interrupted run left is no part of this record.
            std::fs::write(&record.program, PROGRAM).unwrap();
            record.remember("v2", &recorded, 1_000);
            assert_eq!(
                std::fs::read_to_string(&record.stamp)
                    .unwrap()
                    .lines()
                    .nth(1),
                Some(match &recorded {
                    Obstacle::Refused { sha256, .. } => sha256.as_str(),
                    Obstacle::CannotStart { .. } => "-",
                })
            );
            let last = 1_000 + UNATTENDED_RETRY_SECS - 1;
            let attended = Host {
                attended: true,
                ..Host::new(Verdict::Refuses)
            };
            for (tag, now, host, expected) in [
                ("v2", 1_000, &unattended, true),
                ("v2", last, &unattended, true),
                ("v2", last + 1, &unattended, false),
                ("v2", 999, &unattended, false),
                ("v3", 1_000, &unattended, false),
                ("v2", 1_000, &attended, false),
            ] {
                assert_eq!(
                    record.recent(tag, now, host),
                    expected.then(|| recorded.clone()),
                    "tag={tag} now={now} attended={}",
                    host.attended
                );
            }
            assert!(!record.take_approved(&unattended));
            assert!(record.stamp.exists() && !record.program.exists());
        }
        assert!(unattended.asked.borrow().is_empty(), "there is no program");
        // What releases before the fourth line wrote, and what they can read.
        let sha256 = crate::checksum::sha256_hex(PROGRAM);
        assert_eq!(
            std::fs::read_to_string(&record.stamp).unwrap(),
            format!("v2\n{sha256}\n1000\n")
        );

        std::fs::write(&record.stamp, "v2\n").unwrap();
        assert_eq!(record.recent("v2", 1_000, &unattended), None);
        record.forget();
        assert!(!record.stamp.exists());
        record.forget();
    }

    #[test]
    fn a_kept_program_waits_as_long_as_it_is_refused_and_no_longer() {
        let record = waiting("kept-program");
        let refusing = Host::new(Verdict::Refuses);
        for now in [1_000, LATER, 999] {
            let waits = Some(refused(Approval::Noticed));
            assert_eq!(record.recent("v2", now, &refusing), waits);
        }
        assert!(!record.take_approved(&refusing));
        assert_eq!(refusing.asked.take(), vec![PROGRAM; 4]);

        let allowing = Host::new(Verdict::Allows);
        assert_eq!(record.recent("v2", 1_001, &allowing), None);
        assert_eq!(allowing.asked.take(), vec![PROGRAM]);

        // Neither a newer release nor a user who watches needs the answer.
        assert_eq!(record.recent("v3", 1_001, &refusing), None);
        let attended = Host {
            attended: true,
            ..Host::new(Verdict::Refuses)
        };
        assert_eq!(record.recent("v2", 1_001, &attended), None);
        assert!(refusing.asked.take().is_empty() && attended.asked.take().is_empty());
    }

    #[test]
    fn an_approval_is_taken_once() {
        let record = waiting("kept-taken");
        let allowing = Host::new(Verdict::Allows);
        assert!(record.take_approved(&allowing));
        assert!(!record.stamp.exists() && !record.program.exists());
        assert!(!record.take_approved(&allowing));
        // The release is free to be tried whenever the next check is due.
        assert_eq!(record.recent("v2", 1_001, &allowing), None);
    }

    #[test]
    fn a_program_is_kept_while_the_copy_can_tell_of_its_approval() {
        use Verdict::{Allows, Refuses, Silent};

        // The answers about the original, the copy, and the original again.
        for (says, expected, written) in [
            (&[Refuses, Refuses][..], Some(Approval::Noticed), true),
            (&[Refuses, Silent], Some(Approval::Noticed), true),
            (&[Refuses, Allows, Refuses], Some(Approval::Unnoticed), true),
            (&[Refuses, Allows, Silent], Some(Approval::Unnoticed), true),
            // The user was faster than this run.
            (&[Refuses, Allows, Allows], None, true),
            (&[Allows], None, false),
            (&[Silent], Some(Approval::Unnoticed), false),
        ] {
            for attended in [false, true] {
                let host = Host {
                    attended,
                    says: says.to_vec(),
                    ..Host::new(Silent)
                };
                let dir = crate::test_support::temp_dir("kept-while");
                let record = Record::new(&dir, "tool");
                let expected = match expected {
                    Some(Approval::Noticed) if attended => Some(Approval::NoticedInDialog),
                    other => other,
                };
                assert_eq!(keep(&record, &host), expected, "{says:?}");
                assert_eq!(host.asked.take(), vec![PROGRAM; says.len()], "{says:?}");
                assert_eq!(record.program.exists(), written, "{says:?}");
                if let Some(approval) = expected {
                    record.remember("v2", &refused(approval), 1_000);
                    let kept = approval != Approval::Unnoticed;
                    assert_eq!(record.program.exists(), kept, "{says:?}");
                }
            }
        }
    }

    /// A host whose user approves the program right after its first start.
    #[derive(Default)]
    struct Approving {
        starts: std::cell::Cell<usize>,
    }

    impl Runner for Approving {
        fn exists(&self, _command: &str) -> bool {
            false
        }

        fn run(&self, _: &str, _: &[&str], _: Option<Duration>) -> io::Result<Output> {
            unreachable!("the probe only launches")
        }

        fn attended(&self) -> bool {
            true
        }

        fn verdict(&self, _: &Path) -> Verdict {
            Verdict::Allows
        }

        fn launch(&self, _: &Path, _: &[&str], _: Duration) -> io::Result<Launch> {
            self.starts.set(self.starts.get() + 1);
            Ok(match self.starts.get() {
                1 => Launch::Refused,
                _ => Launch::Allowed,
            })
        }
    }

    #[test]
    fn a_program_that_is_approved_during_the_check_is_tried_again_at_once() {
        let dir = crate::test_support::temp_dir("approved-meanwhile");
        let new = dir.join("new");
        std::fs::write(&new, PROGRAM).unwrap();
        let record = Record::new(&dir, "tool");
        for (record, expected, starts) in [
            (Some(&record), None, 2),
            // Without a record, nobody asks.
            (None, Some(refused(Approval::Unnoticed)), 1),
        ] {
            let host = Approving::default();
            let met = obstacle(&host, &new, None, &["--version"], record).unwrap();
            assert_eq!((met, host.starts.get()), (expected, starts));
        }
    }

    #[test]
    fn without_an_answer_a_kept_program_is_left_alone_for_a_while() {
        let record = waiting("kept-silent");
        let silent = Host::new(Verdict::Silent);
        let first_retry = 1_000 + UNATTENDED_RETRY_SECS;
        assert_eq!(
            record.recent("v2", first_retry - 1, &silent),
            Some(refused(Approval::Unnoticed))
        );
        assert_eq!(record.recent("v2", first_retry, &silent), None);
        assert!(!record.take_approved(&silent));
    }

    #[test]
    fn nobody_is_asked_about_a_program_that_is_not_the_refused_one() {
        let allowing = Host::new(Verdict::Allows);
        let other = |record: &Record, why: &str| {
            // The rule for programs that nobody can be asked about.
            assert_eq!(
                record.recent("v2", 1_001, &allowing),
                Some(refused(Approval::Unnoticed)),
                "{why}"
            );
            assert_eq!(record.recent("v2", LATER, &allowing), None, "{why}");
            assert!(!record.take_approved(&allowing), "{why}");
            assert!(allowing.asked.borrow().is_empty(), "{why}");
        };

        let record = waiting("kept-changed");
        std::fs::write(&record.program, b"another program").unwrap();
        other(&record, "changed");
        std::fs::remove_file(&record.program).unwrap();
        other(&record, "removed");
        #[cfg(unix)]
        {
            let elsewhere = record.program.with_extension("elsewhere");
            std::fs::write(&elsewhere, PROGRAM).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &record.program).unwrap();
            other(&record, "a link");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_kept_program_is_private_and_cannot_be_started() {
        use std::os::unix::fs::PermissionsExt as _;

        let record = waiting("kept-mode");
        let refusing = Host::new(Verdict::Refuses);
        let mode = || {
            std::fs::metadata(&record.program)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode(), 0o600);
        // Whatever an earlier file allowed.
        std::fs::set_permissions(&record.program, std::fs::Permissions::from_mode(0o755)).unwrap();
        keep(&record, &refusing);
        assert_eq!(mode(), 0o600);
        // A link is replaced, not followed.
        let target = record.program.with_extension("target");
        std::fs::write(&target, "mine").unwrap();
        std::fs::remove_file(&record.program).unwrap();
        std::os::unix::fs::symlink(&target, &record.program).unwrap();
        keep(&record, &refusing);
        assert_eq!(std::fs::read(&target).unwrap(), b"mine");
        assert_eq!(std::fs::read(&record.program).unwrap(), PROGRAM);
    }

    #[test]
    fn a_kept_program_goes_with_the_next_obstacle_or_its_record() {
        let record = waiting("kept-replaced");
        record.remember("v3", &cannot_start(), 1_000);
        assert!(!record.program.exists());
        let record = waiting("kept-forgotten");
        record.forget();
        assert!(!record.program.exists() && !record.stamp.exists());
    }

    #[test]
    fn a_program_that_cannot_be_kept_is_refused_as_before() {
        let record = Record::new(&crate::test_support::temp_dir("kept-not"), "tool");
        // Nothing can take the place of a directory with content.
        std::fs::create_dir_all(record.program.join("content")).unwrap();
        let refusing = Host::new(Verdict::Refuses);
        assert_eq!(keep(&record, &refusing), Some(Approval::Unnoticed));
        assert_eq!(
            refusing.asked.take().len(),
            1,
            "there is no copy to ask about"
        );
    }

    /// Answers each launch by the name of the program.
    #[derive(Default)]
    struct Launches {
        attended: bool,
        /// Programs that the security software says it refuses.
        known: &'static [&'static str],
        started: std::cell::RefCell<Vec<String>>,
    }

    impl Runner for Launches {
        fn exists(&self, _command: &str) -> bool {
            false
        }

        fn run(&self, _: &str, _: &[&str], _: Option<Duration>) -> io::Result<Output> {
            unreachable!("the probe only launches")
        }

        fn attended(&self) -> bool {
            self.attended
        }

        fn verdict(&self, program: &Path) -> Verdict {
            assert!(!self.attended, "an attended run opens the dialog");
            if self.known.iter().any(|name| program.ends_with(name)) {
                Verdict::Refuses
            } else {
                Verdict::Silent
            }
        }

        fn launch(&self, program: &Path, _: &[&str], _: Duration) -> io::Result<Launch> {
            let name = program.file_name().unwrap().to_str().unwrap();
            self.started.borrow_mut().push(name.to_owned());
            Ok(match name {
                "works" => Launch::Allowed,
                "refused" => Launch::Refused,
                "library" => Launch::Impossible(StartFailure {
                    kind: Kind::Library,
                    reason: "no library".to_owned(),
                }),
                "foreign" => Launch::Impossible(StartFailure {
                    kind: Kind::System,
                    reason: "wrong system".to_owned(),
                }),
                name => unreachable!("{name}"),
            })
        }
    }

    #[test]
    fn a_program_that_cannot_start_is_an_obstacle_unless_the_old_one_fails_alike() {
        let dir = crate::test_support::temp_dir("launch-obstacle");
        let path = |name: &str| {
            std::fs::write(dir.join(name), name).unwrap();
            dir.join(name)
        };
        let refused = Some(Obstacle::Refused {
            sha256: crate::checksum::sha256_hex(b"refused"),
            approval: Approval::Unnoticed,
        });
        let cannot_start = |reason: &str| {
            Some(Obstacle::CannotStart {
                reason: reason.to_owned(),
            })
        };
        let (library, foreign) = (cannot_start("no library"), cannot_start("wrong system"));
        for (new, old, expected) in [
            ("works", Some("works"), &None),
            ("works", Some("library"), &None),
            ("refused", Some("works"), &refused),
            ("refused", Some("library"), &refused),
            ("refused", None, &refused),
            ("library", Some("works"), &library),
            ("library", Some("refused"), &library),
            ("library", Some("library"), &None),
            ("library", None, &None),
            // The old one works through a launcher, which cannot help here.
            ("foreign", Some("library"), &foreign),
            ("foreign", Some("foreign"), &None),
        ] {
            let old_path = old.map(path);
            assert_eq!(
                &obstacle(
                    &Launches::default(),
                    &path(new),
                    old_path.as_deref(),
                    &["--version"],
                    None
                )
                .unwrap(),
                expected,
                "new={new} old={old:?}"
            );
        }
    }

    #[test]
    fn an_unattended_run_starts_nothing_that_is_known_to_be_refused() {
        let dir = crate::test_support::temp_dir("launch-known-refusal");
        let path = |name: &str| {
            std::fs::write(dir.join(name), name).unwrap();
            dir.join(name)
        };
        let (refused, library, works) = (path("refused"), path("library"), path("works"));
        let meet = |runner: &Launches, new: &Path, old: &Path| {
            let obstacle = obstacle(runner, new, Some(old), &["--version"], None).unwrap();
            (obstacle, runner.started.take())
        };
        let expected = Some(Obstacle::Refused {
            sha256: crate::checksum::sha256_hex(b"refused"),
            approval: Approval::Unnoticed,
        });
        let known = &["refused"];
        let unattended = Launches {
            known,
            ..Launches::default()
        };
        assert_eq!(
            meet(&unattended, &refused, &works),
            (expected.clone(), vec![])
        );
        // The user who watches gets the dialog, which only a start opens.
        let attended = Launches {
            attended: true,
            known,
            ..Launches::default()
        };
        let started = vec!["refused".to_owned()];
        assert_eq!(
            meet(&attended, &refused, &works),
            (expected.clone(), started.clone())
        );
        // Without an answer the start tells, as on every other host.
        assert_eq!(
            meet(&Launches::default(), &refused, &works),
            (expected.clone(), started)
        );
        // The old program is not started either.
        let (met, started) = meet(&unattended, &library, &refused);
        assert!(matches!(met, Some(Obstacle::CannotStart { .. })));
        assert_eq!(started, ["library"]);
    }

    #[test]
    fn detail_names_what_stays_and_what_failed() {
        assert_eq!(
            detail("1.0.0", "v2.0.0", &cannot_start(), "update again"),
            "keeping 1.0.0; v2.0.0 cannot start on this system: \
             it needs /lib/ld.so, which is missing here"
        );
        for (approval, expected) in [
            (
                Approval::Unnoticed,
                "keeping 1.0.0; this system refused to start v2.0.0; \
                 approve SHA-256 abc in its security software, then update again",
            ),
            (
                Approval::Noticed,
                "keeping 1.0.0; v2.0.0 waits for your approval in Santa (SHA-256 abc); \
                 after that, the next update installs it by itself",
            ),
            (
                Approval::NoticedInDialog,
                "keeping 1.0.0; v2.0.0 waits: approve it in the Santa window (SHA-256 abc); \
                 the next update installs it by itself",
            ),
        ] {
            let refused = Obstacle::Refused {
                sha256: "abc".to_owned(),
                approval,
            };
            assert_eq!(
                detail("1.0.0", "v2.0.0", &refused, "update again"),
                expected
            );
        }
    }
}
