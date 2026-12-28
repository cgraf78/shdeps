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
//! without a start (see `Runner::refuses`), and starts nothing that it refuses.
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
use std::path::Path;
use std::time::Duration;

use crate::Result;
use crate::checksum;
use crate::process::{Launch, Runner};
use crate::state;

/// Security software may inspect a binary before its first start, so this is
/// longer than the ordinary version probe.
const TIMEOUT: Duration = Duration::from_secs(10);

/// How long unattended runs leave such a release alone. Each attempt downloads
/// the asset, and may open an approval dialog on the user's screen where the
/// security software cannot be asked.
const UNATTENDED_RETRY_SECS: u64 = 6 * 60 * 60;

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
    },
    /// It can never start on this host.
    CannotStart {
        /// What failed, as one line for the user.
        reason: String,
    },
}

/// Starts `new` once and returns what speaks against installing it.
///
/// `old` is the program that it would replace, if there is one. `args` must be a call that the tool is already expected to survive,
/// such as the version probe that shdeps runs on every release-managed command.
pub(crate) fn obstacle(
    runner: &impl Runner,
    new: &Path,
    old: Option<&Path>,
    args: &[&str],
) -> Result<Option<Obstacle>> {
    // Security software may take the file away together with the process.
    let sha256 = checksum::sha256_hex(&fs::read(new)?);
    let ask_first = !runner.attended();
    let launch = |program: &Path| {
        if ask_first && runner.refuses(program) {
            return Ok(Launch::Refused);
        }
        runner.launch(program, args, TIMEOUT)
    };
    Ok(match launch(new)? {
        Launch::Allowed => None,
        Launch::Refused => Some(Obstacle::Refused { sha256 }),
        Launch::Impossible(failure) => match old {
            None => None,
            Some(old) => match launch(old)? {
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
        Obstacle::Refused { sha256 } => format!(
            "keeping {kept}; this system refused to start {tag}; \
             approve SHA-256 {sha256} in its security software, then {retry}"
        ),
        Obstacle::CannotStart { reason } => {
            format!("keeping {kept}; {tag} cannot start on this system: {reason}")
        }
    }
}

/// Returns an earlier obstacle to `tag` that an unattended run should not meet
/// again yet. Attended runs always try again.
pub(crate) fn recent(record: &Path, tag: &str, now: u64, runner: &impl Runner) -> Option<Obstacle> {
    let content = fs::read_to_string(record).ok()?;
    let mut lines = content.lines();
    let (recorded_tag, sha256, at) = (lines.next()?, lines.next()?, lines.next()?);
    // A record from the future means that the clock moved; try again.
    let age = now.checked_sub(at.parse().ok()?)?;
    if recorded_tag != tag || age >= UNATTENDED_RETRY_SECS || runner.attended() {
        return None;
    }
    Some(match lines.next() {
        Some(reason) => Obstacle::CannotStart {
            reason: reason.to_owned(),
        },
        None => Obstacle::Refused {
            sha256: sha256.to_owned(),
        },
    })
}

/// Remembers an obstacle for [`recent`]. Best effort: without a record the next
/// run only tries again, while an error here would hide the obstacle.
///
/// The fourth line, the reason of a [`Obstacle::CannotStart`], is newer than the
/// others. Its second line holds a placeholder, which an older shdeps would show
/// as the digest.
pub(crate) fn remember(record: &Path, tag: &str, obstacle: &Obstacle, now: u64) {
    let content = match obstacle {
        Obstacle::Refused { sha256 } => format!("{tag}\n{sha256}\n{now}\n"),
        Obstacle::CannotStart { reason } => format!("{tag}\n-\n{now}\n{reason}\n"),
    };
    let _ = state::write_atomic(record, &content);
}

/// Drops the record once a release was installed. Best effort: a stale record
/// only names a tag that is no longer the newest.
pub(crate) fn forget(record: &Path) {
    let _ = fs::remove_file(record);
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;
    use std::time::Duration;

    use super::{Obstacle, UNATTENDED_RETRY_SECS, detail, forget, obstacle, recent, remember};
    use crate::process::{Launch, Output, Runner};
    use crate::start_failure::{Kind, StartFailure};

    struct Host {
        attended: bool,
    }

    impl Runner for Host {
        fn exists(&self, _command: &str) -> bool {
            false
        }

        fn run(&self, _: &str, _: &[&str], _: Option<Duration>) -> io::Result<Output> {
            unreachable!("a record never runs anything")
        }

        fn attended(&self) -> bool {
            self.attended
        }
    }

    fn refused() -> Obstacle {
        Obstacle::Refused {
            sha256: "abc".to_owned(),
        }
    }

    fn cannot_start() -> Obstacle {
        Obstacle::CannotStart {
            reason: "it needs /lib/ld.so, which is missing here".to_owned(),
        }
    }

    #[test]
    fn recent_obstacle_applies_only_to_the_same_tag_for_a_while_when_unattended() {
        let record = crate::test_support::temp_dir("refusal-record").join("tool.refused.stamp");
        let unattended = Host { attended: false };
        assert_eq!(recent(&record, "v2", 1_000, &unattended), None);

        for recorded in [cannot_start(), refused()] {
            remember(&record, "v2", &recorded, 1_000);
            assert_eq!(
                std::fs::read_to_string(&record).unwrap().lines().nth(1),
                Some(match &recorded {
                    Obstacle::Refused { sha256 } => sha256.as_str(),
                    Obstacle::CannotStart { .. } => "-",
                })
            );
            let last = 1_000 + UNATTENDED_RETRY_SECS - 1;
            for (tag, now, host, expected) in [
                ("v2", 1_000, &unattended, true),
                ("v2", last, &unattended, true),
                ("v2", last + 1, &unattended, false),
                ("v2", 999, &unattended, false),
                ("v3", 1_000, &unattended, false),
                ("v2", 1_000, &Host { attended: true }, false),
            ] {
                assert_eq!(
                    recent(&record, tag, now, host),
                    expected.then(|| recorded.clone()),
                    "tag={tag} now={now} attended={}",
                    host.attended
                );
            }
        }
        // What releases before the fourth line wrote, and what they can read.
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "v2\nabc\n1000\n");

        std::fs::write(&record, "v2\n").unwrap();
        assert_eq!(recent(&record, "v2", 1_000, &unattended), None);
        forget(&record);
        assert!(!record.exists());
        forget(&record);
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

        fn refuses(&self, program: &Path) -> bool {
            assert!(!self.attended, "an attended run opens the dialog");
            self.known.iter().any(|name| program.ends_with(name))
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
                    &["--version"]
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
            let met = obstacle(runner, new, Some(old), &["--version"]).unwrap();
            (met, runner.started.take())
        };
        let expected = Some(Obstacle::Refused {
            sha256: crate::checksum::sha256_hex(b"refused"),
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
            (expected, started)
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
        assert_eq!(
            detail("1.0.0", "v2.0.0", &refused(), "update again"),
            "keeping 1.0.0; this system refused to start v2.0.0; \
             approve SHA-256 abc in its security software, then update again"
        );
    }
}
