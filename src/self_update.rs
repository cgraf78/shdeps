//! `shdeps self-update` planning and update behavior.
//!
//! Release-archive self-update has stricter rollback and checksum requirements,
//! so this module keeps source-checkout behavior separate from release-install
//! behavior. Keeping it separate from CLI dispatch lets both paths share one
//! summary type and one "do not break the existing install" contract.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::Result;
use crate::cancellation;
use crate::github::{self, Release};
use crate::http::Client;
use crate::install_metadata::{self, Metadata, Method, Read};
pub use crate::launch_probe::{Approval, Obstacle, Record};
use crate::process::Runner;
use crate::release_artifact::{self, Pair};
use crate::release_stage;
use crate::runtime::Env;
use crate::update_repo::TRANSFER_PATIENCE;

/// Decision after applying release-selection rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseDecision {
    /// A release should be downloaded and verified.
    Update(Release),
    /// No non-draft, non-prerelease release is available.
    NoSelectableRelease,
    /// The selectable release is not newer than the installed tag.
    NoUpdate {
        /// Installed tag from metadata.
        current: String,
        /// Best selectable tag that was considered.
        candidate: String,
    },
}

/// Decision after selecting a concrete release archive for this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveDecision {
    /// A verified archive/checksum pair can be downloaded and staged.
    Update {
        /// Selected GitHub release.
        release: Release,
        /// Exact archive/checksum assets for the current host.
        pair: Pair,
    },
    /// No non-draft, non-prerelease release is available.
    NoSelectableRelease,
    /// The latest selectable release is not newer than the installed tag.
    NoUpdate {
        /// Installed tag from metadata.
        current: String,
        /// Best selectable tag that was considered.
        candidate: String,
    },
    /// The current host cannot use any published shdeps release artifact.
    UnsupportedPlatform,
    /// The release exists, but not for the current host label.
    NoSupportedArtifact {
        /// Release tag that was selected before artifact matching.
        tag: String,
        /// Exact artifact platform label required for this host.
        platform_label: String,
    },
}

/// Self-update target selected from checkout shape and install metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The install is a git checkout and should use source-checkout behavior.
    SourceCheckout,
    /// The install metadata identifies a release archive install.
    ReleaseArchive(Metadata),
    /// The install cannot be updated safely by this implementation.
    Unsupported {
        /// Clear diagnostic explaining why automatic self-update is unsafe.
        reason: String,
    },
}

/// Outcome of a self-update attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The target is not a supported self-updatable install.
    Unsupported,
    /// The checkout is dirty, so it was intentionally left untouched.
    DirtySkipped,
    /// A clean checkout fetched its upstream and is fast-forwarded to it.
    Pulled,
    /// The checkout moved forward, but rebuilding the Rust binary failed.
    BuildFailed,
    /// The pull failed non-destructively; the existing checkout remains usable.
    PullFailed,
    /// The download stood still and was ended; the checkout is as it was.
    PullStopped,
}

/// Summary returned by self-update code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// Directory that was inspected.
    pub dir: PathBuf,
    /// Final outcome.
    pub outcome: Outcome,
    /// True when the caller should re-link shdeps-owned extras from `dir`.
    pub relink_extras: bool,
}

/// Outcome of a release-archive self-update attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseArchiveOutcome {
    /// The release archive was activated.
    Updated {
        /// New active release tag.
        tag: String,
    },
    /// The current release tag was reinstalled to restore missing payload files.
    Repaired {
        /// Active release tag that was reinstalled.
        tag: String,
        /// First required file that was missing from the live install.
        missing: String,
    },
    /// The selected release is not newer than the installed release.
    NoUpdate {
        /// Installed tag from metadata.
        current: String,
        /// Best selectable tag that was considered.
        candidate: String,
    },
    /// The running version was kept because the newer one does not start on
    /// this system.
    Kept {
        /// Release tag that does not start.
        tag: String,
        /// Why it does not.
        obstacle: Obstacle,
    },
    /// The release folder has no release of shdeps.
    NotInFolder,
    /// No stable release was available.
    NoSelectableRelease,
    /// This host has no supported shdeps release artifact label.
    UnsupportedPlatform,
    /// The selected release did not contain this host's archive/checksum pair.
    NoSupportedArtifact {
        /// Release tag that was selected.
        tag: String,
        /// Required host artifact platform label.
        platform_label: String,
    },
}

/// Summary for release-archive self-update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseArchiveSummary {
    /// Install directory that was inspected and possibly replaced.
    pub dir: PathBuf,
    /// Final release-archive outcome.
    pub outcome: ReleaseArchiveOutcome,
}

impl ReleaseArchiveSummary {
    /// Returns the command's compatibility exit code for this outcome.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self.outcome {
            ReleaseArchiveOutcome::Updated { .. }
            | ReleaseArchiveOutcome::Repaired { .. }
            | ReleaseArchiveOutcome::NoUpdate { .. }
            | ReleaseArchiveOutcome::NotInFolder => 0,
            ReleaseArchiveOutcome::Kept { .. }
            | ReleaseArchiveOutcome::NoSelectableRelease
            | ReleaseArchiveOutcome::UnsupportedPlatform
            | ReleaseArchiveOutcome::NoSupportedArtifact { .. } => 1,
        }
    }
}

/// Failure after selecting a concrete release archive update.
#[derive(Debug)]
pub enum ReleaseArchiveFailure {
    /// GitHub release metadata could not be fetched or parsed.
    Fetch(crate::Error),
    /// The selected archive failed checksum, extraction, or validation.
    Stage(release_stage::Failure),
    /// The verified staged archive could not be activated safely.
    Activate(crate::release_activate::Failure),
}

impl fmt::Display for ReleaseArchiveFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(error) => write!(formatter, "release metadata fetch failed: {error}"),
            Self::Stage(error) => write!(formatter, "release staging failed: {error}"),
            Self::Activate(error) => write!(formatter, "release activation failed: {error}"),
        }
    }
}

impl std::error::Error for ReleaseArchiveFailure {}

impl Summary {
    /// Whether the check came to an end. One that did not is repeated by the
    /// next update, however recent it is.
    #[must_use]
    pub const fn checked(&self) -> bool {
        !matches!(self.outcome, Outcome::DirtySkipped | Outcome::PullStopped)
    }

    /// Returns the command's compatibility exit code for this outcome.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self.outcome {
            Outcome::Unsupported => 1,
            Outcome::DirtySkipped
            | Outcome::Pulled
            | Outcome::PullFailed
            | Outcome::PullStopped => 0,
            Outcome::BuildFailed => 1,
        }
    }
}

/// Selects the self-update mode for an install directory.
pub fn target(dir: &Path) -> Result<Target> {
    if dir.join(".git").is_dir() {
        // A real checkout wins over metadata because dirty-tree preservation is
        // an active development safety rule. A developer checkout may have
        // stale metadata from conversion experiments; treating `.git` as
        // authoritative avoids accidentally replacing a working tree with a
        // release archive.
        return Ok(Target::SourceCheckout);
    }

    match install_metadata::read(dir)? {
        Read::Missing => Ok(Target::Unsupported {
            reason: "shdeps: not a git clone and no install metadata; rerun install.sh".to_owned(),
        }),
        Read::Invalid { reason } => Ok(Target::Unsupported {
            reason: format!("shdeps: invalid install metadata: {reason}; rerun install.sh"),
        }),
        Read::Valid(metadata) => match metadata.method {
            Method::Release => Ok(Target::ReleaseArchive(metadata)),
            Method::Git => Ok(Target::Unsupported {
                reason: "shdeps: install metadata says git but .git is missing; rerun install.sh"
                    .to_owned(),
            }),
            Method::SourceBuild | Method::Manual => Ok(Target::Unsupported {
                reason: format!(
                    "shdeps: {} installs are not self-updatable; rerun install.sh",
                    metadata.method
                ),
            }),
        },
    }
}

/// Selects the release archive candidate for a metadata-backed self-update.
#[must_use]
pub fn select_release(releases: &[Release], installed_tag: Option<&str>) -> ReleaseDecision {
    // The Bash implementation only ever consumed stable release artifacts.
    // Keeping draft/prerelease filtering here prevents a later download layer
    // from accidentally treating GitHub's newest experimental build as the
    // drop-in replacement that fleet auto-update expects to be boring.
    let Some(candidate) = releases
        .iter()
        .filter(|release| !release.draft && !release.prerelease)
        .max_by(|left, right| compare_tags(&left.tag, &right.tag))
        .cloned()
    else {
        return ReleaseDecision::NoSelectableRelease;
    };

    if let Some(current) = installed_tag.filter(|tag| !tag.is_empty()) {
        // Metadata is the only durable proof of which archive was installed.
        // If the best selectable release does not compare newer, refuse to
        // rewrite files: self-update should be monotonic unless the user does
        // an explicit reinstall or manual rollback.
        if compare_tags(&candidate.tag, current).is_le() {
            return ReleaseDecision::NoUpdate {
                current: current.to_owned(),
                candidate: candidate.tag,
            };
        }
    }

    ReleaseDecision::Update(candidate)
}

/// Selects the concrete release archive candidate for release-style self-update.
#[must_use]
pub fn select_archive(
    releases: &[Release],
    metadata: &Metadata,
    env: &impl Env,
) -> ArchiveDecision {
    let release = match select_release(releases, metadata.tag.as_deref()) {
        ReleaseDecision::Update(release) => release,
        ReleaseDecision::NoSelectableRelease => return ArchiveDecision::NoSelectableRelease,
        ReleaseDecision::NoUpdate { current, candidate } => {
            return ArchiveDecision::NoUpdate { current, candidate };
        }
    };

    let Some(platform_label) = release_artifact::host_label(env) else {
        return ArchiveDecision::UnsupportedPlatform;
    };

    let Some(pair) = release_artifact::select_pair(&release, &platform_label) else {
        // Do not walk backward to older releases when the latest release is
        // missing this platform. A fallback would silently pin a host behind
        // the rest of the fleet and could hide a broken release workflow.
        return ArchiveDecision::NoSupportedArtifact {
            tag: release.tag,
            platform_label,
        };
    };

    ArchiveDecision::Update { release, pair }
}

/// Runs the source-checkout portion of `shdeps self-update`.
pub fn source_checkout(dir: &Path, runner: &impl Runner) -> Result<Summary> {
    source_checkout_within(dir, runner, TRANSFER_PATIENCE)
}

fn source_checkout_within(dir: &Path, runner: &impl Runner, patience: Duration) -> Result<Summary> {
    cancellation::check()?;
    if !dir.join(".git").is_dir() {
        return Ok(Summary {
            dir: dir.to_path_buf(),
            outcome: Outcome::Unsupported,
            relink_extras: false,
        });
    }

    let status = runner.run(
        "git",
        &[
            "-C",
            &dir.display().to_string(),
            "status",
            "--porcelain",
            "--untracked-files=normal",
        ],
        None,
    )?;
    cancellation::check()?;
    if !status.stdout.is_empty() {
        return Ok(Summary {
            dir: dir.to_path_buf(),
            outcome: Outcome::DirtySkipped,
            relink_extras: true,
        });
    }

    let outcome = pull(dir, runner, patience)?;
    cancellation::check()?;

    if outcome == Outcome::Pulled && !ensure_source_binary_current(dir, runner)? {
        return Ok(Summary {
            dir: dir.to_path_buf(),
            outcome: Outcome::BuildFailed,
            relink_extras: true,
        });
    }

    Ok(Summary {
        dir: dir.to_path_buf(),
        // Bash warns but returns success after a failed pull because the
        // existing checkout is still the active, usable implementation.
        // Preserve that non-destructive bias; release-mode rollback will
        // use stricter failure handling when it lands.
        outcome,
        relink_extras: true,
    })
}

/// What Git writes into the log of a checkout for the merge of a pull.
const PULL_ACTION: &str = "GIT_REFLOG_ACTION=pull --ff-only --quiet";

/// `git pull --ff-only --quiet` in two halves: a download, which is ended when
/// it stands still for `patience`, and a merge, which never is. A merge that is
/// ended can leave files deleted, and a dirty checkout is not updated any more.
fn pull(dir: &Path, runner: &impl Runner, patience: Duration) -> Result<Outcome> {
    let target = dir.display().to_string();
    let git = |args: &[&str]| runner.run("git", &[&["-C", &target], args].concat(), None);
    let transfer =
        |args: &[&str]| runner.run_transfer(&[&["-C", &target], args].concat(), patience);

    let fetched = transfer(&["fetch", "--quiet"])?;
    if fetched.timed_out {
        return Ok(Outcome::PullStopped);
    }
    let Some(tip) = fetched.success.then(|| fetched_tip(dir)).flatten() else {
        return Ok(Outcome::PullFailed);
    };

    // A partial clone fetches a file only when something reads it, which would
    // be the merge. A comparison reads the same files and changes nothing. With
    // a sparse checkout it would also read files that nobody checks out.
    let settings = r"^(extensions\.partialclone|remote\..*\.promisor)$";
    let partial = || git(&["config", "--get-regexp", settings]).is_ok_and(|output| output.success);
    let sparse = || {
        git(&["config", "--bool", "core.sparseCheckout"])
            .is_ok_and(|output| output.stdout.trim() == "true")
    };
    if partial() && !sparse() {
        let compare = ["diff", "--no-ext-diff", "--no-textconv", "--shortstat"];
        if transfer(&[&compare[..], &["HEAD", &tip]].concat())?.timed_out {
            return Ok(Outcome::PullStopped);
        }
    }

    cancellation::check()?;
    // Under the name that `git pull` gives it: by that, Git's log of the
    // checkout tells later that these commits came from upstream.
    let merge = ["merge", "--ff-only", "--quiet", &tip];
    let merged = runner.run(
        "env",
        &[&[PULL_ACTION, "git", "-C", &target], &merge[..]].concat(),
        None,
    )?;
    Ok(if merged.success {
        Outcome::Pulled
    } else {
        Outcome::PullFailed
    })
}

/// The commit that the last fetch brought for the current branch, chosen as
/// `git pull` does. None without an upstream or with several.
fn fetched_tip(dir: &Path) -> Option<String> {
    let fetched = fs::read_to_string(dir.join(".git/FETCH_HEAD")).ok()?;
    let mut tips = fetched.lines().filter_map(|line| {
        let (commit, rest) = line.split_once('\t')?;
        rest.starts_with('\t').then_some(commit)
    });
    let tip = tips.next()?;
    tips.next().is_none().then(|| tip.to_owned())
}

fn ensure_source_binary_current(dir: &Path, runner: &impl Runner) -> Result<bool> {
    cancellation::check()?;
    if !dir.join("Cargo.toml").is_file() {
        return Ok(true);
    }

    let Some(head) = checkout_head(dir, runner)? else {
        return Ok(true);
    };

    for (relative, link_target) in [
        ("shdeps", None),
        ("target/release/shdeps", Some("target/release/shdeps")),
        ("target/debug/shdeps", Some("target/debug/shdeps")),
    ] {
        if binary_matches_head(&dir.join(relative), &head, runner)? {
            cancellation::check()?;
            if let Some(link_target) = link_target {
                link_checkout_binary(dir, link_target)?;
            }
            return Ok(true);
        }
    }

    if !runner.exists("cargo") {
        return Ok(false);
    }

    // Source-checkout self-update is the developer/canary path. Release
    // installs update from archives and do not need Rust, but a checked-out
    // Rust tree must keep its sibling binary in lockstep with HEAD or the
    // wrapper can keep executing the previous build after a successful pull.
    let manifest_path = dir.join("Cargo.toml").display().to_string();
    let target_dir = dir.join("target").display().to_string();
    let build = runner.run(
        "cargo",
        &[
            "build",
            "--release",
            "--locked",
            "--manifest-path",
            &manifest_path,
            "--target-dir",
            &target_dir,
        ],
        None,
    )?;
    cancellation::check()?;
    if !build.success {
        return Ok(false);
    }

    if !binary_matches_head(&dir.join("target/release/shdeps"), &head, runner)? {
        return Ok(false);
    }

    cancellation::check()?;
    link_checkout_binary(dir, "target/release/shdeps")?;
    Ok(true)
}

fn checkout_head(dir: &Path, runner: &impl Runner) -> Result<Option<String>> {
    let output = runner.run(
        "git",
        &[
            "-C",
            &dir.display().to_string(),
            "rev-parse",
            "--short=8",
            "HEAD",
        ],
        None,
    )?;
    cancellation::check()?;
    if !output.success {
        return Ok(None);
    }

    let head = output.stdout.trim();
    Ok((!head.is_empty()).then(|| head.to_owned()))
}

fn binary_matches_head(binary: &Path, head: &str, runner: &impl Runner) -> Result<bool> {
    if !crate::process::executable_path(binary) {
        return Ok(false);
    }

    let output = match runner.run(
        &binary.display().to_string(),
        &["version"],
        Some(Duration::from_secs(2)),
    ) {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    cancellation::check()?;

    Ok(output.success && output.stdout.contains(head))
}

fn link_checkout_binary(dir: &Path, target: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link = dir.join("shdeps");
        match fs::remove_file(&link) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        symlink(target, link)?;
    }

    Ok(())
}

/// Runs the release-archive portion of `shdeps self-update`.
///
/// `record` keeps unattended runs from downloading and starting a release again
/// while it does not start on this system. Without `now`, the time of the run,
/// this one tries whatever is recorded and records nothing itself.
pub fn release_archive(
    dir: &Path,
    record: &Record,
    now: Option<u64>,
    metadata: &Metadata,
    env: &impl Env,
    runner: &impl Runner,
    client: &impl Client,
) -> std::result::Result<ReleaseArchiveSummary, ReleaseArchiveFailure> {
    cancellation::check()
        .map_err(crate::Error::from)
        .map_err(ReleaseArchiveFailure::Fetch)?;
    let repo = metadata
        .repo
        .as_deref()
        .filter(|repo| !repo.is_empty())
        .unwrap_or("cgraf78/shdeps");
    let token = if client.is_local() {
        None
    } else {
        github::token(env, runner)
    };
    let releases_json = match client.get(&github::releases_url(repo), token.as_deref()) {
        Err(error) if crate::release_folder::is_not_in_folder(&error) => {
            return Ok(ReleaseArchiveSummary {
                dir: dir.to_path_buf(),
                outcome: ReleaseArchiveOutcome::NotInFolder,
            });
        }
        reply => reply
            .map_err(crate::Error::from)
            .map_err(ReleaseArchiveFailure::Fetch)?,
    };
    cancellation::check()
        .map_err(crate::Error::from)
        .map_err(ReleaseArchiveFailure::Fetch)?;
    let releases = github::parse_releases(&String::from_utf8_lossy(&releases_json))
        .map_err(ReleaseArchiveFailure::Fetch)?;

    let repair_missing = release_stage::missing_required_file(dir);
    let mut repairing_current = None;

    let (release, pair) = match select_archive(&releases, metadata, env) {
        ArchiveDecision::Update { release, pair } => (release, pair),
        ArchiveDecision::NoSelectableRelease => {
            return Ok(ReleaseArchiveSummary {
                dir: dir.to_path_buf(),
                outcome: ReleaseArchiveOutcome::NoSelectableRelease,
            });
        }
        ArchiveDecision::NoUpdate { current, candidate } => {
            if repair_missing.is_some() && current == candidate {
                let Some(platform_label) = release_artifact::host_label(env) else {
                    return Ok(ReleaseArchiveSummary {
                        dir: dir.to_path_buf(),
                        outcome: ReleaseArchiveOutcome::UnsupportedPlatform,
                    });
                };
                let Some(release) = releases
                    .iter()
                    .find(|release| {
                        release.tag == candidate && !release.draft && !release.prerelease
                    })
                    .cloned()
                else {
                    return Ok(ReleaseArchiveSummary {
                        dir: dir.to_path_buf(),
                        outcome: ReleaseArchiveOutcome::NoSelectableRelease,
                    });
                };
                let Some(pair) = release_artifact::select_pair(&release, &platform_label) else {
                    return Ok(ReleaseArchiveSummary {
                        dir: dir.to_path_buf(),
                        outcome: ReleaseArchiveOutcome::NoSupportedArtifact {
                            tag: release.tag,
                            platform_label,
                        },
                    });
                };
                repairing_current = repair_missing.map(str::to_owned);
                (release, pair)
            } else {
                if !client.is_local() {
                    record.forget();
                }
                return Ok(ReleaseArchiveSummary {
                    dir: dir.to_path_buf(),
                    outcome: ReleaseArchiveOutcome::NoUpdate { current, candidate },
                });
            }
        }
        ArchiveDecision::UnsupportedPlatform => {
            return Ok(ReleaseArchiveSummary {
                dir: dir.to_path_buf(),
                outcome: ReleaseArchiveOutcome::UnsupportedPlatform,
            });
        }
        ArchiveDecision::NoSupportedArtifact {
            tag,
            platform_label,
        } => {
            return Ok(ReleaseArchiveSummary {
                dir: dir.to_path_buf(),
                outcome: ReleaseArchiveOutcome::NoSupportedArtifact {
                    tag,
                    platform_label,
                },
            });
        }
    };

    // Without an executable to keep, one that does not start is no loss.
    let replaces_working = crate::process::executable_path(&dir.join("shdeps"));
    if replaces_working {
        if let Some(obstacle) = now.and_then(|now| record.recent(&release.tag, now, runner)) {
            return Ok(ReleaseArchiveSummary {
                dir: dir.to_path_buf(),
                outcome: ReleaseArchiveOutcome::Kept {
                    tag: release.tag,
                    obstacle,
                },
            });
        }
    }

    let stage_parent = dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let staged = release_stage::stage(&pair, &release.tag, &stage_parent, token.as_deref(), client)
        .map_err(ReleaseArchiveFailure::Stage)?;
    let met = if replaces_working {
        // Every release answers this call without reading configuration.
        crate::launch_probe::obstacle(
            runner,
            &staged.dir.join("shdeps"),
            Some(&dir.join("shdeps")),
            &["__api", "version"],
            now.map(|_| record),
        )
    } else {
        Ok(None)
    };
    if let Ok(Some(obstacle)) = met {
        let _ = fs::remove_dir_all(&staged.dir);
        if let Some(now) = now {
            record.remember(&release.tag, &obstacle, now);
        }
        return Ok(ReleaseArchiveSummary {
            dir: dir.to_path_buf(),
            outcome: ReleaseArchiveOutcome::Kept {
                tag: release.tag,
                obstacle,
            },
        });
    }
    let interrupted = met
        .map(|_| ())
        .and_then(|()| cancellation::check().map_err(crate::Error::from));
    if let Err(interrupted) = interrupted {
        let error = match fs::remove_dir_all(&staged.dir) {
            Ok(()) => interrupted,
            Err(cleanup) => std::io::Error::other(format!(
                "{interrupted}; removing cancelled release staging directory also failed: {cleanup}"
            ))
            .into(),
        };
        return Err(ReleaseArchiveFailure::Fetch(error));
    }
    let mut next_metadata = metadata.clone();
    next_metadata.method = Method::Release;
    next_metadata.version = Some(release.tag.clone());
    next_metadata.tag = Some(release.tag.clone());
    next_metadata.repo = Some(repo.to_owned());
    next_metadata.artifact_platform = artifact_platform_from_pair(&pair);

    crate::release_activate::activate(&staged, dir, &next_metadata)
        .map_err(ReleaseArchiveFailure::Activate)?;
    if !client.is_local() {
        record.forget();
    }

    if let Some(missing) = repairing_current {
        Ok(ReleaseArchiveSummary {
            dir: dir.to_path_buf(),
            outcome: ReleaseArchiveOutcome::Repaired {
                tag: release.tag,
                missing,
            },
        })
    } else {
        Ok(ReleaseArchiveSummary {
            dir: dir.to_path_buf(),
            outcome: ReleaseArchiveOutcome::Updated { tag: release.tag },
        })
    }
}

fn artifact_platform_from_pair(pair: &Pair) -> Option<String> {
    let body = pair
        .archive_name
        .strip_prefix("shdeps-")?
        .strip_suffix(".tar.gz")?;
    crate::release_artifact::PLATFORM_LABELS
        .iter()
        .find(|label| body.ends_with(&format!("-{label}")))
        .map(|label| (*label).to_owned())
}

fn compare_tags(left: &str, right: &str) -> std::cmp::Ordering {
    let mut left_parts = TagParts::new(left);
    let mut right_parts = TagParts::new(right);

    loop {
        match (left_parts.next(), right_parts.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(left), Some(right)) => {
                let ordering = left.cmp(&right);
                if !ordering.is_eq() {
                    return ordering;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagPart<'a> {
    Number(&'a str),
    Text(&'a str),
}

impl TagPart<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Number(left), Self::Number(right)) => cmp_number(left, right),
            (Self::Text(left), Self::Text(right)) => left.cmp(right),
            // Numeric chunks sort after text chunks so `v10` compares greater
            // than `vbeta`. This is intentionally only a stable natural sort,
            // not semver: shdeps runtime versions are commit/release-label
            // based, and the spec only needs a deterministic downgrade guard.
            (Self::Number(_), Self::Text(_)) => std::cmp::Ordering::Greater,
            (Self::Text(_), Self::Number(_)) => std::cmp::Ordering::Less,
        }
    }
}

struct TagParts<'a> {
    value: &'a str,
}

impl<'a> TagParts<'a> {
    fn new(value: &'a str) -> Self {
        Self { value }
    }
}

impl<'a> Iterator for TagParts<'a> {
    type Item = TagPart<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let value = self.value;
        if value.is_empty() {
            return None;
        }

        let numeric = value.as_bytes()[0].is_ascii_digit();
        let split = value
            .char_indices()
            .find(|(_, ch)| ch.is_ascii_digit() != numeric)
            .map(|(index, _)| index)
            .unwrap_or(value.len());
        let (part, rest) = value.split_at(split);
        self.value = rest;

        Some(if numeric {
            TagPart::Number(part)
        } else {
            TagPart::Text(part)
        })
    }
}

fn cmp_number(left: &str, right: &str) -> std::cmp::Ordering {
    // Compare by normalized length before bytes so arbitrarily large date-ish
    // or build-number tags never need to fit in a Rust integer type.
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    let left = if left.is_empty() { "0" } else { left };
    let right = if right.is_empty() { "0" } else { right };

    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs;
    use std::io::{self, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tar::{Builder, Header};

    use super::{
        ArchiveDecision, Outcome, PULL_ACTION, ReleaseArchiveFailure, ReleaseArchiveOutcome,
        ReleaseDecision, Target, artifact_platform_from_pair, fetched_tip, release_archive,
        select_archive, select_release, source_checkout, source_checkout_within, target,
    };
    use crate::checksum;
    use crate::github::{Asset, Release};
    use crate::http::Client;
    use crate::install_metadata::{Metadata, Method, write};
    use crate::launch_probe::{Approval, Obstacle, Record};
    use crate::process::{Launch, Output, Process, Runner, Verdict};
    use crate::release_artifact::Pair;
    use crate::runtime::Env;
    use crate::start_failure::{Kind, StartFailure};

    #[derive(Debug, Default)]
    struct FakeRunner {
        outputs: BTreeMap<(String, Vec<String>), Output>,
        /// How the staged binary launches; everything else is allowed.
        new_launch: Option<Launch>,
        /// What the security software says about every program.
        verdict: Option<Verdict>,
        launches: std::sync::Mutex<Vec<(PathBuf, Vec<String>)>>,
        /// What may be ended when it stands still.
        transfers: std::sync::Mutex<Vec<String>>,
    }

    impl FakeRunner {
        /// A fetch that brings a commit for the branch, and the merge of it.
        fn with_pull(self, dir: &Path) -> Self {
            fs::write(
                dir.join(".git/FETCH_HEAD"),
                "feed\tnot-for-merge\tbranch 'next' of example\n\
                 cafe\t\tbranch 'main' of example\n",
            )
            .unwrap();
            let target = dir.display().to_string();
            self.with_output("git", ["-C", &target, "fetch", "--quiet"], true, "")
                .with_output(
                    "env",
                    [
                        PULL_ACTION,
                        "git",
                        "-C",
                        &target,
                        "merge",
                        "--ff-only",
                        "--quiet",
                        "cafe",
                    ],
                    true,
                    "",
                )
        }

        fn with_output<const N: usize>(
            mut self,
            program: &str,
            args: [&str; N],
            success: bool,
            stdout: &str,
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
                    stderr: String::new(),
                },
            );
            self
        }
    }

    impl Runner for FakeRunner {
        fn exists(&self, _command: &str) -> bool {
            true
        }

        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout: Option<Duration>,
        ) -> io::Result<Output> {
            self.outputs
                .get(&(
                    program.to_owned(),
                    args.iter().copied().map(str::to_owned).collect(),
                ))
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing fake command"))
        }

        fn run_transfer(&self, args: &[&str], _patience: Duration) -> io::Result<Output> {
            self.transfers.lock().unwrap().push(args[2].to_owned());
            self.run("git", args, None)
        }

        fn verdict(&self, _program: &Path) -> Verdict {
            self.verdict.unwrap_or(Verdict::Silent)
        }

        fn launch(&self, program: &Path, args: &[&str], _timeout: Duration) -> io::Result<Launch> {
            self.launches.lock().unwrap().push((
                program.to_path_buf(),
                args.iter().map(|arg| (*arg).to_owned()).collect(),
            ));
            let new = fs::read(program).unwrap() == b"new binary";
            Ok(self
                .new_launch
                .clone()
                .filter(|_| new)
                .unwrap_or(Launch::Allowed))
        }
    }

    #[test]
    fn android_x86_64_archive_preserves_its_install_platform() {
        let pair = Pair {
            archive_name: "shdeps-v2026.08.03-android-x86_64.tar.gz".to_owned(),
            archive_url: String::new(),
            archive_api_url: None,
            checksum_name: String::new(),
            checksum_url: String::new(),
            checksum_api_url: None,
        };

        assert_eq!(
            artifact_platform_from_pair(&pair),
            Some("android-x86_64".to_owned())
        );
    }

    #[test]
    fn unsupported_when_directory_is_not_git_checkout() {
        let dir = temp_dir("unsupported");

        let summary = source_checkout(&dir, &FakeRunner::default()).unwrap();

        assert_eq!(summary.outcome, Outcome::Unsupported);
        assert_eq!(summary.exit_code(), 1);
        assert!(!summary.relink_extras);
    }

    #[test]
    fn dirty_checkout_skips_pull_but_still_relinks_extras() {
        let dir = checkout("dirty");
        let runner = FakeRunner::default().with_output(
            "git",
            [
                "-C",
                &dir.display().to_string(),
                "status",
                "--porcelain",
                "--untracked-files=normal",
            ],
            true,
            " M shdeps.sh\n",
        );

        let summary = source_checkout(&dir, &runner).unwrap();

        assert_eq!(summary.outcome, Outcome::DirtySkipped);
        assert_eq!(summary.exit_code(), 0);
        assert!(summary.relink_extras);
    }

    #[test]
    fn clean_checkout_pulls_with_ff_only_quiet() {
        let dir = checkout("clean");
        let runner = FakeRunner::default()
            .with_output(
                "git",
                [
                    "-C",
                    &dir.display().to_string(),
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                true,
                "",
            )
            .with_pull(&dir);

        let summary = source_checkout(&dir, &runner).unwrap();

        assert_eq!(summary.outcome, Outcome::Pulled);
        assert!(summary.relink_extras);
        // A merge that is ended can leave files deleted.
        assert_eq!(*runner.transfers.lock().unwrap(), ["fetch"]);
    }

    #[test]
    fn current_rust_checkout_skips_rebuild_after_pull() {
        let dir = checkout("current-rust");
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"shdeps\"\n").unwrap();
        executable(&dir.join("shdeps"));
        let runner = FakeRunner::default()
            .with_output(
                "git",
                [
                    "-C",
                    &dir.display().to_string(),
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                true,
                "",
            )
            .with_pull(&dir)
            .with_output(
                "git",
                [
                    "-C",
                    &dir.display().to_string(),
                    "rev-parse",
                    "--short=8",
                    "HEAD",
                ],
                true,
                "deadbeef\n",
            )
            .with_output(
                &dir.join("shdeps").display().to_string(),
                ["version"],
                true,
                "shdeps 20990203-040506-deadbeef\n",
            );

        let summary = source_checkout(&dir, &runner).unwrap();

        assert_eq!(summary.outcome, Outcome::Pulled);
        assert_eq!(summary.exit_code(), 0);
    }

    #[test]
    fn stale_rust_checkout_reports_build_failure_after_pull() {
        let dir = checkout("stale-rust");
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"shdeps\"\n").unwrap();
        executable(&dir.join("shdeps"));
        let runner = FakeRunner::default()
            .with_output(
                "git",
                [
                    "-C",
                    &dir.display().to_string(),
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                true,
                "",
            )
            .with_pull(&dir)
            .with_output(
                "git",
                [
                    "-C",
                    &dir.display().to_string(),
                    "rev-parse",
                    "--short=8",
                    "HEAD",
                ],
                true,
                "deadbeef\n",
            )
            .with_output(
                &dir.join("shdeps").display().to_string(),
                ["version"],
                true,
                "shdeps commit cafebabe\n",
            )
            .with_output(
                "cargo",
                [
                    "build",
                    "--release",
                    "--locked",
                    "--manifest-path",
                    &dir.join("Cargo.toml").display().to_string(),
                    "--target-dir",
                    &dir.join("target").display().to_string(),
                ],
                false,
                "",
            );

        let summary = source_checkout(&dir, &runner).unwrap();

        assert_eq!(summary.outcome, Outcome::BuildFailed);
        assert_eq!(summary.exit_code(), 1);
        assert!(summary.relink_extras);
    }

    #[test]
    fn pull_failure_is_non_destructive_success_outcome() {
        let dir = checkout("pull-fails");
        let runner = FakeRunner::default()
            .with_output(
                "git",
                [
                    "-C",
                    &dir.display().to_string(),
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                true,
                "",
            )
            .with_output(
                "git",
                ["-C", &dir.display().to_string(), "fetch", "--quiet"],
                false,
                "",
            );

        let summary = source_checkout(&dir, &runner).unwrap();

        assert_eq!(summary.outcome, Outcome::PullFailed);
        assert_eq!(summary.exit_code(), 0);
        assert!(summary.relink_extras);
    }

    #[test]
    fn pull_needs_exactly_one_branch_to_merge() {
        let dir = checkout("pull-heads");
        let tip = |fetched: &str| {
            fs::write(dir.join(".git/FETCH_HEAD"), fetched).unwrap();
            fetched_tip(&dir)
        };
        assert_eq!(tip(""), None);
        assert_eq!(tip("feed\tnot-for-merge\tbranch 'next' of x\n"), None);
        assert_eq!(tip("cafe\t\tbranch 'main' of x\n").as_deref(), Some("cafe"));
        assert_eq!(tip("cafe\t\tbranch 'a' of x\nfeed\t\t'b' of x\n"), None);
    }

    /// A checkout made with `options`, one commit behind its source, which it
    /// reaches through a stand-in for `ssh`. That one answers while the file
    /// `answers` has a line for each connection.
    #[cfg(unix)]
    fn outdated_checkout(name: &str, options: &[&str]) -> (PathBuf, PathBuf) {
        let dir = temp_dir(name);
        let git = |args: &[&str]| {
            let who = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
            let args = [&who[..], args].concat();
            let output = Process.run("git", &args, None).unwrap();
            assert!(output.success, "git {args:?}: {output:?}");
        };
        let path = |name: &str| dir.join(name).display().to_string();
        let (source, work) = (path("source"), path("work"));
        git(&["init", "--quiet", "-b", "main", &source]);
        for setting in ["uploadpack.allowFilter", "uploadpack.allowAnySHA1InWant"] {
            git(&["-C", &source, "config", setting, "true"]);
        }
        for text in ["one", "two"] {
            fs::write(dir.join("source/file"), text).unwrap();
            git(&["-C", &source, "add", "file"]);
            git(&["-C", &source, "commit", "--quiet", "-m", text]);
            if text == "one" {
                let url = format!("file://{source}");
                git(&[&["clone", "--quiet"][..], options, &[&url, &work]].concat());
            }
        }
        fs::write(
            dir.join("ssh"),
            format!(
                "cd '{}'\n\
                 [ -s answers ] || exec sleep 300\n\
                 sed 1d answers >left && mv left answers\n\
                 for command; do :; done\n\
                 exec sh -c \"$command\"\n",
                dir.display()
            ),
        )
        .unwrap();
        let ssh = format!("/bin/sh '{}'", path("ssh"));
        git(&["-C", &work, "config", "core.sshCommand", &ssh]);
        git(&["-C", &work, "config", "ssh.variant", "ssh"]);
        let url = format!("ssh://example.invalid{source}");
        git(&["-C", &work, "remote", "set-url", "origin", &url]);
        (dir.join("work"), dir.join("answers"))
    }

    #[cfg(unix)]
    #[test]
    fn self_update_that_stands_still_ends_and_the_next_one_completes() {
        // (a full clone, silent at once) and (a partial one, silent when the
        // files of the fetched commit are asked for)
        for (options, answered) in [(&[][..], ""), (&["--filter=blob:none"][..], "fetch\n")] {
            let (work, answers) = outdated_checkout("self-update-still", options);
            fs::write(&answers, answered).unwrap();
            let update =
                || source_checkout_within(&work, &Process, Duration::from_secs(2)).unwrap();
            let file = || fs::read_to_string(work.join("file")).unwrap();

            let stopped = update();
            assert_eq!(stopped.outcome, Outcome::PullStopped, "{options:?}");
            assert!(!stopped.checked(), "the next update must try again");
            assert_eq!(file(), "one");

            fs::write(&answers, "fetch\nfiles\nmore\n").unwrap();
            let pulled = update();
            assert_eq!(pulled.outcome, Outcome::Pulled, "{options:?}");
            assert!(pulled.checked());
            assert_eq!(file(), "two");
            let log = fs::read_to_string(work.join(".git/logs/HEAD")).unwrap();
            assert!(
                log.ends_with("\tpull --ff-only --quiet: Fast-forward\n"),
                "{log}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn self_update_of_a_sparse_partial_clone_leaves_out_what_is_not_checked_out() {
        let (work, answers) =
            outdated_checkout("self-update-sparse", &["--filter=blob:none", "--sparse"]);
        let target = work.to_str().unwrap();
        let set = [
            "-C",
            target,
            "sparse-checkout",
            "set",
            "--no-cone",
            "/other",
        ];
        assert!(Process.run("git", &set, None).unwrap().success);
        fs::write(&answers, "fetch\n").unwrap();

        let update = source_checkout_within(&work, &Process, Duration::from_secs(2)).unwrap();

        assert_eq!(update.outcome, Outcome::Pulled);
        assert!(!work.join("file").exists());
    }

    #[test]
    fn target_prefers_git_checkout_over_metadata() {
        let dir = checkout("target-git");
        write(&dir, &Metadata::new(Method::Release)).unwrap();

        assert_eq!(target(&dir).unwrap(), Target::SourceCheckout);
    }

    #[test]
    fn target_uses_release_metadata_for_archive_installs() {
        let dir = temp_dir("target-release");
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.23".to_owned());
        write(&dir, &metadata).unwrap();

        assert_eq!(target(&dir).unwrap(), Target::ReleaseArchive(metadata));
    }

    #[test]
    fn target_reports_missing_and_invalid_metadata_clearly() {
        let missing = target(&temp_dir("target-missing")).unwrap();
        assert!(
            matches!(missing, Target::Unsupported { reason } if reason.contains("no install metadata"))
        );

        let invalid = temp_dir("target-invalid");
        fs::write(
            invalid.join(".shdeps-install.json"),
            r#"{"schema":2,"method":"release"}"#,
        )
        .unwrap();
        let invalid_target = target(&invalid).unwrap();
        assert!(
            matches!(invalid_target, Target::Unsupported { reason } if reason.contains("invalid install metadata"))
        );
    }

    #[test]
    fn target_rejects_metadata_methods_without_safe_update_path() {
        let git = temp_dir("target-metadata-git");
        write(&git, &Metadata::new(Method::Git)).unwrap();
        let git_target = target(&git).unwrap();
        assert!(
            matches!(git_target, Target::Unsupported { reason } if reason.contains(".git is missing"))
        );

        let manual = temp_dir("target-manual");
        write(&manual, &Metadata::new(Method::Manual)).unwrap();
        let manual_target = target(&manual).unwrap();
        assert!(
            matches!(manual_target, Target::Unsupported { reason } if reason.contains("manual installs are not self-updatable"))
        );
    }

    #[test]
    fn release_selection_skips_drafts_and_prereleases() {
        let decision = select_release(
            &[
                release("v2026.05.24", true, false),
                release("v2026.05.25", false, true),
                release("v2026.05.23", false, false),
            ],
            Some("v2026.05.22"),
        );

        assert_eq!(
            decision,
            ReleaseDecision::Update(release("v2026.05.23", false, false))
        );
    }

    #[test]
    fn release_selection_reports_no_selectable_release() {
        let decision = select_release(
            &[
                release("v2026.05.24", true, false),
                release("v2026.05.25", false, true),
            ],
            Some("v2026.05.22"),
        );

        assert_eq!(decision, ReleaseDecision::NoSelectableRelease);
    }

    #[test]
    fn release_selection_refuses_equal_or_older_tags() {
        assert_eq!(
            select_release(&[release("v2026.05.22", false, false)], Some("v2026.05.23")),
            ReleaseDecision::NoUpdate {
                current: "v2026.05.23".to_owned(),
                candidate: "v2026.05.22".to_owned(),
            }
        );
        assert_eq!(
            select_release(&[release("v2026.05.23", false, false)], Some("v2026.05.23")),
            ReleaseDecision::NoUpdate {
                current: "v2026.05.23".to_owned(),
                candidate: "v2026.05.23".to_owned(),
            }
        );
    }

    #[test]
    fn release_selection_uses_natural_tag_order_not_plain_lexical_order() {
        let decision = select_release(
            &[
                release("v2026.05.9", false, false),
                release("v2026.05.10", false, false),
            ],
            Some("v2026.05.8"),
        );

        assert_eq!(
            decision,
            ReleaseDecision::Update(release("v2026.05.10", false, false))
        );
    }

    #[test]
    fn release_selection_allows_update_when_current_tag_is_unknown() {
        let decision = select_release(&[release("v2026.05.23", false, false)], None);

        assert_eq!(
            decision,
            ReleaseDecision::Update(release("v2026.05.23", false, false))
        );
    }

    #[test]
    fn archive_selection_returns_update_with_exact_platform_pair() {
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.23".to_owned());
        let env = FakeEnv::new()
            .with_var("SHDEPS_TEST_PLATFORM", "linux")
            .with_command("uname -m", "x86_64");

        let decision = select_archive(
            &[release_with_assets("v2026.05.24", &["linux-x86_64-musl"])],
            &metadata,
            &env,
        );

        assert_eq!(
            decision,
            ArchiveDecision::Update {
                release: release_with_assets("v2026.05.24", &["linux-x86_64-musl"]),
                pair: Pair {
                    archive_name: "shdeps-v2026.05.24-linux-x86_64-musl.tar.gz".to_owned(),
                    archive_url: "https://github.com/owner/tool/releases/download/v1/shdeps-v2026.05.24-linux-x86_64-musl.tar.gz"
                        .to_owned(),
                    archive_api_url: None,
                    checksum_name: "shdeps-v2026.05.24-linux-x86_64-musl.tar.gz.sha256".to_owned(),
                    checksum_url:
                        "https://github.com/owner/tool/releases/download/v1/shdeps-v2026.05.24-linux-x86_64-musl.tar.gz.sha256"
                            .to_owned(),
                    checksum_api_url: None,
                },
            }
        );
    }

    #[test]
    fn archive_selection_preserves_no_update_and_platform_errors() {
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.24".to_owned());
        let linux = FakeEnv::new()
            .with_var("SHDEPS_TEST_PLATFORM", "linux")
            .with_command("uname -m", "x86_64");
        let freebsd = FakeEnv::new()
            .with_var("SHDEPS_TEST_PLATFORM", "freebsd")
            .with_command("uname -m", "x86_64");

        assert_eq!(
            select_archive(
                &[release_with_assets("v2026.05.24", &["linux-x86_64-musl"])],
                &metadata,
                &linux,
            ),
            ArchiveDecision::NoUpdate {
                current: "v2026.05.24".to_owned(),
                candidate: "v2026.05.24".to_owned(),
            }
        );
        metadata.tag = Some("v2026.05.23".to_owned());
        assert_eq!(
            select_archive(
                &[release_with_assets("v2026.05.24", &["linux-x86_64-musl"])],
                &metadata,
                &freebsd,
            ),
            ArchiveDecision::UnsupportedPlatform
        );
    }

    #[test]
    fn archive_selection_reports_missing_artifact_for_latest_release() {
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.23".to_owned());
        let env = FakeEnv::new()
            .with_var("SHDEPS_TEST_PLATFORM", "macos")
            .with_command("uname -m", "arm64");

        let decision = select_archive(
            &[release_with_assets("v2026.05.24", &["linux-x86_64-musl"])],
            &metadata,
            &env,
        );

        assert_eq!(
            decision,
            ArchiveDecision::NoSupportedArtifact {
                tag: "v2026.05.24".to_owned(),
                platform_label: "macos-aarch64".to_owned(),
            }
        );
    }

    #[test]
    fn release_archive_self_update_returns_no_update_without_download() {
        let dir = temp_dir("release-no-update");
        fs::create_dir_all(dir.join("man/man1")).unwrap();
        fs::create_dir_all(dir.join("lua/shdeps")).unwrap();
        fs::write(dir.join("shdeps"), "current binary").unwrap();
        fs::write(dir.join("shdeps.sh"), "current shim").unwrap();
        fs::write(dir.join("install.sh"), "install").unwrap();
        fs::write(dir.join("README.md"), "readme").unwrap();
        fs::write(dir.join("LICENSE"), "license").unwrap();
        fs::write(dir.join("man/man1/shdeps.1"), "man").unwrap();
        fs::write(dir.join("lua/shdeps.lua"), "return {}").unwrap();
        fs::write(dir.join("lua/shdeps/core.lua"), "return {}").unwrap();
        fs::write(dir.join("lua/shdeps/bootstrap.lua"), "return {}").unwrap();
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.24".to_owned());
        metadata.repo = Some("cgraf78/shdeps".to_owned());
        let env = FakeEnv::new()
            .with_var("GH_TOKEN", "token")
            .with_var("SHDEPS_TEST_PLATFORM", "linux")
            .with_command("uname -m", "x86_64");
        let client = FakeClient::new().with(
            "https://api.github.com/repos/cgraf78/shdeps/releases?per_page=100",
            releases_json("v2026.05.24").into_bytes(),
        );

        let summary = release_archive(
            &dir,
            &Record::new(&dir, "shdeps"),
            None,
            &metadata,
            &env,
            &FakeRunner::default(),
            &client,
        )
        .unwrap();

        assert_eq!(
            summary.outcome,
            ReleaseArchiveOutcome::NoUpdate {
                current: "v2026.05.24".to_owned(),
                candidate: "v2026.05.24".to_owned(),
            }
        );
        assert_eq!(summary.exit_code(), 0);
        assert_eq!(
            client.urls(),
            vec!["https://api.github.com/repos/cgraf78/shdeps/releases?per_page=100"]
        );
    }

    #[test]
    fn release_archive_self_update_keeps_the_live_install_when_the_new_binary_does_not_start() {
        let refused = |approval| Obstacle::Refused {
            sha256: checksum::sha256_hex(b"new binary"),
            approval,
        };
        let reason = "no loader".to_owned();
        for (launch, verdict, obstacle, launches) in [
            (Launch::Refused, None, refused(Approval::Unnoticed), 1),
            // Its answer makes a start unnecessary.
            (
                Launch::Refused,
                Some(Verdict::Refuses),
                refused(Approval::Noticed),
                0,
            ),
            // The installed program is started too, to see that it can.
            (
                Launch::Impossible(StartFailure {
                    kind: Kind::Library,
                    reason: reason.clone(),
                }),
                None,
                Obstacle::CannotStart { reason },
                2,
            ),
        ] {
            assert_self_update_keeps_the_live_install(launch, verdict, &obstacle, launches);
        }
    }

    fn assert_self_update_keeps_the_live_install(
        launch: Launch,
        verdict: Option<Verdict>,
        obstacle: &Obstacle,
        launch_count: usize,
    ) {
        let root = temp_dir("release-update-refused");
        let dir = root.join("shdeps");
        fs::create_dir_all(&dir).unwrap();
        let live = dir.join("shdeps");
        fs::write(&live, "old binary").unwrap();
        fs::set_permissions(&live, fs::Permissions::from_mode(0o755)).unwrap();
        let state = root.join("state");
        let record = Record::new(&state, "shdeps");
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.23".to_owned());
        let env = FakeEnv::new()
            .with_var("SHDEPS_TEST_PLATFORM", "linux")
            .with_command("uname -m", "x86_64");
        let archive_name = "shdeps-v2026.05.24-linux-x86_64-musl.tar.gz";
        let archive_url =
            format!("https://github.com/owner/tool/releases/download/v1/{archive_name}");
        let archive = release_tar();
        let checksum = format!("{}  {archive_name}\n", checksum::sha256_hex(&archive));
        let client = FakeClient::new()
            .with(
                "https://api.github.com/repos/cgraf78/shdeps/releases?per_page=100",
                releases_json("v2026.05.24").into_bytes(),
            )
            .with(&archive_url, archive)
            .with(&format!("{archive_url}.sha256"), checksum.into_bytes());
        let refusing = FakeRunner {
            new_launch: Some(launch),
            verdict,
            ..FakeRunner::default()
        };

        // The second, unattended run only repeats the message.
        for now in [1_000, 2_000] {
            let summary = release_archive(
                &dir,
                &record,
                Some(now),
                &metadata,
                &env,
                &refusing,
                &client,
            )
            .unwrap();

            assert_eq!(
                summary.outcome,
                ReleaseArchiveOutcome::Kept {
                    tag: "v2026.05.24".to_owned(),
                    obstacle: obstacle.clone(),
                }
            );
            assert_eq!(summary.exit_code(), 1);
            assert_eq!(fs::read(&live).unwrap(), b"old binary");
        }
        let launches = refusing.launches.lock().unwrap();
        assert_eq!(launches.len(), launch_count, "{launches:?}");
        assert!(
            launches
                .iter()
                .all(|(_, args)| args == &["__api", "version"])
        );
        assert_eq!(
            client
                .urls()
                .iter()
                .filter(|url| **url == archive_url)
                .count(),
            1
        );
        let mut left = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        left.sort();
        assert_eq!(left, ["shdeps", "state"], "staging must be removed");

        // An explicit `self-update` tries again and installs once allowed, and
        // so does the next update after the approval of a program that waits.
        let allowing = FakeRunner {
            verdict: verdict.map(|_| Verdict::Allows),
            ..FakeRunner::default()
        };
        let summary = release_archive(
            &dir,
            &record,
            verdict.map(|_| 2_001),
            &metadata,
            &env,
            &allowing,
            &client,
        )
        .unwrap();
        assert!(matches!(
            summary.outcome,
            ReleaseArchiveOutcome::Updated { .. }
        ));
        assert_eq!(fs::read(&live).unwrap(), b"new binary");
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
    }

    #[test]
    fn release_archive_self_update_stages_and_activates_release() {
        let root = temp_dir("release-update-root");
        let dir = root.join("shdeps");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("old"), "old").unwrap();
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.23".to_owned());
        metadata.repo = Some("cgraf78/shdeps".to_owned());
        let env = FakeEnv::new()
            .with_var("GH_TOKEN", "token")
            .with_var("SHDEPS_TEST_PLATFORM", "linux")
            .with_command("uname -m", "x86_64");
        let archive_name = "shdeps-v2026.05.24-linux-x86_64-musl.tar.gz";
        let checksum_name = format!("{archive_name}.sha256");
        let archive = release_tar();
        let checksum = format!("{}  {archive_name}\n", checksum::sha256_hex(&archive));
        let client = FakeClient::new()
            .with(
                "https://api.github.com/repos/cgraf78/shdeps/releases?per_page=100",
                releases_json("v2026.05.24").into_bytes(),
            )
            .with(
                &format!("https://github.com/owner/tool/releases/download/v1/{archive_name}"),
                archive,
            )
            .with(
                &format!("https://github.com/owner/tool/releases/download/v1/{checksum_name}"),
                checksum.into_bytes(),
            );

        let summary = release_archive(
            &dir,
            &Record::new(&root, "shdeps"),
            None,
            &metadata,
            &env,
            &FakeRunner::default(),
            &client,
        )
        .unwrap();

        assert_eq!(
            summary.outcome,
            ReleaseArchiveOutcome::Updated {
                tag: "v2026.05.24".to_owned()
            }
        );
        assert_eq!(
            fs::read_to_string(dir.join("shdeps")).unwrap(),
            "new binary"
        );
        assert!(!dir.join("old").exists());
        let written = crate::install_metadata::read(&dir).unwrap();
        assert!(
            matches!(written, crate::install_metadata::Read::Valid(metadata)
                if metadata.tag.as_deref() == Some("v2026.05.24")
                    && metadata.artifact_platform.as_deref() == Some("linux-x86_64-musl"))
        );
        assert_eq!(client.tokens(), vec![Some("token".to_owned()), None, None]);
    }

    #[test]
    fn release_archive_self_update_repairs_current_tag_missing_required_payload() {
        let root = temp_dir("release-repair-root");
        let dir = root.join("shdeps");
        fs::create_dir_all(dir.join("man/man1")).unwrap();
        fs::create_dir_all(dir.join("lua/shdeps")).unwrap();
        fs::write(dir.join("shdeps"), "current binary").unwrap();
        fs::write(dir.join("shdeps.sh"), "current shim").unwrap();
        fs::write(dir.join("install.sh"), "install").unwrap();
        fs::write(dir.join("README.md"), "readme").unwrap();
        fs::write(dir.join("LICENSE"), "license").unwrap();
        fs::write(dir.join("man/man1/shdeps.1"), "man").unwrap();
        fs::write(dir.join("lua/shdeps.lua"), "return {}").unwrap();
        fs::write(dir.join("lua/shdeps/core.lua"), "return {}").unwrap();
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.24".to_owned());
        metadata.repo = Some("cgraf78/shdeps".to_owned());
        let env = FakeEnv::new()
            .with_var("SHDEPS_TEST_PLATFORM", "linux")
            .with_command("uname -m", "x86_64");
        let archive_name = "shdeps-v2026.05.24-linux-x86_64-musl.tar.gz";
        let checksum_name = format!("{archive_name}.sha256");
        let archive = release_tar();
        let checksum = format!("{}  {archive_name}\n", checksum::sha256_hex(&archive));
        let client = FakeClient::new()
            .with(
                "https://api.github.com/repos/cgraf78/shdeps/releases?per_page=100",
                releases_json("v2026.05.24").into_bytes(),
            )
            .with(
                &format!("https://github.com/owner/tool/releases/download/v1/{archive_name}"),
                archive,
            )
            .with(
                &format!("https://github.com/owner/tool/releases/download/v1/{checksum_name}"),
                checksum.into_bytes(),
            );

        let summary = release_archive(
            &dir,
            &Record::new(&root, "shdeps"),
            None,
            &metadata,
            &env,
            &FakeRunner::default(),
            &client,
        )
        .unwrap();

        assert_eq!(
            summary.outcome,
            ReleaseArchiveOutcome::Repaired {
                tag: "v2026.05.24".to_owned(),
                missing: "lua/shdeps/bootstrap.lua".to_owned(),
            }
        );
        assert!(dir.join("lua/shdeps/bootstrap.lua").is_file());
        assert_eq!(
            fs::read_to_string(dir.join("shdeps")).unwrap(),
            "new binary"
        );
    }

    #[test]
    fn release_archive_self_update_keeps_existing_install_on_bad_archive() {
        let root = temp_dir("release-bad-archive-root");
        let dir = root.join("shdeps");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("shdeps"), "old binary").unwrap();
        fs::write(dir.join("shdeps.sh"), "old shim").unwrap();
        let mut metadata = Metadata::new(Method::Release);
        metadata.tag = Some("v2026.05.23".to_owned());
        metadata.repo = Some("cgraf78/shdeps".to_owned());
        let env = FakeEnv::new()
            .with_var("GH_TOKEN", "token")
            .with_var("SHDEPS_TEST_PLATFORM", "linux")
            .with_command("uname -m", "x86_64");
        let archive_name = "shdeps-v2026.05.24-linux-x86_64-musl.tar.gz";
        let checksum_name = format!("{archive_name}.sha256");
        let archive = release_tar();
        let client = FakeClient::new()
            .with(
                "https://api.github.com/repos/cgraf78/shdeps/releases?per_page=100",
                releases_json("v2026.05.24").into_bytes(),
            )
            .with(
                &format!("https://github.com/owner/tool/releases/download/v1/{archive_name}"),
                archive,
            )
            .with(
                &format!("https://github.com/owner/tool/releases/download/v1/{checksum_name}"),
                b"bad checksum".to_vec(),
            );

        let failure = release_archive(
            &dir,
            &Record::new(&root, "shdeps"),
            None,
            &metadata,
            &env,
            &FakeRunner::default(),
            &client,
        )
        .unwrap_err();

        // A release archive is untrusted until checksum verification and
        // required-file validation both pass. A bad candidate must never move
        // the current install aside, because `self-update` runs from automated
        // bootstrap paths where the old binary is the only recovery tool.
        assert!(matches!(
            failure,
            ReleaseArchiveFailure::Stage(crate::release_stage::Failure::ChecksumMismatch { .. })
        ));
        assert_eq!(
            fs::read_to_string(dir.join("shdeps")).unwrap(),
            "old binary"
        );
        assert_eq!(
            fs::read_to_string(dir.join("shdeps.sh")).unwrap(),
            "old shim"
        );
        assert!(fs::read_dir(&root).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".shdeps-stage")
        }));
    }

    fn checkout(name: &str) -> PathBuf {
        let dir = temp_dir(name);
        fs::create_dir_all(dir.join(".git")).unwrap();
        dir
    }

    fn executable(path: &Path) {
        fs::write(path, b"#!/bin/sh\n").unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn release(tag: &str, draft: bool, prerelease: bool) -> Release {
        Release {
            tag: tag.to_owned(),
            draft,
            prerelease,
            assets: Vec::new(),
        }
    }

    fn release_with_assets(tag: &str, platform_labels: &[&str]) -> Release {
        let assets = platform_labels
            .iter()
            .flat_map(|label| {
                let archive = format!("shdeps-{tag}-{label}.tar.gz");
                let checksum = format!("{archive}.sha256");
                [
                    Asset {
                        name: archive.clone(),
                        url: format!(
                            "https://github.com/owner/tool/releases/download/v1/{archive}"
                        ),
                        api_url: None,
                    },
                    Asset {
                        name: checksum.clone(),
                        url: format!(
                            "https://github.com/owner/tool/releases/download/v1/{checksum}"
                        ),
                        api_url: None,
                    },
                ]
            })
            .collect();

        Release {
            tag: tag.to_owned(),
            draft: false,
            prerelease: false,
            assets,
        }
    }

    #[derive(Default)]
    struct FakeEnv {
        vars: BTreeMap<String, OsString>,
        commands: BTreeMap<String, String>,
    }

    impl FakeEnv {
        fn new() -> Self {
            Self::default()
        }

        fn with_var(mut self, name: &str, value: &str) -> Self {
            self.vars.insert(name.to_owned(), OsString::from(value));
            self
        }

        fn with_command(mut self, command: &str, output: &str) -> Self {
            self.commands.insert(command.to_owned(), output.to_owned());
            self
        }
    }

    impl Env for FakeEnv {
        fn var_os(&self, name: &str) -> Option<OsString> {
            self.vars.get(name).cloned()
        }

        fn command_output(&self, command: &str, args: &[&str]) -> Option<String> {
            self.commands
                .get(&format!("{command} {}", args.join(" ")))
                .cloned()
        }

        fn read_to_string(&self, _path: &Path) -> Option<String> {
            None
        }
    }

    #[derive(Default)]
    struct FakeClient {
        responses: BTreeMap<String, Vec<u8>>,
        calls: std::sync::Mutex<Vec<(String, Option<String>)>>,
    }

    impl FakeClient {
        fn new() -> Self {
            Self::default()
        }

        fn with(mut self, url: &str, body: Vec<u8>) -> Self {
            self.responses.insert(url.to_owned(), body);
            self
        }

        fn urls(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(url, _)| url.clone())
                .collect()
        }

        fn tokens(&self) -> Vec<Option<String>> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(_, token)| token.clone())
                .collect()
        }
    }

    impl Client for FakeClient {
        fn get(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
            self.calls
                .lock()
                .unwrap()
                .push((url.to_owned(), token.map(ToOwned::to_owned)));
            self.responses
                .get(url)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, url.to_owned()))
        }
    }

    fn releases_json(tag: &str) -> String {
        let archive_name = format!("shdeps-{tag}-linux-x86_64-musl.tar.gz");
        format!(
            r#"[{{
              "tag_name": "{tag}",
              "draft": false,
              "prerelease": false,
              "assets": [
                {{"name":"{archive_name}","browser_download_url":"https://github.com/owner/tool/releases/download/v1/{archive_name}"}},
                {{"name":"{archive_name}.sha256","browser_download_url":"https://github.com/owner/tool/releases/download/v1/{archive_name}.sha256"}}
              ]
            }}]"#
        )
    }

    fn release_tar() -> Vec<u8> {
        let files = [
            ("shdeps", &b"new binary"[..]),
            ("shdeps.sh", &b"shim"[..]),
            ("install.sh", &b"install"[..]),
            ("README.md", &b"readme"[..]),
            ("LICENSE", &b"license"[..]),
            ("man/man1/shdeps.1", &b"man"[..]),
            ("lua/shdeps.lua", &b"return {}"[..]),
            ("lua/shdeps/core.lua", &b"return {}"[..]),
            ("lua/shdeps/bootstrap.lua", &b"return {}"[..]),
        ];
        let mut tar = Vec::new();
        {
            let mut builder = Builder::new(&mut tar);
            for (path, body) in files {
                let mut header = Header::new_gnu();
                header.set_path(path).unwrap();
                header.set_size(body.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append(&header, body).unwrap();
            }
            builder.finish().unwrap();
        }

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar).unwrap();
        encoder.finish().unwrap()
    }

    fn temp_dir(name: &str) -> PathBuf {
        crate::test_support::temp_dir(&format!("shdeps-self-update-{name}"))
    }
}
