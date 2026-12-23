//! Checks that this host lets a new binary start before it replaces a working
//! one.
//!
//! Endpoint security can refuse to start a binary it has not seen until its
//! owner approves it. Publishing such a binary would take away a tool that
//! still works, so installers start the staged copy once and keep the old
//! version when the host refuses. Where approvals are by content hash rather
//! than path, approving the staged copy also covers the published one.
//!
//! Only a refusal counts. A staged binary that starts and then fails, crashes,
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

/// How long unattended runs leave a refused release alone. Each attempt
/// downloads the asset and may open an approval dialog on the user's screen.
const UNATTENDED_RETRY_SECS: u64 = 6 * 60 * 60;

/// Starts `binary` once and returns its SHA-256 when the host refused it.
///
/// `args` must be a call that the tool is already expected to survive, such as
/// the version probe that shdeps runs on every release-managed command.
pub(crate) fn refused(
    runner: &impl Runner,
    binary: &Path,
    args: &[&str],
) -> Result<Option<String>> {
    // Security software may take the file away together with the process.
    let sha256 = checksum::sha256_hex(&fs::read(binary)?);
    Ok(match runner.launch(binary, args, TIMEOUT)? {
        Launch::Allowed => None,
        Launch::Refused => Some(sha256),
    })
}

/// Explains a refusal and what the user can do about it. `retry` completes
/// "then ...".
pub(crate) fn detail(kept: &str, tag: &str, sha256: &str, retry: &str) -> String {
    format!(
        "keeping {kept}; this system refused to start {tag}; \
         approve SHA-256 {sha256} in its security software, then {retry}"
    )
}

/// Returns the digest of an earlier refusal of `tag` that an unattended run
/// should not repeat yet. Attended runs always try again.
pub(crate) fn recent_refusal(
    record: &Path,
    tag: &str,
    now: u64,
    runner: &impl Runner,
) -> Option<String> {
    let content = fs::read_to_string(record).ok()?;
    let mut lines = content.lines();
    let (refused_tag, sha256, at) = (lines.next()?, lines.next()?, lines.next()?);
    // A record from the future means that the clock moved; try again.
    let age = now.checked_sub(at.parse().ok()?)?;
    (refused_tag == tag && age < UNATTENDED_RETRY_SECS && !runner.attended())
        .then(|| sha256.to_owned())
}

/// Remembers a refusal for [`recent_refusal`]. Best effort: without a record
/// the next run only asks again, while an error here would hide the refusal.
pub(crate) fn remember(record: &Path, tag: &str, sha256: &str, now: u64) {
    let _ = state::write_atomic(record, &format!("{tag}\n{sha256}\n{now}\n"));
}

/// Drops the record once a release was installed. Best effort: a stale record
/// only names a tag that is no longer the newest.
pub(crate) fn forget(record: &Path) {
    let _ = fs::remove_file(record);
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use super::{UNATTENDED_RETRY_SECS, forget, recent_refusal, remember};
    use crate::process::{Output, Runner};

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

    #[test]
    fn recent_refusal_applies_only_to_the_same_tag_for_a_while_when_unattended() {
        let record = crate::test_support::temp_dir("refusal-record").join("tool.refused.stamp");
        let unattended = Host { attended: false };
        assert_eq!(recent_refusal(&record, "v2", 1_000, &unattended), None);

        remember(&record, "v2", "abc", 1_000);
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
                recent_refusal(&record, tag, now, host).as_deref(),
                expected.then_some("abc"),
                "tag={tag} now={now} attended={}",
                host.attended
            );
        }

        std::fs::write(&record, "v2\n").unwrap();
        assert_eq!(recent_refusal(&record, "v2", 1_000, &unattended), None);
        forget(&record);
        assert!(!record.exists());
        forget(&record);
    }
}
