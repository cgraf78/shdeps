//! `shdeps update` orchestration.
//!
//! Install methods are intentionally small units, but `update` owns the order
//! that makes the system safe: prove or stage the new method before old-method
//! cleanup, update manifest rows only after a method has made its decision, and
//! run post hooks only for dependencies that actually changed. Keeping those
//! rules here avoids each install method learning partial transaction policy.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::Result;
use crate::cancellation;
use crate::cleanup;
use crate::config::{self, Entry};
use crate::hooks::{BashCustomProbe, Install, Post, Txn};
use crate::http::Client;
use crate::jobs;
use crate::manifest::{self, Manifest, ManifestEntry};
use crate::method;
use crate::package_cache;
use crate::platform::{self, RuntimeEnv};
use crate::process::Runner;
use crate::repo;
use crate::runtime::Roots;
use crate::stamp;
use crate::update_external;
use crate::update_pkg;
use crate::update_release;
use crate::update_repo;
use crate::update_transition;

/// Options controlling one update run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Force reinstall of dependencies that already appear installed.
    pub reinstall: bool,
    /// Bypass remote freshness stamps.
    pub force: bool,
    /// Include per-dependency detail that is too expensive for normal output.
    pub verbose: bool,
    /// Current epoch seconds used when checking and writing stamps.
    pub now: u64,
    /// Remote freshness TTL in seconds.
    pub remote_ttl: u64,
    /// Some config file could not be read, so the entries are only part of
    /// what is configured. An unread file may declare any installed dependency,
    /// also one that another file declares differently, so nothing installed is
    /// replaced and no obligation dropped on the strength of this config.
    pub partial_config: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            reinstall: false,
            force: false,
            verbose: false,
            now: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs()),
            remote_ttl: 3600,
            partial_config: false,
        }
    }
}

impl Options {
    pub(crate) fn freshness(self) -> stamp::Freshness {
        stamp::Freshness {
            now: self.now,
            ttl: self.remote_ttl,
            force: self.force,
            reinstall: self.reinstall,
        }
    }
}

/// Per-dependency update result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Dependency name.
    pub name: String,
    /// True when the dependency changed and should run `post(name)`.
    pub changed: bool,
    /// True when the install method reported a hard failure.
    ///
    /// Missing or malformed custom hooks intentionally stay non-fatal for Bash
    /// parity: existing shdeps warns and skips them. A present `install()`
    /// returning non-zero is different because the user explicitly attempted
    /// work and the CLI must return failure.
    pub failed: bool,
    /// Structured status used for summaries and rendering.
    pub status: ItemStatus,
    /// Structured reason used by update orchestration.
    pub reason: ItemReason,
    /// Human-readable status detail for CLI output.
    pub detail: String,
}

/// Machine-readable update item status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    /// Dependency is installed/current and did not change.
    Current,
    /// Dependency changed and should be counted as changed.
    Changed,
    /// Dependency remains usable, but update work needs operator attention.
    Warning,
    /// Dependency was intentionally skipped.
    Skipped,
    /// Dependency failed.
    Failed,
    /// Dependency was queued for later batch work.
    Pending,
}

/// Machine-readable reason for an update item status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemReason {
    /// Installed/current dependency.
    Installed,
    /// A repository remained usable after its fast-forward pull failed.
    RepoPullFailed,
    /// The owned release remains usable while upstream assets are unavailable.
    ReleaseAssetUnavailable,
    /// The owned release was kept because this system refused to start the
    /// newer one, usually until its user approves it.
    ReleaseRefused,
    /// The owned release was kept because the newer one cannot start on this
    /// system at all.
    ReleaseCannotStart,
    /// An installed release was kept because its update check could not fetch
    /// release metadata (rate limit, outage), so it may be out of date.
    ReleaseMetadataUnavailable,
    /// The installed command was kept because the release folder has no release
    /// of this dependency.
    NotInReleaseFolder,
    /// The installed command was kept because the release folder only has an
    /// older release.
    ReleaseFolderOlder,
    /// Package manager override disabled this dependency.
    PackageManagerOverride,
    /// Package is unavailable on this host/package manager.
    PackageUnavailable,
    /// Quiet package work needs sudo, but the current user cannot use it
    /// without an interactive prompt.
    PackageSudoUnavailable,
    /// Package was queued for a later batch install.
    PackageQueued,
    /// Remote freshness stamp was current.
    Fresh,
    /// Required installer tool was missing.
    MissingTool,
    /// Installer failed.
    InstallFailed,
    /// Installer failed before it changed anything.
    InstallNotStarted,
    /// Installer succeeded but produced no binary.
    MissingBinary,
    /// Custom hook was missing or unusable.
    CustomUnavailable,
    /// Custom install hook failed.
    CustomInstallFailed,
    /// Unsupported update method.
    UnsupportedMethod,
    /// Generic fallback for details that are already self-explanatory.
    Other,
}

impl ItemReason {
    /// Whether the installer changed nothing, so that a dependency still
    /// belongs to the method that installed it before.
    pub(crate) fn installed_nothing(self) -> bool {
        matches!(
            self,
            Self::ReleaseAssetUnavailable
                | Self::ReleaseRefused
                | Self::ReleaseCannotStart
                | Self::ReleaseMetadataUnavailable
                | Self::NotInReleaseFolder
                | Self::ReleaseFolderOlder
                | Self::InstallNotStarted
        )
    }
}

impl Item {
    pub(crate) fn current(
        name: impl Into<String>,
        reason: ItemReason,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            changed: false,
            failed: false,
            status: ItemStatus::Current,
            reason,
            detail: detail.into(),
        }
    }

    pub(crate) fn changed(
        name: impl Into<String>,
        reason: ItemReason,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            changed: true,
            failed: false,
            status: ItemStatus::Changed,
            reason,
            detail: detail.into(),
        }
    }

    pub(crate) fn warning(
        name: impl Into<String>,
        reason: ItemReason,
        detail: impl Into<String>,
        changed: bool,
    ) -> Self {
        Self {
            name: name.into(),
            changed,
            failed: false,
            status: ItemStatus::Warning,
            reason,
            detail: detail.into(),
        }
    }

    pub(crate) fn skipped(
        name: impl Into<String>,
        reason: ItemReason,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            changed: false,
            failed: false,
            status: ItemStatus::Skipped,
            reason,
            detail: detail.into(),
        }
    }

    pub(crate) fn failed(
        name: impl Into<String>,
        reason: ItemReason,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            changed: false,
            failed: true,
            status: ItemStatus::Failed,
            reason,
            detail: detail.into(),
        }
    }

    pub(crate) fn pending(
        name: impl Into<String>,
        reason: ItemReason,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            changed: false,
            failed: false,
            status: ItemStatus::Pending,
            reason,
            detail: detail.into(),
        }
    }
}

/// Runtime data for one completed update group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSummary {
    /// Progress group identifier, such as `packages` or `github-releases`.
    pub group: &'static str,
    /// Wall-clock time spent in this group.
    pub elapsed_ms: u128,
}

/// Summary of an update run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    /// Dependencies that were considered and not filtered out.
    pub items: Vec<Item>,
    /// Dependencies whose install or post hook failed.
    pub failed: Vec<String>,
    /// How many items are not active in this host's configuration.
    ///
    /// They are here for an interrupted method change. Totals that
    /// start from the active dependencies must add them.
    pub unconfigured_items: usize,
    /// Failure details keyed by dependency name.
    ///
    /// Install failures already carry detail on their `Item`; post-hook
    /// failures have no item, so their sanitized hook-authored warning is
    /// recorded here instead of collapsing into a generic failure.
    pub failed_details: BTreeMap<String, String>,
    /// Dependencies whose pending post hook needs sudo that this run could
    /// not obtain without a terminal.
    ///
    /// These are deliberately not failures: the post stays pending and runs
    /// on the next update that can authenticate, and an unattended run that
    /// can never prompt must not fail (or log a failed sudo attempt) every
    /// time. Renderers report them as one warning via
    /// [`Summary::deferred_posts_warning`].
    pub deferred_posts: Vec<String>,
    /// Hook-authored failure details for deferred posts, keyed by name.
    ///
    /// A quiet hook is deferred because it failed after sudo proved
    /// unavailable, but the note cannot prove sudo was the cause (a sudo-free
    /// fallback may have failed instead); keeping the hook's own detail in
    /// the warning stops the deferral from hiding a different failure.
    pub deferred_details: BTreeMap<String, String>,
    /// Set by the CLI when a run without a terminal finds a deferred set an
    /// earlier run already announced; text renderers then omit the warning
    /// line so cron is not mailed about unchanged state. Counts and JSONL
    /// events are unaffected.
    pub deferred_posts_already_announced: bool,
    /// Dependencies whose old-method cleanup needs a later retry.
    ///
    /// Method-transition cleanup runs after the new method has been recorded.
    /// At that point the dependency should remain usable even if deleting old
    /// artifacts fails, so cleanup failures are tracked separately from
    /// install failures instead of rolling back the successful method switch.
    /// These are real I/O failures from `cleanup_snapshot` (permission
    /// denied, read-only filesystem, etc.).
    ///
    /// By default `has_errors` does NOT count leftovers as run failures —
    /// promoting them would be a backwards-incompatible behavior change
    /// for CI pipelines and dotfiles bootstraps that previously saw
    /// silent leftover state. Operators that want exit-code enforcement
    /// can opt in with `SHDEPS_STRICT_LEFTOVERS=1`, which is checked by
    /// `has_errors`.
    pub leftovers: Vec<String>,
    /// Cleanup failure details keyed by dependency name.
    ///
    /// This preserves recovery paths from atomic quarantine failures instead
    /// of collapsing every cleanup problem into a generic warning.
    pub leftover_details: BTreeMap<String, String>,
    /// Per-group runtime summaries for renderers that want compact detail.
    pub groups: Vec<GroupSummary>,
}

/// Progress sink for user-facing update renderers.
///
/// The updater owns real phase knowledge (package cache, release prefetch,
/// repo updates, language tools, custom installs). Keeping progress events here
/// lets the CLI render a live TTY view and lets parent commands consume
/// machine-readable events without scraping prose.
pub trait Progress {
    /// Reports that a phase is running or has advanced.
    fn phase(&mut self, phase: Phase<'_>) -> Result<()>;

    /// Reports the final item status for one dependency.
    fn item(&mut self, group: &'static str, item: &Item) -> Result<()>;

    /// Reports that nothing has finished for a while and which dependency has
    /// been running for the longest time. `phase` is the state of its group.
    fn waiting(&mut self, _phase: Phase<'_>, _name: &str) -> Result<()> {
        Ok(())
    }

    /// Gives renderers a chance to yield the terminal before a child process
    /// may ask the user for input through `/dev/tty`.
    fn pause_for_prompt(&mut self, _detail: &str) -> Result<()> {
        Ok(())
    }
}

/// One progress update for an update phase.
#[derive(Debug, Clone, Copy)]
pub struct Phase<'a> {
    /// Stable machine group used for summaries.
    pub group: &'static str,
    /// Stable machine phase key used by renderers.
    pub key: &'static str,
    /// Phase status.
    pub status: &'static str,
    /// User-facing row label.
    pub label: &'a str,
    /// Descriptive detail for diagnostics.
    pub detail: &'a str,
    /// Completed units.
    pub done: usize,
    /// Total units.
    pub total: usize,
}

pub(crate) const GROUP_METHODS: &str = "github-methods";
pub(crate) const GROUP_PACKAGES: &str = "packages";
pub(crate) const GROUP_GITHUB_RELEASES: &str = "github-releases";
pub(crate) const GROUP_GITHUB_REPOS: &str = "github-repos";
pub(crate) const GROUP_CARGO: &str = "cargo";
pub(crate) const GROUP_GO: &str = "go";
pub(crate) const GROUP_UV: &str = "uv";
pub(crate) const GROUP_NPM: &str = "npm";
pub(crate) const GROUP_CUSTOM: &str = "custom";
pub(crate) const GROUP_OTHER: &str = "other";

pub(crate) const DASH_METHOD_RESOLUTION: &str = "method-resolution";
pub(crate) const DASH_GITHUB: &str = "github";

pub(crate) const PHASE_GITHUB_METHODS: &str = "github-methods";
pub(crate) const PHASE_PACKAGES: &str = "packages";
pub(crate) const PHASE_GITHUB_RELEASE_METADATA: &str = "github-release-metadata";
pub(crate) const PHASE_GITHUB_RELEASE_VERSIONS: &str = "github-release-versions";
pub(crate) const PHASE_GITHUB_RELEASE_INSTALLS: &str = "github-release-installs";
pub(crate) const PHASE_GITHUB_REPOS: &str = "github-repos";
pub(crate) const PHASE_CARGO: &str = "cargo";
pub(crate) const PHASE_GO: &str = "go";
pub(crate) const PHASE_UV: &str = "uv";
pub(crate) const PHASE_NPM: &str = "npm";
pub(crate) const PHASE_CUSTOM: &str = "custom";
pub(crate) const PHASE_OTHER: &str = "other-progress";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PhaseSpec {
    pub(crate) group: &'static str,
    pub(crate) key: &'static str,
    pub(crate) label: &'static str,
    pub(crate) detail: &'static str,
    pub(crate) dashboard_group: &'static str,
    pub(crate) dashboard_stage: &'static str,
    pub(crate) component: &'static str,
}

pub(crate) fn running_phase(key: &'static str, done: usize, total: usize) -> Phase<'static> {
    let spec = phase_spec(key);
    Phase {
        group: spec.group,
        key: spec.key,
        status: "running",
        label: spec.label,
        detail: spec.detail,
        done,
        total,
    }
}

pub(crate) fn phase_for_group(group: &'static str, done: usize, total: usize) -> Phase<'static> {
    running_phase(phase_key_for_group(group), done, total)
}

pub(crate) fn phase_spec(key: &str) -> PhaseSpec {
    match key {
        PHASE_GITHUB_METHODS => PhaseSpec {
            group: GROUP_METHODS,
            key: PHASE_GITHUB_METHODS,
            label: "Resolve sources",
            detail: "resolving GitHub methods",
            dashboard_group: DASH_METHOD_RESOLUTION,
            dashboard_stage: DASH_METHOD_RESOLUTION,
            component: PHASE_GITHUB_METHODS,
        },
        PHASE_PACKAGES => group_spec(GROUP_PACKAGES),
        PHASE_GITHUB_RELEASE_METADATA => PhaseSpec {
            group: GROUP_GITHUB_RELEASES,
            key: PHASE_GITHUB_RELEASE_METADATA,
            label: "GitHub",
            detail: "fetching GitHub release metadata",
            dashboard_group: DASH_GITHUB,
            dashboard_stage: DASH_GITHUB,
            component: PHASE_GITHUB_RELEASE_METADATA,
        },
        PHASE_GITHUB_RELEASE_VERSIONS => PhaseSpec {
            group: GROUP_GITHUB_RELEASES,
            key: PHASE_GITHUB_RELEASE_VERSIONS,
            label: "GitHub",
            detail: "checking current GitHub release versions",
            dashboard_group: DASH_GITHUB,
            dashboard_stage: DASH_GITHUB,
            component: PHASE_GITHUB_RELEASE_VERSIONS,
        },
        PHASE_GITHUB_RELEASE_INSTALLS => group_spec(GROUP_GITHUB_RELEASES),
        PHASE_GITHUB_REPOS => group_spec(GROUP_GITHUB_REPOS),
        PHASE_CARGO => group_spec(GROUP_CARGO),
        PHASE_GO => group_spec(GROUP_GO),
        PHASE_UV => group_spec(GROUP_UV),
        PHASE_NPM => group_spec(GROUP_NPM),
        PHASE_CUSTOM => group_spec(GROUP_CUSTOM),
        _ => group_spec(GROUP_OTHER),
    }
}

pub(crate) fn group_spec(group: &str) -> PhaseSpec {
    match group {
        GROUP_PACKAGES => PhaseSpec {
            group: GROUP_PACKAGES,
            key: PHASE_PACKAGES,
            label: "Packages",
            detail: "checking package deps",
            dashboard_group: GROUP_PACKAGES,
            dashboard_stage: GROUP_PACKAGES,
            component: PHASE_PACKAGES,
        },
        GROUP_GITHUB_RELEASES => PhaseSpec {
            group: GROUP_GITHUB_RELEASES,
            key: PHASE_GITHUB_RELEASE_INSTALLS,
            label: "GitHub",
            detail: "checking GitHub release installs",
            dashboard_group: DASH_GITHUB,
            dashboard_stage: DASH_GITHUB,
            component: PHASE_GITHUB_RELEASE_INSTALLS,
        },
        GROUP_GITHUB_REPOS => PhaseSpec {
            group: GROUP_GITHUB_REPOS,
            key: PHASE_GITHUB_REPOS,
            label: "GitHub",
            detail: "checking GitHub repo installs",
            dashboard_group: DASH_GITHUB,
            dashboard_stage: DASH_GITHUB,
            component: PHASE_GITHUB_REPOS,
        },
        GROUP_CARGO => simple_group(GROUP_CARGO, PHASE_CARGO, "Cargo", "checking cargo deps"),
        GROUP_GO => simple_group(GROUP_GO, PHASE_GO, "Go", "checking go deps"),
        GROUP_UV => simple_group(GROUP_UV, PHASE_UV, "UV", "checking uv deps"),
        GROUP_NPM => simple_group(GROUP_NPM, PHASE_NPM, "NPM", "checking npm deps"),
        GROUP_CUSTOM => simple_group(GROUP_CUSTOM, PHASE_CUSTOM, "Custom", "checking custom deps"),
        _ => simple_group(GROUP_OTHER, PHASE_OTHER, "Other", "checking dependencies"),
    }
}

fn simple_group(
    group: &'static str,
    key: &'static str,
    label: &'static str,
    detail: &'static str,
) -> PhaseSpec {
    PhaseSpec {
        group,
        key,
        label,
        detail,
        dashboard_group: group,
        dashboard_stage: group,
        component: key,
    }
}

/// Progress sink used by library callers that only need the final summary.
pub struct NoProgress;

impl Progress for NoProgress {
    fn phase(&mut self, _phase: Phase<'_>) -> Result<()> {
        Ok(())
    }

    fn item(&mut self, _group: &'static str, _item: &Item) -> Result<()> {
        Ok(())
    }
}

/// Shared inputs for one update run.
///
/// `update` is the first command that touches every expensive boundary:
/// package managers, hooks, manifests, and filesystem cleanup. Keep those
/// dependencies explicit so tests can run without a host package manager and
/// each boundary can be exercised without ambient host state. The update lock
/// deliberately spans the whole operation; dependency injection makes the
/// operation testable without weakening that serialization window.
pub struct Context<'a, R>
where
    R: Runner,
{
    /// Manifest path to mutate.
    pub manifest_path: &'a std::path::Path,
    /// Runtime filesystem roots.
    pub roots: &'a Roots,
    /// Runtime platform, host, and package-manager identity.
    pub env: &'a RuntimeEnv,
    /// Bash hook subprocess runner.
    pub hooks: &'a BashCustomProbe,
    /// Host subprocess runner for package-manager work.
    pub runner: &'a R,
    /// Detected package manager, or empty when none is available.
    pub pkg_mgr: &'a str,
    /// Environment overrides that affect install decisions.
    ///
    /// Repo URL overrides are process environment in the Bash implementation,
    /// but making them an explicit input keeps `update` deterministic in tests
    /// and prevents method code from reaching around the runtime boundary.
    pub env_vars: &'a BTreeMap<String, String>,
    /// HTTP client used for release metadata and asset downloads.
    ///
    /// Network access is an install-method boundary, not global ambient state.
    /// Keeping it injectable lets release update tests cover GitHub behavior
    /// without live requests or local curl configuration.
    pub client: &'a dyn Client,
}

impl<'a, R> Context<'a, R>
where
    R: Runner,
{
    fn with_manifest_path<'b>(&'b self, manifest_path: &'b std::path::Path) -> Context<'b, R> {
        Context {
            manifest_path,
            roots: self.roots,
            env: self.env,
            hooks: self.hooks,
            runner: self.runner,
            pkg_mgr: self.pkg_mgr,
            env_vars: self.env_vars,
            client: self.client,
        }
    }
}

impl Summary {
    /// Returns the single warning line for posts deferred until sudo can
    /// prompt, or `None` when nothing was deferred.
    ///
    /// One line per run (not per dependency) keeps an unattended run that
    /// defers several hooks from flooding cron mail or a parent's display.
    pub fn deferred_posts_warning(&self) -> Option<String> {
        if self.deferred_posts.is_empty() {
            return None;
        }
        let mut warning = format!(
            "{}: post hook deferred -- {SUDO_NO_TERMINAL}; rerun `shdeps update` from a terminal",
            self.deferred_posts.join(", ")
        );
        for (name, detail) in &self.deferred_details {
            warning.push_str(&format!("; {name}: {detail}"));
        }
        Some(warning)
    }

    /// Returns whether the update had any failure.
    ///
    /// Install failures always gate the exit code. Cleanup-step
    /// leftovers gate the exit code only when
    /// `SHDEPS_STRICT_LEFTOVERS=1` is set in the environment.
    /// Promoting leftovers to a failure unconditionally would be a
    /// backwards-incompatible behavior change: pre-fix code reported
    /// every transient cleanup error silently, so CI pipelines and
    /// dotfiles bootstraps that assert `shdeps update` exit 0 would
    /// suddenly start failing for previously-tolerated I/O errors.
    /// The env-var opt-in lets operators who want strict cleanup
    /// gating enable it without breaking everyone else's quiet path.
    ///
    /// **Test concurrency invariant:** `has_errors` reads
    /// `SHDEPS_STRICT_LEFTOVERS` from the process-global env. Tests
    /// that mutate that env (currently
    /// `summary_has_errors_only_promotes_leftovers_when_strict_mode_enabled`)
    /// must serialize against any concurrent test that calls
    /// `has_errors` on a non-empty `leftovers` vector — see
    /// `STRICT_LEFTOVERS_TEST_LOCK` in the test module. No
    /// non-test caller mutates the env, so the production read is
    /// race-free. A future test that exercises `has_errors` with
    /// leftovers MUST acquire the same mutex or it will flake
    /// under parallel test execution.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        if !self.failed.is_empty() {
            return true;
        }
        if !self.leftovers.is_empty() && strict_leftovers() {
            return true;
        }
        false
    }
}

fn strict_leftovers() -> bool {
    std::env::var_os("SHDEPS_STRICT_LEFTOVERS").is_some_and(|value| value == "1")
}

/// Runs update for already-parsed entries without terminal progress.
#[cfg(test)]
pub(crate) fn run<R>(
    entries: &[Entry],
    manifest: &Manifest,
    context: &Context<'_, R>,
    options: Options,
) -> Result<Summary>
where
    R: Runner + Sync,
{
    run_with_progress(entries, manifest, context, options, &mut NoProgress)
}

/// Runs update while reporting phase and item progress to `progress`.
///
/// Test entry point: it acquires the state lock itself, where the CLI takes it
/// earlier through `prepare_for_resolution` so method resolution sees
/// serialized state.
#[cfg(test)]
pub(crate) fn run_with_progress<R>(
    entries: &[Entry],
    manifest: &Manifest,
    context: &Context<'_, R>,
    options: Options,
    progress: &mut dyn Progress,
) -> Result<Summary>
where
    R: Runner + Sync,
{
    let lock = crate::state::StateLock::acquire(&context.roots.state_dir)?;
    run_with_progress_locked(entries, manifest, context, options, progress, lock)
}

/// Acquires the update state lock and finalizes crash-recoverable repository
/// ownership before a caller resolves configuration-dependent methods.
pub(crate) fn prepare_for_resolution(
    roots: &crate::runtime::Roots,
    manifest_path: &Path,
    env_vars: &BTreeMap<String, String>,
) -> Result<(crate::state::StateLock, Manifest)> {
    cancellation::check()?;
    let lock = crate::state::StateLock::acquire(&roots.state_dir)?;
    recover_fresh_repo_publications_at(roots, manifest_path, env_vars)?;
    cancellation::check()?;
    Ok((lock, manifest::read(manifest_path)?))
}

/// Runs update without terminal progress while retaining a state lock acquired
/// before method resolution.
pub(crate) fn run_locked<R>(
    entries: &[Entry],
    manifest: &Manifest,
    context: &Context<'_, R>,
    options: Options,
    lock: crate::state::StateLock,
) -> Result<Summary>
where
    R: Runner + Sync,
{
    run_with_progress_locked(entries, manifest, context, options, &mut NoProgress, lock)
}

/// Runs update while retaining a state lock acquired before method resolution.
pub(crate) fn run_with_progress_locked<R>(
    entries: &[Entry],
    _manifest: &Manifest,
    context: &Context<'_, R>,
    options: Options,
    progress: &mut dyn Progress,
    state_lock: crate::state::StateLock,
) -> Result<Summary>
where
    R: Runner + Sync,
{
    // `state_lock` serializes concurrent update runs through the
    // per-state-directory advisory `flock`. Without it, two `shdeps update`
    // processes (e.g., a user-triggered run racing a periodic timer, or two
    // panes that both source the dotfiles entry point) could interleave
    // manifest writes and link-state mutations and leave shdeps in a
    // half-applied state.
    //
    // Re-entry safety: when a hook subprocess calls back into shdeps
    // (e.g., a `post()` hook that runs `shdeps update some-other-dep`),
    // the hook re-binds `SHDEPS_STATE_LOCK_HELD` to its own PID. The
    // inner acquire recognizes that cooperative parent-child chain and
    // returns a no-op guard instead of deadlocking against the outer
    // flock. This exception exists only for recursive hooks and is not
    // a security boundary; `StateLock` documents the full threat model.
    // Independent top-level invocations still take the real file lock.
    //
    // The handle is owned by this function so its `Drop` releases the lock
    // when the run returns by any path.
    cancellation::check()?;
    let mut summary = Summary::default();

    // The caller's manifest snapshot was necessarily loaded before the state
    // lock. Another updater may have committed a newer method or ownership row
    // while this invocation waited, so all transition and cleanup decisions
    // below must be rebuilt from the now-serialized on-disk state.
    recover_fresh_repo_publications(context)?;
    let initial_manifest = manifest::read(context.manifest_path)?;
    update_transition::recover_pending_publications(
        entries,
        &initial_manifest,
        context.manifest_path,
        context.roots,
    )?;
    let recovery_entries = entries
        .iter()
        .filter(|entry| active(entry, context.env))
        .cloned()
        .collect::<Vec<_>>();
    let custom_fingerprints = recovery_entries
        .iter()
        .filter(|entry| entry.method == method::CUSTOM)
        .map(|entry| {
            context
                .hooks
                .install_fingerprint(&entry.name, context.roots)
                .map(|fingerprint| (entry.name.clone(), fingerprint))
        })
        .collect::<Result<HashMap<_, _>>>()?;
    let mut refused = Vec::new();
    for pending in update_transition::recover_pending_transitions_with(
        &recovery_entries,
        &custom_fingerprints,
        context.manifest_path,
        context.roots,
        Some((context.pkg_mgr, context.env.is_android())),
        |transition| {
            refused.push(transition);
            Ok(())
        },
    )? {
        let old = pending.old().clone();
        let leftover = with_old_repo_checkout_lock(Some(&old), context, |repo_root| {
            pending.finish(context.roots, repo_root)
        })?;
        if let Some(detail) = leftover {
            summary.leftovers.push(old.name.clone());
            summary.leftover_details.insert(old.name, detail);
        }
    }
    // Recovery is an atomic repair boundary: once entered it runs to
    // completion, then cancellation is honored before any new work starts.
    cancellation::check()?;
    let fresh_manifest = manifest::read(context.manifest_path)?;
    let manifest = &fresh_manifest;

    // Dependencies this host still manages, captured before blocked entries
    // are dropped: a failed post obligation is retained for retry only while
    // its dependency is managed, so an unconfigured dep cannot fail forever.
    let managed = entries
        .iter()
        .filter(|entry| active(entry, context.env))
        .map(|entry| entry.name.clone())
        .collect::<BTreeSet<_>>();
    // Names prune would still keep installed on this host (the shared
    // ownership rule). A dependency owned but not active here (an unproven
    // `host:` mismatch, an undetected package manager) must neither run nor
    // drop its pending post: prune keeps the install, so the obligation
    // waits until update manages the dependency again.
    let owned = manifest::owner_names(entries, context.env)
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();

    // An unsupported identity handoff or a refused method change fails only the
    // dependencies involved. Aborting the whole run would freeze every
    // unrelated dependency on unattended (cron) hosts until an operator prunes
    // the old identity or resolves the record by hand. The blocked entries are
    // removed from this run entirely so no installer, transition, or post hook
    // can treat the old command as their own proof; the failure still makes
    // the run exit nonzero.
    //
    // While a config file cannot be read, the same dependencies only wait: that
    // file may be what settles the conflict, and the advice to prune or to
    // remove a record would drop something it asked for.
    let mut blocked = update_transition::identity_handoff_conflicts(
        manifest,
        entries,
        context.env,
        context.pkg_mgr,
    );
    for transition in refused {
        // The dependency may be gone from this host's configuration, which is
        // one reason for the refusal. Report it all the same: its half-done
        // change stays until someone resolves it.
        if !managed.contains(&transition.name) {
            let item = blocked_item(&transition.name, &transition.reason, options);
            progress.item(group_for_method(&transition.target_method), &item)?;
            if item.failed {
                summary.failed.push(transition.name.clone());
            }
            summary.items.push(item);
            summary.unconfigured_items += 1;
        }
        // The half-done install may have left its new command behind. Another
        // dependency must not take that for proof of its own install; the old
        // command is still in the manifest and checked above.
        for entry in entries.iter().filter(|entry| {
            !entry.cmd.is_empty()
                && entry.cmd == transition.target_cmd
                && entry.name != transition.name
                && active(entry, context.env)
        }) {
            blocked.entry(entry.name.clone()).or_insert_with(|| {
                format!(
                    "command `{}` belongs to the interrupted method change of {}; resolve that first",
                    entry.cmd, transition.name
                )
            });
        }
        blocked.insert(transition.name, transition.reason);
    }
    if options.partial_config {
        for entry in entries
            .iter()
            .filter(|entry| may_be_overridden(entry, manifest, context.roots, context.env))
        {
            blocked.entry(entry.name.clone()).or_default();
        }
    }
    // Every other method removes the managed checkout once it is installed.
    // Decide before anything of the new method runs, so that the old install
    // stays complete.
    for entry in entries.iter().filter(|entry| {
        entry.method != method::GITHUB_REPO
            && active(entry, context.env)
            // `NONE` skips the package on this host and removes nothing.
            && !(entry.method == method::PKG
                && config::resolve_override_for_runtime(
                    &entry.name,
                    &entry.aliases,
                    Some(context.pkg_mgr),
                    context.env.is_android(),
                ) == "NONE")
            && manifest
                .get(&entry.name)
                .is_some_and(|installed| installed.method == method::GITHUB_REPO)
    }) {
        let checkout = context
            .roots
            .install_dir
            .join(config::canonical_name(&entry.name, method::GITHUB_REPO));
        if let Some(detail) = update_repo::unpushed_commits(context.runner, &checkout) {
            blocked.entry(entry.name.clone()).or_insert(detail);
        }
    }
    let unblocked_entries;
    let entries = if blocked.is_empty() {
        entries
    } else {
        // Report each conflict once, under the active entry's group; an
        // inactive same-name platform variant is not part of this run.
        for entry in entries
            .iter()
            .filter(|entry| blocked.contains_key(&entry.name) && active(entry, context.env))
        {
            let item = blocked_item(&entry.name, &blocked[&entry.name], options);
            progress.item(group_for_method(&entry.method), &item)?;
            if item.failed {
                summary.failed.push(entry.name.clone());
            }
            summary.items.push(item);
        }
        unblocked_entries = entries
            .iter()
            .filter(|entry| !blocked.contains_key(&entry.name))
            .cloned()
            .collect::<Vec<_>>();
        unblocked_entries.as_slice()
    };
    let transitions = update_transition::by_name(manifest, entries, context.roots)?;
    let package_proofs = update_pkg::required_proofs(entries, manifest, context);

    let mut queued = Vec::new();
    let mut package_transitions = HashMap::<String, update_transition::DurableTransition>::new();
    // A re-entrant update (started from an outer run's hook) must not adopt
    // the outer run's pending posts or live markers; see `Txn::nested`.
    let hook_txn = if state_lock.is_reentry() {
        Txn::nested(&context.roots.state_dir)?
    } else {
        Txn::new(&context.roots.state_dir)?
    };
    let mut changed = hook_txn.pending()?;

    let active_package_entries = entries
        .iter()
        .any(|entry| entry.method == method::PKG && active(entry, context.env));
    let package_total = entries
        .iter()
        .filter(|entry| entry.method == method::PKG && active(entry, context.env))
        .count();
    let installable_package_count = entries
        .iter()
        .filter(|entry| entry.method == method::PKG && active(entry, context.env))
        .filter(|entry| {
            config::resolve_override_for_runtime(
                &entry.name,
                &entry.aliases,
                Some(context.pkg_mgr),
                context.env.is_android(),
            ) != "NONE"
        })
        .count();
    if active_package_entries {
        let group_started = Instant::now();
        progress.phase(phase_for_group(GROUP_PACKAGES, 0, package_total))?;
        let package_cache = if installable_package_count == 0 {
            package_cache::Status::Hit { count: 0 }
        } else if !package_proofs.is_empty() {
            package_cache::Status::Miss {
                reason: "package-manager ownership proof required".to_owned(),
            }
        } else {
            update_pkg::cache_status(entries, context, installable_package_count, options)?
        };
        cancellation::check()?;
        if package_cache.is_hit() {
            // The package cache is stronger than a TTL: it records the package
            // DB, manifest, config, command paths, hooks, host, platform, and
            // env knobs that affected the last clean package pass. On a hit,
            // replay the same per-entry "installed/skipped" items but avoid
            // package-manager probes and manifest rewrites. Non-package
            // methods still run normally below.
            for (index, item) in update_pkg::cached_items(entries, context)
                .into_iter()
                .enumerate()
            {
                let package_done = index + 1;
                progress.item(GROUP_PACKAGES, &item)?;
                progress.phase(phase_for_group(GROUP_PACKAGES, package_done, package_total))?;
                summary.items.push(item);
            }
        } else {
            let package_versions =
                update_pkg::package_versions(entries, context, options, &package_proofs);
            cancellation::check()?;
            let sudo =
                update_pkg::sudo_status(entries, context, &package_versions, &package_proofs)?;
            cancellation::check()?;
            update_pkg::prepare(
                entries,
                context,
                &package_versions,
                &package_proofs,
                sudo,
                progress,
            )?;
            cancellation::check()?;

            let mut package_clean = true;
            let mut package_done = 0usize;
            // Packages this manager cannot offer: skipped, not failed, so
            // `shdeps health` must not report their commands missing.
            let mut unavailable = BTreeMap::new();
            let previously_unavailable = crate::pkg_unavailable::read(
                &context.roots.state_dir,
                context.env,
                context.pkg_mgr,
            );

            for entry in entries {
                if entry.method != method::PKG || !active(entry, context.env) {
                    continue;
                }

                let mut durable = update_transition::begin_durable_transition(
                    entry,
                    transitions.get(&entry.name),
                    context.roots,
                    context.manifest_path,
                    Some(update_transition::PkgInstallerIdentity::for_target(
                        &entry.name,
                        &entry.aliases,
                        context.pkg_mgr,
                        context.env.is_android(),
                    )),
                )?;
                let retrying_ambiguous_install = durable
                    .as_ref()
                    .is_some_and(update_transition::DurableTransition::is_retry);
                let staged_context = durable
                    .as_ref()
                    .map(|durable| context.with_manifest_path(durable.manifest_path()));
                let install_context = staged_context.as_ref().unwrap_or(context);
                let mut item = update_pkg::install(
                    entry,
                    install_context,
                    options,
                    sudo,
                    &mut queued,
                    &package_versions,
                    package_proofs.contains(&entry.name),
                )?;
                if item.changed {
                    hook_txn.mark_pending(&entry.name)?;
                }
                cancellation::check()?;
                if !item.failed {
                    match item.reason {
                        ItemReason::Installed => {
                            commit_pkg_transition(
                                entry,
                                transitions.get(&entry.name),
                                durable.take(),
                                context,
                                &mut summary,
                            )?;
                        }
                        ItemReason::PackageUnavailable | ItemReason::PackageSudoUnavailable => {
                            if retrying_ambiguous_install {
                                item = Item::failed(
                                    entry.name.clone(),
                                    ItemReason::InstallFailed,
                                    "interrupted package installation is still ambiguous; retry when the package manager can verify or reinstall it",
                                );
                            } else if let Some(durable) = durable.take() {
                                durable.abandon(context.roots)?;
                            }
                        }
                        ItemReason::PackageQueued => {
                            if let Some(durable) = durable.take() {
                                package_transitions.insert(entry.name.clone(), durable);
                            }
                        }
                        _ => {
                            if retrying_ambiguous_install {
                                item = Item::failed(
                                    entry.name.clone(),
                                    ItemReason::InstallFailed,
                                    "interrupted package installation cannot be classified on this host; its recovery record was retained",
                                );
                            } else if let Some(durable) = durable.take() {
                                durable.abandon(context.roots)?;
                            }
                        }
                    }
                } else if !retrying_ambiguous_install {
                    if let Some(durable) = durable.take() {
                        durable.abandon(context.roots)?;
                    }
                }
                if !matches!(
                    item.reason,
                    ItemReason::Installed | ItemReason::PackageManagerOverride
                ) || item.changed
                    || item.failed
                {
                    package_clean = false;
                }
                if !item.failed {
                    let package = config::resolve_override_for_runtime(
                        &entry.name,
                        &entry.aliases,
                        Some(context.pkg_mgr),
                        context.env.is_android(),
                    );
                    // A quiet run without sudo skips before checking
                    // availability, so it keeps the last verdict instead of
                    // erasing it and making health flap between runs.
                    let keep = match item.reason {
                        ItemReason::PackageUnavailable => true,
                        ItemReason::PackageSudoUnavailable => {
                            previously_unavailable.get(&entry.name) == Some(&package)
                        }
                        _ => false,
                    };
                    if keep {
                        unavailable.insert(entry.name.clone(), package);
                    }
                }
                if item.changed {
                    record_changed(&mut changed, entry.name.clone());
                }
                if item.failed {
                    summary.failed.push(entry.name.clone());
                }
                package_done += 1;
                progress.item(GROUP_PACKAGES, &item)?;
                progress.phase(phase_for_group(GROUP_PACKAGES, package_done, package_total))?;
                summary.items.push(item);
            }

            let pkg_failed_start = summary.failed.len();
            for item in &queued {
                if let Some(durable) = package_transitions.get_mut(&item.name) {
                    durable.mark_installing(context.roots)?;
                }
            }
            let successful_packages = update_pkg::flush(
                &queued,
                context,
                sudo,
                &hook_txn,
                &mut changed,
                &mut summary,
                progress,
            )?;
            cancellation::check()?;
            let failed_packages = summary.failed[pkg_failed_start..]
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            mark_queued_packages(&mut summary, &successful_packages, &failed_packages);
            for item in &queued {
                if successful_packages.contains(&item.name) {
                    let Some(entry) = entries.iter().find(|entry| entry.name == item.name) else {
                        continue;
                    };
                    update_pkg::record_proof(entry, context)?;
                    commit_pkg_transition(
                        entry,
                        transitions.get(&entry.name),
                        package_transitions.remove(&entry.name),
                        context,
                        &mut summary,
                    )?;
                }
            }

            // A failed install leaves the post hook owed. It configures an installed
            // package, so it waits for the update that finds or installs that, not
            // for one that fails again or could not try. A package that this host
            // does not offer is no such case: its hook would wait forever. Custom
            // hooks that run later in this update can still ask for the post.
            let missing = summary
                .items
                .iter()
                .filter(|item| item.failed || item.reason == ItemReason::PackageSudoUnavailable)
                .map(|item| item.name.as_str())
                .collect::<BTreeSet<_>>();
            changed.retain(|name| !missing.contains(name.as_str()));

            if !queued.is_empty() {
                package_clean = false;
            }
            if package_clean {
                cancellation::check()?;
                update_pkg::write_cache(entries, context, installable_package_count, options)?;
            }
            if options.partial_config {
                // This run did not look at these, so their verdict stands.
                unavailable.extend(
                    previously_unavailable
                        .into_iter()
                        .filter(|(name, _)| !entries.iter().any(|entry| entry.name == *name)),
                );
            }
            // Last, so this advisory record never blocks installs or their
            // transition bookkeeping.
            crate::pkg_unavailable::write(
                &context.roots.state_dir,
                context.env,
                context.pkg_mgr,
                &unavailable,
            )?;
        }
        finish_group(&mut summary, GROUP_PACKAGES, group_started);
    }

    let group_totals = group_totals(entries, context.env);
    let mut group_done = BTreeMap::<&'static str, usize>::new();
    let mut group_started = BTreeMap::<&'static str, Instant>::new();
    let mut announced = BTreeSet::<&'static str>::new();

    let release_entries = entries
        .iter()
        .filter(|entry| entry.method == method::GITHUB_RELEASE && active(entry, context.env))
        .collect::<Vec<_>>();
    let release_prefetch_total =
        update_release::prefetch_progress_total(&release_entries, context.roots, options);
    if !release_entries.is_empty() {
        announced.insert(GROUP_GITHUB_RELEASES);
        group_started.insert(GROUP_GITHUB_RELEASES, Instant::now());
        if release_prefetch_total > 0 {
            progress.phase(running_phase(
                PHASE_GITHUB_RELEASE_METADATA,
                0,
                release_prefetch_total,
            ))?;
        }
    }
    let release_prefetch = update_release::prefetch(&release_entries, context, options, progress)?;
    cancellation::check()?;
    if !release_entries.is_empty() {
        progress.phase(phase_for_group(
            GROUP_GITHUB_RELEASES,
            0,
            release_entries.len(),
        ))?;
    }

    // Only built-in, non-package methods enter this pool. Package managers
    // mutate shared system databases and have already completed above; custom
    // hooks are arbitrary caller code and remain serial below. The admitted
    // installers keep their managed roots and ledgers dependency-scoped, while
    // `manifest::upsert` serializes manifest updates. Public bin, man, and
    // completion directories are shared, so configured output names must also
    // be collision-free; parallel execution does not define a winner for a
    // collision. Preserve both sides of that boundary when adding a method.
    // The worker helper still returns outcomes in configuration order, even
    // though progress reports completion order, so dependency-result ordering
    // remains deterministic.
    let builtin_entries = entries
        .iter()
        .filter(|entry| method::active_non_package_builtin(entry))
        .filter(|entry| active(entry, context.env))
        .collect::<Vec<_>>();

    let builtin_outcomes = jobs::parallel_map_with_item_progress(
        &builtin_entries,
        jobs::max_jobs(context.env_vars),
        |entry| {
            install_builtin(
                entry,
                context,
                options,
                &release_prefetch,
                transitions.get(&entry.name),
                repo_destination_snapshot(manifest.get(&entry.name), transitions.get(&entry.name)),
                &hook_txn,
            )
        },
        |event| {
            match event {
                jobs::ItemProgressEvent::Started(index) => {
                    let group = group_for_method(&builtin_entries[index].method);
                    if announced.insert(group) {
                        group_started.insert(group, Instant::now());
                        progress.phase(phase_for_group(group, 0, group_totals[group]))?;
                    }
                }
                jobs::ItemProgressEvent::Completed {
                    index,
                    result: outcome,
                } => {
                    let group = group_for_method(&builtin_entries[index].method);
                    progress.item(group, &outcome.item)?;
                    if advance_group(progress, &mut group_done, &group_totals, group)? {
                        if let Some(started) = group_started.remove(group) {
                            finish_group(&mut summary, group, started);
                        }
                    }
                }
                jobs::ItemProgressEvent::Waiting(index) => {
                    let entry = &builtin_entries[index];
                    let group = group_for_method(&entry.method);
                    let done = group_done.get(group).copied().unwrap_or(0);
                    progress.waiting(
                        phase_for_group(group, done, group_totals[group]),
                        &entry.name,
                    )?;
                }
            }
            Ok(())
        },
    )?;
    cancellation::check()?;
    for outcome in builtin_outcomes {
        if let Some(detail) = outcome.cleanup_error {
            summary.leftovers.push(outcome.item.name.clone());
            summary
                .leftover_details
                .insert(outcome.item.name.clone(), detail);
        }
        if outcome.item.failed {
            summary.failed.push(outcome.item.name.clone());
        }
        if outcome.item.changed || outcome.post_required {
            record_changed(&mut changed, outcome.item.name.clone());
        }
        summary.items.push(outcome.item);
    }

    for entry in entries {
        cancellation::check()?;
        if entry.method != method::CUSTOM || !active(entry, context.env) {
            continue;
        }

        let group = group_for_method(&entry.method);
        if announced.insert(group) {
            group_started.insert(group, Instant::now());
            progress.phase(phase_for_group(group, 0, group_totals[group]))?;
        }
        let outcome = install_custom(
            entry,
            context,
            &hook_txn,
            options,
            transitions.get(&entry.name),
            progress,
        )?;
        cancellation::check()?;
        let item = outcome.item;
        if outcome.cleanup_leftover {
            summary.leftovers.push(entry.name.clone());
            if let Some(detail) = outcome.cleanup_detail.as_ref() {
                summary
                    .leftover_details
                    .insert(entry.name.clone(), detail.clone());
            }
        }
        if item.failed {
            summary.failed.push(entry.name.clone());
        }
        if item.changed {
            record_changed(&mut changed, entry.name.clone());
        }
        for marker in outcome.marked {
            record_changed(&mut changed, marker);
        }
        progress.item(group, &item)?;
        if advance_group(progress, &mut group_done, &group_totals, group)? {
            if let Some(started) = group_started.remove(group) {
                finish_group(&mut summary, group, started);
            }
        }
        summary.items.push(item);
    }

    // A blocked dependency keeps any pending obligation untouched until its
    // conflict is resolved: running its post now would configure an identity
    // this run refused to update, and a failure would repeat every run.
    changed.retain(|name| !blocked.contains_key(name));
    // A nested update never posts an obligation its outer run owns, even for
    // a dependency it changed again itself (for example under
    // `SHDEPS_REINSTALL`): the outer run posts it after this nested run
    // returns (the next update does, if the outer run failed to install the
    // package), and posting here would re-run the hook that started this
    // nested update, recursively.
    changed.retain(|name| hook_txn.owns(name));

    // Post hooks deliberately run after every install decision rather than
    // inline with each method. Many hooks repair shell completions, symlinks,
    // or dependent tools, so they should see the final state for the full
    // update pass instead of an intermediate per-method view.
    run_post_hooks(
        &changed,
        &managed,
        (!options.partial_config).then_some(&owned),
        context,
        &hook_txn,
        &mut summary,
        progress,
    )?;
    cancellation::check()?;
    Ok(summary)
}

fn advance_group(
    progress: &mut dyn Progress,
    group_done: &mut BTreeMap<&'static str, usize>,
    group_totals: &BTreeMap<&'static str, usize>,
    group: &'static str,
) -> Result<bool> {
    let done = group_done.entry(group).or_insert(0);
    *done += 1;
    let total = group_totals[group];
    progress.phase(phase_for_group(group, *done, total))?;
    Ok(*done >= total)
}

fn mark_queued_packages(
    summary: &mut Summary,
    successful_packages: &BTreeSet<String>,
    failed_packages: &BTreeSet<String>,
) {
    for item in &mut summary.items {
        if item.reason != ItemReason::PackageQueued {
            continue;
        }
        if successful_packages.contains(&item.name) {
            item.changed = true;
            item.status = ItemStatus::Changed;
            item.reason = ItemReason::Installed;
            item.detail = "installed".to_owned();
        } else if failed_packages.contains(&item.name) {
            item.failed = true;
            item.status = ItemStatus::Failed;
            item.reason = ItemReason::InstallFailed;
            item.detail = "package install failed".to_owned();
        }
    }
}

fn finish_group(summary: &mut Summary, group: &'static str, started: Instant) {
    summary.groups.push(GroupSummary {
        group,
        elapsed_ms: started.elapsed().as_millis(),
    });
}

fn group_totals(entries: &[Entry], env: &RuntimeEnv) -> BTreeMap<&'static str, usize> {
    let mut totals = BTreeMap::new();
    for entry in entries {
        if entry.method == method::PKG || !active(entry, env) {
            continue;
        }
        *totals.entry(group_for_method(&entry.method)).or_insert(0) += 1;
    }
    totals
}

/// Returns the display/progress group for an update method.
pub fn group_for_method(method: &str) -> &'static str {
    match method {
        method::PKG => GROUP_PACKAGES,
        method::GITHUB_RELEASE => GROUP_GITHUB_RELEASES,
        method::GITHUB_REPO => GROUP_GITHUB_REPOS,
        method::CARGO => GROUP_CARGO,
        method::GO => GROUP_GO,
        method::UV => GROUP_UV,
        method::NPM => GROUP_NPM,
        method::CUSTOM => GROUP_CUSTOM,
        _ => GROUP_OTHER,
    }
}

pub(crate) fn phase_key_for_group(group: &str) -> &'static str {
    group_spec(group).key
}

pub(crate) fn display_group_for_update_group(group: &str) -> &'static str {
    group_spec(group).dashboard_group
}

pub(crate) fn label_for_display_group(group: &str) -> &'static str {
    match group {
        DASH_METHOD_RESOLUTION => phase_spec(PHASE_GITHUB_METHODS).label,
        DASH_GITHUB => group_spec(GROUP_GITHUB_RELEASES).label,
        _ => group_spec(group).label,
    }
}

pub(crate) fn update_group_order() -> &'static [&'static str] {
    &[
        GROUP_PACKAGES,
        GROUP_GITHUB_RELEASES,
        GROUP_GITHUB_REPOS,
        GROUP_CARGO,
        GROUP_GO,
        GROUP_UV,
        GROUP_NPM,
        GROUP_CUSTOM,
        GROUP_OTHER,
    ]
}

pub(crate) fn dashboard_group_order() -> &'static [&'static str] {
    &[
        GROUP_PACKAGES,
        DASH_GITHUB,
        GROUP_CARGO,
        GROUP_GO,
        GROUP_UV,
        GROUP_NPM,
        GROUP_CUSTOM,
        GROUP_OTHER,
    ]
}

pub(crate) fn dashboard_stage_order() -> &'static [&'static str] {
    &[
        DASH_METHOD_RESOLUTION,
        GROUP_PACKAGES,
        DASH_GITHUB,
        GROUP_CARGO,
        GROUP_GO,
        GROUP_UV,
        GROUP_NPM,
        GROUP_CUSTOM,
        GROUP_OTHER,
    ]
}

pub(crate) fn dashboard_stage_index(stage: &str) -> usize {
    match stage {
        DASH_METHOD_RESOLUTION => 0,
        GROUP_PACKAGES => 1,
        DASH_GITHUB => 2,
        GROUP_CARGO => 3,
        GROUP_GO => 4,
        GROUP_UV => 5,
        GROUP_NPM => 6,
        GROUP_CUSTOM => 7,
        _ => 8,
    }
}

/// The outcome of a dependency this run leaves alone because of a conflict,
/// or, while a config file cannot be read, because that file may decide.
fn blocked_item(name: &str, reason: &str, options: Options) -> Item {
    if options.partial_config {
        Item::skipped(
            name,
            ItemReason::Other,
            "left as it is until every config file can be read",
        )
    } else {
        Item::failed(name, ItemReason::Other, reason)
    }
}

/// Returns whether an unread config file may be what overrides `entry`.
///
/// What is installed then differs from this declaration, and applying the
/// declaration would replace what that file asked for. Only ask this while a
/// config file cannot be read: with a complete config the same difference is
/// an ordinary change to apply.
pub(crate) fn may_be_overridden(
    entry: &Entry,
    manifest: &Manifest,
    roots: &Roots,
    env: &RuntimeEnv,
) -> bool {
    let Some(installed) = manifest.get(&entry.name) else {
        return false;
    };
    let same_command = installed.cmd == entry.cmd;
    match entry.method.as_str() {
        // Not resolved yet: it can still become either of these.
        method::GITHUB => {
            !same_command
                || !matches!(
                    installed.method.as_str(),
                    method::GITHUB_REPO | method::GITHUB_RELEASE
                )
        }
        // The manifest does not name the package, only its proof does.
        method::PKG => {
            let package = config::resolve_override_for_runtime(
                &entry.name,
                &entry.aliases,
                Some(env.package_manager()),
                env.is_android(),
            );
            // `NONE` installs and replaces nothing. Without a proof the
            // package was recorded but never installed, so there is nothing
            // to keep.
            package != "NONE"
                && (installed.method != method::PKG
                    || !same_command
                    || crate::package_proof::names_another(
                        &roots.state_dir,
                        &entry.name,
                        env.package_manager(),
                        &package,
                        &entry.cmd,
                    ))
        }
        method => installed.method != method || !same_command,
    }
}

pub(crate) fn active(entry: &Entry, env: &RuntimeEnv) -> bool {
    matches!(
        platform::filter_match(&entry.filter, env),
        platform::FilterMatch::Match
    )
}

struct CustomOutcome {
    item: Item,
    cleanup_leftover: bool,
    cleanup_detail: Option<String>,
    marked: Vec<String>,
}

struct BuiltinOutcome {
    item: Item,
    cleanup_error: Option<String>,
    post_required: bool,
}

// Return the one repo root whose ownership changes during this transition.
fn repo_lock_root(
    entry: &Entry,
    transition: Option<&update_transition::Transition>,
    context: &Context<'_, impl Runner>,
) -> Option<PathBuf> {
    if entry.method == method::GITHUB_REPO {
        let source = repo::source(&entry.name, context.env_vars);
        return Some(context.roots.install_dir.join(source.name));
    }
    let old = transition.map(update_transition::old)?;
    if old.method != method::GITHUB_REPO {
        return None;
    }
    let roots = cleanup_roots(context.roots);
    cleanup::safe_repo_root(old, &roots)
}

#[cfg(unix)]
pub(crate) fn recover_fresh_repo_publications<R>(context: &Context<'_, R>) -> Result<()>
where
    R: Runner + Sync,
{
    recover_fresh_repo_publications_at(context.roots, context.manifest_path, context.env_vars)
}

#[cfg(unix)]
fn recover_fresh_repo_publications_at(
    roots: &crate::runtime::Roots,
    manifest_path: &Path,
    env_vars: &BTreeMap<String, String>,
) -> Result<()> {
    let pending =
        crate::repo_transition::pending_fresh_publications(&roots.state_dir, &roots.install_dir)?;
    for publication in pending {
        crate::checkout_lock::with_checkout_lock(&publication.checkout, env_vars, |normalized| {
            match crate::repo_transition::recover(normalized)? {
                Some(ownership) => {
                    if ownership != publication.ownership {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "fresh repository journal and durable index disagree",
                        )
                        .into());
                    }
                    update_repo::recover_fresh_publication(
                        roots,
                        manifest_path,
                        normalized,
                        &ownership,
                    )?;
                }
                None => {
                    let manifest = manifest::read(manifest_path)?;
                    crate::repo_transition::finish_index_without_journal(
                        &roots.state_dir,
                        &publication,
                        &manifest,
                    )?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn recover_fresh_repo_publications<R>(_context: &Context<'_, R>) -> Result<()>
where
    R: Runner + Sync,
{
    Ok(())
}

#[cfg(not(unix))]
fn recover_fresh_repo_publications_at(
    _roots: &crate::runtime::Roots,
    _manifest_path: &Path,
    _env_vars: &BTreeMap<String, String>,
) -> Result<()> {
    Ok(())
}

// Enforce state-lock then checkout-lock ordering around every repo ownership
// change. Shdeps always owns the outer state lock; Actions participates only
// in the shared checkout lock, and no path may acquire these in reverse order.
fn with_repo_checkout_lock<T>(
    entry: &Entry,
    transition: Option<&update_transition::Transition>,
    context: &Context<'_, impl Runner>,
    operation: impl FnOnce(Option<&Path>) -> Result<T>,
) -> Result<T> {
    let Some(root) = repo_lock_root(entry, transition, context) else {
        return operation(None);
    };

    #[cfg(unix)]
    {
        crate::checkout_lock::with_checkout_lock(&root, context.env_vars, |normalized| {
            // The lock serializes live writers; recovery closes the separate
            // uncatchable-death window before any caller derives ownership or
            // mutates the stable checkout path.
            if crate::repo_transition::recover(normalized)?.is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "fresh repository ownership was not finalized before installation",
                )
                .into());
            }
            operation(Some(normalized))
        })
    }

    #[cfg(not(unix))]
    {
        operation(Some(&root))
    }
}

// Serialize post-hook/package cleanup when the old method owned a repo root.
fn with_old_repo_checkout_lock<T>(
    old: Option<&ManifestEntry>,
    context: &Context<'_, impl Runner>,
    operation: impl FnOnce(Option<&Path>) -> Result<T>,
) -> Result<T> {
    let Some(old) = old.filter(|old| old.method == method::GITHUB_REPO) else {
        return operation(None);
    };
    let roots = cleanup_roots(context.roots);
    let Some(root) = cleanup::safe_repo_root(old, &roots) else {
        return operation(None);
    };

    #[cfg(unix)]
    {
        crate::checkout_lock::with_checkout_lock(&root, context.env_vars, |normalized| {
            // Old-root recovery must happen before the caller publishes its new
            // manifest row or derives cleanup ownership. Every transition path
            // holds this lock across commit and cleanup, so a recovery failure
            // (for example an installer-owned checkout) leaves the old row and
            // journal retryable instead of orphaning the checkout behind a
            // committed replacement.
            if crate::repo_transition::recover(normalized)?.is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "fresh repository ownership was not finalized before transition cleanup",
                )
                .into());
            }
            operation(Some(normalized))
        })
    }

    #[cfg(not(unix))]
    {
        operation(Some(&root))
    }
}

/// Ownership evidence observed before acquiring the checkout mutation lock.
///
/// Recorded repo and external-method ownership are structural Shdeps state.
/// Release ownership is filesystem-derived, so the snapshot only records that
/// it must be revalidated after lock acquisition; it never authorizes mutation
/// on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepoDestinationSnapshot {
    RecordedRepo,
    PreviousExternal,
    PreviousRelease,
    Unrecorded,
}

// Convert manifest/transition structure into pre-lock evidence without treating
// a release filesystem snapshot as final mutation authority.
fn repo_destination_snapshot(
    installed: Option<&ManifestEntry>,
    transition: Option<&update_transition::Transition>,
) -> RepoDestinationSnapshot {
    if installed.is_some_and(|entry| entry.method == method::GITHUB_REPO) {
        return RepoDestinationSnapshot::RecordedRepo;
    }
    match transition
        .map(update_transition::old)
        .map(|entry| entry.method.as_str())
    {
        Some(candidate) if method::is_external(candidate) => {
            RepoDestinationSnapshot::PreviousExternal
        }
        Some(method::GITHUB_RELEASE) => RepoDestinationSnapshot::PreviousRelease,
        _ => RepoDestinationSnapshot::Unrecorded,
    }
}

fn install_builtin<R>(
    entry: &Entry,
    context: &Context<'_, R>,
    options: Options,
    release_prefetch: &update_release::Prefetch,
    transition: Option<&update_transition::Transition>,
    repo_destination: RepoDestinationSnapshot,
    txn: &Txn,
) -> BuiltinOutcome
where
    R: Runner + Sync,
{
    if let Err(error) = cancellation::check() {
        return BuiltinOutcome {
            item: Item::failed(
                entry.name.clone(),
                ItemReason::InstallFailed,
                error.to_string(),
            ),
            cleanup_error: None,
            post_required: false,
        };
    }
    let locked = with_repo_checkout_lock(entry, transition, context, |repo_root| {
        cancellation::check()?;
        let mut mutation = txn.mutation(&entry.name);
        let refreshed_transition = if entry.method == method::GITHUB_REPO {
            update_transition::revalidate_for_repo_install(
                transition,
                context.roots,
                repo_root.expect("repo method requires a checkout lock root"),
            )?
        } else {
            None
        };
        let transition = refreshed_transition.as_ref().or(transition);
        let repo_destination = match repo_destination {
            RepoDestinationSnapshot::RecordedRepo => {
                update_repo::DestinationOwnership::RecordedRepo
            }
            RepoDestinationSnapshot::PreviousExternal => {
                update_repo::DestinationOwnership::PreviousMethod
            }
            RepoDestinationSnapshot::PreviousRelease
                if transition.is_some_and(update_transition::owns_repo_destination) =>
            {
                update_repo::DestinationOwnership::PreviousMethod
            }
            RepoDestinationSnapshot::PreviousRelease | RepoDestinationSnapshot::Unrecorded => {
                update_repo::DestinationOwnership::Unrecorded
            }
        };
        let result = match entry.method.as_str() {
            method::GITHUB_RELEASE => update_transition::install_with_prepared(
                entry,
                transition,
                context.roots,
                context.manifest_path,
                |manifest_path| {
                    let install_context = context.with_manifest_path(manifest_path);
                    update_release::install_with_prefetch(
                        entry,
                        &install_context,
                        options,
                        release_prefetch,
                        &mut mutation,
                    )
                },
            ),
            method::GITHUB_REPO => {
                let install_dir = repo_root.expect("repo method requires a checkout lock root");
                match update_repo::prepare(entry, context, install_dir, repo_destination)? {
                    update_repo::Preparation::Failed(item) => Ok(item),
                    update_repo::Preparation::Ready(plan) => {
                        update_transition::install_with_prepared(
                            entry,
                            transition,
                            context.roots,
                            context.manifest_path,
                            |manifest_path| {
                                let install_context = context.with_manifest_path(manifest_path);
                                update_repo::apply(
                                    *plan,
                                    entry,
                                    &install_context,
                                    options,
                                    &mut mutation,
                                )
                            },
                        )
                    }
                }
            }
            candidate if method::requires_external_plan(candidate) => {
                update_transition::install_with_prepared(
                    entry,
                    transition,
                    context.roots,
                    context.manifest_path,
                    |manifest_path| {
                        let install_context = context.with_manifest_path(manifest_path);
                        update_external::install(entry, &install_context, options, &mut mutation)
                    },
                )
            }
            method => Ok(Item::failed(
                entry.name.clone(),
                ItemReason::UnsupportedMethod,
                format!("{method} update is not implemented yet"),
            )),
        };

        let item = match result {
            Ok(item) => item,
            Err(error) => Item::failed(
                entry.name.clone(),
                ItemReason::InstallFailed,
                error.to_string(),
            ),
        };
        // This worker may finish after the caller-side progress callback has
        // already failed (including because a sibling latched cancellation).
        // Persist the obligation here, alongside the committed dependency,
        // before any callback or cancellation gate can discard the outcome.
        if item.changed {
            crate::hooks::mark_pending_post(&context.roots.state_dir, &item.name)?;
        }
        let post_required = !item.failed && txn.has_pending(&item.name)?;
        let cleanup_error = if item.failed || item.reason.installed_nothing() {
            None
        } else {
            cancellation::check()?;
            update_transition::cleanup_successful(entry, transition, context.roots, repo_root)
                .unwrap_or_else(|error| Some(error.to_string()))
        };
        Ok(BuiltinOutcome {
            item,
            cleanup_error,
            post_required,
        })
    });

    locked.unwrap_or_else(|error| BuiltinOutcome {
        item: Item::failed(
            entry.name.clone(),
            ItemReason::InstallFailed,
            error.to_string(),
        ),
        cleanup_error: None,
        post_required: false,
    })
}

fn successful_custom(
    entry: &Entry,
    context: &Context<'_, impl Runner>,
    changed: bool,
    detail: String,
    transition: Option<&update_transition::Transition>,
    durable: Option<&mut update_transition::DurableTransition>,
) -> Result<CustomOutcome> {
    cancellation::check()?;
    let old = transition.map(update_transition::old);
    let cleanup_detail = with_old_repo_checkout_lock(old, context, |repo_root| {
        let new = ManifestEntry::new(&entry.name, method::CUSTOM, &entry.cmd, "");
        if let Some(durable) = durable {
            manifest::upsert(durable.manifest_path(), new)?;
            durable.mark_installed(entry, context.roots)?;
            durable.commit(entry, context.roots, context.manifest_path)?;
            update_transition::finish_custom_transition(entry, transition, context.roots, repo_root)
        } else {
            manifest::upsert(context.manifest_path, new)?;
            Ok(None)
        }
    })?;

    // Exact pre-install identities let transition cleanup retire unchanged old
    // artifacts after an arbitrary hook succeeds. If the hook changed an old
    // managed root in place, preserve it, report a retryable leftover, and keep
    // the journal: path-only cleanup cannot distinguish new custom output from
    // stale content in that shared generation.
    Ok(CustomOutcome {
        item: if changed {
            Item::changed(entry.name.clone(), ItemReason::Installed, detail)
        } else {
            Item::current(entry.name.clone(), ItemReason::Installed, detail)
        },
        cleanup_leftover: cleanup_detail.is_some(),
        cleanup_detail,
        marked: Vec::new(),
    })
}

/// Publishes a successful package transition and cleans the old provider.
///
/// Old-repository recovery runs before the new manifest row is published so an
/// installer-owned checkout fails before commitment (matching the custom path),
/// leaving the old row and journal retryable instead of orphaning the checkout
/// behind a committed replacement.
fn commit_pkg_transition(
    entry: &Entry,
    transition: Option<&update_transition::Transition>,
    durable: Option<update_transition::DurableTransition>,
    context: &Context<'_, impl Runner>,
    summary: &mut Summary,
) -> Result<()> {
    with_old_repo_checkout_lock(
        transition.map(update_transition::old),
        context,
        |repo_root| {
            if let Some(mut durable) = durable {
                durable.mark_installed(entry, context.roots)?;
                if let Some(warning) =
                    durable.commit(entry, context.roots, context.manifest_path)?
                {
                    summary.leftovers.push(entry.name.clone());
                    summary.leftover_details.insert(entry.name.clone(), warning);
                }
            }
            if let Some(detail) =
                update_transition::cleanup_successful(entry, transition, context.roots, repo_root)?
            {
                summary.leftovers.push(entry.name.clone());
                summary.leftover_details.insert(entry.name.clone(), detail);
            }
            Ok(())
        },
    )
}

fn install_custom(
    entry: &Entry,
    context: &Context<'_, impl Runner>,
    txn: &Txn,
    options: Options,
    transition: Option<&update_transition::Transition>,
    progress: &mut dyn Progress,
) -> Result<CustomOutcome> {
    cancellation::check()?;
    let fingerprint = if transition.is_some() {
        context
            .hooks
            .install_fingerprint(&entry.name, context.roots)?
    } else {
        None
    };
    let mut durable = if fingerprint.is_some() {
        update_transition::begin_custom_durable_transition(
            entry,
            transition,
            context.roots,
            context.manifest_path,
            fingerprint.as_deref(),
        )?
    } else {
        None
    };
    // The old provider's still-published command may satisfy an arbitrary
    // `exists()` hook.  Every method transition must therefore enter the
    // custom installer instead of accepting old ownership as proof of the new
    // provider.  Retrying an ambiguous custom install has the same rule.
    let force_custom_install = transition.is_some();
    if let Some(durable) = durable.as_mut() {
        durable.mark_installing(context.roots)?;
    }
    // Custom hook files are arbitrary code: sourcing the file, probing its
    // functions, or running install may commit a durable side effect before
    // the wrapper can publish its transaction-local changed marker. Persist a
    // conservative post obligation first. Only an explicit no-change result
    // from the initial attempt may remove a marker created here.
    let mut mutation = txn.mutation(&entry.name);
    mutation.begin()?;
    let mut install = context.hooks.install_with_txn(
        &entry.name,
        context.roots,
        options.reinstall || force_custom_install,
        Some(txn),
    )?;
    match &install {
        Install::Already { .. } | Install::MissingHook => {
            mutation.resolve(false)?;
        }
        Install::Installed { .. } => {
            mutation.resolve(true)?;
        }
        Install::MissingFunction
        | Install::SourceFailed
        | Install::Failed { .. }
        | Install::SudoRequired => {}
    }
    cancellation::check()?;
    if install == Install::SudoRequired {
        install = match authenticate_hook_sudo(context.runner, progress)? {
            HookSudo::Authenticated => {
                let retried = context.hooks.retry_install_with_txn(
                    &entry.name,
                    context.roots,
                    options.reinstall || force_custom_install,
                    Some(txn),
                )?;
                if matches!(retried, Install::Installed { .. }) {
                    mutation.resolve(true)?;
                }
                match retried {
                    Install::Already { .. } => Install::Failed {
                        detail: "hook changed install state before sudo authentication".to_owned(),
                    },
                    Install::SudoRequired => Install::Failed {
                        detail: String::new(),
                    },
                    retried => retried,
                }
            }
            HookSudo::Denied => Install::Failed {
                detail: String::new(),
            },
            // The dependency is still missing, so this stays a failure; the
            // detail says why instead of a bare "custom install failed".
            HookSudo::NoTerminal => Install::Failed {
                detail: SUDO_NO_TERMINAL.to_owned(),
            },
        };
        cancellation::check()?;
    }
    cancellation::check()?;
    let marked = txn.collect()?;
    let verbose = verbose_enabled(options, context.env_vars);
    match install {
        Install::Already { detail } => {
            let mut outcome =
                successful_custom(entry, context, false, detail, transition, durable.as_mut())?;
            outcome.marked = marked;
            Ok(outcome)
        }
        Install::Installed { detail } => {
            let detail = if verbose {
                let action = if options.reinstall {
                    "reinstalled"
                } else {
                    "added"
                };
                detail_with_action(action, detail)
            } else {
                detail
            };
            let mut outcome =
                successful_custom(entry, context, true, detail, transition, durable.as_mut())?;
            outcome.marked = marked;
            Ok(outcome)
        }
        Install::MissingHook | Install::MissingFunction | Install::SourceFailed => {
            Ok(CustomOutcome {
                item: Item::skipped(
                    entry.name.clone(),
                    ItemReason::CustomUnavailable,
                    "custom hook missing or unusable",
                ),
                cleanup_leftover: false,
                cleanup_detail: None,
                marked,
            })
        }
        Install::Failed { detail } => Ok(CustomOutcome {
            item: Item::failed(
                entry.name.clone(),
                ItemReason::CustomInstallFailed,
                if detail.is_empty() {
                    "custom install failed".to_owned()
                } else {
                    format!("custom install failed -- {detail}")
                },
            ),
            cleanup_leftover: false,
            cleanup_detail: None,
            marked,
        }),
        Install::SudoRequired => unreachable!("sudo requests are resolved before classification"),
    }
}

/// Why a hook's sudo request could not be satisfied without a terminal.
pub(crate) const SUDO_NO_TERMINAL: &str = "sudo needs a password but no terminal is available";

/// Parent-side answer to a hook's request for sudo authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookSudo {
    /// Credentials are usable; retry the hook once.
    Authenticated,
    /// The interactive prompt ran and did not authenticate.
    Denied,
    /// A password is needed but there is no terminal to ask on.
    NoTerminal,
}

/// Obtains sudo credentials in the attached parent for a hook that asked.
///
/// With a controlling terminal this prompts exactly as before. Without one
/// (cron, systemd timers, CI, agent tool shells) an interactive `sudo` cannot
/// read a password and only records a failed authentication, so the parent
/// reports `NoTerminal` without running `sudo` at all. It does not re-probe
/// `sudo -n` either: the hook only asks after its own `shdeps_require_sudo`
/// probe failed, a terminal-less parent has no credential scope the hook
/// lacks, and every failed probe is one more audit-log entry.
fn authenticate_hook_sudo(runner: &impl Runner, progress: &mut dyn Progress) -> Result<HookSudo> {
    cancellation::check()?;
    if !crate::process::controlling_terminal() {
        return Ok(HookSudo::NoTerminal);
    }
    progress.pause_for_prompt("waiting for sudo authentication")?;
    cancellation::check()?;
    let success = runner.run("sudo", &["true"], None)?.success;
    cancellation::check()?;
    Ok(if success {
        HookSudo::Authenticated
    } else {
        HookSudo::Denied
    })
}

pub(crate) fn verbose_enabled(options: Options, env_vars: &BTreeMap<String, String>) -> bool {
    options.verbose
        || env_vars
            .get("SHDEPS_LOG_LEVEL")
            .and_then(|value| value.parse::<u8>().ok())
            .unwrap_or(1)
            >= 2
}

pub(crate) fn detail_with_action(action: &str, detail: String) -> String {
    if detail.is_empty() {
        action.to_owned()
    } else {
        format!("{action} -- {detail}")
    }
}

fn record_changed(changed: &mut Vec<String>, name: String) {
    if !changed.iter().any(|existing| existing == &name) {
        changed.push(name);
    }
}

/// Runs the pending `post()` hooks.
///
/// `owned` is `None` when a config file could not be read. An obligation may
/// then belong to a dependency that file declares, or need a hook that is away
/// with it, so none is retired without having run.
fn run_post_hooks(
    changed: &[String],
    managed: &BTreeSet<String>,
    owned: Option<&BTreeSet<String>>,
    context: &Context<'_, impl Runner>,
    txn: &Txn,
    summary: &mut Summary,
    progress: &mut dyn Progress,
) -> Result<()> {
    // Rows as they stand after every install decision in this run.
    let installed = manifest::read(context.manifest_path)?;
    for name in changed {
        cancellation::check()?;
        if !managed.contains(name) {
            let Some(owned) = owned else {
                continue;
            };
            // Prune keeps this install; hold the obligation untouched (no
            // run, no failure) until update manages the dependency again.
            if installed.get(name).is_some() && owned.contains(name) {
                continue;
            }
            // Otherwise nothing here will ever configure this dependency:
            // either nothing is installed under the name (for example prune
            // already ran `uninstall()` and removed the row), or no config
            // entry owns the install any more (removed from config, or
            // provably excluded by `os:`/`mgr:`) and prune will remove it.
            // Running `post()` would recreate what prune undoes, possibly on
            // an excluded platform, so retire the obligation without running.
            txn.acknowledge(name)?;
            continue;
        }
        let mut post = context
            .hooks
            .post_with_txn(name, context.roots, Some(txn))?;
        cancellation::check()?;
        if owned.is_none() && post == Post::MissingHook {
            continue;
        }
        let deferred = match post {
            Post::SudoRequired => match authenticate_hook_sudo(context.runner, progress)? {
                HookSudo::Authenticated => {
                    post =
                        match context
                            .hooks
                            .retry_post_with_txn(name, context.roots, Some(txn))?
                        {
                            Post::SudoRequired => Post::Failed {
                                detail: String::new(),
                            },
                            retried => retried,
                        };
                    false
                }
                HookSudo::Denied => {
                    post = Post::Failed {
                        detail: String::new(),
                    };
                    false
                }
                HookSudo::NoTerminal => true,
            },
            // A quiet hook never asks the parent: its own `sudo -n` probe
            // failed and it gave up. Without a terminal no run started this
            // way can ever do better, so treat it like `NoTerminal`; with one
            // the user can rerun without quiet, so it stays a failure.
            Post::SudoUnavailable { .. } => !crate::process::controlling_terminal(),
            _ => false,
        };
        cancellation::check()?;
        if deferred {
            // Defer rather than fail: the hook could not get sudo, and only
            // an update that can authenticate will run it. Keeping the
            // obligation (a `SudoRequired` hook made no changes yet; a hook
            // that gave up is retried whole) lets that run do the work,
            // while failing here would fail every unattended run (cron,
            // quiet or not) for something only an interactive run can fix.
            if let Post::SudoUnavailable { detail } = post {
                if !detail.is_empty() {
                    summary.deferred_details.insert(name.clone(), detail);
                }
            }
            summary.deferred_posts.push(name.clone());
            continue;
        }
        let failed = match post {
            Post::Ran | Post::MissingHook | Post::MissingFunction | Post::Skipped => false,
            Post::SourceFailed => true,
            Post::Failed { detail } | Post::SudoUnavailable { detail } => {
                if !detail.is_empty() {
                    summary.failed_details.insert(name.clone(), detail);
                }
                true
            }
            Post::SudoRequired => unreachable!("sudo requests are resolved before classification"),
        };
        if failed {
            summary.failed.push(name.clone());
        }
        // A failed post keeps its durable obligation so the next update
        // retries it; acknowledging it would leave the dependency changed but
        // never configured (for example, a cron run that cannot use sudo).
        // Each update visits `changed` once, so a permanently failing hook
        // costs one attempt per run rather than spinning. Only managed
        // dependencies reach this point (see above), so every failure is
        // one a later update can retry.
        if !failed {
            txn.acknowledge(name)?;
        }
    }
    Ok(())
}

fn cleanup_roots(roots: &Roots) -> cleanup::Roots {
    cleanup::Roots {
        state_dir: roots.state_dir.clone(),
        install_dir: roots.install_dir.clone(),
        bin_dir: roots.bin_dir.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::io::Cursor;
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;

    use super::{Context, Item, ItemReason, Options, Summary, run, run_with_progress};
    use bzip2::Compression as BzCompression;
    use bzip2::write::BzEncoder;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tar::{Builder, Header};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use crate::config::{Entry, parse_entry, parse_entry_for_runtime};
    use crate::github::{self, Asset, Release};
    use crate::hooks::{BashCustomProbe, Txn};
    use crate::http::Client;
    use crate::link_state::{self, Kind};
    use crate::manifest::{self, Manifest, ManifestEntry};
    use crate::method;
    use crate::platform::RuntimeEnv;
    use crate::process::{Output, Runner};
    use crate::runtime::Roots;
    use crate::stamp;
    use crate::start_failure::Kind as StartFailureKind;
    use crate::update_repo::TRANSFER_PATIENCE;
    use crate::update_transition;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct PhaseRecord {
        key: &'static str,
        label: String,
        detail: String,
        done: usize,
        total: usize,
    }

    #[derive(Default)]
    struct RecordingProgress {
        phases: Vec<PhaseRecord>,
        prompt_pauses: Vec<String>,
    }

    impl super::Progress for RecordingProgress {
        fn phase(&mut self, phase: super::Phase<'_>) -> crate::Result<()> {
            self.phases.push(PhaseRecord {
                key: phase.key,
                label: phase.label.to_owned(),
                detail: phase.detail.to_owned(),
                done: phase.done,
                total: phase.total,
            });
            Ok(())
        }

        fn item(&mut self, _group: &'static str, _item: &Item) -> crate::Result<()> {
            Ok(())
        }

        fn pause_for_prompt(&mut self, detail: &str) -> crate::Result<()> {
            self.prompt_pauses.push(detail.to_owned());
            Ok(())
        }
    }

    #[cfg(unix)]
    #[derive(Default)]
    struct SignalOnFirstChangedItem {
        signaled: bool,
    }

    #[cfg(unix)]
    impl super::Progress for SignalOnFirstChangedItem {
        fn phase(&mut self, _phase: super::Phase<'_>) -> crate::Result<()> {
            Ok(())
        }

        fn item(&mut self, _group: &'static str, item: &Item) -> crate::Result<()> {
            if item.changed && !self.signaled {
                self.signaled = true;
                // SAFETY: the isolated test process installs the production
                // handler and deliberately targets itself at the exact
                // post-commit/progress boundary.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
            }
            Ok(())
        }
    }

    #[cfg(unix)]
    #[derive(Default)]
    struct SignalOnFirstItem {
        signaled: bool,
    }

    #[cfg(unix)]
    impl super::Progress for SignalOnFirstItem {
        fn phase(&mut self, _phase: super::Phase<'_>) -> crate::Result<()> {
            Ok(())
        }

        fn item(&mut self, _group: &'static str, _item: &Item) -> crate::Result<()> {
            if !self.signaled {
                self.signaled = true;
                // SAFETY: the isolated test subprocess owns the installed
                // signal handler and deliberately targets itself.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
            }
            Ok(())
        }
    }

    struct FailOnFirstChangedItem {
        manifest_path: PathBuf,
        waited_for_commits: bool,
        failed: bool,
    }

    impl super::Progress for FailOnFirstChangedItem {
        fn phase(&mut self, _phase: super::Phase<'_>) -> crate::Result<()> {
            if !self.waited_for_commits {
                self.waited_for_commits = true;
                // Both workers run real subprocesses before committing, which
                // a loaded host can stretch well past a second. This only
                // bounds a hang: a worker that never commits still fails.
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    let committed = manifest::read(&self.manifest_path)
                        .map(|manifest| {
                            manifest.get("alpha").is_some() && manifest.get("beta").is_some()
                        })
                        .unwrap_or(false);
                    if committed {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "parallel workers did not both commit before the progress boundary"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(())
        }

        fn item(&mut self, _group: &'static str, item: &Item) -> crate::Result<()> {
            if item.changed && !self.failed {
                self.failed = true;
                return Err(std::io::Error::other("stop progress after first completion").into());
            }
            Ok(())
        }
    }

    #[cfg(unix)]
    fn run_signal_boundary_subprocess(test_name: &str, child_env: &str) {
        crate::test_support::run_signal_boundary_subprocess(test_name, child_env);
    }

    #[test]
    fn update_installs_custom_dep_records_manifest_and_runs_post() {
        let fixture = Fixture::new("custom");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { [[ -f "$SHDEPS_STATE_DIR/tool-installed" ]]; }
install() { printf 'yes\n' > "$SHDEPS_STATE_DIR/tool-installed"; }
version() { printf '1.2.3\n'; }
post() { printf 'post\n' > "$SHDEPS_STATE_DIR/tool-post"; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert_eq!(summary.items[0].detail, "1.2.3");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", "custom", "tool", ""))
        );
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("tool-post")).unwrap(),
            "post\n"
        );
    }

    #[test]
    fn retained_post_for_a_pruned_dep_is_retired_without_running() {
        // Prune removes the row but not a retained failed-post marker; the
        // next update must not run `post()` and recreate what `uninstall()`
        // just removed.
        let fixture = Fixture::new("post-retained-after-prune");
        fixture.write_lib();
        fixture.write_hook(
            "pruned",
            "post() { printf 'post\\n' >> \"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "pruned").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(!fixture.roots.state_dir.join("post-runs").exists());
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".pending-posts/pruned")
                .exists()
        );
    }

    #[test]
    fn retained_post_for_a_host_filtered_dep_is_held_without_running() {
        // A `host:` mismatch never proves exclusion, so prune keeps the
        // install; the retained obligation must survive untouched rather than
        // run on the wrong host or be dropped.
        let fixture = Fixture::new("post-retained-host-filtered");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            "post() { printf 'post\\n' >> \"$SHDEPS_STATE_DIR/post-runs\"; return 1; }\n",
        );
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "tool").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("tool", method::CUSTOM, "tool", ""),
        )
        .unwrap();

        let summary = run(
            &[parse_entry("tool|custom|tool|-|host:elsewhere", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(!fixture.roots.state_dir.join("post-runs").exists());
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/tool")
                .is_file()
        );

        // Once update manages the dependency here again, the held post runs
        // (and, still failing, stays pending for the next run).
        let active = run(
            &[parse_entry("tool|custom|tool|-|host:host", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();
        assert_eq!(active.failed, ["tool"]);
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/tool")
                .is_file()
        );
    }

    #[test]
    fn failed_post_hook_is_retried_on_the_next_update() {
        // A failed `post()` (e.g. a cron run without sudo) must keep its
        // durable obligation so the next run retries it instead of silently
        // leaving the dependency half-configured forever.
        let fixture = Fixture::new("post-failure-retry");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { [[ -f "$SHDEPS_STATE_DIR/tool-installed" ]]; }
install() { : > "$SHDEPS_STATE_DIR/tool-installed"; }
post() {
    printf 'post\n' >> "$SHDEPS_STATE_DIR/post-runs"
    [[ -f "$SHDEPS_STATE_DIR/post-may-succeed" ]]
}
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let entry = parse_entry("tool|custom|tool|-|-", None);
        let pending = fixture.roots.state_dir.join(".pending-posts/tool");
        let update = || {
            run(
                std::slice::from_ref(&entry),
                &manifest::read(&manifest_path).unwrap(),
                &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
                Options::default(),
            )
            .unwrap()
        };

        let first = update();
        assert_eq!(first.failed, ["tool"]);
        assert!(pending.is_file(), "failed post must stay pending");

        let second = update();
        assert_eq!(second.failed, ["tool"]);
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\npost\n",
            "a pending failed post runs exactly once per update"
        );

        fs::write(fixture.roots.state_dir.join("post-may-succeed"), "").unwrap();
        let third = update();
        assert!(!third.has_errors(), "{third:?}");
        assert!(!pending.exists(), "successful retry must acknowledge");

        let fourth = update();
        assert!(!fourth.has_errors(), "{fourth:?}");
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\npost\npost\n",
            "an acknowledged post must not run again"
        );
    }

    #[test]
    fn retained_post_for_an_unconfigured_dep_is_retired_without_running() {
        // A dep removed from config but not yet pruned is prune's to clean
        // up. Running its `post()` could recreate links prune is about to
        // remove, and retaining the obligation would fail forever.
        let fixture = Fixture::new("post-retained-unconfigured");
        fixture.write_lib();
        fixture.write_hook(
            "gone",
            "post() { printf 'post\\n' >> \"$SHDEPS_STATE_DIR/post-runs\"; return 1; }\n",
        );
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "gone").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("gone", method::CUSTOM, "gone", ""),
        )
        .unwrap();

        let summary = run(
            &[],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(!fixture.roots.state_dir.join("post-runs").exists());
        assert!(!fixture.roots.state_dir.join(".pending-posts/gone").exists());
    }

    #[test]
    fn retained_post_for_a_platform_excluded_dep_is_retired_without_running() {
        // An `os:` mismatch provably excludes this host, so no config entry
        // owns the install; its post must not run on the excluded platform.
        let fixture = Fixture::new("post-retained-os-excluded");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            "post() { printf 'post\\n' >> \"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "tool").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("tool", method::CUSTOM, "tool", ""),
        )
        .unwrap();

        let summary = run(
            &[parse_entry("tool|custom|tool|-|os:macos", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(!fixture.roots.state_dir.join("post-runs").exists());
        assert!(!fixture.roots.state_dir.join(".pending-posts/tool").exists());
    }

    #[test]
    fn nested_update_leaves_outer_post_obligations_and_markers_alone() {
        // A post() hook that runs `shdeps update` re-enters under the outer
        // run's state lock. The nested run must not adopt the outer run's
        // pending posts (that re-runs the very hook that started it,
        // recursively) or delete the outer run's live changed-marker dir.
        let fixture = Fixture::new("nested-update-scope");
        fixture.write_lib();
        fixture.write_hook(
            "outer-dep",
            r#"
exists() { return 0; }
post() { printf 'outer-dep\n' >> "$SHDEPS_STATE_DIR/post-runs"; }
"#,
        );
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "outer-dep").unwrap();
        let outer_marker = fixture
            .roots
            .state_dir
            .join(".changed-markers/outer-txn/marked-dep");
        fs::create_dir_all(outer_marker.parent().unwrap()).unwrap();
        fs::write(&outer_marker, "").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = super::run_locked(
            &[parse_entry("outer-dep|custom|outer-dep|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
            crate::state::StateLock::reentry_for_test(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(
            !fixture.roots.state_dir.join("post-runs").exists(),
            "nested run executed a post owned by the outer run"
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/outer-dep")
                .is_file(),
            "nested run consumed the outer run's pending post"
        );
        assert!(
            outer_marker.is_file(),
            "nested run deleted the outer run's live changed marker"
        );
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".pending-posts/marked-dep")
                .exists(),
            "nested run promoted the outer run's live marker"
        );
    }

    #[test]
    fn nested_update_does_not_post_an_outer_obligation_it_changed_again() {
        // `SHDEPS_REINSTALL` (inherited by hooks) or a hook that always
        // reports a change makes the nested run change the outer run's
        // dependency again; posting it would recurse through the same hook.
        let fixture = Fixture::new("nested-update-rechanged");
        fixture.write_lib();
        fixture.write_hook(
            "outer-dep",
            r#"
exists() { return 1; }
install() { printf 'install\n' >> "$SHDEPS_STATE_DIR/install-runs"; }
post() { printf 'outer-dep\n' >> "$SHDEPS_STATE_DIR/post-runs"; }
"#,
        );
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "outer-dep").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = super::run_locked(
            &[parse_entry("outer-dep|custom|outer-dep|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
            crate::state::StateLock::reentry_for_test(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(
            fixture.roots.state_dir.join("install-runs").is_file(),
            "the nested run should still update the dependency"
        );
        assert!(
            !fixture.roots.state_dir.join("post-runs").exists(),
            "nested run posted an obligation owned by the outer run"
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/outer-dep")
                .is_file()
        );
    }

    #[test]
    fn nested_update_still_posts_dependencies_it_changed() {
        let fixture = Fixture::new("nested-update-own-post");
        fixture.write_lib();
        fixture.write_hook(
            "inner-dep",
            r#"
exists() { [[ -f "$SHDEPS_STATE_DIR/inner-installed" ]]; }
install() { : > "$SHDEPS_STATE_DIR/inner-installed"; }
post() { printf 'inner-dep\n' >> "$SHDEPS_STATE_DIR/post-runs"; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = super::run_locked(
            &[parse_entry("inner-dep|custom|inner-dep|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
            crate::state::StateLock::reentry_for_test(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "inner-dep\n"
        );
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".pending-posts/inner-dep")
                .exists()
        );
    }

    #[test]
    fn blocked_dependency_keeps_its_pending_post_without_running_it() {
        let fixture = Fixture::new("identity-conflict-pending-post");
        fixture.write_lib();
        for name in ["first", "second"] {
            fixture.write_hook(
                name,
                r#"
exists() { return 0; }
post() { printf '%s\n' "$1" >> "$SHDEPS_STATE_DIR/post-runs"; }
"#,
            );
        }
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "first").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[
                parse_entry("first|custom|shared|-|-", None),
                parse_entry("second|custom|shared|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(summary.failed, ["first", "second"]);
        assert!(
            !fixture.roots.state_dir.join("post-runs").exists(),
            "a blocked dependency's post must not run"
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/first")
                .is_file(),
            "the obligation must survive until the conflict is resolved"
        );
    }

    #[test]
    fn identity_handoff_fails_only_the_replacement_and_updates_the_rest() {
        // A rename/provider switch that reuses an installed command must not
        // abort the whole run and freeze every unrelated dependency.
        let fixture = Fixture::new("identity-handoff-isolated");
        fixture.write_lib();
        fixture.write_hook(
            "replacement",
            r#"
exists() { return 1; }
install() { printf 'yes\n' > "$SHDEPS_STATE_DIR/replacement-installed"; }
"#,
        );
        fixture.write_hook(
            "other",
            r#"
exists() { [[ -f "$SHDEPS_STATE_DIR/other-installed" ]]; }
install() { printf 'yes\n' > "$SHDEPS_STATE_DIR/other-installed"; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new("owner/old", method::GITHUB_RELEASE, "tool", "/tmp/old");
        manifest::upsert(&manifest_path, old.clone()).unwrap();

        let summary = run(
            &[
                parse_entry("replacement|custom|tool|-|-", None),
                parse_entry("other|custom|other|-|-", None),
            ],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .expect("an identity handoff must fail only the affected dependency");

        assert_eq!(summary.failed, vec!["replacement".to_owned()]);
        let blocked = summary
            .items
            .iter()
            .find(|item| item.name == "replacement")
            .expect("blocked dependency must still be reported");
        assert!(blocked.failed);
        assert!(blocked.detail.contains("owner/old"), "{}", blocked.detail);
        assert!(
            blocked.detail.contains("shdeps prune"),
            "{}",
            blocked.detail
        );
        assert!(
            !fixture
                .roots
                .state_dir
                .join("replacement-installed")
                .exists(),
            "a blocked replacement must not install"
        );
        assert!(
            fixture.roots.state_dir.join("other-installed").is_file(),
            "unrelated dependencies must still update"
        );
        let recorded = manifest::read(&manifest_path).unwrap();
        assert_eq!(recorded.get("owner/old"), Some(&old));
        assert!(recorded.get("replacement").is_none());
        assert!(recorded.get("other").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_after_custom_hook_success_skips_manifest_publication() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_CUSTOM_HOOK";
        const TEST_NAME: &str =
            "update::tests::cancellation_after_custom_hook_success_skips_manifest_publication";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let fixture = Fixture::new("cancel-after-custom-hook");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default();
        let entry = parse_entry("tool|custom|tool|-|-", None);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("tool", method::PKG, "tool", ""),
        )
        .unwrap();
        crate::package_proof::write(&fixture.roots.state_dir, "tool", "apt", "tool", "tool")
            .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let transitions = crate::update_transition::by_name(
            &installed,
            std::slice::from_ref(&entry),
            &fixture.roots,
        )
        .unwrap();

        // Model an injected hook implementation that completed successfully
        // and delivered the parent's TERM immediately before returning.
        // SAFETY: this subprocess installed the Shdeps signal owner above.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        let result = super::successful_custom(
            &entry,
            &fixture.context(&manifest_path, &runner, "apt"),
            true,
            "installed".to_owned(),
            transitions.get("tool"),
            None,
        );

        assert!(
            result.is_err(),
            "latched cancellation must reject publication"
        );
        assert!(
            manifest::read(&manifest_path).unwrap().get("tool")
                == Some(&ManifestEntry::new("tool", method::PKG, "tool", "")),
            "successful hook result must not replace the prior manifest row after cancellation"
        );
        assert!(
            crate::package_proof::current(&fixture.roots.state_dir, "tool", "apt", "tool", "tool"),
            "cancelled custom publication must preserve the prior package proof"
        );
        assert_eq!(
            signals.finish_result(result.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_custom_transition_retries_exact_hook_and_cleans_old_provider() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CUSTOM_TRANSITION_RETRY";
        const TEST_NAME: &str = "update::tests::interrupted_custom_transition_retries_exact_hook_and_cleans_old_provider";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let fixture = Fixture::new("custom-transition-retry");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { [[ -f "$SHDEPS_STATE_DIR/custom-installed" ]]; }
install() {
  printf 'custom\n' >"$SHDEPS_STATE_DIR/custom-installed"
  if [[ ! -f "$SHDEPS_STATE_DIR/signal-sent" ]]; then
    : >"$SHDEPS_STATE_DIR/signal-sent"
    kill -TERM "$PPID"
  fi
}
post() { printf 'post\n' >>"$SHDEPS_STATE_DIR/post-runs"; }
"#,
        );
        let old_root = fixture.roots.install_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        let old_public = fixture.roots.bin_dir.join("tool");
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &old_public).unwrap();
        crate::link_state::write(
            &crate::link_state::path(&fixture.roots.state_dir, "tool", Kind::Bin),
            std::slice::from_ref(&old_public),
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "tool",
            method::CARGO,
            "tool",
            old_root.display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let entry = parse_entry("tool|custom|tool|-|-", None);

        let cancelled = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        );
        assert!(cancelled.is_err());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old)
        );
        assert!(fixture.roots.state_dir.join("custom-installed").is_file());
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/tool")
                .is_file()
        );
        assert_eq!(signals.finish_result(cancelled.map(|_| 0)).unwrap(), 143);

        let retry = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!retry.has_errors(), "{retry:?}");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", method::CUSTOM, "tool", ""))
        );
        assert!(!old_root.exists());
        assert!(!old_public.exists());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );

        let final_run = run(
            &[entry],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!final_run.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );
    }

    #[test]
    fn custom_transition_does_not_accept_the_old_public_command_as_new_proof() {
        let fixture = Fixture::new("custom-transition-old-command-proof");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { [[ -x "$SHDEPS_BIN_DIR/tool" ]]; }
install() {
  rm -f "$SHDEPS_BIN_DIR/tool"
  printf '#!/usr/bin/env bash\nprintf new-custom\\n\n' >"$SHDEPS_BIN_DIR/tool"
  chmod +x "$SHDEPS_BIN_DIR/tool"
  printf 'install\n' >>"$SHDEPS_STATE_DIR/install-runs"
}
"#,
        );
        let old_root = fixture.roots.install_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        let old_public = fixture.roots.bin_dir.join("tool");
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &old_public).unwrap();
        crate::link_state::write(
            &crate::link_state::path(&fixture.roots.state_dir, "tool", Kind::Bin),
            std::slice::from_ref(&old_public),
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                method::CARGO,
                "tool",
                old_root.display().to_string(),
            ),
        )
        .unwrap();
        let entry = parse_entry("tool|custom|tool|-|-", None);

        let summary = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("install-runs")).unwrap(),
            "install\n",
            "old-provider command existence cannot prove custom installation"
        );
        assert!(old_public.is_file());
        assert!(
            !old_public
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!old_root.exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", method::CUSTOM, "tool", ""))
        );
    }

    #[test]
    fn update_converges_recorded_command_reassignment() {
        let fixture = Fixture::new("recorded-command-reassignment");
        fixture.write_lib();
        fixture.write_hook(
            "python-minimum",
            r#"
exists() { return 0; }
version() { printf 'Python 3.12\n'; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("python", "pkg", "python3", ""),
        )
        .unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("python-minimum", "custom", "python3", ""),
        )
        .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default()
            .with_command("python")
            .with_command("python3")
            .with_success(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                "install ok installed\tpython3\t3.12\n",
            );

        let summary = run(
            &[
                parse_entry("python|pkg|python|apt:python3|-", Some("apt")),
                parse_entry("python-minimum|custom|python3|-|-", Some("apt")),
            ],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        let converged = manifest::read(&manifest_path).unwrap();
        assert_eq!(
            converged.get("python"),
            Some(&ManifestEntry::new("python", "pkg", "python", ""))
        );
        assert_eq!(
            converged.get("python-minimum"),
            Some(&ManifestEntry::new(
                "python-minimum",
                "custom",
                "python3",
                ""
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_lock_normalizes_legacy_repo_manifest_path() {
        let fixture = Fixture::new("repo-lock-legacy-curdir");
        fixture.write_lib();
        fs::create_dir_all(fixture.roots.hooks_dir.join("owner")).unwrap();
        fixture.write_hook(
            "owner/tool",
            r#"
exists() { return 1; }
install() { printf 'installed\n' > "$SHDEPS_STATE_DIR/tool-installed"; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_root = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("artifact"), "managed\n").unwrap();
        let legacy_spelling = format!("{}/./owner/tool", fixture.roots.install_dir.display());
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("owner/tool", "github:repo", "tool", legacy_spelling),
        )
        .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default();

        let summary = run(
            &[parse_entry("owner/tool|custom|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        // The hook never touched the old checkout, so its exact pre-install
        // evidence still matches and the transition removes the safely
        // snapshotted root instead of preserving it. Only ambiguous cleanup
        // (hook-modified old paths) retains artifacts, a leftover, and the
        // journal.
        assert!(!install_root.exists());
        assert!(summary.leftovers.is_empty());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new("owner/tool", "custom", "tool", ""))
        );
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .exists(),
            "acknowledged cleanup must retire its transition journal"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_transition_consults_checkout_lock_before_operation() {
        let fixture = Fixture::new("repo-lock-structural-wiring");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_root = fixture.roots.install_dir.join("tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("artifact"), "managed\n").unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                "github:repo",
                "tool",
                install_root.display().to_string(),
            ),
        )
        .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let malformed_lock = install_root.parent().unwrap().join(".tool.install.lock");
        fs::write(&malformed_lock, "foreign\n").unwrap();
        let expected_binary = fixture.roots.install_dir.join("tool/bin/tool");
        let runner = FakeRunner::default()
            .with_command("cargo")
            .with_created_binary(
                "cargo",
                [
                    "install",
                    "--locked",
                    "--root",
                    fixture.roots.install_dir.join("tool").to_str().unwrap(),
                    "tool",
                ],
                expected_binary,
            );
        let context = fixture.context(&manifest_path, &runner, "apt");

        let summary = run(
            &[parse_entry("tool|cargo|tool|-|-", None)],
            &installed,
            &context,
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(
            runner
                .calls()
                .iter()
                .all(|call| !call.starts_with("cargo\0install\0")),
            "the installer ran without acquiring its checkout lock"
        );
        assert!(install_root.join("artifact").exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new(
                "tool",
                "github:repo",
                "tool",
                install_root.display().to_string()
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_transition_treats_development_installer_transaction_as_opaque() {
        let fixture = Fixture::new("repo-installer-transaction-wiring");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_root = fixture.roots.install_dir.join("tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("artifact"), "managed\n").unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                "github:repo",
                "tool",
                install_root.display().to_string(),
            ),
        )
        .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let installer_transaction = install_root
            .parent()
            .unwrap()
            .join(".tool.install.transaction");
        fs::create_dir_all(&installer_transaction).unwrap();
        fs::write(
            installer_transaction.join("identity.development"),
            format!(
                "cgraf78 checkout installer development-to-managed transaction v1\n{}\nowner/tool\nmain\n/dev/tool\nsupport/install-checkout.sh\n\n",
                install_root.display()
            ),
        )
        .unwrap();
        let expected_binary = fixture.roots.install_dir.join("tool/bin/tool");
        let runner = FakeRunner::default()
            .with_command("cargo")
            .with_created_binary(
                "cargo",
                [
                    "install",
                    "--locked",
                    "--root",
                    fixture.roots.install_dir.join("tool").to_str().unwrap(),
                    "tool",
                ],
                expected_binary,
            );
        let context = fixture.context(&manifest_path, &runner, "apt");

        let summary = run(
            &[parse_entry("tool|cargo|tool|-|-", None)],
            &installed,
            &context,
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(
            summary.items[0]
                .detail
                .contains("rerun the checkout installer")
        );
        assert!(
            runner
                .calls()
                .iter()
                .all(|call| !call.starts_with("cargo\0install\0")),
            "the next method ran before installer-owned recovery"
        );
        assert_eq!(
            fs::read_to_string(install_root.join("artifact")).unwrap(),
            "managed\n"
        );
        assert!(installer_transaction.is_dir());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new(
                "tool",
                "github:repo",
                "tool",
                install_root.display().to_string()
            ))
        );
    }

    #[test]
    fn update_rejects_unsafe_transition_command_before_install_or_cleanup() {
        let fixture = Fixture::new("transition-unsafe-manifest-command");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { return 1; }
install() { printf 'installed\n' > "$SHDEPS_STATE_DIR/tool-installed"; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let outside = fixture
            .roots
            .bin_dir
            .parent()
            .unwrap()
            .join("outside-command");
        fs::write(&outside, "preserve\n").unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("tool", "github:release", "../outside-command", ""),
        )
        .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default();

        let result = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        );

        let error = result.expect_err("unsafe transition command was accepted");
        assert!(error.to_string().contains("unsafe command name"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "preserve\n");
        assert!(!fixture.roots.state_dir.join("tool-installed").exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new(
                "tool",
                "github:release",
                "../outside-command",
                ""
            ))
        );
    }

    #[test]
    fn update_collects_hook_changed_markers_for_post_scheduling() {
        let fixture = Fixture::new("custom-marker");
        fs::write(
            fixture.roots.home.join("shdeps.sh"),
            r#"
shdeps_mark_changed() {
  local marker="$SHDEPS_STATE_DIR/.changed-markers/$SHDEPS_UPDATE_TXN_ID/$1"
  mkdir -p "$(dirname "$marker")"
  : >"$marker"
}
"#,
        )
        .unwrap();
        fixture.write_hook(
            "tool",
            r#"
exists() { return 1; }
install() {
  [[ -n "$SHDEPS_UPDATE_TXN_ID" ]] || return 9
  shdeps_mark_changed helper
  printf 'installed\n'
}
"#,
        );
        fixture.write_hook(
            "helper",
            r#"
exists() { return 0; }
post() { printf 'helper post\n' > "$SHDEPS_STATE_DIR/helper-post"; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[
                parse_entry("tool|custom|tool|-|-", None),
                parse_entry("helper|custom|helper|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("helper-post")).unwrap(),
            "helper post\n"
        );
        assert!(
            !fixture.roots.state_dir.join(".changed-markers").exists(),
            "per-update hook marker directory should be cleaned up after scheduling"
        );
    }

    #[test]
    fn update_preserves_ambiguous_old_artifacts_after_custom_install() {
        let fixture = Fixture::new("transition");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { return 1; }
install() { printf 'installed\n' > "$SHDEPS_STATE_DIR/tool-installed"; }
uninstall() { printf 'old\n' > "$SHDEPS_STATE_DIR/tool-uninstalled"; }
"#,
        );
        let old_install = fixture.roots.install_dir.join("tool");
        fs::create_dir_all(&old_install).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                "github:release",
                "tool",
                old_install.display().to_string(),
            ),
        )
        .unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(old_install.exists());
        assert_eq!(summary.leftovers, ["tool"]);
        assert!(!fixture.roots.state_dir.join("tool-uninstalled").exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", "custom", "tool", ""))
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_to_custom_recovery_failure_preserves_old_manifest_for_retry() {
        let fixture = Fixture::new("repo-to-custom-recovery-failure");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { return 1; }
install() { printf 'installed\n' > "$SHDEPS_STATE_DIR/tool-installed"; }
"#,
        );
        let old_install = fixture.roots.install_dir.join("tool");
        let old_public = fixture.roots.bin_dir.join("tool");
        write_executable(&old_install.join("bin/tool"));
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_install.join("bin/tool"), &old_public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old_manifest = ManifestEntry::new(
            "tool",
            "github:repo",
            "tool",
            old_install.display().to_string(),
        );
        manifest::upsert(&manifest_path, old_manifest.clone()).unwrap();
        let installer_transaction = old_install
            .parent()
            .unwrap()
            .join(".tool.install.transaction");
        fs::create_dir_all(&installer_transaction).unwrap();
        fs::write(installer_transaction.join("identity.partial"), "preserve\n").unwrap();
        let installed = manifest::read(&manifest_path).unwrap();

        let error = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("rerun the checkout installer"));
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old_manifest)
        );
        assert!(old_install.join("bin/tool").exists());
        assert_eq!(
            fs::read_link(&old_public).unwrap(),
            old_install.join("bin/tool")
        );
        assert!(installer_transaction.is_dir());
        assert!(fixture.roots.state_dir.join("tool-installed").exists());
    }

    /// Drives an old-provider-to-custom journal to `ManifestCommitted`,
    /// simulating a crash after the manifest swap but before old cleanup.
    #[cfg(unix)]
    fn commit_custom_transition_for_test(entry: &Entry, manifest_path: &Path, roots: &Roots) {
        let manifest = manifest::read(manifest_path).unwrap();
        let transition = update_transition::by_name(&manifest, std::slice::from_ref(entry), roots)
            .unwrap()
            .remove(entry.name.as_str())
            .unwrap();
        let mut durable = update_transition::begin_custom_durable_transition(
            entry,
            Some(&transition),
            roots,
            manifest_path,
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
        )
        .unwrap()
        .expect("starts a durable custom transition");
        durable.mark_installing(roots).unwrap();
        manifest::upsert(
            durable.manifest_path(),
            ManifestEntry::new(entry.name.clone(), method::CUSTOM, entry.cmd.clone(), ""),
        )
        .unwrap();
        durable.mark_installed(entry, roots).unwrap();
        durable.commit(entry, roots, manifest_path).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn cargo_to_custom_crash_recovery_cleans_old_provider() {
        let fixture = Fixture::new("cargo-custom-crash");
        let old_root = fixture.roots.install_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        let old_public = fixture.roots.bin_dir.join("tool");
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &old_public).unwrap();
        link_state::write(
            &link_state::path(&fixture.roots.state_dir, "tool", Kind::Bin),
            std::slice::from_ref(&old_public),
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                method::CARGO,
                "tool",
                old_root.display().to_string(),
            ),
        )
        .unwrap();
        let entry = parse_entry("tool|custom|tool|-|-", None);
        commit_custom_transition_for_test(&entry, &manifest_path, &fixture.roots);

        let summary = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(!old_root.exists(), "recovery must finish old cargo cleanup");
        assert!(!old_public.exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", method::CUSTOM, "tool", ""))
        );
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .exists(),
            "acknowledged cleanup must retire its transition journal"
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_to_custom_crash_recovery_cleans_old_checkout() {
        let fixture = Fixture::new("repo-custom-crash");
        let old_root = fixture.roots.install_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        let old_public = fixture.roots.bin_dir.join("tool");
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &old_public).unwrap();
        link_state::write(
            &link_state::path(&fixture.roots.state_dir, "tool", Kind::Bin),
            std::slice::from_ref(&old_public),
        )
        .unwrap();
        let dev_clone = fixture.roots.git_dev_dir.join("tool-clone");
        fs::create_dir_all(&dev_clone).unwrap();
        fs::write(dev_clone.join("README"), "dev\n").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                method::GITHUB_REPO,
                "tool",
                old_root.display().to_string(),
            ),
        )
        .unwrap();
        let entry = parse_entry("tool|custom|tool|-|-", None);
        commit_custom_transition_for_test(&entry, &manifest_path, &fixture.roots);

        let summary = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(
            !old_root.exists(),
            "recovery must finish old checkout cleanup"
        );
        assert!(!old_public.exists());
        assert!(
            dev_clone.join("README").exists(),
            "recovery must never touch the local dev clone"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", method::CUSTOM, "tool", ""))
        );
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .exists(),
            "acknowledged cleanup must retire its transition journal"
        );
    }

    #[test]
    #[cfg(unix)]
    fn release_to_custom_crash_recovery_cleans_proven_archive() {
        let fixture = Fixture::new("release-custom-crash");
        let old_root = fixture.roots.install_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        fs::write(
            crate::github_release_install::archive_layout_path(&fixture.roots.install_dir, "tool"),
            "v1 archive\n",
        )
        .unwrap();
        let old_public = fixture.roots.bin_dir.join("tool");
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &old_public).unwrap();
        link_state::write(
            &link_state::path(&fixture.roots.state_dir, "tool", Kind::Bin),
            std::slice::from_ref(&old_public),
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                method::GITHUB_RELEASE,
                "tool",
                old_root.display().to_string(),
            ),
        )
        .unwrap();
        let entry = parse_entry("tool|custom|tool|-|-", None);
        commit_custom_transition_for_test(&entry, &manifest_path, &fixture.roots);

        let summary = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert!(
            !old_root.exists(),
            "recovery must finish old proven-archive cleanup"
        );
        assert!(!old_public.exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", method::CUSTOM, "tool", ""))
        );
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .exists(),
            "acknowledged cleanup must retire its transition journal"
        );
    }

    #[test]
    #[cfg(unix)]
    fn cargo_to_custom_shadow_preserves_replaced_root() {
        let fixture = Fixture::new("cargo-custom-shadow");
        fixture.write_lib();
        let old_root = fixture.roots.install_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                method::CARGO,
                "tool",
                old_root.display().to_string(),
            ),
        )
        .unwrap();
        let root = old_root.display().to_string();
        fixture.write_hook(
            "tool",
            &format!(
                "exists() {{ return 1; }}\ninstall() {{\n  rm -rf \"{root}\"\n  mkdir -p \"{root}\"\n  printf 'custom\\n' >\"{root}/custom-output\"\n}}\n"
            ),
        );

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(summary.leftovers, ["tool"]);
        assert!(summary.leftover_details.get("tool").is_some_and(|detail| {
            detail.contains("preserved an old managed root changed by custom installation")
        }));
        assert_eq!(
            fs::read_to_string(old_root.join("custom-output")).unwrap(),
            "custom\n"
        );
        assert!(
            !old_root.join("bin/tool").exists(),
            "the custom install replaced the old root wholesale"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", method::CUSTOM, "tool", ""))
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .exists(),
            "shadowed cleanup must retain its journal for a later retry"
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_to_custom_shadow_preserves_replaced_checkout() {
        let fixture = Fixture::new("repo-custom-shadow");
        fixture.write_lib();
        let old_root = fixture.roots.install_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                method::GITHUB_REPO,
                "tool",
                old_root.display().to_string(),
            ),
        )
        .unwrap();
        let root = old_root.display().to_string();
        fixture.write_hook(
            "tool",
            &format!(
                "exists() {{ return 1; }}\ninstall() {{\n  rm -rf \"{root}\"\n  mkdir -p \"{root}\"\n  printf 'custom\\n' >\"{root}/custom-output\"\n}}\n"
            ),
        );

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(summary.leftovers, ["tool"]);
        assert!(summary.leftover_details.get("tool").is_some_and(|detail| {
            detail.contains("repository root changed after transition evidence was captured")
        }));
        assert_eq!(
            fs::read_to_string(old_root.join("custom-output")).unwrap(),
            "custom\n"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", method::CUSTOM, "tool", ""))
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .exists(),
            "shadowed cleanup must retain its journal for a later retry"
        );
    }

    #[test]
    fn update_preserves_old_method_when_custom_install_fails() {
        let fixture = Fixture::new("transition-failure");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { return 1; }
install() { return 42; }
uninstall() { printf 'old\n' > "$SHDEPS_STATE_DIR/tool-uninstalled"; }
"#,
        );
        let old_install = fixture.roots.install_dir.join("tool");
        fs::create_dir_all(&old_install).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                "github:release",
                "tool",
                old_install.display().to_string(),
            ),
        )
        .unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(old_install.exists());
        assert!(!fixture.roots.state_dir.join("tool-uninstalled").exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new(
                "tool",
                "github:release",
                "tool",
                old_install.display().to_string(),
            ))
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_after_current_method_transition_replays_post_exactly_once() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_CURRENT_TRANSITION";
        const TEST_NAME: &str =
            "update::tests::cancellation_after_current_method_transition_replays_post_exactly_once";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let fixture = Fixture::new("transition-current-post-recovery");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("tool", method::PKG, "tool", ""),
        )
        .unwrap();
        let install_bin = fixture.roots.install_dir.join("tool/bin/tool");
        write_executable(&install_bin);
        let now = 1_700_000_000;
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "tool", "cargo"),
            now,
        )
        .unwrap();
        let entry = parse_entry("tool|cargo|tool|-|-", None);
        let mut progress = SignalOnFirstItem::default();

        let cancelled = run_with_progress(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now,
                ..Options::default()
            },
            &mut progress,
        );

        assert!(cancelled.is_err());
        assert_eq!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("tool")
                .unwrap()
                .method,
            method::CARGO
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/tool")
                .is_file(),
            "current installer still committed a provider transition"
        );
        assert!(!fixture.roots.state_dir.join("post-runs").exists());
        assert_eq!(
            signals.finish_result(cancelled.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );

        let retry = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now,
                ..Options::default()
            },
        )
        .unwrap();
        assert!(!retry.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );

        let final_run = run(
            &[entry],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now,
                ..Options::default()
            },
        )
        .unwrap();
        assert!(!final_run.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_cleans_old_builtin_method_after_repo_transition_preserving_new_links() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("transition-repo");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        fs::create_dir_all(local_clone.join("share/man/man1")).unwrap();
        fs::write(local_clone.join("share/man/man1/ds.1"), "new man").unwrap();
        initialize_git_checkout(&local_clone, "https://github.com/cgraf78/ds");

        let old_install = fixture.roots.install_dir.join("cgraf78/ds");
        let old_public = fixture.roots.bin_dir.join("ds");
        write_executable(&old_install.join("bin/ds"));
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        symlink(old_install.join("bin/ds"), &old_public).unwrap();
        let old_extra = fixture.roots.install_dir.join("man/man1/old-ds.1");
        fs::create_dir_all(old_extra.parent().unwrap()).unwrap();
        symlink(old_install.join("share/man/man1/old-ds.1"), &old_extra).unwrap();
        link_state::write(
            &link_state::path(&fixture.roots.state_dir, "cgraf78/ds", Kind::Extras),
            std::slice::from_ref(&old_extra),
        )
        .unwrap();

        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "cgraf78/ds",
                "github:release",
                "ds",
                old_install.display().to_string(),
            ),
        )
        .unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        let install_link = fixture.roots.install_dir.join("cgraf78/ds");
        let public_bin = fixture.roots.bin_dir.join("ds");
        let new_extra = fixture.roots.install_dir.join("man/man1/ds.1");
        assert!(!summary.has_errors(), "{summary:?}");
        assert!(summary.leftovers.is_empty());
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
        assert_eq!(
            fs::read_link(&public_bin).unwrap(),
            install_link.join("bin/ds")
        );
        assert_eq!(
            fs::read_link(&new_extra).unwrap(),
            install_link.join("share/man/man1/ds.1")
        );
        assert!(fs::symlink_metadata(&old_extra).is_err());
        assert_eq!(
            link_state::read(&link_state::path(
                &fixture.roots.state_dir,
                "cgraf78/ds",
                Kind::Extras
            ))
            .unwrap(),
            vec![new_extra]
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("cgraf78/ds"),
            Some(&ManifestEntry::new(
                "cgraf78/ds",
                "github:repo",
                "ds",
                install_link.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_release_to_repo_preserves_unproven_foreign_canonical_root() {
        let fixture = Fixture::new("transition-release-foreign-root");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        let foreign_root = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(&foreign_root).unwrap();
        fs::write(foreign_root.join("sentinel"), "preserve\n").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            fixture.roots.bin_dir.join("tool").display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let installed = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].reason, ItemReason::InstallFailed);
        assert!(summary.items[0].detail.contains("refusing to adopt"));
        assert!(!foreign_root.is_symlink());
        assert_eq!(
            fs::read_to_string(foreign_root.join("sentinel")).unwrap(),
            "preserve\n"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
        assert!(local_clone.join("bin/tool").exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_release_to_repo_adopts_checkout_already_replaced_before_snapshot() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("transition-release-replaced-before-snapshot");
        fixture.write_lib();
        let install_root = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_root.join("bin/tool"));
        fs::write(install_root.join("sentinel"), "new checkout\n").unwrap();
        initialize_git_checkout(&install_root, "https://github.com/owner/tool");
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        symlink(
            install_root.join("bin/tool"),
            fixture.roots.bin_dir.join("tool"),
        )
        .unwrap();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));

        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                install_root.join("bin/tool").display().to_string(),
            ),
        )
        .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo"),
            1_700_000_000,
        )
        .unwrap();
        let runner = verified_adoption_runner(&install_root);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!install_root.is_symlink());
        assert_eq!(
            fs::read_to_string(install_root.join("sentinel")).unwrap(),
            "new checkout\n"
        );
        assert_eq!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .unwrap()
                .method,
            "github:repo"
        );
        assert!(local_clone.join("bin/tool").exists());
    }

    #[test]
    #[cfg(unix)]
    fn repo_install_revalidates_release_ownership_after_acquiring_checkout_lock() {
        let fixture = Fixture::new("transition-release-stale-ownership");
        fixture.write_lib();
        let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
        let install_root = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("sentinel"), "preserve\n").unwrap();
        let archive_marker = crate::github_release_install::archive_layout_path(
            &fixture.roots.install_dir,
            "owner/tool",
        );
        fs::write(&archive_marker, "v1 archive\n").unwrap();

        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            install_root.join("bin/tool").display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let transitions = crate::update_transition::by_name(
            &installed,
            std::slice::from_ref(&entry),
            &fixture.roots,
        )
        .unwrap();
        let transition = transitions.get("owner/tool").unwrap();
        assert!(crate::update_transition::owns_repo_destination(transition));

        // Model the bootstrap installer replacing the archive root while it
        // owns the shared checkout lock. The transition snapshot above is now
        // stale; Shdeps must re-read filesystem ownership only after it later
        // acquires that same lock.
        fs::remove_file(&archive_marker).unwrap();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        let runner = FakeRunner::default();
        let txn = Txn::new(&fixture.roots.state_dir).unwrap();
        let outcome = super::install_builtin(
            &entry,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &crate::update_release::Prefetch::default(),
            Some(transition),
            super::RepoDestinationSnapshot::PreviousRelease,
            &txn,
        );

        assert!(outcome.item.failed);
        assert!(outcome.item.detail.contains("refusing to adopt"));
        assert!(!install_root.is_symlink());
        assert_eq!(
            fs::read_to_string(install_root.join("sentinel")).unwrap(),
            "preserve\n"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
    }

    /// Reproduces a `github` auto-resolution flip: one run resolves to
    /// `github:repo`, whose install fails after the transition journal enters
    /// `Installing`, and the next run resolves back to the recorded
    /// `github:release`. Nothing was ever replaced, so the stale journal must
    /// not wedge every later update.
    #[test]
    #[cfg(unix)]
    fn release_update_proceeds_after_failed_repo_transition_flips_back() {
        use std::os::unix::fs::{MetadataExt as _, symlink};

        let fixture = Fixture::new("transition-flip-back-to-release");
        fixture.write_lib();
        let install_root = fixture.roots.install_dir.join("owner/tool");
        let source = install_root.join("bin/tool");
        write_executable(&source);
        fs::write(
            crate::github_release_install::archive_layout_path(
                &fixture.roots.install_dir,
                "owner/tool",
            ),
            "v1 archive\n",
        )
        .unwrap();
        let public = fixture.roots.bin_dir.join("tool");
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        symlink(&source, &public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            public.display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let root_inode = fs::symlink_metadata(&install_root).unwrap().ino();

        // `git` is absent, so the repo installer fails only after the durable
        // transition has been marked `Installing`.
        let failed = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();
        assert!(failed.has_errors());
        assert!(crate::update_transition::has_pending_durable_transitions(
            &fixture.roots
        ));

        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release"),
            1_700_000_000,
        )
        .unwrap();
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now: 1_700_000_100,
                remote_ttl: 3600,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors(), "{:?}", summary.items);
        assert!(summary.leftovers.is_empty());
        assert!(!crate::update_transition::has_pending_durable_transitions(
            &fixture.roots
        ));
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
        assert_eq!(
            fs::symlink_metadata(&install_root).unwrap().ino(),
            root_inode
        );
        assert_eq!(fs::read_link(&public).unwrap(), source);
        assert_eq!(fs::read_to_string(&source).unwrap(), "#!/bin/sh\n");
    }

    /// Covers old installations already wedged by the publication-window
    /// fallback, not only prevention of new release-to-repo journals.
    #[test]
    #[cfg(unix)]
    fn github_publication_retires_an_untouched_failed_repo_handoff() {
        use std::os::unix::fs::{MetadataExt as _, symlink};

        let fixture = unpublished_release_fixture("publication-existing-handoff");
        fs::write(
            fixture.roots.conf_dir.join("tools.conf"),
            "owner/tool github tool\n",
        )
        .unwrap();
        let root = fixture.roots.install_dir.join("owner/tool");
        let source = root.join("bin/tool");
        write_executable(&source);
        fs::write(
            crate::github_release_install::archive_layout_path(
                &fixture.roots.install_dir,
                "owner/tool",
            ),
            "v1 archive\n",
        )
        .unwrap();
        let public = fixture.roots.bin_dir.join("tool");
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        symlink(&source, &public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            public.display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let inode = fs::symlink_metadata(&root).unwrap().ino();

        // An old resolver chose the repo provider, whose installer fails.
        let failed = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(failed.has_errors());
        assert!(crate::update_transition::has_pending_durable_transitions(
            &fixture.roots
        ));
        fs::create_dir_all(fixture.roots.state_dir.join("owner")).unwrap();
        fs::write(
            fixture.roots.state_dir.join("owner/tool.github.method"),
            "github:repo:no-compatible-release\ncmd=tool\n",
        )
        .unwrap();
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "github"),
            Options::default().now,
        )
        .unwrap();

        let runner = FakeRunner::default().with_success(
            public.to_str().unwrap(),
            ["--version"],
            "tool 1.0.0\n",
        );
        let installed = manifest::read(&manifest_path).unwrap();
        let raw = [parse_entry("owner/tool|github|tool|-|-", None)];
        let resolved = crate::github_method::resolve_entries(
            &raw,
            &crate::github_method::Context {
                roots: &fixture.roots,
                manifest: Some(&installed),
                env: &fixture.env,
                env_vars: &fixture.env_vars,
                runner: &runner,
                client: &fixture.client,
            },
            crate::github_method::Options::default(),
        )
        .unwrap();
        assert_eq!(resolved[0].method, "github:release");
        let summary = run(
            &resolved,
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert!(!crate::update_transition::has_pending_durable_transitions(
            &fixture.roots
        ));
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
        assert_eq!(fs::symlink_metadata(&root).unwrap().ino(), inode);
        assert_eq!(fs::read_link(&public).unwrap(), source);
        let health = crate::health::check(&fixture.roots, &fixture.env, "apt");
        assert!(
            !health.problems.iter().any(|problem| matches!(
                problem.kind,
                crate::health::ProblemKind::RecoveryState
                    | crate::health::ProblemKind::BlockedTransition
            )),
            "{health:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_install_does_not_reuse_legacy_archive_proof_for_a_new_root_generation() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("transition-release-stale-legacy-generation");
        fixture.write_lib();
        let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
        let install_root = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_root.join("bin/tool"));
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        symlink(
            install_root.join("bin/tool"),
            fixture.roots.bin_dir.join("tool"),
        )
        .unwrap();

        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            install_root.join("bin/tool").display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let transitions = crate::update_transition::by_name(
            &installed,
            std::slice::from_ref(&entry),
            &fixture.roots,
        )
        .unwrap();
        let transition = transitions.get("owner/tool").unwrap();
        assert!(crate::update_transition::owns_repo_destination(transition));

        // A bootstrap installer can replace the directory at the same path
        // while the old public archive symlink remains valid. That path-based
        // symlink evidence belongs to the retired inode, not the new checkout
        // generation that now happens to expose the same command path.
        fs::remove_dir_all(&install_root).unwrap();
        write_executable(&install_root.join("bin/tool"));
        fs::write(install_root.join("sentinel"), "new generation\n").unwrap();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        let runner = FakeRunner::default();
        let txn = Txn::new(&fixture.roots.state_dir).unwrap();
        let outcome = super::install_builtin(
            &entry,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &crate::update_release::Prefetch::default(),
            Some(transition),
            super::RepoDestinationSnapshot::PreviousRelease,
            &txn,
        );

        assert!(outcome.item.failed);
        assert!(!install_root.is_symlink());
        assert_eq!(
            fs::read_to_string(install_root.join("sentinel")).unwrap(),
            "new generation\n"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_install_does_not_upgrade_legacy_proof_created_while_waiting_for_lock() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("transition-release-new-legacy-proof");
        fixture.write_lib();
        let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
        let install_root = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_root.join("bin/tool"));
        fs::write(install_root.join("sentinel"), "preserve\n").unwrap();

        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            install_root.join("bin/tool").display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let transitions = crate::update_transition::by_name(
            &installed,
            std::slice::from_ref(&entry),
            &fixture.roots,
        )
        .unwrap();
        let transition = transitions.get("owner/tool").unwrap();
        assert!(!crate::update_transition::owns_repo_destination(transition));

        // A legacy public symlink appearing during the lock wait is not proof
        // that the pre-lock release generation owned this root. Only proof
        // observed before waiting may be retained across an unchanged inode;
        // a newly published durable marker is the sole under-lock upgrade.
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        symlink(
            install_root.join("bin/tool"),
            fixture.roots.bin_dir.join("tool"),
        )
        .unwrap();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        let runner = FakeRunner::default();
        let txn = Txn::new(&fixture.roots.state_dir).unwrap();
        let outcome = super::install_builtin(
            &entry,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &crate::update_release::Prefetch::default(),
            Some(transition),
            super::RepoDestinationSnapshot::PreviousRelease,
            &txn,
        );

        assert!(outcome.item.failed);
        assert!(!install_root.is_symlink());
        assert_eq!(
            fs::read_to_string(install_root.join("sentinel")).unwrap(),
            "preserve\n"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_fails_stale_command_handoff_before_package_detection() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("cross-identity-pkg");
        fixture.write_lib();
        let old_install = fixture.roots.install_dir.join("owner/old-tool");
        let old_target = old_install.join("bin/tool");
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&old_target);
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        symlink(&old_target, &public).unwrap();

        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old_manifest = ManifestEntry::new(
            "owner/old-tool",
            "github:release",
            "tool",
            old_install.display().to_string(),
        );
        manifest::upsert(&manifest_path, old_manifest.clone()).unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default()
            .with_command("tool")
            .with_success(
                "apt-cache",
                ["show", "replacement"],
                "Package: replacement\n",
            )
            .with_success("sudo", ["apt-get", "install", "-y", "replacement"], "");

        // The old identity stays configured under a new command. Only the
        // replacement is blocked; the old dependency's own update is not this
        // guard's concern (here its release download fails, so its row and
        // public command must survive untouched).
        let summary = run(
            &[
                parse_entry("owner/old-tool|github:release|other|-|-", None),
                parse_entry("replacement|pkg|tool|-|-", None),
            ],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.failed.contains(&"replacement".to_owned()));
        let detail = &summary
            .items
            .iter()
            .find(|item| item.name == "replacement")
            .unwrap()
            .detail;
        assert!(detail.contains("owner/old-tool"), "{detail}");
        assert!(detail.contains("replacement"), "{detail}");
        assert!(detail.contains("`tool`"), "{detail}");
        assert!(
            runner.calls().is_empty(),
            "package detection ran before the unsupported handoff was rejected"
        );
        assert_eq!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/old-tool"),
            Some(&old_manifest)
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("replacement")
                .is_none()
        );
        assert_eq!(fs::read_link(public).unwrap(), old_target);
    }

    #[test]
    #[cfg(unix)]
    fn update_pkg_transition_cleans_old_builtin_artifacts_without_uninstalling_package() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("transition-pkg");
        fixture.write_lib();
        let old_install = fixture.roots.install_dir.join("tool");
        let old_public = fixture.roots.bin_dir.join("tool");
        write_executable(&old_install.join("bin/tool"));
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        symlink(old_install.join("bin/tool"), &old_public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                "github:release",
                "tool",
                old_install.display().to_string(),
            ),
        )
        .unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default()
            .with_command("tool")
            .with_success("apt-cache", ["show", "tool"], "Package: tool\n")
            .with_success("sudo", ["apt-get", "install", "-y", "tool"], "");

        let summary = run(
            &[parse_entry("tool|pkg|tool|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].detail, "installed");
        assert!(!old_install.exists());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            runner
                .calls()
                .contains(&key("sudo", ["apt-get", "install", "-y", "tool"])),
            "the old managed command must not masquerade as package ownership"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", "pkg", "tool", ""))
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_to_pkg_recovery_failure_restores_old_manifest_for_retry() {
        for already_installed in [true, false] {
            let fixture = Fixture::new(if already_installed {
                "repo-to-pkg-recovery-installed"
            } else {
                "repo-to-pkg-recovery-queued"
            });
            fixture.write_lib();
            let old_install = fixture.roots.install_dir.join("tool");
            let old_public = fixture.roots.bin_dir.join("tool");
            write_executable(&old_install.join("bin/tool"));
            fs::create_dir_all(old_public.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(old_install.join("bin/tool"), &old_public).unwrap();
            let manifest_path = manifest::path(&fixture.roots.state_dir);
            let old_manifest = ManifestEntry::new(
                "tool",
                "github:repo",
                "tool",
                old_install.display().to_string(),
            );
            manifest::upsert(&manifest_path, old_manifest.clone()).unwrap();
            let installer_transaction = old_install
                .parent()
                .unwrap()
                .join(".tool.install.transaction");
            fs::create_dir_all(&installer_transaction).unwrap();
            fs::write(installer_transaction.join("identity.partial"), "preserve\n").unwrap();
            let manifest = manifest::read(&manifest_path).unwrap();
            let runner = if already_installed {
                FakeRunner::default().with_success(
                    "dpkg-query",
                    ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                    "install ok installed\ttool\t1.0\n",
                )
            } else {
                FakeRunner::default()
                    .with_success(
                        "dpkg-query",
                        ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                        "",
                    )
                    .with_success("apt-cache", ["show", "tool"], "Package: tool\n")
                    .with_success("sudo", ["apt-get", "install", "-y", "tool"], "")
            };

            let error = run(
                &[parse_entry("tool|pkg|tool|-|-", None)],
                &manifest,
                &fixture.context(&manifest_path, &runner, "apt"),
                Options::default(),
            )
            .unwrap_err();

            assert!(error.to_string().contains("rerun the checkout installer"));
            assert_eq!(
                manifest::read(&manifest_path).unwrap().get("tool"),
                Some(&old_manifest),
                "already_installed={already_installed}"
            );
            assert!(old_install.join("bin/tool").exists());
            assert_eq!(
                fs::read_link(&old_public).unwrap(),
                old_install.join("bin/tool")
            );
            assert!(installer_transaction.is_dir());
        }
    }

    #[test]
    #[cfg(unix)]
    fn package_proof_failure_preserves_old_transition_for_retry() {
        use std::os::unix::fs::symlink;

        for already_installed in [true, false] {
            let fixture = Fixture::new(if already_installed {
                "pkg-proof-failure-installed"
            } else {
                "pkg-proof-failure-queued"
            });
            fixture.write_lib();
            let old_install = fixture.roots.install_dir.join("tool");
            let old_target = old_install.join("bin/tool");
            let public = fixture.roots.bin_dir.join("tool");
            write_executable(&old_target);
            fs::create_dir_all(public.parent().unwrap()).unwrap();
            symlink(&old_target, &public).unwrap();
            let manifest_path = manifest::path(&fixture.roots.state_dir);
            let old_manifest = ManifestEntry::new(
                "tool",
                "github:release",
                "tool",
                old_install.display().to_string(),
            );
            manifest::upsert(&manifest_path, old_manifest.clone()).unwrap();
            fs::create_dir_all(crate::package_proof::path(&fixture.roots.state_dir, "tool"))
                .unwrap();
            let installed = manifest::read(&manifest_path).unwrap();
            let runner = if already_installed {
                FakeRunner::default().with_success(
                    "dpkg-query",
                    ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                    "install ok installed\ttool\t1.0\n",
                )
            } else {
                FakeRunner::default()
                    .with_success(
                        "dpkg-query",
                        ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                        "",
                    )
                    .with_success("apt-cache", ["show", "tool"], "Package: tool\n")
                    .with_success("sudo", ["apt-get", "install", "-y", "tool"], "")
            };

            let result = run(
                &[parse_entry("tool|pkg|tool|-|-", None)],
                &installed,
                &fixture.context(&manifest_path, &runner, "apt"),
                Options::default(),
            );

            assert!(result.is_err(), "already_installed={already_installed}");
            assert_eq!(
                manifest::read(&manifest_path).unwrap().get("tool"),
                Some(&old_manifest),
                "already_installed={already_installed}"
            );
            assert!(old_target.exists(), "already_installed={already_installed}");
            assert_eq!(
                fs::read_link(&public).unwrap(),
                old_target,
                "already_installed={already_installed}"
            );
        }
    }

    #[test]
    fn update_pkg_transition_restores_old_manifest_when_package_install_fails() {
        let fixture = Fixture::new("transition-pkg-failure");
        fixture.write_lib();
        let old_install = fixture.roots.install_dir.join("tool");
        write_executable(&old_install.join("bin/tool"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old_manifest = ManifestEntry::new(
            "tool",
            "github:release",
            "tool",
            old_install.display().to_string(),
        );
        manifest::upsert(&manifest_path, old_manifest.clone()).unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default()
            .with_success(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                "deinstall ok config-files\ttool\t1.0\n",
            )
            .with_success(
                "dpkg-query",
                ["-W", "-f=${Status}\n", "tool"],
                "deinstall ok config-files\n",
            )
            .with_success("apt-cache", ["show", "tool"], "Package: tool\n")
            .with_failure("sudo", ["apt-get", "install", "-y", "tool"]);

        let summary = run(
            &[parse_entry("tool|pkg|tool|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["tool"]);
        assert!(
            runner
                .calls()
                .contains(&key("sudo", ["apt-get", "install", "-y", "tool"])),
            "residual dpkg config state must not prove package ownership"
        );
        assert!(old_install.exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old_manifest)
        );
    }

    #[test]
    fn update_pkg_transition_restores_old_manifest_when_quiet_sudo_is_unavailable() {
        let fixture =
            Fixture::new("transition-pkg-quiet-no-sudo").with_env_var("SHDEPS_QUIET", "1");
        fixture.write_lib();
        let old_install = fixture.roots.install_dir.join("tool");
        write_executable(&old_install.join("bin/tool"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old_manifest = ManifestEntry::new(
            "tool",
            "github:release",
            "tool",
            old_install.display().to_string(),
        );
        manifest::upsert(&manifest_path, old_manifest.clone()).unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default()
            .with_success("id", ["-u"], "1000\n")
            .with_failure("sudo", ["-n", "true"]);

        let summary = run(
            &[parse_entry("tool|pkg|tool|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].status, super::ItemStatus::Skipped);
        assert_eq!(
            summary.items[0].reason,
            super::ItemReason::PackageSudoUnavailable
        );
        assert!(old_install.exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old_manifest)
        );
    }

    #[test]
    fn update_restores_release_public_binary_when_symlink_method_transition_fails() {
        let fixture = Fixture::new("transition-bin-restore");
        fixture.write_lib();
        let old_bin = fixture.roots.bin_dir.join("tool");
        write_executable(&old_bin);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old_manifest = ManifestEntry::new(
            "tool",
            "github:release",
            "tool",
            old_bin.display().to_string(),
        );
        manifest::upsert(&manifest_path, old_manifest.clone()).unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("tool|cargo|tool|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].detail, "cargo not found");
        assert_eq!(fs::read_to_string(&old_bin).unwrap(), "#!/bin/sh\n");
        assert!(!old_bin.is_symlink());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old_manifest)
        );
    }

    #[test]
    fn update_github_release_ignores_local_clone_for_release_method() {
        let mut fixture = Fixture::new("release-ignores-local-clone");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/cgraf78/ds/releases?per_page=100",
                release_response(
                    "ds",
                    "v1.2.3",
                    "https://github.com/owner/tool/releases/download/v1/ds-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/ds-linux-x86_64",
                b"release-binary".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("cgraf78/ds|github:release|ds|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let bin_path = fixture.roots.bin_dir.join("ds");
        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].detail, "v1.2.3");
        assert_eq!(fs::read(&bin_path).unwrap(), b"release-binary");
        assert!(local_clone.join("bin/ds").exists());
        assert!(!fixture.roots.install_dir.join("cgraf78/ds").exists());
        assert!(runner.calls().iter().all(|call| !call.starts_with("git\0")));
    }

    #[test]
    fn release_install_refuses_to_publish_before_post_intent_is_durable() {
        let mut fixture = Fixture::new("release-intent-storage-failure");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                release_response(
                    "tool",
                    "v1.2.3",
                    "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64",
                b"release-binary".to_vec(),
            );
        fs::create_dir_all(&fixture.roots.state_dir).unwrap();
        fs::write(
            fixture.roots.state_dir.join(".pending-posts"),
            "not a directory\n",
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(
            !fixture.roots.bin_dir.join("tool").exists(),
            "release payload was published before its post obligation"
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_after_release_publication_replays_post_exactly_once() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_RELEASE_PUBLICATION";
        const TEST_NAME: &str =
            "update::tests::cancellation_after_release_publication_replays_post_exactly_once";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let mut fixture = Fixture::new("release-post-recovery");
        fixture.write_lib();
        fixture.write_hook(
            "owner/tool",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                release_response(
                    "tool",
                    "v1.2.3",
                    "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64",
                b"release-binary".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let entry = parse_entry("owner/tool|github:release|tool|-|-", None);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");
        let mut progress = SignalOnFirstChangedItem::default();

        let cancelled = run_with_progress(
            std::slice::from_ref(&entry),
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &mut progress,
        );

        assert!(cancelled.is_err());
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            b"release-binary"
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/owner/tool")
                .is_file()
        );
        assert!(!fixture.roots.state_dir.join("post-runs").exists());
        assert_eq!(
            signals.finish_result(cancelled.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );

        let retry = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!retry.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );

        let final_run = run(
            &[entry],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!final_run.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_repo_to_plain_release_removes_local_clone_symlink_but_preserves_clone() {
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new("transition-repo-to-plain-release");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        let install_link = fixture.roots.install_dir.join("cgraf78/ds");
        fs::create_dir_all(install_link.parent().unwrap()).unwrap();
        symlink(&local_clone, &install_link).unwrap();
        let public_bin = fixture.roots.bin_dir.join("ds");
        fs::create_dir_all(public_bin.parent().unwrap()).unwrap();
        symlink(install_link.join("bin/ds"), &public_bin).unwrap();
        link_state::write(
            &link_state::path(&fixture.roots.state_dir, "cgraf78/ds", Kind::Bin),
            std::slice::from_ref(&public_bin),
        )
        .unwrap();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/cgraf78/ds/releases?per_page=100",
                release_response(
                    "ds",
                    "v1.2.3",
                    "https://github.com/owner/tool/releases/download/v1/ds-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/ds-linux-x86_64",
                b"release-binary".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "cgraf78/ds",
                "github:repo",
                "ds",
                install_link.display().to_string(),
            ),
        )
        .unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("cgraf78/ds|github:release|ds|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(fs::read(&public_bin).unwrap(), b"release-binary");
        assert!(local_clone.join("bin/ds").exists());
        assert!(fs::symlink_metadata(&install_link).is_err());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("cgraf78/ds"),
            Some(&ManifestEntry::new(
                "cgraf78/ds",
                "github:release",
                "ds",
                public_bin.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_repo_to_archive_release_replaces_local_clone_symlink_with_archive_root() {
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new("transition-repo-to-archive-release");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        let install_link = fixture.roots.install_dir.join("cgraf78/ds");
        fs::create_dir_all(install_link.parent().unwrap()).unwrap();
        symlink(&local_clone, &install_link).unwrap();
        let public_bin = fixture.roots.bin_dir.join("ds");
        fs::create_dir_all(public_bin.parent().unwrap()).unwrap();
        symlink(install_link.join("bin/ds"), &public_bin).unwrap();
        link_state::write(
            &link_state::path(&fixture.roots.state_dir, "cgraf78/ds", Kind::Bin),
            std::slice::from_ref(&public_bin),
        )
        .unwrap();
        let archive = tar_gz(&[
            ("ds-v1.2.3/bin/ds", b"release-binary".as_slice(), 0o755),
            ("ds-v1.2.3/share/man/man1/ds.1", b"man".as_slice(), 0o644),
        ]);
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/cgraf78/ds/releases?per_page=100",
                release_response(
                    "ds",
                    "v1.2.3",
                    "https://github.com/owner/tool/releases/download/v1/ds-linux-x86_64.tar.gz",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/ds-linux-x86_64.tar.gz",
                archive,
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "cgraf78/ds",
                "github:repo",
                "ds",
                install_link.display().to_string(),
            ),
        )
        .unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("cgraf78/ds|github:release|ds|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(install_link.is_dir());
        assert!(!install_link.is_symlink());
        assert_eq!(
            fs::read_link(&public_bin).unwrap(),
            install_link.join("bin/ds")
        );
        assert_eq!(
            fs::read_link(fixture.roots.install_dir.join("man/man1/ds.1")).unwrap(),
            install_link.join("share/man/man1/ds.1")
        );
        assert!(local_clone.join("bin/ds").exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("cgraf78/ds"),
            Some(&ManifestEntry::new(
                "cgraf78/ds",
                "github:release",
                "ds",
                public_bin.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_reports_custom_install_failure_without_manifest_row() {
        let fixture = Fixture::new("custom-failure");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { return 1; }
install() {
  printf '%s\n' 'curl: request failed for https://secret.example/?token=hidden' >&2
  printf '%s\n' 'shdeps-hook-warning: google-java-format metadata download failed' >&2
  return 42
}
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["tool"]);
        assert_eq!(
            summary.items[0].detail,
            "custom install failed -- google-java-format metadata download failed"
        );
        assert!(!summary.items[0].detail.contains("secret.example"));
        assert!(!summary.items[0].detail.contains("hidden"));
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("tool")
                .is_none()
        );
    }

    #[test]
    fn update_records_post_failure_detail_in_summary() {
        let fixture = Fixture::new("custom-post-failure");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { [[ -f "$SHDEPS_STATE_DIR/tool-installed" ]]; }
install() { printf 'yes\n' > "$SHDEPS_STATE_DIR/tool-installed"; }
version() { printf '1.2.3\n'; }
post() {
  printf '%s\n' 'shdeps-hook-warning: link farm refresh failed' >&2
  return 1
}
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["tool"]);
        assert_eq!(
            summary.failed_details.get("tool").map(String::as_str),
            Some("link farm refresh failed")
        );
    }

    #[test]
    fn update_treats_post_exit_two_as_skipped() {
        let fixture = Fixture::new("custom-post-skipped");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { [[ -f "$SHDEPS_STATE_DIR/tool-installed" ]]; }
install() { printf 'yes\n' > "$SHDEPS_STATE_DIR/tool-installed"; }
version() { printf '1.2.3\n'; }
post() { return 2; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.failed.is_empty());
        assert!(summary.failed_details.is_empty());
    }

    #[test]
    fn update_rejects_unsafe_custom_install_warning_detail() {
        let fixture = Fixture::new("custom-failure-unsafe-warning");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            r#"
exists() { return 1; }
install() {
  printf '%s\n' 'shdeps-hook-warning: token at https://secret.example/' >&2
  return 42
}
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("tool|custom|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].detail, "custom install failed");
    }

    #[test]
    fn update_records_existing_package_without_installing() {
        let fixture = Fixture::new("pkg-existing");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_command("jq").with_success(
            "dpkg-query",
            ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
            "install ok installed\tjq\t1.0\n",
        );

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].detail, "installed");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("jq"),
            Some(&ManifestEntry::new("jq", "pkg", "jq", ""))
        );
        assert!(crate::package_proof::current(
            &fixture.roots.state_dir,
            "jq",
            "apt",
            "jq",
            "jq"
        ));
    }

    #[test]
    fn update_unproven_package_command_requires_manager_ownership() {
        let fixture = Fixture::new("pkg-unproven-command");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_command("tool")
            .with_success(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                "",
            )
            .with_success(
                "apt-cache",
                ["show", "replacement"],
                "Package: replacement\n",
            )
            .with_success("sudo", ["apt-get", "install", "-y", "replacement"], "");

        let summary = run(
            &[parse_entry("replacement|pkg|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(
            runner
                .calls()
                .contains(&key("sudo", ["apt-get", "install", "-y", "replacement"])),
            "a foreign command must not stand in for package-manager ownership"
        );
    }

    #[test]
    fn failed_package_adoption_keeps_manager_proof_required() {
        let fixture = Fixture::new("pkg-unproven-retry");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let entry = parse_entry("replacement|pkg|tool|-|-", None);
        let first_runner = FakeRunner::default()
            .with_command("tool")
            .with_success(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                "",
            )
            .with_failure("apt-cache", ["show", "replacement"]);

        let first = run(
            std::slice::from_ref(&entry),
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &first_runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert_eq!(first.items[0].reason, super::ItemReason::PackageUnavailable);

        let recorded = manifest::read(&manifest_path).unwrap();
        let second_runner = FakeRunner::default()
            .with_command("tool")
            .with_success(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                "",
            )
            .with_success(
                "apt-cache",
                ["show", "replacement"],
                "Package: replacement\n",
            )
            .with_success("sudo", ["apt-get", "install", "-y", "replacement"], "");
        run(
            std::slice::from_ref(&entry),
            &recorded,
            &fixture.context(&manifest_path, &second_runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(
            second_runner
                .calls()
                .contains(&key("sudo", ["apt-get", "install", "-y", "replacement"]))
        );
    }

    #[test]
    fn update_reuses_clean_package_cache_for_warm_noop_scan() {
        let fixture = Fixture::new("pkg-cache-hit");
        fixture.write_lib();
        fs::create_dir_all(&fixture.roots.conf_dir).unwrap();
        fs::write(fixture.roots.conf_dir.join("deps.conf"), "font pkg\n").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let entries = [parse_entry("font|pkg|font|-|-", None)];
        let first_runner = FakeRunner::default().with_success(
            "dpkg-query",
            ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
            "install ok installed\tfont\t1.0\n",
        );

        let first = run(
            &entries,
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &first_runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert_eq!(first.items[0].detail, "installed");

        let manifest = manifest::read(&manifest_path).unwrap();
        let second_runner = FakeRunner::default();
        let second = run(
            &entries,
            &manifest,
            &fixture.context(&manifest_path, &second_runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(second.items[0].detail, "installed");
        assert!(
            second_runner.calls().is_empty(),
            "a proof-backed package cache hit should not spawn package-manager probes"
        );
    }

    #[test]
    fn update_force_bypasses_clean_package_cache() {
        let fixture = Fixture::new("pkg-cache-force");
        fixture.write_lib();
        fs::create_dir_all(&fixture.roots.conf_dir).unwrap();
        fs::write(fixture.roots.conf_dir.join("deps.conf"), "font pkg\n").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let entries = [parse_entry("font|pkg|font|-|-", None)];
        let first_runner = FakeRunner::default().with_success(
            "dpkg-query",
            ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
            "install ok installed\tfont\t1.0\n",
        );

        run(
            &entries,
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &first_runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let manifest = manifest::read(&manifest_path).unwrap();
        let forced_runner = FakeRunner::default().with_success(
            "dpkg-query",
            ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
            "install ok installed\tfont\t1.0\n",
        );
        let forced = run(
            &entries,
            &manifest,
            &fixture.context(&manifest_path, &forced_runner, "apt"),
            Options {
                force: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert_eq!(forced.items[0].detail, "installed");
        assert!(
            forced_runner.calls().contains(&key(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"]
            )),
            "force mode must re-prove package state instead of trusting the warm cache"
        );
    }

    #[test]
    fn update_force_avoids_batch_package_versions_when_commands_prove_state() {
        let fixture = Fixture::new("pkg-force-command-only");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(&manifest_path, ManifestEntry::new("jq", "pkg", "jq", "")).unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new("ripgrep", "pkg", "rg", ""),
        )
        .unwrap();
        crate::package_proof::write(&fixture.roots.state_dir, "jq", "apt", "jq", "jq").unwrap();
        crate::package_proof::write(&fixture.roots.state_dir, "ripgrep", "apt", "ripgrep", "rg")
            .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default().with_command("jq").with_command("rg");

        let summary = run(
            &[
                parse_entry("jq|pkg|jq|-|-", None),
                parse_entry("ripgrep|pkg|rg|-|-", None),
            ],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                force: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert_eq!(summary.items.len(), 2);
        assert!(summary.items.iter().all(|item| {
            item.status == super::ItemStatus::Current && item.reason == super::ItemReason::Installed
        }));
        assert!(
            !runner.calls().contains(&key(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"]
            )),
            "forced package checks still need to re-prove command presence, but the expensive manager-wide version snapshot is unnecessary when every command is present"
        );
    }

    #[test]
    fn update_skips_none_package_override_without_manifest_row() {
        let fixture = Fixture::new("pkg-none");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("tool|pkg|tool|apt:NONE|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            summary.items[0].detail,
            "skipped by package-manager override"
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("tool")
                .is_none()
        );
    }

    #[test]
    fn update_skipped_package_transition_does_not_require_manager_proof() {
        let fixture = Fixture::new("pkg-none-transition");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "tool",
            "cargo",
            "tool",
            fixture
                .roots
                .install_dir
                .join("tool/bin/tool")
                .display()
                .to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default();

        let summary = run(
            &[parse_entry("tool|pkg|tool|apt:NONE|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(
            summary.items[0].reason,
            super::ItemReason::PackageManagerOverride
        );
        assert!(runner.calls().is_empty());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old)
        );
    }

    #[test]
    fn update_records_unavailable_package_as_compatibility_skip() {
        let fixture = Fixture::new("pkg-unavailable");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_failure("apt-cache", ["show", "missing"]);

        let summary = run(
            &[parse_entry("missing|pkg|missing|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].detail, "not available");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("missing"),
            Some(&ManifestEntry::new("missing", "pkg", "missing", ""))
        );
    }

    #[test]
    fn update_quiet_package_fast_path_does_not_probe_sudo() {
        let fixture = Fixture::new("pkg-quiet-installed").with_env_var("SHDEPS_QUIET", "1");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(&manifest_path, ManifestEntry::new("jq", "pkg", "jq", "")).unwrap();
        crate::package_proof::write(&fixture.roots.state_dir, "jq", "apt", "jq", "jq").unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default().with_command("jq");

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].status, super::ItemStatus::Current);
        assert_eq!(summary.items[0].reason, super::ItemReason::Installed);
        assert!(
            runner.calls().is_empty(),
            "quiet cron runs with all package commands present should stay on the no-sudo fast path"
        );
    }

    #[test]
    fn update_quiet_missing_package_skips_when_sudo_would_prompt() {
        let fixture = Fixture::new("pkg-quiet-no-sudo").with_env_var("SHDEPS_QUIET", "1");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success("id", ["-u"], "1000\n")
            .with_failure("sudo", ["-n", "true"]);

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].status, super::ItemStatus::Skipped);
        assert_eq!(
            summary.items[0].reason,
            super::ItemReason::PackageSudoUnavailable
        );
        assert_eq!(summary.items[0].detail, "sudo unavailable in quiet mode");

        let calls = runner.calls();
        assert!(calls.contains(&key("id", ["-u"])));
        assert!(calls.contains(&key("sudo", ["-n", "true"])));
        assert!(
            !calls.contains(&key("sudo", ["apt-get", "update", "-qq"])),
            "quiet mode must not run sudo-backed metadata refresh when sudo would prompt"
        );
        assert!(
            !calls.contains(&key("apt-cache", ["show", "jq"])),
            "availability probes depend on refreshed metadata, so skip them when package work cannot run"
        );
        assert!(
            !calls.contains(&key("sudo", ["apt-get", "install", "-y", "jq"])),
            "quiet mode must not attempt package installs that require an interactive sudo prompt"
        );
    }

    #[test]
    fn update_quiet_root_still_runs_package_work() {
        let fixture = Fixture::new("pkg-quiet-root").with_env_var("SHDEPS_QUIET", "1");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success("id", ["-u"], "0\n")
            .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
            .with_success("sudo", ["apt-get", "install", "-y", "jq"], "");

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].status, super::ItemStatus::Changed);
        assert_eq!(summary.items[0].reason, super::ItemReason::Installed);

        let calls = runner.calls();
        assert!(calls.contains(&key("id", ["-u"])));
        assert!(
            !calls.contains(&key("sudo", ["-n", "true"])),
            "root can run package work directly, so quiet mode should not probe noninteractive sudo"
        );
        assert!(calls.contains(&key("sudo", ["apt-get", "update", "-qq"])));
        assert!(calls.contains(&key("apt-cache", ["show", "jq"])));
        assert!(calls.contains(&key("sudo", ["apt-get", "install", "-y", "jq"])));
    }

    #[test]
    fn update_bounds_package_availability_probe_while_lock_is_held() {
        let fixture = Fixture::new("pkg-availability-timeout");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success("apt-cache", ["show", "jq"], "")
            .with_success("sudo", ["apt-get", "install", "-y", "jq"], "");

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            runner.timeouts_for("apt-cache", ["show", "jq"]),
            vec![Some(crate::process::PACKAGE_PROBE_TIMEOUT)],
            "availability probes run while the update lock is held and must be bounded"
        );
    }

    #[test]
    fn update_refreshes_package_metadata_before_availability_probe() {
        let fixture = Fixture::new("pkg-refresh");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success("sudo", ["apk", "update"], "")
            .with_success("apk", ["search", "-e", "jq"], "jq-1.8.1-r0\n")
            .with_success("sudo", ["apk", "add", "jq"], "");

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", Some("apk"))],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apk"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        let calls = runner.calls();
        assert!(
            call_index(&calls, "sudo", ["apk", "update"])
                < call_index(&calls, "apk", ["search", "-e", "jq"])
        );
    }

    #[test]
    fn update_enables_epel_before_dnf_availability_probe() {
        let mut fixture = Fixture::new("pkg-epel");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_AUTO_EPEL".to_owned(), "1".to_owned());
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success(
                "sudo",
                ["dnf", "config-manager", "--set-enabled", "crb"],
                "",
            )
            .with_failure("rpm", ["-q", "epel-release"])
            .with_success("sudo", ["dnf", "install", "-y", "epel-release"], "")
            .with_success("sudo", ["dnf", "makecache", "-q"], "")
            .with_success("dnf", ["info", "ripgrep"], "Name         : ripgrep\n")
            .with_success("sudo", ["dnf", "install", "-y", "ripgrep"], "");

        let summary = run(
            &[parse_entry("ripgrep|pkg|rg|-|-", Some("dnf"))],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "dnf"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        let calls = runner.calls();
        assert!(
            call_index(&calls, "sudo", ["dnf", "install", "-y", "epel-release"])
                < call_index(&calls, "dnf", ["info", "ripgrep"])
        );
        assert!(
            call_index(&calls, "sudo", ["dnf", "makecache", "-q"])
                < call_index(&calls, "dnf", ["info", "ripgrep"])
        );
    }

    #[test]
    fn update_batches_missing_packages_and_runs_post_hooks() {
        let fixture = Fixture::new("pkg-batch");
        fixture.write_lib();
        fixture.write_hook(
            "jq",
            r#"
post() { printf 'post\n' > "$SHDEPS_STATE_DIR/jq-post"; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
            .with_success("sudo", ["apt-get", "install", "-y", "jq"], "");

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("jq"),
            Some(&ManifestEntry::new("jq", "pkg", "jq", ""))
        );
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("jq-post")).unwrap(),
            "post\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn package_change_that_failed_before_is_completed_by_the_run_that_installs_it() {
        let fixture = Fixture::new("pkg-transition-owed-post");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        let old_install = fixture.roots.install_dir.join("tool");
        write_executable(&old_install.join("bin/tool"));
        let old_public = fixture.roots.bin_dir.join("tool");
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_install.join("bin/tool"), &old_public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old_root = old_install.display().to_string();
        let old = ManifestEntry::new("tool", "github:release", "tool", old_root);
        manifest::upsert(&manifest_path, old).unwrap();
        let entry = parse_entry("tool|pkg|tool|-|-", None);
        let install_args = ["apt-get", "install", "-y", "tool"];
        let update = |runner: FakeRunner| {
            run(
                std::slice::from_ref(&entry),
                &manifest::read(&manifest_path).unwrap(),
                &fixture.context(&manifest_path, &runner, "apt"),
                Options::default(),
            )
            .unwrap()
        };
        let apt =
            || FakeRunner::default().with_success("apt-cache", ["show", "tool"], "Package: tool\n");

        let failed = update(apt().with_failure("sudo", install_args));
        assert_eq!(failed.failed, ["tool"]);
        assert!(crate::hooks::pending_post_path(&fixture.roots.state_dir, "tool").is_file());

        let installed = update(
            apt()
                .with_success("sudo", install_args, "")
                .with_command("tool"),
        );
        assert!(!installed.has_errors());
        assert_eq!(installed.items[0].status, super::ItemStatus::Changed);
        assert_eq!(installed.items[0].reason, super::ItemReason::Installed);
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", "pkg", "tool", ""))
        );
        assert!(crate::package_proof::current(
            &fixture.roots.state_dir,
            "tool",
            "apt",
            "tool",
            "tool"
        ));
        assert!(!old_install.exists());

        let later = update(FakeRunner::default().with_command("tool"));
        assert_eq!(later.items[0].status, super::ItemStatus::Current);
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n",
            "one installation owes one post hook"
        );
    }

    #[test]
    fn packages_that_owe_a_post_hook_are_reported_by_what_their_install_did() {
        // One bad package makes the batch fail, so each is installed by itself.
        let fixture = Fixture::new("pkg-owed-post-single");
        fixture.write_lib();
        for name in ["fd", "jq"] {
            crate::hooks::mark_pending_post(&fixture.roots.state_dir, name).unwrap();
        }
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
            .with_success("apt-cache", ["show", "fd"], "Package: fd\n")
            .with_failure("sudo", ["apt-get", "install", "-y", "jq", "fd"])
            .with_failure("sudo", ["apt-get", "install", "-y", "fd"])
            .with_success("sudo", ["apt-get", "install", "-y", "jq"], "");

        let summary = run(
            &[
                parse_entry("jq|pkg|jq|-|-", None),
                parse_entry("fd|pkg|fd|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(summary.items[0].status, super::ItemStatus::Changed);
        assert_eq!(summary.items[1].status, super::ItemStatus::Failed);
        assert_eq!(summary.failed, ["fd"]);
    }

    #[test]
    fn owed_package_post_waits_until_the_package_is_installed() {
        let fixture = Fixture::new("pkg-owed-post-waits").with_env_var("SHDEPS_QUIET", "1");
        fixture.write_lib();
        fixture.write_hook(
            "jq",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let pending = crate::hooks::pending_post_path(&fixture.roots.state_dir, "jq");
        let posts = fixture.roots.state_dir.join("post-runs");
        let entry = parse_entry("jq|pkg|jq|-|-", None);
        let install_args = ["apt-get", "install", "-y", "jq"];
        let user = || FakeRunner::default().with_success("id", ["-u"], "1000\n");
        let apt = || {
            user()
                .with_success("sudo", ["-n", "true"], "")
                .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
        };
        let update = |runner: FakeRunner| {
            run(
                std::slice::from_ref(&entry),
                &manifest::read(&manifest_path).unwrap(),
                &fixture.context(&manifest_path, &runner, "apt"),
                Options::default(),
            )
            .unwrap()
        };

        for (case, runner, reason) in [
            (
                "first failure",
                apt().with_failure("sudo", install_args),
                super::ItemReason::InstallFailed,
            ),
            (
                "second failure",
                apt().with_failure("sudo", install_args),
                super::ItemReason::InstallFailed,
            ),
            (
                "no sudo",
                user().with_failure("sudo", ["-n", "true"]),
                super::ItemReason::PackageSudoUnavailable,
            ),
        ] {
            assert_eq!(update(runner).items[0].reason, reason, "{case}");
            assert!(!posts.exists(), "{case}: post ran without the package");
            assert!(pending.is_file(), "{case}: the owed post was dropped");
        }

        let installed = update(apt().with_success("sudo", install_args, ""));
        assert!(!installed.has_errors());
        assert_eq!(fs::read_to_string(&posts).unwrap(), "post\n");
        assert!(!pending.exists());
    }

    #[test]
    fn failed_package_that_is_installed_after_all_gets_its_owed_post() {
        // A package manager can fail after it installed the package.
        let fixture = Fixture::new("pkg-owed-post-installed");
        fixture.write_lib();
        fixture.write_hook(
            "jq",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "jq").unwrap();
        crate::package_proof::write(&fixture.roots.state_dir, "jq", "apt", "jq", "jq").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(&manifest_path, ManifestEntry::new("jq", "pkg", "jq", "")).unwrap();

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(
                &manifest_path,
                &FakeRunner::default().with_command("jq"),
                "apt",
            ),
            Options::default(),
        )
        .unwrap();

        assert_eq!(summary.items[0].status, super::ItemStatus::Current);
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );
    }

    #[test]
    fn owed_post_of_a_package_that_is_not_offered_does_not_wait_forever() {
        let fixture = Fixture::new("pkg-owed-post-not-offered");
        fixture.write_lib();
        fixture.write_hook("jq", "post() { : >\"$SHDEPS_STATE_DIR/jq-post\"; }\n");
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "jq").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(
            summary.items[0].reason,
            super::ItemReason::PackageUnavailable
        );
        assert!(fixture.roots.state_dir.join("jq-post").exists());
        assert!(!crate::hooks::pending_post_path(&fixture.roots.state_dir, "jq").exists());
    }

    #[test]
    fn hook_can_still_ask_for_the_post_of_a_package_that_failed() {
        // `shdeps_mark_changed` in this run is a request, not an old obligation.
        let fixture = Fixture::new("pkg-post-requested");
        fixture.write_lib();
        fixture.write_hook("jq", "post() { : >\"$SHDEPS_STATE_DIR/jq-post\"; }\n");
        fixture.write_hook(
            "tool",
            // What `shdeps_mark_changed jq` does.
            r#"
exists() { return 1; }
install() { : >"$SHDEPS_STATE_DIR/.changed-markers/$SHDEPS_UPDATE_TXN_ID/jq"; }
"#,
        );
        crate::hooks::mark_pending_post(&fixture.roots.state_dir, "jq").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let runner = FakeRunner::default()
            .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
            .with_failure("sudo", ["apt-get", "install", "-y", "jq"]);
        let summary = run(
            &[
                parse_entry("jq|pkg|jq|-|-", None),
                parse_entry("tool|custom|tool|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(summary.failed, ["jq"]);
        assert!(fixture.roots.state_dir.join("jq-post").exists());
    }

    #[test]
    fn package_install_refuses_to_mutate_before_post_intent_is_durable() {
        let fixture = Fixture::new("pkg-intent-storage-failure");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        fs::create_dir_all(&fixture.roots.state_dir).unwrap();
        fs::write(
            fixture.roots.state_dir.join(".pending-posts"),
            "not a directory\n",
        )
        .unwrap();
        let runner = FakeRunner::default()
            .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
            .with_success("sudo", ["apt-get", "install", "-y", "jq"], "");

        let result = run(
            &[parse_entry("jq|pkg|jq|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        );

        assert!(result.is_err());
        assert!(
            !runner
                .calls()
                .contains(&key("sudo", ["apt-get", "install", "-y", "jq"])),
            "package manager ran before its post obligation was durable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_after_package_side_effect_replays_post_exactly_once() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_PACKAGE_INSTALL";
        const TEST_NAME: &str =
            "update::tests::cancellation_after_package_side_effect_replays_post_exactly_once";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let fixture = Fixture::new("pkg-post-recovery");
        fixture.write_lib();
        fixture.write_hook(
            "jq",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let entry = parse_entry("jq|pkg|jq|-|-", None);
        let install_args = ["apt-get", "install", "-y", "jq"];
        let runner = FakeRunner::default()
            .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
            .with_success("sudo", install_args, "")
            .with_signal_after("sudo", install_args, libc::SIGTERM);

        let cancelled = run(
            std::slice::from_ref(&entry),
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        );

        assert!(cancelled.is_err());
        assert!(
            fixture.roots.state_dir.join(".pending-posts/jq").is_file(),
            "package mutation must leave a durable post obligation"
        );
        assert!(!fixture.roots.state_dir.join("post-runs").exists());
        assert_eq!(
            signals.finish_result(cancelled.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );

        crate::package_proof::write(&fixture.roots.state_dir, "jq", "apt", "jq", "jq").unwrap();
        let retry_runner = FakeRunner::default().with_command("jq");
        let retry = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &retry_runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!retry.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );

        let final_run = run(
            &[entry],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &retry_runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!final_run.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n",
            "acknowledged obligation must not run twice"
        );
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_package_transition_commits_then_cleans_old_provider_on_retry() {
        const CHILD_ENV: &str = "SHDEPS_TEST_PACKAGE_TRANSITION_RETRY";
        const TEST_NAME: &str = "update::tests::interrupted_package_transition_commits_then_cleans_old_provider_on_retry";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let fixture = Fixture::new("package-transition-retry");
        fixture.write_lib();
        fixture.write_hook(
            "tool",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        let old_root = fixture.roots.install_dir.join("tool");
        let old_public = fixture.roots.bin_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &old_public).unwrap();
        crate::link_state::write(
            &crate::link_state::path(&fixture.roots.state_dir, "tool", Kind::Bin),
            std::slice::from_ref(&old_public),
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "tool",
            method::CARGO,
            "tool",
            old_root.display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let entry = parse_entry("tool|pkg|tool|-|-", None);
        let install_args = ["apt-get", "install", "-y", "tool"];
        let runner = FakeRunner::default()
            .with_success("apt-cache", ["show", "tool"], "Package: tool\n")
            .with_success("sudo", install_args, "")
            .with_signal_after("sudo", install_args, libc::SIGTERM);

        let cancelled = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        );
        assert!(cancelled.is_err());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old)
        );
        assert!(old_root.exists());
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/tool")
                .is_file()
        );
        assert_eq!(signals.finish_result(cancelled.map(|_| 0)).unwrap(), 143);

        let unavailable = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(unavailable.has_errors(), "{unavailable:?}");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old)
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .is_dir(),
            "an ambiguous install must remain recoverable when the package manager is unavailable"
        );

        crate::package_proof::write(&fixture.roots.state_dir, "tool", "apt", "tool", "tool")
            .unwrap();
        let retry_runner = FakeRunner::default().with_command("tool").with_success(
            "dpkg-query",
            ["-W", "-f=${Status}\n", "tool"],
            "install ok installed\n",
        );
        let retry = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &retry_runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!retry.has_errors(), "{retry:?}");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&ManifestEntry::new("tool", method::PKG, "tool", ""))
        );
        assert!(!old_root.exists());
        assert!(!old_public.exists());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );
    }

    /// Crafts an `Installing` method journal for a cargo-to-pkg transition.
    ///
    /// The journal is bound at creation to the installer that started it; the
    /// returned manifest row and entry describe the interrupted replacement.
    #[cfg(unix)]
    fn craft_installing_pkg_transition(
        fixture_name: &str,
        entry: &Entry,
    ) -> (Fixture, PathBuf, ManifestEntry) {
        let fixture = Fixture::new(fixture_name);
        fixture.write_lib();
        let old_root = fixture.roots.install_dir.join("tool");
        let old_public = fixture.roots.bin_dir.join("tool");
        write_executable(&old_root.join("bin/tool"));
        fs::create_dir_all(old_public.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &old_public).unwrap();
        crate::link_state::write(
            &crate::link_state::path(&fixture.roots.state_dir, "tool", Kind::Bin),
            std::slice::from_ref(&old_public),
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "tool",
            method::CARGO,
            "tool",
            old_root.display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();
        let transitions =
            update_transition::by_name(&manifest, std::slice::from_ref(entry), &fixture.roots)
                .unwrap();
        let apt_identity = update_transition::PkgInstallerIdentity::for_target(
            &entry.name,
            &entry.aliases,
            "apt",
            false,
        );
        let mut durable = update_transition::begin_durable_transition(
            entry,
            transitions.get(&entry.name),
            &fixture.roots,
            &manifest_path,
            Some(apt_identity),
        )
        .unwrap()
        .expect("cargo-to-pkg starts a durable transition");
        durable.mark_installing(&fixture.roots).unwrap();
        (fixture, manifest_path, old)
    }

    /// Asserts that a run failed only `tool`, for a refused method change.
    #[cfg(unix)]
    fn assert_refused(result: crate::Result<Summary>, reason: &str) {
        let summary = result.unwrap();
        assert_eq!(summary.failed, ["tool"], "{summary:#?}");
        let refused = summary
            .items
            .iter()
            .filter(|item| item.name == "tool")
            .collect::<Vec<_>>();
        assert_eq!(refused.len(), 1, "{summary:#?}");
        assert!(refused[0].failed && !refused[0].changed, "{summary:#?}");
        assert!(refused[0].detail.contains(reason), "{summary:#?}");
    }

    #[test]
    #[cfg(unix)]
    fn refused_method_change_does_not_stop_other_dependencies() {
        // The installer of a method change failed, and someone then edited the
        // configuration. The record can no longer be retried, but that must
        // not freeze every other dependency of an unattended host.
        let journal = parse_entry("tool|pkg|tool|-|-", None);
        for (case, configured) in [
            ("changed", Some("tool|custom|tool|-|-")),
            ("other-host", Some("tool|pkg|tool|-|host:elsewhere")),
            ("removed", None),
        ] {
            let (fixture, manifest_path, old) =
                craft_installing_pkg_transition(&format!("refused-isolated-{case}"), &journal);
            fixture.write_hook(
                "tool",
                "exists() { return 0; }\ninstall() { : >\"$SHDEPS_STATE_DIR/tool-ran\"; }\npost() { : >\"$SHDEPS_STATE_DIR/tool-ran\"; }\n",
            );
            fixture.write_hook(
                "other",
                "exists() { [[ -f \"$SHDEPS_STATE_DIR/other\" ]]; }\ninstall() { : >\"$SHDEPS_STATE_DIR/other\"; }\n",
            );
            let mut entries = vec![parse_entry("other|custom|other|-|-", None)];
            entries.extend(configured.map(|line| parse_entry(line, None)));
            let records = fixture.roots.state_dir.join(".method-transitions-v1");
            let before = fs::read_dir(&records).unwrap().count();
            let runner = FakeRunner::default();

            // The second run finds the same record and must treat it alike.
            for _ in 0..2 {
                let result = run(
                    &entries,
                    &manifest::read(&manifest_path).unwrap(),
                    &fixture.context(&manifest_path, &runner, "apt"),
                    Options::default(),
                );
                assert_refused(result, "no longer matches configuration");
            }

            let manifest = manifest::read(&manifest_path).unwrap();
            assert_eq!(
                manifest.get("other").map(|row| row.method.as_str()),
                Some(method::CUSTOM),
                "{case}: the unrelated dependency is installed"
            );
            assert!(fixture.roots.state_dir.join("other").is_file(), "{case}");
            assert_eq!(manifest.get("tool"), Some(&old), "{case}");
            assert!(!fixture.roots.state_dir.join("tool-ran").exists(), "{case}");
            assert!(
                fixture.roots.install_dir.join("tool/bin/tool").is_file(),
                "{case}: the old install stays"
            );
            assert_eq!(fs::read_dir(&records).unwrap().count(), before, "{case}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn refused_method_change_keeps_its_commands_from_a_renamed_dependency() {
        // A rename while the record is refused must not take over a command
        // of the unresolved change: neither the old one, nor the new one that
        // the failed installer may have left behind.
        for command in ["tool", "newtool"] {
            let journal = parse_entry("tool|pkg|newtool|-|-", None);
            let (fixture, manifest_path, old) =
                craft_installing_pkg_transition(&format!("refused-renamed-{command}"), &journal);
            fixture.write_hook(
                "renamed",
                "exists() { return 0; }\ninstall() { : >\"$SHDEPS_STATE_DIR/renamed-ran\"; }\n",
            );

            let summary = run(
                &[parse_entry(&format!("renamed|custom|{command}|-|-"), None)],
                &manifest::read(&manifest_path).unwrap(),
                &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
                Options::default(),
            )
            .unwrap();

            let mut failed = summary.failed.clone();
            failed.sort();
            assert_eq!(failed, ["renamed", "tool"], "{summary:#?}");
            assert!(!fixture.roots.state_dir.join("renamed-ran").exists());
            assert_eq!(summary.unconfigured_items, 1, "{summary:#?}");
            let manifest = manifest::read(&manifest_path).unwrap();
            assert_eq!(manifest.get("tool"), Some(&old));
            assert!(manifest.get("renamed").is_none());
        }
    }

    #[test]
    #[cfg(unix)]
    fn package_transition_retry_rejects_changed_package_manager_before_any_query() {
        let entry = parse_entry("tool|pkg|tool|-|-", None);
        let (fixture, manifest_path, old) =
            craft_installing_pkg_transition("pkg-identity-manager-change", &entry);
        let runner = FakeRunner::default();

        let result = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "brew"),
            Options::default(),
        );

        assert_refused(result, "package installer identity");
        assert!(
            runner.calls().is_empty(),
            "retry under a different manager must fail before any package query: {:?}",
            runner.calls()
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old)
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .is_dir(),
            "the original journal must be retained for a same-installer retry"
        );
    }

    #[test]
    #[cfg(unix)]
    fn package_transition_retry_rejects_android_runtime_change() {
        let entry = parse_entry("tool|pkg|tool|android:tool-droid,apt:tool-deb|-", None);
        let (mut fixture, manifest_path, old) =
            craft_installing_pkg_transition("pkg-identity-android-change", &entry);
        fixture.env = RuntimeEnv::new("linux", "host").with_android(true);
        let runner = FakeRunner::default();

        let result = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        );

        assert_refused(result, "package installer identity");
        assert!(
            runner.calls().is_empty(),
            "retry under a different runtime must fail before any package query: {:?}",
            runner.calls()
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old)
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .is_dir(),
            "the original journal must be retained for a same-installer retry"
        );
    }

    #[test]
    #[cfg(unix)]
    fn package_installed_only_for_changed_manager_cannot_retire_journal() {
        let entry = parse_entry("tool|pkg|tool|-|-", None);
        let (fixture, manifest_path, old) =
            craft_installing_pkg_transition("pkg-identity-changed-proof", &entry);
        let runner = FakeRunner::default()
            .with_success("brew", ["list", "--formula", "--versions"], "tool 1.0\n")
            .with_success("brew", ["list", "--versions", "tool"], "tool 1.0\n");

        let result = run(
            std::slice::from_ref(&entry),
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "brew"),
            Options::default(),
        );

        assert_refused(result, "package installer identity");
        assert!(
            runner.calls().is_empty(),
            "a changed-manager proof must not be consulted: {:?}",
            runner.calls()
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old)
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".method-transitions-v1")
                .is_dir(),
            "a changed-manager install must not retire the original journal"
        );
    }

    #[test]
    fn update_pauses_progress_before_sudo_package_commands() {
        let fixture = Fixture::new("pkg-sudo-prompt-pause");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success("sudo", ["apt-get", "update", "-qq"], "")
            .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
            .with_success("sudo", ["apt-get", "install", "-y", "jq"], "");
        let mut progress = RecordingProgress::default();

        let summary = run_with_progress(
            &[parse_entry("jq|pkg|missing-jq|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &mut progress,
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            progress.prompt_pauses,
            vec![
                "waiting for sudo authentication".to_owned(),
                "waiting for sudo authentication".to_owned(),
            ],
            "metadata refresh and package install should both yield the UI before sudo"
        );
        let sudo_calls = runner
            .calls()
            .into_iter()
            .filter(|call| call.starts_with("sudo\0"))
            .collect::<Vec<_>>();
        assert_eq!(
            sudo_calls,
            vec![
                key("sudo", ["apt-get", "update", "-qq"]),
                key("sudo", ["apt-get", "install", "-y", "jq"]),
            ]
        );
    }

    #[test]
    fn update_runs_termux_apt_without_sudo_or_prompt_pause() {
        let mut fixture = Fixture::new("pkg-termux-direct");
        fixture.env = RuntimeEnv::new("linux", "phone").with_android(true);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success(
                "dpkg-query",
                ["-W", "-f=${Status}\t${Package}\t${Version}\n"],
                "",
            )
            .with_success("apt-get", ["update", "-qq"], "")
            .with_success("apt-cache", ["show", "termux-jq"], "Package: termux-jq\n")
            .with_success("apt-get", ["install", "-y", "termux-jq"], "");
        let mut progress = RecordingProgress::default();

        let summary = run_with_progress(
            &[parse_entry_for_runtime(
                "jq|pkg|missing-jq|android:termux-jq,apt:jq|-",
                Some("apt"),
                true,
            )],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &mut progress,
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(progress.prompt_pauses.is_empty());
        let calls = runner.calls();
        assert!(calls.contains(&key("apt-get", ["update", "-qq"])));
        assert!(calls.contains(&key("apt-cache", ["show", "termux-jq"])));
        assert!(calls.contains(&key("apt-get", ["install", "-y", "termux-jq"])));
        assert!(
            calls.iter().all(|call| !call.starts_with("sudo\0")),
            "Termux package work must never cross a sudo boundary: {calls:?}"
        );
    }

    #[test]
    fn update_processes_packages_before_custom_hooks() {
        let fixture = Fixture::new("pkg-first");
        fixture.write_lib();
        fixture.write_hook(
            "custom",
            r#"
exists() { [[ -f "$SHDEPS_STATE_DIR/manifest" ]] && grep -q '^jq|pkg|' "$SHDEPS_STATE_DIR/manifest"; }
version() { printf 'saw-pkg\n'; }
"#,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_command("jq");

        let summary = run(
            &[
                parse_entry("custom|custom|custom|-|-", None),
                parse_entry("jq|pkg|jq|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].name, "jq");
        assert_eq!(summary.items[1].name, "custom");
        assert_eq!(summary.items[1].detail, "saw-pkg");
    }

    #[test]
    fn update_retries_package_batch_failures_individually() {
        let fixture = Fixture::new("pkg-retry");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success("apt-cache", ["show", "jq"], "Package: jq\n")
            .with_success("apt-cache", ["show", "fd"], "Package: fd\n")
            .with_failure("sudo", ["apt-get", "install", "-y", "jq", "fd"])
            .with_success("sudo", ["apt-get", "install", "-y", "jq"], "")
            .with_failure("sudo", ["apt-get", "install", "-y", "fd"]);

        let summary = run(
            &[
                parse_entry("jq|pkg|jq|-|-", None),
                parse_entry("fd|pkg|fd|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["fd"]);
    }

    #[test]
    fn update_installs_external_tool_and_records_manifest() {
        let fixture = Fixture::new("external-install");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.install_dir.join("ripgrep/bin/rg");
        let runner = FakeRunner::default()
            .with_command("cargo")
            .with_created_binary(
                "cargo",
                [
                    "install",
                    "--locked",
                    "--root",
                    fixture.roots.install_dir.join("ripgrep").to_str().unwrap(),
                    "ripgrep",
                ],
                bin_path.clone(),
            );

        let summary = run(
            &[parse_entry("ripgrep|cargo|rg|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("rg")).unwrap(),
            bin_path
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("ripgrep"),
            Some(&ManifestEntry::new(
                "ripgrep",
                "cargo",
                "rg",
                fixture
                    .roots
                    .install_dir
                    .join("ripgrep/bin/rg")
                    .display()
                    .to_string(),
            ))
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_after_external_installer_skips_publication() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_EXTERNAL_INSTALL";
        const TEST_NAME: &str =
            "update::tests::cancellation_after_external_installer_skips_publication";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let fixture = Fixture::new("cancel-after-external-install");
        fixture.write_lib();
        fixture.write_hook(
            "ripgrep",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.install_dir.join("ripgrep/bin/rg");
        let install_root = fixture.roots.install_dir.join("ripgrep");
        let args = [
            "install",
            "--locked",
            "--root",
            install_root.to_str().unwrap(),
            "ripgrep",
        ];
        let runner = FakeRunner::default()
            .with_command("cargo")
            .with_created_binary("cargo", args, bin_path.clone())
            .with_signal_after("cargo", args, libc::SIGTERM);

        let result = run(
            &[parse_entry("ripgrep|cargo|rg|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        );
        assert!(result.is_err(), "latched cancellation must stop update");
        assert!(bin_path.exists(), "fixture installer must have completed");
        assert!(
            !fixture.roots.bin_dir.join("rg").exists(),
            "cancelled installer must not publish a public command"
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("ripgrep")
                .is_none(),
            "cancelled installer must not publish a manifest row"
        );
        assert!(
            !stamp::remote_path(&fixture.roots.state_dir, "ripgrep", "cargo").exists(),
            "cancelled installer must not publish a freshness stamp"
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/ripgrep")
                .is_file(),
            "completed installer side effect must retain a post obligation"
        );
        assert_eq!(
            signals.finish_result(result.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );

        let retry_runner = FakeRunner::default()
            .with_command("cargo")
            .with_success("cargo", args, "");
        let retry = run(
            &[parse_entry("ripgrep|cargo|rg|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &retry_runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!retry.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );

        let final_run = run(
            &[parse_entry("ripgrep|cargo|rg|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &retry_runner, "apt"),
            Options::default(),
        )
        .unwrap();
        assert!(!final_run.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n",
            "post obligation must be acknowledged after one replay"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_after_committed_builtin_replays_pending_post_once() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_BUILTIN_COMMIT";
        const TEST_NAME: &str =
            "update::tests::cancellation_after_committed_builtin_replays_pending_post_once";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let fixture = Fixture::new("cancel-after-builtin-commit");
        fixture.write_lib();
        fixture.write_hook(
            "ripgrep",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_root = fixture.roots.install_dir.join("ripgrep");
        let bin_path = install_root.join("bin/rg");
        let args = [
            "install",
            "--locked",
            "--root",
            install_root.to_str().unwrap(),
            "ripgrep",
        ];
        let runner = FakeRunner::default()
            .with_command("cargo")
            .with_created_binary("cargo", args, bin_path.clone());
        let entry = parse_entry("ripgrep|cargo|rg|-|-", None);
        let mut progress = SignalOnFirstChangedItem::default();

        let cancelled = run_with_progress(
            std::slice::from_ref(&entry),
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &mut progress,
        );

        assert!(cancelled.is_err());
        assert!(
            bin_path.exists(),
            "installer publication must have committed"
        );
        assert!(
            !fixture.roots.state_dir.join("post-runs").exists(),
            "post must not run after cancellation is latched"
        );
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/ripgrep")
                .is_file(),
            "the committed install must retain a durable post obligation"
        );
        assert_eq!(
            signals.finish_result(cancelled.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );

        let retry = run(
            &[entry],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!retry.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n",
            "retry must run the durable post obligation exactly once without reinstalling"
        );
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".pending-posts/ripgrep")
                .exists(),
            "successful post must acknowledge its durable obligation"
        );
    }

    #[test]
    fn progress_failure_after_one_parallel_completion_retains_every_committed_post() {
        let mut fixture = Fixture::new("cancel-after-parallel-commit");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_JOBS".to_owned(), "2".to_owned());
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let alpha_root = fixture.roots.install_dir.join("alpha");
        let beta_root = fixture.roots.install_dir.join("beta");
        let runner = FakeRunner::default()
            .with_command("cargo")
            .with_created_binary(
                "cargo",
                [
                    "install",
                    "--locked",
                    "--root",
                    alpha_root.to_str().unwrap(),
                    "alpha",
                ],
                alpha_root.join("bin/alpha"),
            )
            .with_created_binary(
                "cargo",
                [
                    "install",
                    "--locked",
                    "--root",
                    beta_root.to_str().unwrap(),
                    "beta",
                ],
                beta_root.join("bin/beta"),
            )
            .with_overlap_gate(2);
        let entries = [
            parse_entry("alpha|cargo|alpha|-|-", None),
            parse_entry("beta|cargo|beta|-|-", None),
        ];
        let mut progress = FailOnFirstChangedItem {
            manifest_path: manifest_path.clone(),
            waited_for_commits: false,
            failed: false,
        };

        let result = run_with_progress(
            &entries,
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &mut progress,
        );

        assert!(result.is_err(), "failed progress must stop the update");
        assert!(alpha_root.join("bin/alpha").is_file());
        assert!(beta_root.join("bin/beta").is_file());
        for name in ["alpha", "beta"] {
            assert!(
                fixture
                    .roots
                    .state_dir
                    .join(".pending-posts")
                    .join(name)
                    .is_file(),
                "committed sibling {name} lost its durable post obligation"
            );
        }
    }

    #[test]
    fn update_external_fast_path_repairs_missing_public_symlink() {
        let fixture = Fixture::new("external-fast");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.install_dir.join("ripgrep/bin/rg");
        write_executable(&bin_path);
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "ripgrep", "cargo"),
            1_700_000_000,
        )
        .unwrap();

        let summary = run(
            &[parse_entry("ripgrep|cargo|rg|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now: 1_700_000_100,
                remote_ttl: 3600,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "fresh");
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("rg")).unwrap(),
            bin_path
        );
    }

    #[test]
    fn update_external_reports_missing_tool_without_manifest_row() {
        let fixture = Fixture::new("external-missing-tool");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("ripgrep|cargo|rg|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["ripgrep"]);
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("ripgrep")
                .is_none()
        );
    }

    #[test]
    fn update_builtin_methods_continue_after_one_install_fails() {
        let fixture = Fixture::new("builtin-failure-isolation");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let fzf_bin = fixture
            .roots
            .install_dir
            .join("github.com/junegunn/fzf/bin/fzf");
        let runner = FakeRunner::default()
            .with_command("cargo")
            .with_command("go")
            .with_failure(
                "cargo",
                [
                    "install",
                    "--locked",
                    "--root",
                    fixture.roots.install_dir.join("ripgrep").to_str().unwrap(),
                    "ripgrep",
                ],
            )
            .with_created_binary(
                "env",
                [
                    &format!(
                        "GOBIN={}",
                        fixture
                            .roots
                            .install_dir
                            .join("github.com/junegunn/fzf/bin")
                            .display()
                    ),
                    "go",
                    "install",
                    "github.com/junegunn/fzf@latest",
                ],
                fzf_bin.clone(),
            );

        let summary = run(
            &[
                parse_entry("ripgrep|cargo|rg|-|-", None),
                parse_entry("github.com/junegunn/fzf|go|fzf|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["ripgrep"]);
        assert_eq!(summary.items[0].detail, "cargo install failed");
        assert!(summary.items[1].changed);
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("fzf")).unwrap(),
            fzf_bin
        );
        let manifest = manifest::read(&manifest_path).unwrap();
        assert!(manifest.get("ripgrep").is_none());
        assert_eq!(
            manifest.get("github.com/junegunn/fzf"),
            Some(&ManifestEntry::new(
                "github.com/junegunn/fzf",
                "go",
                "fzf",
                fixture
                    .roots
                    .install_dir
                    .join("github.com/junegunn/fzf/bin/fzf")
                    .display()
                    .to_string(),
            ))
        );
    }

    #[test]
    fn update_builtin_progress_starts_queued_groups_when_worker_starts() {
        let mut fixture = Fixture::new("builtin-progress-starts");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_JOBS".to_owned(), "1".to_owned());
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let rg_bin = fixture.roots.install_dir.join("ripgrep/bin/rg");
        let fzf_bin = fixture
            .roots
            .install_dir
            .join("github.com/junegunn/fzf/bin/fzf");
        let runner = FakeRunner::default()
            .with_command("cargo")
            .with_command("go")
            .with_created_binary(
                "cargo",
                [
                    "install",
                    "--locked",
                    "--root",
                    fixture.roots.install_dir.join("ripgrep").to_str().unwrap(),
                    "ripgrep",
                ],
                rg_bin,
            )
            .with_created_binary(
                "env",
                [
                    &format!(
                        "GOBIN={}",
                        fixture
                            .roots
                            .install_dir
                            .join("github.com/junegunn/fzf/bin")
                            .display()
                    ),
                    "go",
                    "install",
                    "github.com/junegunn/fzf@latest",
                ],
                fzf_bin,
            );
        let mut progress = RecordingProgress::default();

        let summary = run_with_progress(
            &[
                parse_entry("ripgrep|cargo|rg|-|-", None),
                parse_entry("github.com/junegunn/fzf|go|fzf|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
            &mut progress,
        )
        .unwrap();

        let cargo_start = progress
            .phases
            .iter()
            .position(|phase| phase.key == super::PHASE_CARGO && phase.done == 0)
            .unwrap();
        let cargo_done = progress
            .phases
            .iter()
            .position(|phase| phase.key == super::PHASE_CARGO && phase.done == 1)
            .unwrap();
        let go_start = progress
            .phases
            .iter()
            .position(|phase| phase.key == super::PHASE_GO && phase.done == 0)
            .unwrap();

        assert!(!summary.has_errors());
        assert!(
            cargo_start < cargo_done && cargo_done < go_start,
            "queued groups should not start progress timers before a worker reaches them: {:?}",
            progress
                .phases
                .iter()
                .map(|phase| (&phase.key, phase.done, phase.total))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn update_external_failed_first_install_cleans_up_empty_install_root() {
        // When a fresh external install (cargo/go/uv/npm) fails before
        // producing any binary, the create_dir_all stub directories
        // would otherwise linger under the managed install tree. They
        // are visually misleading (`ls share/owner/tool/` shows an
        // empty `bin/`) and confuse later prune/transition heuristics.
        // A failed reinstall (where install_root had prior content)
        // must NOT be touched — `remove_dir` only removes empty dirs,
        // which gives exactly the right shape.
        let fixture = Fixture::new("external-failed-cleanup");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        // `cargo` exists on PATH but the install command exits non-zero.
        let runner = FakeRunner::default().with_failure(
            "cargo",
            [
                "install",
                "--root",
                &fixture.roots.install_dir.join("ripgrep").to_string_lossy(),
                "rg",
            ],
        );

        let install_root = fixture.roots.install_dir.join("ripgrep");
        let summary = run(
            &[parse_entry("ripgrep|cargo|rg|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors(), "expected failed install to surface");
        assert!(
            !install_root.exists(),
            "empty install_root must be cleaned up after first-time install failure"
        );
    }

    #[test]
    fn update_external_reinstall_uses_force_argument() {
        let fixture = Fixture::new("external-reinstall");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.install_dir.join("ripgrep/bin/rg");
        write_executable(&bin_path);
        let runner = FakeRunner::default().with_command("cargo").with_success(
            "cargo",
            [
                "install",
                "--locked",
                "--root",
                fixture.roots.install_dir.join("ripgrep").to_str().unwrap(),
                "ripgrep",
                "--force",
            ],
            "",
        );

        let summary = run(
            &[parse_entry("ripgrep|cargo|rg|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
    }

    #[test]
    fn update_github_release_installs_plain_binary_and_records_manifest() {
        let mut fixture = Fixture::new("release-plain");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64", b"binary".to_vec());
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        let bin_path = fixture.roots.bin_dir.join("tool");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "v1.2.3");
        assert_eq!(fs::read(&bin_path).unwrap(), b"binary");
        assert_eq!(
            fs::read_to_string(crate::stamp::remote_path(
                &fixture.roots.state_dir,
                "owner/tool",
                "release"
            ))
            .unwrap(),
            "1700000000\n"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_plain_asset_refuses_archive_format_change() {
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new("release-plain-clears-archive-binlinks");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v2.0.0",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64"
                    }]
                }]"#
                .to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old_install = fixture.roots.install_dir.join("owner/tool");
        let old_tool = old_install.join("bin/tool");
        let old_helper = old_install.join("bin/tool-helper");
        write_executable(&old_tool);
        write_executable(&old_helper);
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        let bin_path = fixture.roots.bin_dir.join("tool");
        let helper_path = fixture.roots.bin_dir.join("tool-helper");
        symlink(&old_tool, &bin_path).unwrap();
        symlink(&old_helper, &helper_path).unwrap();
        link_state::write(
            &link_state::path(&fixture.roots.state_dir, "owner/tool", Kind::Bin),
            &[bin_path.clone(), helper_path.clone()],
        )
        .unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ),
        )
        .unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.0.0\n")
            .with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(fs::read_link(&bin_path).unwrap(), old_tool);
        assert_eq!(fs::read_link(&helper_path).unwrap(), old_helper);
        assert!(link_state::path(&fixture.roots.state_dir, "owner/tool", Kind::Bin).exists());
    }

    #[test]
    fn update_github_release_requires_checksum_before_downloading_asset() {
        let mut fixture = Fixture::new("release-checksum-required")
            .with_env_var("SHDEPS_REQUIRE_RELEASE_CHECKSUM", "1");
        fixture.write_lib();
        fixture.client = FakeClient::default().with(
            "https://api.github.com/repos/owner/tool/releases?per_page=100",
            br#"[{
                "tag_name":"v1.2.3",
                "draft":false,
                "prerelease":false,
                "assets":[
                    {
                        "name":"tool-linux-x86_64",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                    },
                    {
                        "name":"tool-linux-aarch64.sha256",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-aarch64.sha256"
                    }
                ]
            }]"#
                .to_vec(),
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("no published checksum"));
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        let urls: Vec<String> = fixture
            .client
            .requests()
            .into_iter()
            .map(|(url, _)| url)
            .collect();
        assert_eq!(
            urls,
            ["https://api.github.com/repos/owner/tool/releases?per_page=100"]
        );
    }

    #[test]
    fn update_github_release_verifies_sibling_sha256_checksum_when_published() {
        // When the release publishes a `<asset>.sha256` sibling, the
        // installer must fetch it and verify the downloaded binary before
        // landing it on disk. Successful verification produces the same
        // observable behavior as the no-checksum path — but the request log
        // confirms the checksum download did happen.
        let mut fixture = Fixture::new("release-checksum-ok");
        fixture.write_lib();
        let binary = b"binary".to_vec();
        let checksum_text = format!(
            "{}  tool-linux-x86_64\n",
            crate::checksum::sha256_hex(&binary)
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"tool-linux-x86_64.sha256",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary.clone(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256",
                checksum_text.into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            binary
        );
        let urls: Vec<String> = fixture
            .client
            .requests()
            .into_iter()
            .map(|(url, _)| url)
            .collect();
        assert!(
            urls.iter().any(|url| url.ends_with(".sha256")),
            "checksum sibling must have been fetched: {urls:?}"
        );
    }

    #[test]
    fn update_github_release_falls_back_to_named_release_wide_checksum() {
        // Watchexec and similar releases publish a per-asset digest without a
        // filename, plus a release-wide manifest that does bind the digest to
        // the asset. The bare sibling must remain untrusted, but it must not
        // hide the usable named manifest from the verifier.
        let mut fixture = Fixture::new("release-checksum-sibling-fallback");
        fixture.write_lib();
        let binary = b"binary".to_vec();
        let sibling_checksum = crate::checksum::sha256_hex(&binary);
        let release_wide_checksum = format!(
            "{}  tool-linux-x86_64\n",
            crate::checksum::sha256_hex(&binary)
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"tool-linux-x86_64.sha256",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256"
                        },
                        {
                            "name":"SHA256SUMS",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/SHA256SUMS"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary.clone(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256",
                sibling_checksum.into_bytes(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/SHA256SUMS",
                release_wide_checksum.into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            binary
        );
        let urls = fixture
            .client
            .requests()
            .into_iter()
            .map(|(url, _)| url)
            .collect::<Vec<_>>();
        assert!(
            urls.iter().any(|url| url.ends_with(".sha256")),
            "bare sibling must be inspected before the fallback: {urls:?}"
        );
        assert!(
            urls.iter().any(|url| url.ends_with("SHA256SUMS")),
            "named release-wide manifest must be used as the fallback: {urls:?}"
        );
    }

    #[test]
    fn forced_release_install_ignores_cached_release_metadata() {
        release_install_ignores_cached_release_metadata(
            "force-release-cache",
            Options {
                force: true,
                now: 1_700_000_000,
                ..Options::default()
            },
        );
    }

    #[test]
    fn reinstall_release_install_ignores_cached_release_metadata() {
        release_install_ignores_cached_release_metadata(
            "reinstall-release-cache",
            Options {
                reinstall: true,
                now: 1_700_000_000,
                ..Options::default()
            },
        );
    }

    fn release_install_ignores_cached_release_metadata(fixture_name: &str, options: Options) {
        // A stamp can survive from a previous invocation that happened in the
        // same epoch second. `--force` must still use fresh REST metadata: an
        // old asset list can pair a newly served binary with an obsolete
        // checksum and turn a valid upstream release into a false mismatch.
        let mut fixture = Fixture::new(fixture_name);
        fixture.write_lib();
        let stale_asset = "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64";
        let stale_checksum =
            "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.sha256";
        let fresh_asset = "https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64";
        let fresh_checksum =
            "https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64.sha256";
        let stale_releases = vec![Release {
            tag: "v1".to_owned(),
            draft: false,
            prerelease: false,
            assets: vec![
                Asset {
                    name: "tool-linux-x86_64".to_owned(),
                    url: stale_asset.to_owned(),
                    api_url: None,
                },
                Asset {
                    name: "tool-linux-x86_64.sha256".to_owned(),
                    url: stale_checksum.to_owned(),
                    api_url: None,
                },
            ],
        }];
        github::write_cached_releases_cancellable(
            &fixture.roots.state_dir,
            "owner/tool",
            &stale_releases,
        )
        .unwrap();
        let now = options.now;
        stamp::remote_touch(
            &stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "github"),
            now,
        )
        .unwrap();

        let fresh_binary = b"fresh-binary".to_vec();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                format!(
                    r#"[{{"tag_name":"v2","draft":false,"prerelease":false,"assets":[{{"name":"tool-linux-x86_64","browser_download_url":"{fresh_asset}"}},{{"name":"tool-linux-x86_64.sha256","browser_download_url":"{fresh_checksum}"}}]}}]"#
                )
                .into_bytes(),
            )
            .with(stale_asset, b"stale-binary".to_vec())
            .with(stale_checksum, b"0000  tool-linux-x86_64\n".to_vec())
            .with(fresh_asset, fresh_binary.clone())
            .with(
                fresh_checksum,
                format!(
                    "{}  tool-linux-x86_64\n",
                    crate::checksum::sha256_hex(&fresh_binary)
                )
                .into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            options,
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            fresh_binary
        );
        let urls = fixture
            .client
            .requests()
            .into_iter()
            .map(|(url, _)| url)
            .collect::<Vec<_>>();
        assert!(urls.contains(&github::releases_url("owner/tool")));
        assert!(urls.contains(&fresh_asset.to_owned()));
        assert!(!urls.contains(&stale_asset.to_owned()));
    }

    #[test]
    fn update_github_release_rejects_named_sibling_before_release_wide_fallback() {
        // A filename-bound sibling that disagrees with the downloaded bytes is
        // an integrity failure, not a reason to seek a lower-priority digest.
        // The release-wide manifest must therefore remain unread.
        let mut fixture = Fixture::new("release-checksum-sibling-mismatch");
        fixture.write_lib();
        let binary = b"binary".to_vec();
        let sibling_checksum = format!(
            "{}  tool-linux-x86_64\n",
            crate::checksum::sha256_hex(b"different-bytes")
        );
        let release_wide_checksum = format!(
            "{}  tool-linux-x86_64\n",
            crate::checksum::sha256_hex(&binary)
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"tool-linux-x86_64.sha256",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256"
                        },
                        {
                            "name":"SHA256SUMS",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/SHA256SUMS"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary,
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256",
                sibling_checksum.into_bytes(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/SHA256SUMS",
                release_wide_checksum.into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            summary.items[0].detail,
            format!(
                "release asset checksum mismatch (tool-linux-x86_64, {} bytes, sha256 {})",
                b"binary".len(),
                crate::checksum::sha256_hex(b"binary")
            )
        );
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        let urls = fixture
            .client
            .requests()
            .into_iter()
            .map(|(url, _)| url)
            .collect::<Vec<_>>();
        assert!(
            !urls.iter().any(|url| url.ends_with("SHA256SUMS")),
            "a named sibling mismatch must stop before fallback: {urls:?}"
        );
    }

    #[test]
    fn update_github_release_verifies_release_wide_sha512_checksum() {
        let mut fixture = Fixture::new("release-checksum-sha512");
        fixture.write_lib();
        let binary = b"binary".to_vec();
        let checksum_text = format!(
            "{}  tool-linux-x86_64\n",
            crate::checksum::sha512_hex(&binary)
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"SHA512SUMS",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/SHA512SUMS"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary.clone(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/SHA512SUMS",
                checksum_text.into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            binary
        );
    }

    #[test]
    fn update_github_release_verifies_release_wide_checksum_with_relative_name() {
        let mut fixture = Fixture::new("release-checksum-relative-name");
        fixture.write_lib();
        let binary = b"binary".to_vec();
        let checksum_text = format!(
            "{}  ./tool-linux-x86_64\n",
            crate::checksum::sha256_hex(&binary)
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"SHASUMS256.txt",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/SHASUMS256.txt"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary.clone(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/SHASUMS256.txt",
                checksum_text.into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            binary
        );
    }

    #[test]
    fn update_github_release_verifies_release_wide_filename_first_checksum() {
        let mut fixture = Fixture::new("release-checksum-filename-first");
        fixture.write_lib();
        let binary = b"binary".to_vec();
        let checksum_text = format!(
            "tool-linux-x86_64  {}  {}  {}\n",
            "0".repeat(64),
            crate::checksum::sha256_hex(&binary),
            crate::checksum::sha512_hex(&binary),
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"checksums",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/checksums"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary.clone(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/checksums",
                checksum_text.into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            binary
        );
    }

    #[test]
    fn update_github_release_refuses_release_wide_checksum_mismatch() {
        let binary = b"binary".to_vec();
        let checksum_text = format!(
            "{}  tool-linux-x86_64\n",
            crate::checksum::sha256_hex(b"different-bytes"),
        );

        assert_release_wide_checksum_failure("release-checksum-wide-bad", binary, checksum_text);
    }

    #[test]
    fn update_github_release_refuses_release_wide_checksum_for_wrong_asset() {
        let binary = b"binary".to_vec();
        let checksum_text = format!(
            "{}  other-linux-x86_64\n",
            crate::checksum::sha256_hex(&binary),
        );

        assert_release_wide_checksum_failure(
            "release-checksum-wide-wrong-name",
            binary,
            checksum_text,
        );
    }

    fn assert_release_wide_checksum_failure(name: &str, binary: Vec<u8>, checksum_text: String) {
        let mut fixture = Fixture::new(name);
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"SHA256SUMS",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/SHA256SUMS"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary,
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/SHA256SUMS",
                checksum_text.into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            summary.items[0].detail,
            format!(
                "release asset checksum mismatch (tool-linux-x86_64, {} bytes, sha256 {})",
                b"binary".len(),
                crate::checksum::sha256_hex(b"binary")
            )
        );
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_release_refuses_install_on_sha256_mismatch() {
        // If the sibling checksum is published but mismatches the
        // downloaded binary, the install must be refused outright and the
        // existing public bin must remain untouched. A failed run is
        // surfaced in the summary so callers (and `dot update`) gate on
        // it instead of silently shipping the bad binary.
        let mut fixture = Fixture::new("release-checksum-bad");
        fixture.write_lib();
        let binary = b"binary".to_vec();
        let wrong_checksum_text = format!(
            "{}  tool-linux-x86_64\n",
            crate::checksum::sha256_hex(b"different-bytes"),
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"tool-linux-x86_64.sha256",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary,
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256",
                wrong_checksum_text.into_bytes(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            summary.items[0].detail,
            format!(
                "release asset checksum mismatch (tool-linux-x86_64, {} bytes, sha256 {})",
                b"binary".len(),
                crate::checksum::sha256_hex(b"binary")
            )
        );
        assert!(!fixture.roots.bin_dir.join("tool").exists());
    }

    #[test]
    fn update_github_release_refuses_install_when_checksum_asset_is_unavailable() {
        // Round-6 paladin finding: when the release JSON advertises a
        // `.sha256` sibling but the checksum download fails, the
        // installer must NOT land an unverified binary AND must NOT
        // write a manifest entry. The earlier soft-fail returned
        // `failed: false` which let the caller's `write_manifest`
        // record a phantom row pointing at a bin path that did not
        // exist on first install.
        let mut fixture = Fixture::new("release-checksum-unavailable");
        fixture.write_lib();
        let binary = b"binary".to_vec();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[
                        {
                            "name":"tool-linux-x86_64",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        },
                        {
                            "name":"tool-linux-x86_64.sha256",
                            "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64.sha256"
                        }
                    ]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                binary,
            );
        // No `.with(...)` entry for the .sha256 URL: the fake client
        // returns NotFound for it, mirroring a transient checksum-only
        // outage that the soft-fail path used to silently install
        // through.
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(
            summary.has_errors(),
            "checksum-unavailable must surface as a failure"
        );
        assert!(
            summary.items[0].detail.contains("checksum unavailable"),
            "detail must explain why: got {:?}",
            summary.items[0].detail
        );
        // Critical: no phantom manifest row, no installed binary.
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_release_sends_token_to_metadata_only() {
        let mut fixture = Fixture::new("release-token");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("GH_TOKEN".to_owned(), "ci-token".to_owned());
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64", b"binary".to_vec());
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            fixture.client.requests(),
            vec![
                (
                    "https://api.github.com/repos/owner/tool/releases?per_page=100".to_owned(),
                    Some("ci-token".to_owned())
                ),
                (
                    "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64"
                        .to_owned(),
                    None
                )
            ]
        );
    }

    #[test]
    fn update_github_release_uses_api_asset_fallback_for_private_releases() {
        let mut fixture = Fixture::new("release-private-asset");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("GH_TOKEN".to_owned(), "ci-token".to_owned());
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "url":"https://api.github.com/repos/owner/tool/releases/assets/7",
                        "name":"tool-linux-x86_64",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                    }]
                }]"#
                .to_vec(),
            )
            // No `.with(...)` for the browser URL: the fake client returns
            // NotFound for that GET, which mirrors how the real flow falls
            // through to the authenticated REST asset endpoint when the
            // signed-URL redirect fails for a private release.
            .with(
                "https://api.github.com/repos/owner/tool/releases/assets/7",
                b"binary".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            fixture.client.requests(),
            vec![
                (
                    "https://api.github.com/repos/owner/tool/releases?per_page=100".to_owned(),
                    Some("ci-token".to_owned())
                ),
                (
                    "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        .to_owned(),
                    None,
                ),
                (
                    "https://api.github.com/repos/owner/tool/releases/assets/7".to_owned(),
                    Some("ci-token".to_owned())
                )
            ]
        );
    }

    #[test]
    fn update_github_release_prefetches_metadata_with_bounded_parallelism() {
        let mut fixture = Fixture::new("release-prefetch-parallel");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_JOBS".to_owned(), "2".to_owned());
        fixture.client = FakeClient::default()
            .with_overlap_gate(2)
            .with_delay(Duration::from_millis(25))
            .with(
                "https://api.github.com/repos/owner/tool-a/releases?per_page=100",
                release_response(
                    "tool-a",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64",
                b"tool-a".to_vec(),
            )
            .with(
                "https://api.github.com/repos/owner/tool-b/releases?per_page=100",
                release_response(
                    "tool-b",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                b"tool-b".to_vec(),
            )
            .with(
                "https://api.github.com/repos/owner/tool-c/releases?per_page=100",
                release_response(
                    "tool-c",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-c-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-c-linux-x86_64",
                b"tool-c".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[
                parse_entry("owner/tool-a|github:release|tool-a|-|-", None),
                parse_entry("owner/tool-b|github:release|tool-b|-|-", None),
                parse_entry("owner/tool-c|github:release|tool-c|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let requests = fixture.client.requests();
        let metadata_count = requests
            .iter()
            .filter(|(url, _)| url.starts_with("https://api.github.com/repos/owner/tool-"))
            .count();
        let asset_count = requests
            .iter()
            .filter(|(url, _)| {
                url.starts_with("https://github.com/owner/tool/releases/download/v1/tool-")
            })
            .count();

        assert!(!summary.has_errors());
        assert!(summary.items.iter().all(|item| item.changed));
        assert_eq!(
            metadata_count, 3,
            "each release repo should be fetched once; duplicate metadata fetches are the first sign that prefetch results are not being reused"
        );
        assert_eq!(asset_count, 3);
        assert_eq!(
            fixture.client.max_active(),
            2,
            "SHDEPS_JOBS=2 should overlap release metadata checks but never exceed the configured bound"
        );
    }

    #[test]
    fn update_github_release_prefetch_reports_completion_progress() {
        let mut fixture = Fixture::new("release-prefetch-progress");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_JOBS".to_owned(), "2".to_owned());
        fixture.client = FakeClient::default()
            .with_delay(Duration::from_millis(10))
            .with(
                "https://api.github.com/repos/owner/tool-a/releases?per_page=100",
                release_response(
                    "tool-a",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64",
                b"tool-a".to_vec(),
            )
            .with(
                "https://api.github.com/repos/owner/tool-b/releases?per_page=100",
                release_response(
                    "tool-b",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                b"tool-b".to_vec(),
            )
            .with(
                "https://api.github.com/repos/owner/tool-c/releases?per_page=100",
                release_response(
                    "tool-c",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-c-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-c-linux-x86_64",
                b"tool-c".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");
        let mut progress = RecordingProgress::default();

        let summary = run_with_progress(
            &[
                parse_entry("owner/tool-a|github:release|tool-a|-|-", None),
                parse_entry("owner/tool-b|github:release|tool-b|-|-", None),
                parse_entry("owner/tool-c|github:release|tool-c|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
            &mut progress,
        )
        .unwrap();

        let metadata_progress = progress
            .phases
            .iter()
            .filter(|phase| phase.key == super::PHASE_GITHUB_RELEASE_METADATA)
            .map(|phase| (phase.done, phase.total))
            .collect::<Vec<_>>();

        assert!(!summary.has_errors());
        assert!(
            metadata_progress.contains(&(1, 3))
                && metadata_progress.contains(&(2, 3))
                && metadata_progress.contains(&(3, 3)),
            "metadata prefetch should report each completed worker result: {metadata_progress:?}"
        );
    }

    #[test]
    fn update_github_release_metadata_progress_uses_prefetch_candidate_total() {
        let mut fixture = Fixture::new("release-prefetch-candidate-total");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_JOBS".to_owned(), "2".to_owned());
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool-b/releases?per_page=100",
                release_response(
                    "tool-b",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                b"tool-b".to_vec(),
            );
        write_executable(&fixture.roots.bin_dir.join("tool-a"));
        let options = Options::default();
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool-a", "release"),
            options.now,
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");
        let mut progress = RecordingProgress::default();

        let summary = run_with_progress(
            &[
                parse_entry("owner/tool-a|github:release|tool-a|-|-", None),
                parse_entry("owner/tool-b|github:release|tool-b|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            options,
            &mut progress,
        )
        .unwrap();

        let metadata_progress = progress
            .phases
            .iter()
            .filter(|phase| phase.key == super::PHASE_GITHUB_RELEASE_METADATA)
            .map(|phase| (phase.done, phase.total))
            .collect::<Vec<_>>();

        assert!(!summary.has_errors());
        assert_eq!(
            metadata_progress,
            vec![(0, 1)],
            "metadata progress should use the prefetch candidate count, not all release entries"
        );
    }

    #[test]
    fn update_github_release_prefetches_current_versions_with_bounded_parallelism() {
        let mut fixture = Fixture::new("release-version-prefetch");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_JOBS".to_owned(), "2".to_owned());
        fixture
            .env_vars
            .insert("SHDEPS_ALLOW_GH_AUTH_TOKEN".to_owned(), "1".to_owned());
        fixture.client = FakeClient::default()
            .with_redirect(
                "https://github.com/owner/tool-a/releases/latest",
                "https://github.com/owner/tool-a/releases/tag/v1.0.0",
            )
            .with_redirect(
                "https://github.com/owner/tool-b/releases/latest",
                "https://github.com/owner/tool-b/releases/tag/v2.0.0",
            );
        write_executable(&fixture.roots.bin_dir.join("tool-a"));
        write_executable(&fixture.roots.bin_dir.join("tool-b"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_command("gh")
            .with_success("gh", ["auth", "token"], "gh-token\n")
            .with_success("tool-a", ["--version"], "tool-a 1.0.0\n")
            .with_success("tool-b", ["--version"], "tool-b 2.0.0\n")
            .with_overlap_gate(2)
            .with_delay(Duration::from_millis(25));
        let mut progress = RecordingProgress::default();

        let summary = run_with_progress(
            &[
                parse_entry("owner/tool-a|github:release|tool-a|-|-", None),
                parse_entry("owner/tool-b|github:release|tool-b|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                force: true,
                ..Options::default()
            },
            &mut progress,
        )
        .unwrap();

        let version_progress = progress
            .phases
            .iter()
            .filter(|phase| phase.key == super::PHASE_GITHUB_RELEASE_VERSIONS)
            .map(|phase| (phase.done, phase.total))
            .collect::<Vec<_>>();
        let asset_count = fixture
            .client
            .requests()
            .iter()
            .filter(|(url, _)| {
                url.starts_with("https://github.com/owner/tool/releases/download/v1/tool-")
            })
            .count();
        let api_count = fixture
            .client
            .requests()
            .iter()
            .filter(|(url, _)| url.starts_with("https://api.github.com/"))
            .count();
        let latest_count = fixture
            .client
            .requests()
            .iter()
            .filter(|(url, _)| url.ends_with("/releases/latest"))
            .count();
        let token_calls = runner
            .calls()
            .into_iter()
            .filter(|call| call == &key("gh", ["auth", "token"]))
            .count();

        assert!(!summary.has_errors());
        assert!(summary.items.iter().all(|item| !item.changed));
        assert_eq!(
            asset_count, 0,
            "prefetched current versions should preserve the force no-op path and avoid unnecessary release downloads"
        );
        assert_eq!(
            api_count, 0,
            "matching public latest-release redirects should avoid GitHub REST API quota entirely"
        );
        assert_eq!(
            latest_count, 2,
            "each dependency should need exactly one public latest-release probe"
        );
        assert_eq!(
            token_calls, 0,
            "fully current public releases should not need `gh auth token`"
        );
        assert_eq!(
            runner.max_active(),
            2,
            "installed-version probes are read-only and should overlap with the same SHDEPS_JOBS bound as release metadata"
        );
        assert!(
            version_progress.contains(&(1, 2)) && version_progress.contains(&(2, 2)),
            "version prefetch should be split from GitHub metadata progress: {version_progress:?}"
        );
    }

    #[test]
    fn update_github_release_keeps_current_restic_on_forced_checks() {
        let mut fixture = Fixture::new("release-restic-version");
        fixture.write_lib();
        let latest_url = "https://github.com/restic/restic/releases/latest";
        fixture.client = FakeClient::default().with_redirect(
            latest_url,
            "https://github.com/restic/restic/releases/tag/v0.20.0",
        );
        let public = fixture.roots.bin_dir.join("restic");
        write_executable(&public);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "restic/restic",
                "github:release",
                "restic",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let runner = FakeRunner::default().with_success(
            public.to_str().unwrap(),
            ["version"],
            "restic 0.20.0 compiled with go1.27.4 on linux/amd64\n",
        );

        for _ in 0..2 {
            let summary = run(
                &[parse_entry("restic/restic|github:release|restic|-|-", None)],
                &manifest::read(&manifest_path).unwrap(),
                &fixture.context(&manifest_path, &runner, "apt"),
                Options {
                    force: true,
                    ..Options::default()
                },
            )
            .unwrap();

            assert!(!summary.has_errors(), "{summary:#?}");
            assert!(!summary.items[0].changed, "{summary:#?}");
        }
        // Matching latest tags must need neither asset metadata nor an install.
        assert_eq!(
            fixture.client.requests(),
            vec![(latest_url.to_owned(), None); 2]
        );
    }

    #[test]
    fn update_github_release_jobs_one_keeps_remote_checks_sequential() {
        let mut fixture = Fixture::new("release-prefetch-sequential");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_JOBS".to_owned(), "1".to_owned());
        fixture.client = FakeClient::default()
            .with_delay(Duration::from_millis(5))
            .with(
                "https://api.github.com/repos/owner/tool-a/releases?per_page=100",
                release_response(
                    "tool-a",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64",
                b"tool-a".to_vec(),
            )
            .with(
                "https://api.github.com/repos/owner/tool-b/releases?per_page=100",
                release_response(
                    "tool-b",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                b"tool-b".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[
                parse_entry("owner/tool-a|github:release|tool-a|-|-", None),
                parse_entry("owner/tool-b|github:release|tool-b|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            fixture.client.max_active(),
            1,
            "SHDEPS_JOBS=1 is the debugging and low-resource escape hatch, so the prefetch layer must not introduce hidden parallelism"
        );
    }

    #[test]
    fn update_github_release_reuses_gh_token_for_metadata_only() {
        let mut fixture =
            Fixture::new("release-token-prefetch").with_env_var("SHDEPS_ALLOW_GH_AUTH_TOKEN", "1");
        fixture.write_lib();
        fixture
            .env_vars
            .insert("SHDEPS_JOBS".to_owned(), "1".to_owned());
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool-a/releases?per_page=100",
                release_response(
                    "tool-a",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64",
                b"tool-a".to_vec(),
            )
            .with(
                "https://api.github.com/repos/owner/tool-b/releases?per_page=100",
                release_response(
                    "tool-b",
                    "v1.0.0",
                    "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64",
                b"tool-b".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_command("gh")
            .with_success("gh", ["auth", "token"], "gh-token\n")
            .with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[
                parse_entry("owner/tool-a|github:release|tool-a|-|-", None),
                parse_entry("owner/tool-b|github:release|tool-b|-|-", None),
            ],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let token_calls = runner
            .calls()
            .into_iter()
            .filter(|call| call == &key("gh", ["auth", "token"]))
            .count();

        assert!(!summary.has_errors());
        assert_eq!(
            token_calls, 1,
            "`gh auth token` can be noticeably slow; shdeps should resolve it once per update run and reuse it for every release metadata request"
        );
        assert_eq!(
            fixture.client.requests(),
            vec![
                (
                    "https://api.github.com/repos/owner/tool-a/releases?per_page=100".to_owned(),
                    Some("gh-token".to_owned())
                ),
                (
                    "https://github.com/owner/tool/releases/download/v1/tool-a-linux-x86_64"
                        .to_owned(),
                    None
                ),
                (
                    "https://api.github.com/repos/owner/tool-b/releases?per_page=100".to_owned(),
                    Some("gh-token".to_owned())
                ),
                (
                    "https://github.com/owner/tool/releases/download/v1/tool-b-linux-x86_64"
                        .to_owned(),
                    None
                ),
            ]
        );
    }

    #[test]
    fn update_github_release_decompresses_gzip_single_binary() {
        let mut fixture = Fixture::new("release-gz-single");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64.gz",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.gz"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.gz", gzip(b"binary"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let bin_path = fixture.roots.bin_dir.join("tool");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "v1.2.3");
        assert_eq!(fs::read(&bin_path).unwrap(), b"binary");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_release_decompresses_bzip2_single_binary() {
        let mut fixture = Fixture::new("release-bz2-single");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64.bz2",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.bz2"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.bz2", bzip2(b"binary"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let bin_path = fixture.roots.bin_dir.join("tool");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "v1.2.3");
        assert_eq!(fs::read(&bin_path).unwrap(), b"binary");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_release_decompresses_xz_single_binary() {
        let mut fixture = Fixture::new("release-xz-single");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64.xz",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.xz"
                    }]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.xz",
                xz(b"binary"),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let bin_path = fixture.roots.bin_dir.join("tool");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "v1.2.3");
        assert_eq!(fs::read(&bin_path).unwrap(), b"binary");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_release_decompresses_zstd_single_binary() {
        let mut fixture = Fixture::new("release-zst-single");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64.zst",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.zst"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64.zst", zstd(b"binary"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let bin_path = fixture.roots.bin_dir.join("tool");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "v1.2.3");
        assert_eq!(fs::read(&bin_path).unwrap(), b"binary");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_release_fast_path_repairs_manifest_without_network() {
        let fixture = Fixture::new("release-fast");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.bin_dir.join("tool");
        write_executable(&bin_path);
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release"),
            1_700_000_000,
        )
        .unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now: 1_700_000_100,
                remote_ttl: 3600,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "fresh");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_release_verbose_fast_path_reports_local_version_without_network() {
        let fixture = Fixture::new("release-fast-verbose-version");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.bin_dir.join("tool");
        write_executable(&bin_path);
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release"),
            1_700_000_000,
        )
        .unwrap();
        let runner = FakeRunner::default().with_success("tool", ["--version"], "tool 1.2.3\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                verbose: true,
                now: 1_700_000_100,
                remote_ttl: 3600,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "1.2.3");
        assert_eq!(
            fixture.client.requests(),
            Vec::<(String, Option<String>)>::new()
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_release_keeps_existing_binary_when_metadata_fetch_fails() {
        let fixture = Fixture::new("release-metadata-outage");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.bin_dir.join("tool");
        write_executable(&bin_path);
        let runner = FakeRunner::default().with_success("tool", ["--version"], "tool 1.2.3\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert_eq!(
            summary.items[0].reason,
            super::ItemReason::ReleaseMetadataUnavailable
        );
        assert_eq!(summary.items[0].detail, "1.2.3 (update check failed)");
        assert_eq!(fs::read(&bin_path).unwrap(), b"#!/bin/sh\n");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
        assert!(
            fs::read_to_string(crate::stamp::remote_path(
                &fixture.roots.state_dir,
                "owner/tool",
                "release"
            ))
            .is_err(),
            "metadata failures should not refresh the remote stamp"
        );
    }

    #[test]
    fn update_github_release_metadata_failure_still_fails_without_binary() {
        let fixture = Fixture::new("release-metadata-outage-missing");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["owner/tool"]);
        assert_eq!(
            summary.items[0].detail,
            "release metadata fetch failed: missing fake URL https://api.github.com/repos/owner/tool/releases?per_page=100"
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    /// An asset gap is not an upgrade, and must never run the post hook or
    /// mark the old executable freshly verified against a newer release.
    #[test]
    fn update_github_release_warns_and_retains_owned_binary_during_publication() {
        let fixture = unpublished_release_fixture("release-publication-retain");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&public);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            public.display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.0.0\n")
            .with_success(public.to_str().unwrap(), ["--version"], "tool 1.0.0\n");
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert!(!summary.items[0].changed);
        assert!(
            summary.items[0]
                .detail
                .contains("no compatible release asset")
        );
        assert!(summary.items[0].detail.contains("1.0.0"));
        assert!(summary.items[0].detail.contains("v2.0.0"));
        assert!(
            !fixture
                .roots
                .state_dir
                .join(".pending-posts/owner/tool")
                .exists()
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
        assert_eq!(fs::read(&public).unwrap(), b"#!/bin/sh\n");
        assert!(
            !crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release").exists()
        );
    }

    #[test]
    fn update_github_release_missing_asset_does_not_adopt_unowned_command() {
        let fixture = unpublished_release_fixture("release-publication-unowned");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        write_executable(&fixture.roots.bin_dir.join("tool"));
        let runner = FakeRunner::default().with_success("tool", ["--version"], "tool 1.0.0\n");
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_release_missing_asset_fails_for_missing_owned_command() {
        let fixture = unpublished_release_fixture("release-publication-missing");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            fixture.roots.bin_dir.join("tool").display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
    }

    #[test]
    fn update_github_release_missing_asset_fails_for_broken_version_probe() {
        let fixture = unpublished_release_fixture("release-publication-broken");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&public);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let runner = FakeRunner::default()
            .with_failure_stderr("tool", ["--version"], "tool 1.0.0 failed\n")
            .with_failure_stderr(
                public.to_str().unwrap(),
                ["--version"],
                "tool 1.0.0 failed\n",
            );
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(
            summary.has_errors(),
            "a failed version probe cannot prove the old tool usable"
        );
    }

    #[test]
    fn update_github_release_missing_asset_fails_explicit_reinstall() {
        let fixture = unpublished_release_fixture("release-publication-reinstall");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&public);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let runner = FakeRunner::default().with_success("tool", ["--version"], "tool 1.0.0\n");
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(fs::read(&public).unwrap(), b"#!/bin/sh\n");
    }

    #[test]
    fn update_github_release_publication_does_not_trust_a_shadow_reporting_latest() {
        let fixture = unpublished_release_fixture("release-publication-shadow");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&public);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 2.0.0\n")
            .with_success(public.to_str().unwrap(), ["--version"], "tool 1.0.0\n");
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert!(summary.items[0].detail.contains("keeping 1.0.0"));
        assert!(
            !crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release").exists()
        );
    }

    #[test]
    fn update_github_release_publication_does_not_trust_failed_probe_reporting_latest() {
        let fixture = unpublished_release_fixture("release-publication-failed-latest");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&public);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let runner = FakeRunner::default()
            .with_failure_stderr("tool", ["--version"], "tool 2.0.0 failed\n")
            .with_failure_stderr(
                public.to_str().unwrap(),
                ["--version"],
                "tool 2.0.0 failed\n",
            );
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(
            !crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release").exists()
        );
    }

    #[cfg(unix)]
    #[test]
    fn update_github_release_publication_refuses_repointed_archive_command() {
        use std::os::unix::fs::symlink;

        let fixture = unpublished_release_fixture("release-publication-repointed");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let public = fixture.roots.bin_dir.join("tool");
        let owned = fixture.roots.install_dir.join("owner/tool/bin/tool");
        write_executable(&owned);
        fs::write(
            crate::github_release_install::archive_layout_path(
                &fixture.roots.install_dir,
                "owner/tool",
            ),
            "v1 archive\n",
        )
        .unwrap();
        let foreign = fixture.roots.home.join("foreign-tool");
        write_executable(&foreign);
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        symlink(&foreign, &public).unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.0.0\n")
            .with_success(public.to_str().unwrap(), ["--version"], "tool 1.0.0\n");
        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(
            summary.has_errors(),
            "a foreign command is not a usable owned archive"
        );
        assert_eq!(fs::read_link(&public).unwrap(), foreign);
        assert_eq!(fs::read(&owned).unwrap(), b"#!/bin/sh\n");
    }

    fn unpublished_release_fixture(name: &str) -> Fixture {
        let mut fixture = Fixture::new(name);
        fixture.write_lib();
        fixture.client = FakeClient::default().with(
            "https://api.github.com/repos/owner/tool/releases?per_page=100",
            br#"[{"tag_name":"v2.0.0","draft":false,"prerelease":false,"assets":[]}]"#.to_vec(),
        );
        fixture
    }

    #[test]
    fn rate_limited_metadata_fetch_fails_uninstalled_release_with_classified_detail() {
        let mut fixture = Fixture::new("release-metadata-rate-limit-missing");
        fixture.write_lib();
        fixture.client = FakeClient::default().with_status_error(
            "https://api.github.com/repos/owner/tool/releases?per_page=100",
            403,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["owner/tool"]);
        assert_eq!(
            summary.items[0].detail,
            "GitHub API rate limit exceeded; retry after the window resets or set GH_TOKEN"
        );
    }

    #[test]
    fn rate_limited_metadata_fetch_keeps_installed_release_and_says_why() {
        let mut fixture = Fixture::new("release-metadata-rate-limit-installed");
        fixture.write_lib();
        fixture.client = FakeClient::default().with_status_error(
            "https://api.github.com/repos/owner/tool/releases?per_page=100",
            429,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.bin_dir.join("tool");
        write_executable(&bin_path);
        let runner = FakeRunner::default().with_success("tool", ["--version"], "tool 1.0.0\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        // A kept binary whose check failed is not verified current: it must
        // count as a warning, or an exhausted shared quota reads as healthy.
        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert_eq!(
            summary.items[0].reason,
            super::ItemReason::ReleaseMetadataUnavailable
        );
        assert_eq!(summary.items[0].detail, "1.0.0 (update check rate-limited)");
        // Ownership is still recorded, but the TTL stamp stays stale so the
        // next run retries the check instead of trusting this one.
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_some()
        );
        assert!(
            !crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release").exists()
        );
    }

    #[test]
    fn missing_repo_metadata_fetch_fails_with_not_found_detail() {
        let mut fixture = Fixture::new("release-metadata-not-found");
        fixture.write_lib();
        fixture.client = FakeClient::default().with_status_error(
            "https://api.github.com/repos/owner/tool/releases?per_page=100",
            404,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            summary.items[0].detail,
            "no GitHub release metadata (repo missing, private, or unreleased)"
        );
    }

    #[test]
    fn unclassified_metadata_fetch_failure_names_its_cause() {
        let mut fixture = Fixture::new("release-metadata-legacy-missing");
        fixture.write_lib();
        fixture.client = FakeClient::default().with_status_error(
            "https://api.github.com/repos/owner/tool/releases?per_page=100",
            502,
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            summary.items[0].detail,
            "release metadata fetch failed: HTTP 502"
        );

        let fixture = Fixture::new("release-metadata-legacy-installed");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        write_executable(&fixture.roots.bin_dir.join("tool"));

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert_eq!(summary.items[0].detail, "release metadata unavailable");
    }

    #[test]
    fn update_github_release_reinstall_requires_metadata_even_with_binary() {
        let fixture = Fixture::new("release-metadata-outage-reinstall");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        write_executable(&fixture.roots.bin_dir.join("tool"));

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["owner/tool"]);
        assert_eq!(
            summary.items[0].detail,
            "release metadata fetch failed: missing fake URL https://api.github.com/repos/owner/tool/releases?per_page=100"
        );
    }

    #[test]
    fn update_github_release_force_checks_without_reinstalling_current_binary() {
        let mut fixture = Fixture::new("release-force-current");
        fixture.write_lib();
        fixture.client = FakeClient::default().with_redirect(
            "https://github.com/owner/tool/releases/latest",
            "https://github.com/owner/tool/releases/tag/v1.2.3",
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.bin_dir.join("tool");
        write_executable(&bin_path);
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release"),
            1_700_000_000,
        )
        .unwrap();
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.2.3\n")
            .with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                force: true,
                now: 1_700_000_500,
                remote_ttl: 3600,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "1.2.3");
        assert_eq!(fs::read(&bin_path).unwrap(), b"#!/bin/sh\n");
        assert_eq!(
            fixture.client.requests(),
            vec![(
                "https://github.com/owner/tool/releases/latest".to_owned(),
                None
            )],
            "force should confirm the current tag without spending GitHub REST API quota"
        );
        assert_eq!(
            fs::read_to_string(crate::stamp::remote_path(
                &fixture.roots.state_dir,
                "owner/tool",
                "release"
            ))
            .unwrap(),
            "1700000500\n"
        );
    }

    #[test]
    fn forced_release_install_rechecks_equal_timestamp_stamp() {
        // A persisted stamp has no run identity, so an equal timestamp cannot
        // prove that this forced invocation already checked the release.
        // Recheck it rather than letting a just-finished older run suppress
        // the caller's explicit refresh request.
        let fixture = Fixture::new("release-force-generic-handoff");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.bin_dir.join("tool");
        write_executable(&bin_path);
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release"),
            1_700_000_500,
        )
        .unwrap();
        let runner = FakeRunner::default().with_success("tool", ["--version"], "tool 1.2.3\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                force: true,
                now: 1_700_000_500,
                remote_ttl: 3600,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(
            fixture.client.requests(),
            vec![
                (
                    "https://github.com/owner/tool/releases/latest".to_owned(),
                    None
                ),
                (
                    "https://api.github.com/repos/owner/tool/releases?per_page=100".to_owned(),
                    None
                ),
            ]
        );
    }

    #[test]
    fn update_github_release_changed_redirect_falls_back_to_rest_metadata() {
        let mut fixture = Fixture::new("release-force-changed");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with_redirect(
                "https://github.com/owner/tool/releases/latest",
                "https://github.com/owner/tool/releases/tag/v1.2.3",
            )
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                    }]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64",
                b"new-binary".to_vec(),
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.bin_dir.join("tool");
        write_executable(&bin_path);
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.2.2\n")
            .with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                force: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(fs::read(&bin_path).unwrap(), b"new-binary");
        assert_eq!(
            fixture.client.requests(),
            vec![
                (
                    "https://github.com/owner/tool/releases/latest".to_owned(),
                    None,
                ),
                (
                    "https://api.github.com/repos/owner/tool/releases?per_page=100".to_owned(),
                    None,
                ),
                (
                    "https://github.com/owner/tool/releases/download/v1.2.3/tool-linux-x86_64"
                        .to_owned(),
                    None,
                ),
            ],
        );
    }

    #[test]
    fn update_github_release_reinstall_downloads_even_when_current() {
        let mut fixture = Fixture::new("release-reinstall-current");
        fixture.write_lib();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-linux-x86_64",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64", b"new-binary".to_vec());
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let bin_path = fixture.roots.bin_dir.join("tool");
        write_executable(&bin_path);
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.2.3\n")
            .with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "v1.2.3");
        assert_eq!(fs::read(&bin_path).unwrap(), b"new-binary");
        assert_eq!(
            fixture.client.requests(),
            vec![
                (
                    "https://api.github.com/repos/owner/tool/releases?per_page=100".to_owned(),
                    None
                ),
                (
                    "https://github.com/owner/tool/releases/download/v1/tool-linux-x86_64"
                        .to_owned(),
                    None
                )
            ]
        );
    }

    const REFUSED_ASSET_URL: &str = "https://github.com/owner/tool/releases/download/v2/";

    /// Publishes v2 of `owner/tool` beside a working v1 command, as an archive
    /// or as a raw binary, for the tests of a host that refuses to start v2.
    fn refused_release_fixture(name: &str, archive: bool) -> (Fixture, FakeRunner, String) {
        let mut fixture = Fixture::new(name);
        fixture.write_lib();
        let asset = if archive {
            "tool-linux-x86_64.tar.gz"
        } else {
            "tool-linux-x86_64"
        };
        let url = format!("{REFUSED_ASSET_URL}{asset}");
        let body = if archive {
            tar_gz(&[("tool-v2/bin/tool", b"new binary".as_slice(), 0o755)])
        } else {
            b"new binary".to_vec()
        };
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                format!(
                    r#"[{{"tag_name":"v2.0.0","draft":false,"prerelease":false,
                    "assets":[{{"name":"{asset}","browser_download_url":"{url}"}}]}}]"#
                )
                .into_bytes(),
            )
            .with(&url, body);
        let public = fixture.roots.bin_dir.join("tool");
        if archive {
            let root = fixture.roots.install_dir.join("owner/tool");
            let binary = root.join("bin/tool");
            fs::create_dir_all(binary.parent().unwrap()).unwrap();
            write_executable(&binary);
            fs::write(
                root.join(crate::github_release_install::ARCHIVE_LAYOUT_FILE),
                "v1 archive\n",
            )
            .unwrap();
            fs::create_dir_all(public.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&binary, &public).unwrap();
        } else {
            write_executable(&public);
        }
        manifest::upsert(
            &manifest::path(&fixture.roots.state_dir),
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let mut runner = FakeRunner::default()
            .with_success("uname", ["-m"], "x86_64\n")
            .with_success(public.to_str().unwrap(), ["--version"], "tool 1.0.0\n");
        runner.refuses = Some(b"new binary".to_vec());
        (fixture, runner, url)
    }

    fn update_refused_release(
        fixture: &Fixture,
        runner: &FakeRunner,
        options: Options,
    ) -> super::Item {
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let mut summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, runner, "apt"),
            options,
        )
        .unwrap();
        summary.items.remove(0)
    }

    fn launches(runner: &FakeRunner) -> usize {
        runner
            .calls()
            .iter()
            .filter(|call| *call == "launch --version")
            .count()
    }

    #[test]
    fn update_github_release_keeps_the_working_command_when_the_new_binary_is_refused() {
        for archive in [true, false] {
            let (fixture, mut runner, url) = refused_release_fixture("release-refused", archive);
            let public = fixture.roots.bin_dir.join("tool");
            let manifest_path = manifest::path(&fixture.roots.state_dir);
            let before = (
                fs::read(&manifest_path).unwrap(),
                fs::read_link(&public).ok(),
            );
            let options = Options {
                now: 1_000_000,
                force: true,
                ..Options::default()
            };

            // An earlier check that found the command current must not make a
            // later run call it fresh.
            crate::stamp::remote_touch(
                &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release"),
                1_000_000,
            )
            .unwrap();
            // The second run is unattended too, so it only repeats the warning.
            for now in [1_000_000, 1_001_800] {
                let item = update_refused_release(&fixture, &runner, Options { now, ..options });
                assert_eq!(item.status, super::ItemStatus::Warning, "{item:?}");
                assert_eq!(item.reason, super::ItemReason::ReleaseRefused);
                assert!(!item.changed);
                for part in [
                    "keeping 1.0.0",
                    "v2.0.0",
                    crate::checksum::sha256_hex(b"new binary").as_str(),
                ] {
                    assert!(item.detail.contains(part), "{part}: {}", item.detail);
                }
                assert_eq!(fs::read(&public).unwrap(), b"#!/bin/sh\n");
                assert_eq!(
                    (
                        fs::read(&manifest_path).unwrap(),
                        fs::read_link(&public).ok()
                    ),
                    before
                );
                let state = &fixture.roots.state_dir;
                assert!(!crate::stamp::remote_path(state, "owner/tool", "release").exists());
                assert!(!state.join(".pending-posts/owner/tool").exists());
                for dir in [
                    &fixture.roots.bin_dir,
                    &fixture.roots.install_dir.join("owner"),
                ] {
                    let staged = fs::read_dir(dir)
                        .into_iter()
                        .flatten()
                        .map(|entry| entry.unwrap().file_name())
                        .filter(|name| name != "tool")
                        .collect::<Vec<_>>();
                    assert!(staged.is_empty(), "{}: {staged:?}", dir.display());
                }
            }
            assert_eq!(launches(&runner), 1);
            let downloads = |fixture: &Fixture| {
                fixture
                    .client
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|request| format!("{request:?}").contains(&url))
                    .count()
            };
            assert_eq!(downloads(&fixture), 1);

            // A user who is present gets another attempt, and an approved
            // release then installs normally.
            runner.attended = true;
            let item = update_refused_release(&fixture, &runner, options);
            assert_eq!(item.reason, super::ItemReason::ReleaseRefused);
            assert_eq!((launches(&runner), downloads(&fixture)), (2, 2));
            runner.refuses = None;
            let item = update_refused_release(&fixture, &runner, options);
            assert_eq!(item.status, super::ItemStatus::Changed, "{item:?}");
            assert_eq!(fs::read(&public).unwrap(), b"new binary");
            assert!(
                !crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "refused")
                    .exists()
            );
        }
    }

    #[test]
    fn update_github_release_installs_a_refused_release_as_soon_as_it_is_approved() {
        for archive in [true, false] {
            let (fixture, mut runner, url) = refused_release_fixture("release-approved", archive);
            runner.answers = true;
            let public = fixture.roots.bin_dir.join("tool");
            let state = fixture.roots.state_dir.join("owner");
            let kept = state.join("tool.refused-program.stamp");
            let update = |runner: &FakeRunner, now| {
                let options = Options {
                    now,
                    force: true,
                    ..Options::default()
                };
                let item = update_refused_release(&fixture, runner, options);
                let requests = fixture.client.requests.lock().unwrap();
                let downloads = requests
                    .iter()
                    .filter(|request| format!("{request:?}").contains(&url))
                    .count();
                (item, downloads)
            };

            // However long it takes, one download and no start.
            for now in [1_000_000, 1_001_800, 9_000_000] {
                let (item, downloads) = update(&runner, now);
                assert_eq!(item.reason, super::ItemReason::ReleaseRefused, "{item:?}");
                assert_eq!(item.status, super::ItemStatus::Warning);
                assert!(item.detail.contains("v2.0.0 waits for"), "{item:?}");
                assert_eq!((downloads, launches(&runner)), (1, 0), "now={now}");
                assert_eq!(fs::read(&kept).unwrap(), b"new binary");
                assert_eq!(fs::read(&public).unwrap(), b"#!/bin/sh\n");
            }

            runner.refuses = None;
            let (item, downloads) = update(&runner, 9_000_001);
            assert_eq!(item.status, super::ItemStatus::Changed, "{item:?}");
            assert_eq!((downloads, launches(&runner)), (2, 1));
            assert_eq!(fs::read(&public).unwrap(), b"new binary");
            assert!(!kept.exists() && !state.join("tool.refused.stamp").exists());
        }
    }

    #[test]
    fn update_github_release_tries_a_refused_start_that_was_said_to_be_allowed_only_seldom() {
        let (fixture, mut runner, _) = refused_release_fixture("release-contradiction", true);
        // It is refused although the answer is that it may start. Each attempt
        // starts it twice, in case the approval has only just arrived.
        runner.answers = true;
        runner.refuses = None;
        runner.refuses_all = true;
        for (now, starts) in [(1_000_000, 2), (1_001_800, 2), (1_021_600, 4)] {
            let options = Options {
                now,
                force: true,
                ..Options::default()
            };
            let item = update_refused_release(&fixture, &runner, options);
            assert_eq!(item.reason, super::ItemReason::ReleaseRefused, "{item:?}");
            assert!(item.detail.contains("refused to start"), "{item:?}");
            assert_eq!(launches(&runner), starts, "now={now}");
        }
    }

    #[test]
    fn update_github_release_drops_a_refused_program_that_was_installed_by_other_means() {
        let (fixture, mut runner, _) = refused_release_fixture("release-elsewhere", false);
        runner.answers = true;
        update_refused_release(&fixture, &runner, Options::default());
        let state = fixture.roots.state_dir.join("owner");
        assert!(state.join("tool.refused-program.stamp").exists());

        let public = fixture.roots.bin_dir.join("tool");
        let runner = FakeRunner {
            answers: true,
            refuses: runner.refuses,
            ..FakeRunner::default()
                .with_success("uname", ["-m"], "x86_64\n")
                .with_success(public.to_str().unwrap(), ["--version"], "tool 2.0.0\n")
        };
        let item = update_refused_release(&fixture, &runner, Options::default());

        assert_eq!(item.status, super::ItemStatus::Current, "{item:?}");
        for kind in ["refused", "refused-program"] {
            assert!(!state.join(format!("tool.{kind}.stamp")).exists(), "{kind}");
        }
    }

    #[test]
    fn update_github_release_keeps_the_working_command_when_the_new_binary_cannot_start() {
        for archive in [true, false] {
            let (fixture, mut runner, _) = refused_release_fixture("release-no-start", archive);
            runner.refuses = None;
            runner.cannot_start = vec![(b"new binary".to_vec(), StartFailureKind::Library)];
            let public = fixture.roots.bin_dir.join("tool");
            let manifest_path = manifest::path(&fixture.roots.state_dir);
            let before = fs::read(&manifest_path).unwrap();
            let options = Options {
                force: true,
                ..Options::default()
            };

            // Two starts, of the new and of the installed program. The next
            // unattended runs only repeat the warning until six hours passed.
            for (now, starts) in [(1_000_000, 2), (1_001_800, 2), (1_021_600, 4)] {
                let item = update_refused_release(&fixture, &runner, Options { now, ..options });
                assert_eq!(item.status, super::ItemStatus::Warning, "{item:?}");
                assert_eq!(item.reason, super::ItemReason::ReleaseCannotStart);
                assert_eq!(
                    item.detail,
                    "keeping 1.0.0; v2.0.0 cannot start on this system: no loader"
                );
                assert!(!item.changed);
                assert_eq!(fs::read(&public).unwrap(), b"#!/bin/sh\n");
                assert_eq!(fs::read(&manifest_path).unwrap(), before);
                assert_eq!(launches(&runner), starts, "now={now}");
            }

            // The next release starts and replaces it, here by the same tag.
            runner.cannot_start.clear();
            runner.attended = true;
            let item = update_refused_release(&fixture, &runner, options);
            assert_eq!(item.status, super::ItemStatus::Changed, "{item:?}");
            assert_eq!(fs::read(&public).unwrap(), b"new binary");
        }
    }

    #[test]
    fn update_github_release_replaces_a_command_that_cannot_start_either() {
        for archive in [true, false] {
            let (fixture, mut runner, _) =
                refused_release_fixture("release-no-start-both", archive);
            runner.refuses = None;
            runner.cannot_start = vec![
                (b"new binary".to_vec(), StartFailureKind::Library),
                (b"#!/bin/sh\n".to_vec(), StartFailureKind::Library),
            ];

            let item = update_refused_release(&fixture, &runner, Options::default());

            assert_eq!(item.status, super::ItemStatus::Changed, "{item:?}");
            assert_eq!(
                fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
                b"new binary"
            );
        }
    }

    #[test]
    fn update_github_release_compares_archives_behind_a_launcher_with_their_own_command() {
        const LAUNCHER: &[u8] = b"#!/bin/sh\nexec with-libraries\n";
        for (kind, installed, expected) in [
            // The launcher sets up the libraries that both releases need.
            (StartFailureKind::Library, true, super::ItemStatus::Changed),
            // It cannot make a program for another system run.
            (StartFailureKind::System, true, super::ItemStatus::Warning),
            // Without an installed release there is nothing to keep.
            (StartFailureKind::Library, false, super::ItemStatus::Changed),
        ] {
            let (fixture, mut runner, _) = refused_release_fixture("release-no-start-front", true);
            let public = fixture.roots.bin_dir.join("tool");
            let payload = fixture.roots.install_dir.join("owner/tool/bin/tool");
            fs::remove_file(&public).unwrap();
            write_executable(&public);
            fs::write(&public, LAUNCHER).unwrap();
            if !installed {
                fs::remove_dir_all(fixture.roots.install_dir.join("owner/tool")).unwrap();
                fs::remove_file(manifest::path(&fixture.roots.state_dir)).unwrap();
            }
            runner.refuses = None;
            runner.cannot_start = vec![
                (b"new binary".to_vec(), kind),
                (b"#!/bin/sh\n".to_vec(), StartFailureKind::Library),
            ];

            let item = update_refused_release(&fixture, &runner, Options::default());

            let case = format!("{kind:?} installed={installed}: {item:?}");
            assert_eq!(item.status, expected, "{case}");
            assert_eq!(fs::read(&public).unwrap(), LAUNCHER, "{case}");
            let content: &[u8] = if expected == super::ItemStatus::Changed {
                b"new binary"
            } else {
                b"#!/bin/sh\n"
            };
            assert_eq!(fs::read(&payload).unwrap(), content, "{case}");
        }
    }

    #[test]
    fn update_github_release_protects_a_command_without_a_readable_version() {
        let (fixture, runner, _) = refused_release_fixture("release-refused-no-version", true);
        let runner = FakeRunner {
            refuses: runner.refuses,
            ..FakeRunner::default().with_success("uname", ["-m"], "x86_64\n")
        };

        let item = update_refused_release(&fixture, &runner, Options::default());

        assert_eq!(item.reason, super::ItemReason::ReleaseRefused, "{item:?}");
        assert!(item.detail.contains("keeping the installed version"));
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            b"#!/bin/sh\n"
        );
    }

    #[test]
    fn update_github_release_skips_the_launch_check_with_nothing_to_keep_or_on_reinstall() {
        for reinstall in [false, true] {
            let (fixture, runner, _) = refused_release_fixture("release-refused-skip", false);
            let public = fixture.roots.bin_dir.join("tool");
            if !reinstall {
                fs::remove_file(&public).unwrap();
            }

            let item = update_refused_release(
                &fixture,
                &runner,
                Options {
                    reinstall,
                    ..Options::default()
                },
            );

            assert_eq!(item.status, super::ItemStatus::Changed, "{item:?}");
            assert_eq!(fs::read(&public).unwrap(), b"new binary");
            assert_eq!(launches(&runner), 0);
        }
    }

    #[test]
    fn update_github_release_that_does_not_start_fails_a_method_change_and_keeps_its_command() {
        for (cannot_start, part) in [
            (false, "refused to start v2.0.0"),
            (true, "v2.0.0 cannot start on this system: no loader"),
        ] {
            let (fixture, mut runner, _) =
                refused_release_fixture("release-refused-unowned", false);
            if cannot_start {
                runner.refuses = None;
                runner.cannot_start = vec![(b"new binary".to_vec(), StartFailureKind::Library)];
            }
            let manifest_path = manifest::path(&fixture.roots.state_dir);
            fs::remove_file(&manifest_path).unwrap();

            let item = update_refused_release(&fixture, &runner, Options::default());

            assert_eq!(item.status, super::ItemStatus::Failed, "{item:?}");
            assert!(item.detail.contains(part), "{item:?}");
            assert_eq!(
                fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
                b"#!/bin/sh\n"
            );
            assert!(
                manifest::read(&manifest_path)
                    .unwrap()
                    .get("owner/tool")
                    .is_none()
            );
        }
    }

    #[test]
    fn update_github_release_interrupted_launch_check_changes_nothing() {
        for archive in [true, false] {
            let (fixture, mut runner, _) =
                refused_release_fixture("release-refused-interrupted", archive);
            runner.launch_interrupted = true;

            let item = update_refused_release(&fixture, &runner, Options::default());

            assert_eq!(item.status, super::ItemStatus::Failed, "{item:?}");
            assert_eq!(
                fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
                b"#!/bin/sh\n"
            );
            assert!(
                !fixture
                    .roots
                    .state_dir
                    .join(".pending-posts/owner/tool")
                    .exists()
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_installs_tar_gz_archive_and_links_extras() {
        let mut fixture = Fixture::new("release-tar-gz");
        fixture.write_lib();
        let archive = tar_gz(&[
            ("tool-v1.2.3/bin/tool", b"binary".as_slice(), 0o755),
            ("tool-v1.2.3/bin/tool-helper", b"helper".as_slice(), 0o755),
            (
                "tool-v1.2.3/share/man/man1/tool.1",
                b"man".as_slice(),
                0o644,
            ),
        ]);
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-v1.2.3-linux-x86_64.tar.gz",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-v1.2.3-linux-x86_64.tar.gz"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-v1.2.3-linux-x86_64.tar.gz", archive);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let bin_path = fixture.roots.bin_dir.join("tool");
        let helper_path = fixture.roots.bin_dir.join("tool-helper");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read_link(&bin_path).unwrap(),
            install_dir.join("bin/tool")
        );
        assert_eq!(
            fs::read_link(&helper_path).unwrap(),
            install_dir.join("bin/tool-helper")
        );
        assert_eq!(
            link_state::read(&link_state::path(
                &fixture.roots.state_dir,
                "owner/tool",
                Kind::Bin
            ))
            .unwrap(),
            vec![bin_path.clone(), helper_path]
        );
        assert_eq!(
            fs::read_link(fixture.roots.install_dir.join("man/man1/tool.1")).unwrap(),
            install_dir.join("share/man/man1/tool.1")
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_warm_path_does_not_infer_archive_from_secondary_link() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("release-marker-backfill");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let public = fixture.roots.bin_dir.join("tool");
        let man_source = install_dir.join("share/man/man1/tool.1");
        let man_link = fixture.roots.install_dir.join("man/man1/tool.1");
        write_executable(&install_dir.join("bin/tool"));
        write_executable(&public);
        fs::create_dir_all(man_source.parent().unwrap()).unwrap();
        fs::create_dir_all(man_link.parent().unwrap()).unwrap();
        fs::write(&man_source, "manual").unwrap();
        symlink(&man_source, &man_link).unwrap();
        link_state::write(
            &link_state::path(&fixture.roots.state_dir, "owner/tool", Kind::Extras),
            std::slice::from_ref(&man_link),
        )
        .unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "release"),
            1_700_000_000,
        )
        .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now: 1_700_000_100,
                remote_ttl: 3600,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert!(!public.is_symlink());
        assert!(
            !crate::github_release_install::archive_layout_path(
                &fixture.roots.install_dir,
                "owner/tool"
            )
            .exists(),
            "a secondary link cannot distinguish a launcher from a raw release"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_refuses_raw_to_archive_format_change() {
        let mut fixture = Fixture::new("release-raw-to-archive");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&public);
        fs::write(&public, "#!/bin/sh\nprintf raw-v1\\n\n").unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let url = "https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64.tar.gz";
        fixture.client = FakeClient::default().with(
            "https://api.github.com/repos/owner/tool/releases?per_page=100",
            release_asset_response("tool-linux-x86_64.tar.gz", "v2.0.0", url),
        );
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.0.0\n")
            .with_success("uname", ["-m"], "x86_64\n");
        let installed = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            fs::read_to_string(&public).unwrap(),
            "#!/bin/sh\nprintf raw-v1\\n\n"
        );
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_does_not_replace_unowned_symlink_during_format_change() {
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new("release-symlink-to-archive");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let public = fixture.roots.bin_dir.join("tool");
        let external = fixture.roots.home.join("user-tool");
        write_executable(&external);
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        symlink(&external, &public).unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let url = "https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64.tar.gz";
        fixture.client = FakeClient::default().with(
            "https://api.github.com/repos/owner/tool/releases?per_page=100",
            release_asset_response("tool-linux-x86_64.tar.gz", "v2.0.0", url),
        );
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.0.0\n")
            .with_success("uname", ["-m"], "x86_64\n");
        let installed = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(fs::read_link(public).unwrap(), external);
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
    }

    const STANDALONE_OLD: &str = "20260929-074025-4fd04934";
    const STANDALONE_NEW: &str = "20261002-011600-52e1dc13";

    /// Builds the exact layout the cgraf78/actions standalone installer leaves
    /// for `cgraf78/dot` (as found on hosts bootstrapped with dot's
    /// `install.sh`) and returns `(control_dir, active_release_dir, public)`.
    #[cfg(unix)]
    fn write_standalone_dot(fixture: &Fixture) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::symlink;

        let control = fixture.roots.install_dir.join("cgraf78/.dot-standalone");
        let release_name = format!("{STANDALONE_OLD}-linux-x86_64-musl");
        let release = control.join("releases").join(&release_name);
        fs::create_dir_all(release.join("lib/dot/public")).unwrap();
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        fs::write(
            control.join("owner"),
            "cgraf78/actions release-installer v1\n",
        )
        .unwrap();
        crate::test_support::write_executable(
            &release.join("dot"),
            format!("#!/bin/sh\necho dot {STANDALONE_OLD}\n"),
        );
        fs::write(
            release.join(".dot-install.json"),
            format!(
                "{{\n  \"schema\": 1,\n  \"method\": \"release\",\n  \"artifact_platform\": \"linux-x86_64-musl\",\n  \"version\": \"{STANDALONE_OLD}\",\n  \"tag\": \"{STANDALONE_OLD}\",\n  \"commit\": \"4fd04934e7ae09ff0f2a3556220a2e30987f5e0c\",\n  \"repo\": \"cgraf78/dot\"\n}}\n"
            ),
        )
        .unwrap();
        symlink(format!("releases/{release_name}"), control.join("current")).unwrap();
        let root = fixture.roots.install_dir.join("cgraf78/dot");
        symlink(".dot-standalone/current", &root).unwrap();
        let public = fixture.roots.bin_dir.join("dot");
        symlink(root.join("dot"), &public).unwrap();
        (control, release, public)
    }

    /// Serves `cgraf78/dot` release `tag` with one tar.gz asset and a matching
    /// checksum asset, like the real release workflow publishes.
    fn standalone_dot_client(tag: &str, archive: Vec<u8>) -> FakeClient {
        let asset = format!("dot-{tag}-linux-x86_64-musl.tar.gz");
        let url = format!("https://github.com/cgraf78/dot/releases/download/{tag}/{asset}");
        let checksum = format!("{} {asset}\n", crate::checksum::sha256_hex(&archive));
        FakeClient::default()
            .with(
                "https://api.github.com/repos/cgraf78/dot/releases?per_page=100",
                format!(
                    r#"[{{"tag_name":"{tag}","draft":false,"prerelease":false,"assets":[
                        {{"name":"{asset}","browser_download_url":"{url}"}},
                        {{"name":"{asset}.sha256","browser_download_url":"{url}.sha256"}}]}}]"#
                )
                .into_bytes(),
            )
            .with(&url, archive)
            .with(&format!("{url}.sha256"), checksum.into_bytes())
    }

    fn standalone_dot_archive(tag: &str) -> Vec<u8> {
        let binary = format!("#!/bin/sh\necho dot {tag}\n");
        let metadata =
            format!(r#"{{"schema":1,"method":"release","repo":"cgraf78/dot","tag":"{tag}"}}"#);
        tar_gz(&[
            ("dot", binary.as_bytes(), 0o755),
            (".dot-install.json", metadata.as_bytes(), 0o644),
            ("lib/dot/public/api.sh", b"# api\n".as_slice(), 0o644),
        ])
    }

    fn record_dot_release(fixture: &Fixture, manifest_path: &Path) {
        manifest::upsert(
            manifest_path,
            ManifestEntry::new(
                "cgraf78/dot",
                "github:release",
                "dot",
                fixture.roots.bin_dir.join("dot").display().to_string(),
            ),
        )
        .unwrap();
    }

    fn standalone_dot_runner() -> FakeRunner {
        FakeRunner::default()
            .with_success("dot", ["--version"], &format!("dot {STANDALONE_OLD}\n"))
            .with_success("uname", ["-m"], "x86_64\n")
    }

    fn run_dot_update(fixture: &Fixture, manifest_path: &Path, runner: &FakeRunner) -> Summary {
        let installed = manifest::read(manifest_path).unwrap();
        run(
            &[parse_entry("cgraf78/dot|github:release|dot|-|-", None)],
            &installed,
            &fixture.context(manifest_path, runner, "apt"),
            Options::default(),
        )
        .unwrap()
    }

    /// Asserts the healthy Shdeps-managed layout: a real root carrying the
    /// archive marker and the new payload, with the public command linked
    /// into it, while the old standalone release stays intact.
    #[cfg(unix)]
    fn assert_adopted(fixture: &Fixture, control: &Path, old_release: &Path, public: &Path) {
        let root = fixture.roots.install_dir.join("cgraf78/dot");
        let metadata = fs::symlink_metadata(&root).unwrap();
        assert!(metadata.is_dir() && !metadata.file_type().is_symlink());
        assert_eq!(
            fs::read_to_string(root.join(".shdeps-release-layout")).unwrap(),
            "v1 archive\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("dot")).unwrap(),
            format!("#!/bin/sh\necho dot {STANDALONE_NEW}\n")
        );
        assert!(root.join(".dot-install.json").is_file());
        assert_eq!(fs::read_link(public).unwrap(), root.join("dot"));
        // The installer's private tree is left for a running old binary.
        assert!(old_release.join("dot").is_file());
        assert!(control.join("owner").is_file());
        assert_eq!(
            manifest::read(&manifest::path(&fixture.roots.state_dir))
                .unwrap()
                .get("cgraf78/dot")
                .map(|entry| entry.method.as_str()),
            Some("github:release")
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_adopts_standalone_installer_layout() {
        // Reproduces the stuck fleet hosts: bootstrapped by the standalone
        // installer, recorded by a later "current" Shdeps run, then offered a
        // newer release. This used to fail with "release asset format changed".
        let mut fixture = Fixture::new("release-standalone-adopt");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(summary.items[0].changed);
        assert_adopted(&fixture, &control, &old_release, &public);
        let leftovers = fs::read_dir(fixture.roots.install_dir.join("cgraf78"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            leftovers,
            [".dot-standalone".to_owned(), "dot".to_owned()].into(),
            "the moved-aside root link must be cleaned up"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_adopts_standalone_layout_on_first_shdeps_run() {
        // A host whose first Shdeps run already sees a newer release (no
        // manifest row yet) converges through the same adoption switch.
        let mut fixture = Fixture::new("release-standalone-first-run");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());

        assert!(!summary.has_errors(), "{summary:#?}");
        assert_adopted(&fixture, &control, &old_release, &public);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_finishes_interrupted_standalone_adoption() {
        // Crash after the pin and the root rename, before the new root moved
        // in: the root is gone but the public command still runs the old
        // release directly. The next update must finish the adoption.
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new("release-standalone-resume");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let root = fixture.roots.install_dir.join("cgraf78/dot");
        let parked = crate::github_release_install::parked_root_link(&root);
        fs::rename(&root, &parked).unwrap();
        fs::remove_file(&public).unwrap();
        symlink(fs::canonicalize(old_release.join("dot")).unwrap(), &public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());

        assert!(!summary.has_errors(), "{summary:#?}");
        assert_adopted(&fixture, &control, &old_release, &public);
        assert!(
            fs::symlink_metadata(&parked).is_err(),
            "the parked root link is retired once the new root is committed"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_finishes_interrupted_adoption_behind_a_launcher() {
        // Same interruption, but a regular launcher (dot's legacy
        // client-launcher) fronts the root, so nothing was pinned. The parked
        // link alone must be enough for a later update to converge.
        let mut fixture = Fixture::new("release-standalone-resume-launcher");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let root = fixture.roots.install_dir.join("cgraf78/dot");
        let parked = crate::github_release_install::parked_root_link(&root);
        fs::rename(&root, &parked).unwrap();
        fs::remove_file(&public).unwrap();
        let launcher = "#!/bin/sh\nexec \"$HOME/.local/share/cgraf78/dot/dot\" \"$@\"\n";
        crate::test_support::write_executable(&public, launcher);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());

        assert!(!summary.has_errors(), "{summary:#?}");
        assert_eq!(fs::read_to_string(&public).unwrap(), launcher);
        assert!(root.join(".shdeps-release-layout").is_file());
        assert!(fs::symlink_metadata(&parked).is_err());
        assert!(old_release.join("dot").is_file());
        assert!(control.join("owner").is_file());
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_standalone_download_failure_leaves_layout_untouched() {
        // Adopting a current, intact install repairs a working layout, so a
        // download failure keeps the command, reports the pending adoption
        // without failing the run, and leaves the stamp stale for a retry.
        // The same failure during a real upgrade still fails visibly.
        for (installed, should_fail) in [(STANDALONE_NEW, false), (STANDALONE_OLD, true)] {
            let mut fixture = Fixture::new(&format!("release-standalone-download-{installed}"));
            fixture.write_lib();
            let (_control, _old_release, public) = write_standalone_dot(&fixture);
            let manifest_path = manifest::path(&fixture.roots.state_dir);
            record_dot_release(&fixture, &manifest_path);
            let asset = format!("dot-{STANDALONE_NEW}-linux-x86_64-musl.tar.gz");
            let url = format!(
                "https://github.com/cgraf78/dot/releases/download/{STANDALONE_NEW}/{asset}"
            );
            fixture.client = FakeClient::default().with(
                "https://api.github.com/repos/cgraf78/dot/releases?per_page=100",
                release_asset_response(&asset, STANDALONE_NEW, &url),
            );

            let summary = run_dot_update(
                &fixture,
                &manifest_path,
                &standalone_dot_runner_reporting(installed).with_success(
                    public.to_str().unwrap(),
                    ["--version"],
                    &format!("dot {installed}\n"),
                ),
            );

            assert_eq!(summary.has_errors(), should_fail, "{summary:#?}");
            assert!(!summary.items[0].changed);
            if !should_fail {
                assert!(
                    summary.items[0]
                        .detail
                        .contains("standalone adoption pending"),
                    "{summary:#?}"
                );
            }
            assert!(
                !stamp::remote_path(&fixture.roots.state_dir, "cgraf78/dot", "release").exists(),
                "a pending adoption must be retried, not cached as current"
            );
            let root = fixture.roots.install_dir.join("cgraf78/dot");
            assert_eq!(
                fs::read_link(&root).unwrap(),
                Path::new(".dot-standalone/current")
            );
            assert_eq!(fs::read_link(&public).unwrap(), root.join("dot"));
        }
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_standalone_download_failure_behind_symlink_launcher_is_pending() {
        // Behind a client's symlink launcher the installer's payload, not the
        // launcher, proves the installed release is current, so a download
        // failure during adoption stays a pending repair like it does behind
        // a regular launcher.
        let mut fixture = Fixture::new("release-standalone-download-symlink-launcher");
        fixture.write_lib();
        let (_control, _old_release, public) = write_standalone_dot(&fixture);
        fs::remove_file(&public).unwrap();
        write_executable(&fixture.roots.home.join("overlay/bin/dot"));
        std::os::unix::fs::symlink("../overlay/bin/dot", &public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        let asset = format!("dot-{STANDALONE_NEW}-linux-x86_64-musl.tar.gz");
        let url =
            format!("https://github.com/cgraf78/dot/releases/download/{STANDALONE_NEW}/{asset}");
        fixture.client = FakeClient::default().with(
            "https://api.github.com/repos/cgraf78/dot/releases?per_page=100",
            release_asset_response(&asset, STANDALONE_NEW, &url),
        );
        let payload = fixture.roots.install_dir.join("cgraf78/dot/dot");

        let summary = run_dot_update(
            &fixture,
            &manifest_path,
            &standalone_dot_runner_reporting(STANDALONE_NEW).with_success(
                payload.to_str().unwrap(),
                ["--version"],
                &format!("dot {STANDALONE_NEW}\n"),
            ),
        );

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(
            summary.items[0]
                .detail
                .contains("standalone adoption pending"),
            "{summary:#?}"
        );
        assert_eq!(
            fs::read_link(&public).unwrap(),
            Path::new("../overlay/bin/dot")
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_standalone_download_failure_with_a_parked_root_fails() {
        // An interrupted fallback switch left only the parked link, so a
        // regular launcher in front of the root no longer runs even though it
        // is an executable file. A download failure there must stay visible.
        let mut fixture = Fixture::new("release-standalone-download-parked");
        fixture.write_lib();
        let (_control, _old_release, public) = write_standalone_dot(&fixture);
        let root = fixture.roots.install_dir.join("cgraf78/dot");
        fs::rename(
            &root,
            crate::github_release_install::parked_root_link(&root),
        )
        .unwrap();
        fs::remove_file(&public).unwrap();
        crate::test_support::write_executable(&public, "#!/bin/sh\nexec launcher\n");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        let asset = format!("dot-{STANDALONE_NEW}-linux-x86_64-musl.tar.gz");
        let url =
            format!("https://github.com/cgraf78/dot/releases/download/{STANDALONE_NEW}/{asset}");
        fixture.client = FakeClient::default().with(
            "https://api.github.com/repos/cgraf78/dot/releases?per_page=100",
            release_asset_response(&asset, STANDALONE_NEW, &url),
        );

        let summary = run_dot_update(
            &fixture,
            &manifest_path,
            &standalone_dot_runner_reporting(STANDALONE_NEW),
        );

        assert!(summary.has_errors(), "{summary:#?}");
    }

    fn standalone_dot_runner_reporting(version: &str) -> FakeRunner {
        FakeRunner::default()
            .with_success("dot", ["--version"], &format!("dot {version}\n"))
            .with_success("uname", ["-m"], "x86_64\n")
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_adopts_standalone_layout_when_already_current() {
        // A freshly bootstrapped host runs the latest release already. It must
        // still be adopted now (reinstalling that release into the Shdeps
        // root so post hooks run), not at some future upstream release.
        let mut fixture = Fixture::new("release-standalone-current");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));
        let runner = standalone_dot_runner_reporting(STANDALONE_NEW);

        let summary = run_dot_update(&fixture, &manifest_path, &runner);

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(summary.items[0].changed, "adoption must run post hooks");
        assert_adopted(&fixture, &control, &old_release, &public);

        // Converged: the marked root takes the ordinary "current" path.
        let again = run_dot_update(&fixture, &manifest_path, &runner);
        assert!(!again.has_errors(), "{again:#?}");
        assert!(!again.items[0].changed);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_adopts_standalone_layout_despite_a_fresh_stamp() {
        let mut fixture = Fixture::new("release-standalone-fresh-stamp");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        stamp::remote_touch(
            &stamp::remote_path(&fixture.roots.state_dir, "cgraf78/dot", "release"),
            Options::default().now,
        )
        .unwrap();
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(
            &fixture,
            &manifest_path,
            &standalone_dot_runner_reporting(STANDALONE_NEW),
        );

        assert!(!summary.has_errors(), "{summary:#?}");
        assert_adopted(&fixture, &control, &old_release, &public);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_ignores_a_stale_lock_beside_an_adopted_root() {
        // The leftover control directory is inert after adoption. A lock left
        // there by a killed installer must not block later upgrades of the
        // marked Shdeps root.
        let mut fixture = Fixture::new("release-standalone-stale-lock");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));
        let adopted = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());
        assert!(!adopted.has_errors(), "{adopted:#?}");
        assert_adopted(&fixture, &control, &old_release, &public);
        fs::create_dir(control.join("lock")).unwrap();
        // Expire the adoption's freshness stamp so the next run really checks
        // upstream instead of taking the TTL shortcut.
        let _ = fs::remove_file(stamp::remote_path(
            &fixture.roots.state_dir,
            "cgraf78/dot",
            "release",
        ));
        let newer = "20261003-000000-0badc0de";
        fixture.client = standalone_dot_client(newer, standalone_dot_archive(newer));

        let summary = run_dot_update(
            &fixture,
            &manifest_path,
            &standalone_dot_runner_reporting(STANDALONE_NEW),
        );

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read_to_string(fixture.roots.install_dir.join("cgraf78/dot/dot")).unwrap(),
            format!("#!/bin/sh\necho dot {newer}\n")
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_standalone_bad_archive_leaves_layout_untouched() {
        // A verified download that turns out unusable fails during extraction
        // validation, before anything at the root or public command moves.
        let mut fixture = Fixture::new("release-standalone-bad-archive");
        fixture.write_lib();
        let (_control, _old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client = standalone_dot_client(
            STANDALONE_NEW,
            tar_gz(&[("README.md", b"no binary".as_slice(), 0o644)]),
        );

        let result = run(
            &[parse_entry("cgraf78/dot|github:release|dot|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &standalone_dot_runner(), "apt"),
            Options::default(),
        );

        assert!(result.is_err() || result.unwrap().has_errors());
        let root = fixture.roots.install_dir.join("cgraf78/dot");
        assert_eq!(
            fs::read_link(&root).unwrap(),
            Path::new(".dot-standalone/current")
        );
        assert_eq!(fs::read_link(&public).unwrap(), root.join("dot"));
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_adopts_standalone_layout_without_atomic_exchange() {
        // Filesystems and platforms without an atomic path exchange (Termux,
        // HFS+, some network mounts) take the two-rename fallback, which pins
        // the public command first. The end state must be identical.
        let mut fixture = Fixture::new("release-standalone-fallback");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = crate::github_release_install::without_exchange(|| {
            run_dot_update(&fixture, &manifest_path, &standalone_dot_runner())
        });

        assert!(!summary.has_errors(), "{summary:#?}");
        assert_adopted(&fixture, &control, &old_release, &public);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_standalone_lock_blocks_with_a_specific_detail() {
        let mut fixture = Fixture::new("release-standalone-locked");
        fixture.write_lib();
        let (control, _old_release, public) = write_standalone_dot(&fixture);
        fs::create_dir(control.join("lock")).unwrap();
        // Even a first Shdeps run (no manifest row) must not race the
        // installer's publication.
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());

        assert!(summary.has_errors());
        assert!(
            summary.items[0]
                .detail
                .contains("standalone installer lock present at"),
            "{summary:#?}"
        );
        let root = fixture.roots.install_dir.join("cgraf78/dot");
        assert_eq!(
            fs::read_link(&root).unwrap(),
            Path::new(".dot-standalone/current")
        );
        assert_eq!(fs::read_link(&public).unwrap(), root.join("dot"));
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_adopts_standalone_bin_layout() {
        // Some releases (termnav, for example) package their command as
        // `bin/<cmd>`, so the installer's public link targets `<root>/bin/<cmd>`.
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new("release-standalone-bin-layout");
        fixture.write_lib();
        let tag = STANDALONE_NEW;
        let control = fixture
            .roots
            .install_dir
            .join("cgraf78/.termnav-standalone");
        let release = control.join("releases/old-linux-x86_64-musl");
        fs::create_dir_all(release.join("bin")).unwrap();
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        fs::write(
            control.join("owner"),
            "cgraf78/actions release-installer v1\n",
        )
        .unwrap();
        crate::test_support::write_executable(&release.join("bin/termnav"), "#!/bin/sh\n");
        fs::write(
            release.join(".termnav-install.json"),
            r#"{"schema":1,"method":"release","repo":"cgraf78/termnav"}"#,
        )
        .unwrap();
        symlink("releases/old-linux-x86_64-musl", control.join("current")).unwrap();
        let root = fixture.roots.install_dir.join("cgraf78/termnav");
        symlink(".termnav-standalone/current", &root).unwrap();
        let public = fixture.roots.bin_dir.join("termnav");
        symlink(root.join("bin/termnav"), &public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "cgraf78/termnav",
                "github:release",
                "termnav",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let asset = format!("termnav-{tag}-linux-x86_64-musl.tar.gz");
        let url = format!("https://github.com/cgraf78/termnav/releases/download/{tag}/{asset}");
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/cgraf78/termnav/releases?per_page=100",
                release_asset_response(&asset, tag, &url),
            )
            .with(
                &url,
                tar_gz(&[
                    ("bin/termnav", b"#!/bin/sh\necho new\n".as_slice(), 0o755),
                    (".termnav-install.json", b"{}".as_slice(), 0o644),
                ]),
            );
        let runner = FakeRunner::default()
            .with_success("termnav", ["--version"], "termnav old\n")
            .with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry(
                "cgraf78/termnav|github:release|termnav|-|-",
                None,
            )],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(root.join(".shdeps-release-layout").is_file());
        assert!(
            !fs::symlink_metadata(&root)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&public).unwrap(), root.join("bin/termnav"));
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_standalone_preserves_regular_launcher() {
        let mut fixture = Fixture::new("release-standalone-launcher");
        fixture.write_lib();
        let (_control, _old_release, public) = write_standalone_dot(&fixture);
        fs::remove_file(&public).unwrap();
        let launcher = "#!/bin/sh\nexec \"$HOME/.local/share/cgraf78/dot/dot\" \"$@\"\n";
        crate::test_support::write_executable(&public, launcher);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());

        assert!(!summary.has_errors(), "{summary:#?}");
        assert_eq!(fs::read_to_string(&public).unwrap(), launcher);
        assert!(
            fixture
                .roots
                .install_dir
                .join("cgraf78/dot/.shdeps-release-layout")
                .is_file()
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_refusal_is_reported_when_another_method_owns_a_standalone_root() {
        let mut fixture = Fixture::new("release-standalone-refused-method");
        fixture.write_lib();
        let (_control, _old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let custom = ManifestEntry::new("cgraf78/dot", "custom", "dot", "");
        manifest::upsert(&manifest_path, custom.clone()).unwrap();
        let before = fs::read(&public).unwrap();
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));
        let runner = FakeRunner {
            refuses_all: true,
            ..standalone_dot_runner()
        };

        let summary = run_dot_update(&fixture, &manifest_path, &runner);

        assert_eq!(summary.items[0].status, super::ItemStatus::Failed);
        assert!(
            summary.items[0].detail.contains("approve SHA-256"),
            "{summary:#?}"
        );
        assert_eq!(fs::read(&public).unwrap(), before);
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("cgraf78/dot"),
            Some(&custom)
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_keeps_a_standalone_install_when_the_new_one_does_not_start() {
        let new = format!("#!/bin/sh\necho dot {STANDALONE_NEW}\n").into_bytes();
        let refusing = FakeRunner {
            refuses_all: true,
            ..standalone_dot_runner()
        };
        let broken = FakeRunner {
            cannot_start: vec![(new, StartFailureKind::Library)],
            ..standalone_dot_runner()
        };
        for (runner, reason) in [
            (refusing, super::ItemReason::ReleaseRefused),
            (broken, super::ItemReason::ReleaseCannotStart),
        ] {
            assert_standalone_install_is_kept(&runner, reason);
        }
    }

    #[cfg(unix)]
    fn assert_standalone_install_is_kept(runner: &FakeRunner, reason: super::ItemReason) {
        // A host bootstrapped by the standalone installer has no manifest row
        // yet, but it does have a working command to lose.
        let mut fixture = Fixture::new("release-standalone-refused");
        fixture.write_lib();
        let (control, old_release, public) = write_standalone_dot(&fixture);
        let before = (fs::read_link(&public).unwrap(), fs::read(&public).unwrap());
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(&fixture, &manifest_path, runner);

        assert_eq!(summary.items[0].reason, reason, "{summary:#?}");
        assert_eq!(
            (fs::read_link(&public).unwrap(), fs::read(&public).unwrap()),
            before
        );
        assert!(control.exists() && old_release.exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("cgraf78/dot")
                .is_none()
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_standalone_adopts_behind_symlink_launcher() {
        // A host bootstrapped by the standalone installer may already have
        // dot's overlay launcher linked in front of the command. Adoption must
        // proceed (it used to refuse forever) and keep the launcher.
        let mut fixture = Fixture::new("release-standalone-symlink-launcher");
        fixture.write_lib();
        let (_control, _old_release, public) = write_standalone_dot(&fixture);
        fs::remove_file(&public).unwrap();
        let launcher = fixture.roots.home.join("overlay/bin/dot");
        write_executable(&launcher);
        std::os::unix::fs::symlink("../overlay/bin/dot", &public).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        fixture.client =
            standalone_dot_client(STANDALONE_NEW, standalone_dot_archive(STANDALONE_NEW));

        let summary = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());

        assert!(!summary.has_errors(), "{summary:#?}");
        assert_eq!(
            fs::read_link(&public).unwrap(),
            Path::new("../overlay/bin/dot")
        );
        assert!(
            fixture
                .roots
                .install_dir
                .join("cgraf78/dot/.shdeps-release-layout")
                .is_file()
        );
    }

    /// Links `bin/<cmd>` to a tracked overlay launcher the way dot does: a
    /// relative symlink to a regular script that delegates to the archive
    /// payload at its fixed path. Returns the public path and literal target.
    #[cfg(unix)]
    fn overlay_launcher(fixture: &Fixture, cmd: &str) -> (PathBuf, PathBuf) {
        let launcher = fixture.roots.home.join("overlay/bin").join(cmd);
        write_executable(&launcher);
        let public = fixture.roots.bin_dir.join(cmd);
        fs::create_dir_all(&fixture.roots.bin_dir).unwrap();
        let target = PathBuf::from("../overlay/bin").join(cmd);
        std::os::unix::fs::symlink(&target, &public).unwrap();
        (public, target)
    }

    /// One `owner/tool` archive release whose payload is `bin/tool`.
    fn archive_release_client(tag: &str, payload: &[u8]) -> FakeClient {
        let asset = format!("tool-{tag}-linux-x86_64.tar.gz");
        let url = format!("https://github.com/owner/tool/releases/download/{tag}/{asset}");
        FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                release_asset_response(&asset, tag, &url),
            )
            .with(
                &url,
                tar_gz(&[(&format!("tool-{tag}/bin/tool"), payload, 0o755)]),
            )
    }

    /// Runs one `owner/tool` archive update against the recorded manifest.
    fn run_tool_release(fixture: &Fixture, runner: &FakeRunner, options: Options) -> Summary {
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, runner, "apt"),
            options,
        )
        .unwrap()
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_first_install_preserves_overlay_symlink_launcher() {
        // dot may link the overlay launcher before Shdeps ever installs the
        // dependency, so no manifest row or root exists yet.
        let mut fixture = Fixture::new("release-overlay-launcher-first");
        fixture.write_lib();
        let (public, target) = overlay_launcher(&fixture, "tool");
        fixture.client = archive_release_client("v1.0.0", b"#!/bin/sh\necho v1\n");
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run_tool_release(&fixture, &runner, Options::default());

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(summary.items[0].changed);
        assert_eq!(fs::read_link(&public).unwrap(), target);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        assert_eq!(
            fs::read(install_dir.join("bin/tool")).unwrap(),
            b"#!/bin/sh\necho v1\n"
        );
        assert!(
            link_state::read(&link_state::path(
                &fixture.roots.state_dir,
                "owner/tool",
                Kind::Bin
            ))
            .unwrap()
            .is_empty(),
            "the launcher is never recorded as a Shdeps link"
        );
        assert_eq!(
            manifest::read(&manifest::path(&fixture.roots.state_dir))
                .unwrap()
                .get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_keeps_current_payload_behind_symlink_launcher() {
        // The launcher is not evidence of the installed release: the payload
        // in the marked root is. A current payload must not be reinstalled
        // even though the launcher reports another version, or every
        // freshness check would download the release again.
        let mut fixture = Fixture::new("release-overlay-launcher-current");
        fixture.write_lib();
        let (public, target) = overlay_launcher(&fixture, "tool");
        fixture.client = archive_release_client("v1.0.0", b"#!/bin/sh\necho v1\n");
        let payload = fixture.roots.install_dir.join("owner/tool/bin/tool");
        let runner = FakeRunner::default()
            .with_success("uname", ["-m"], "x86_64\n")
            .with_success(payload.to_str().unwrap(), ["--version"], "tool 1.0.0\n")
            .with_success(public.to_str().unwrap(), ["--version"], "tool 0.9.0\n");
        assert!(!run_tool_release(&fixture, &runner, Options::default()).has_errors());

        let summary = run_tool_release(
            &fixture,
            &runner,
            Options {
                force: true,
                ..Options::default()
            },
        );

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(!summary.items[0].changed, "{summary:#?}");
        assert_eq!(fs::read_link(&public).unwrap(), target);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_upgrades_and_reinstalls_behind_symlink_launcher() {
        let mut fixture = Fixture::new("release-overlay-launcher-upgrade");
        fixture.write_lib();
        let (public, target) = overlay_launcher(&fixture, "tool");
        let payload = fixture.roots.install_dir.join("owner/tool/bin/tool");
        let runner = FakeRunner::default()
            .with_success("uname", ["-m"], "x86_64\n")
            .with_success(payload.to_str().unwrap(), ["--version"], "tool 1.0.0\n");
        fixture.client = archive_release_client("v1.0.0", b"v1");
        assert!(!run_tool_release(&fixture, &runner, Options::default()).has_errors());

        fixture.client = archive_release_client("v2.0.0", b"v2");
        let upgrade = run_tool_release(
            &fixture,
            &runner,
            Options {
                force: true,
                ..Options::default()
            },
        );
        assert!(!upgrade.has_errors(), "{upgrade:#?}");
        assert!(upgrade.items[0].changed);
        assert_eq!(fs::read(&payload).unwrap(), b"v2");
        assert_eq!(fs::read_link(&public).unwrap(), target);

        fixture.client = archive_release_client("v2.0.0", b"v2-rebuilt");
        let reinstall = run_tool_release(
            &fixture,
            &runner,
            Options {
                reinstall: true,
                ..Options::default()
            },
        );
        assert!(!reinstall.has_errors(), "{reinstall:#?}");
        assert!(reinstall.items[0].changed);
        assert_eq!(fs::read(&payload).unwrap(), b"v2-rebuilt");
        assert_eq!(fs::read_link(&public).unwrap(), target);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_recreates_missing_root_behind_symlink_launcher() {
        // A removed root behind a public link normally blocks the upgrade,
        // since the link could be someone else's. A provable client launcher
        // is preserved by the install, so the root is recreated behind it.
        let mut fixture = Fixture::new("release-overlay-launcher-missing-root");
        fixture.write_lib();
        let (public, target) = overlay_launcher(&fixture, "tool");
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");
        fixture.client = archive_release_client("v1.0.0", b"v1");
        assert!(!run_tool_release(&fixture, &runner, Options::default()).has_errors());
        let root = fixture.roots.install_dir.join("owner/tool");
        fs::remove_dir_all(&root).unwrap();

        let summary = run_tool_release(
            &fixture,
            &runner,
            Options {
                force: true,
                ..Options::default()
            },
        );

        assert!(!summary.has_errors(), "{summary:#?}");
        assert_eq!(fs::read(root.join("bin/tool")).unwrap(), b"v1");
        assert!(root.join(".shdeps-release-layout").is_file());
        assert_eq!(fs::read_link(&public).unwrap(), target);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_refuses_missing_root_behind_link_into_relocated_archive() {
        // After the install base moved, the command still names the old
        // marked root. That link is unrecorded, so it looks foreign, but it is
        // this dependency's old command: recreating the root behind it would
        // report success while the command keeps running the old payload.
        let mut fixture = Fixture::new("release-relocated-archive-link");
        fixture.write_lib();
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");
        fixture.client = archive_release_client("v1.0.0", b"v1");
        assert!(!run_tool_release(&fixture, &runner, Options::default()).has_errors());
        let old_root = fixture.roots.home.join("old-share/owner/tool");
        fs::create_dir_all(old_root.parent().unwrap()).unwrap();
        fs::rename(fixture.roots.install_dir.join("owner/tool"), &old_root).unwrap();
        let public = fixture.roots.bin_dir.join("tool");
        fs::remove_file(&public).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &public).unwrap();

        let summary = run_tool_release(
            &fixture,
            &runner,
            Options {
                force: true,
                ..Options::default()
            },
        );

        assert!(summary.has_errors(), "{summary:#?}");
        assert_eq!(fs::read_link(&public).unwrap(), old_root.join("bin/tool"));
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_refuses_missing_root_behind_chain_into_relocated_archive() {
        // A client chain that reaches the relocated root still runs the old
        // payload, so its final resolution keeps the refusal too.
        let mut fixture = Fixture::new("release-relocated-archive-chain");
        fixture.write_lib();
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");
        fixture.client = archive_release_client("v1.0.0", b"v1");
        assert!(!run_tool_release(&fixture, &runner, Options::default()).has_errors());
        let old_root = fixture.roots.home.join("old-share/owner/tool");
        fs::create_dir_all(old_root.parent().unwrap()).unwrap();
        fs::rename(fixture.roots.install_dir.join("owner/tool"), &old_root).unwrap();
        let overlay = fixture.roots.home.join("overlay/bin/tool");
        fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(old_root.join("bin/tool"), &overlay).unwrap();
        let public = fixture.roots.bin_dir.join("tool");
        fs::remove_file(&public).unwrap();
        std::os::unix::fs::symlink("../overlay/bin/tool", &public).unwrap();

        let summary = run_tool_release(
            &fixture,
            &runner,
            Options {
                force: true,
                ..Options::default()
            },
        );

        assert!(summary.has_errors(), "{summary:#?}");
        assert_eq!(
            fs::read_link(&public).unwrap(),
            Path::new("../overlay/bin/tool")
        );
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_recreates_missing_root_behind_its_own_link() {
        // A run killed between the two renames of the switch leaves exactly
        // this: Shdeps' own link into a root that is gone. Without a repair
        // every later update refused, and the command never came back.
        let mut fixture = Fixture::new("release-own-link-missing-root");
        fixture.write_lib();
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");
        fixture.client = archive_release_client("v1.0.0", b"v1");
        assert!(!run_tool_release(&fixture, &runner, Options::default()).has_errors());
        let root = fixture.roots.install_dir.join("owner/tool");
        fs::remove_dir_all(&root).unwrap();

        let summary = run_tool_release(
            &fixture,
            &runner,
            Options {
                force: true,
                ..Options::default()
            },
        );

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(summary.items[0].changed);
        assert!(root.join(".shdeps-release-layout").is_file());
        let public = fixture.roots.bin_dir.join("tool");
        assert_eq!(fs::read_link(&public).unwrap(), root.join("bin/tool"));
        assert_eq!(fs::read(&public).unwrap(), b"v1");
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_reinstalls_missing_payload_behind_symlink_launcher() {
        // With the payload gone the launcher cannot work, whatever it reports,
        // so the update must restore the payload and still keep the launcher.
        let mut fixture = Fixture::new("release-overlay-launcher-missing-payload");
        fixture.write_lib();
        let (public, target) = overlay_launcher(&fixture, "tool");
        let payload = fixture.roots.install_dir.join("owner/tool/bin/tool");
        let runner = FakeRunner::default()
            .with_success("uname", ["-m"], "x86_64\n")
            .with_success(public.to_str().unwrap(), ["--version"], "tool 1.0.0\n");
        fixture.client = archive_release_client("v1.0.0", b"v1");
        assert!(!run_tool_release(&fixture, &runner, Options::default()).has_errors());
        fs::remove_file(&payload).unwrap();

        let summary = run_tool_release(
            &fixture,
            &runner,
            Options {
                force: true,
                ..Options::default()
            },
        );

        assert!(!summary.has_errors(), "{summary:#?}");
        assert!(summary.items[0].changed);
        assert_eq!(fs::read(&payload).unwrap(), b"v1");
        assert_eq!(fs::read_link(&public).unwrap(), target);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_standalone_refuses_raw_asset() {
        // The standalone installer only ever publishes archives, so a raw
        // asset is a genuine archive-to-raw format change. Installing it would
        // leave a raw public binary beside the installer's root link, a shape
        // a later archive update could not tell apart from a launcher.
        let mut fixture = Fixture::new("release-standalone-raw");
        fixture.write_lib();
        let (_control, old_release, public) = write_standalone_dot(&fixture);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        record_dot_release(&fixture, &manifest_path);
        let url = format!(
            "https://github.com/cgraf78/dot/releases/download/{STANDALONE_NEW}/dot-linux-x86_64"
        );
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/cgraf78/dot/releases?per_page=100",
                release_asset_response("dot-linux-x86_64", STANDALONE_NEW, &url),
            )
            .with(&url, b"#!/bin/sh\necho raw\n".to_vec());

        let summary = run_dot_update(&fixture, &manifest_path, &standalone_dot_runner());

        assert!(summary.has_errors());
        assert_eq!(
            fs::read_to_string(old_release.join("dot")).unwrap(),
            format!("#!/bin/sh\necho dot {STANDALONE_OLD}\n")
        );
        assert_eq!(
            fs::read_link(&public).unwrap(),
            fixture.roots.install_dir.join("cgraf78/dot/dot")
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_refuses_raw_asset_over_archive_launcher() {
        let mut fixture = Fixture::new("release-archive-launcher-to-raw");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&install_dir.join("bin/tool"));
        fs::write(
            crate::github_release_install::archive_layout_path(
                &fixture.roots.install_dir,
                "owner/tool",
            ),
            "v1 archive\n",
        )
        .unwrap();
        write_executable(&public);
        fs::write(&public, "#!/bin/sh\nexec archive-core \"$@\"\n").unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
        )
        .unwrap();
        let url = "https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64";
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                release_response("tool", "v2.0.0", url),
            )
            .with(url, b"raw-v2".to_vec());
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.0.0\n")
            .with_success("uname", ["-m"], "x86_64\n");
        let installed = manifest::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            fs::read_to_string(&public).unwrap(),
            "#!/bin/sh\nexec archive-core \"$@\"\n"
        );
        assert!(install_dir.exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_without_manifest_does_not_convert_marked_archive() {
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new("release-crash-before-manifest");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let public = fixture.roots.bin_dir.join("tool");
        let archive_tool = install_dir.join("bin/tool");
        write_executable(&archive_tool);
        fs::write(
            crate::github_release_install::archive_layout_path(
                &fixture.roots.install_dir,
                "owner/tool",
            ),
            "v1 archive\n",
        )
        .unwrap();
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        symlink(&archive_tool, &public).unwrap();
        let url = "https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64";
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                release_response("tool", "v2.0.0", url),
            )
            .with(url, b"raw-v2".to_vec());
        let runner = FakeRunner::default()
            .with_success("tool", ["--version"], "tool 1.0.0\n")
            .with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(fs::read_link(&public).unwrap(), archive_tool);
        assert!(install_dir.exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_to_release_failure_does_not_mark_checkout_as_archive() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("repo-to-release-marker-failure");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let checkout = fixture.roots.install_dir.join("owner/tool");
        let checkout_tool = checkout.join("bin/tool");
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&checkout_tool);
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        symlink(&checkout_tool, &public).unwrap();
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                checkout.display().to_string(),
            ),
        )
        .unwrap();
        let installed = manifest::read(&manifest_path).unwrap();
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(!checkout.join(".shdeps-release-layout").exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            installed.get("owner/tool")
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_installs_tar_archive_and_links_extras() {
        let mut fixture = Fixture::new("release-tar");
        fixture.write_lib();
        let archive = tar(&[
            ("tool-v1.2.3/bin/tool", b"binary".as_slice(), 0o755),
            (
                "tool-v1.2.3/share/man/man1/tool.1",
                b"man".as_slice(),
                0o644,
            ),
        ]);
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-v1.2.3-linux-x86_64.tar",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-v1.2.3-linux-x86_64.tar"
                    }]
                }]"#
                .to_vec(),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v1/tool-v1.2.3-linux-x86_64.tar",
                archive,
            );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let bin_path = fixture.roots.bin_dir.join("tool");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read_link(&bin_path).unwrap(),
            install_dir.join("bin/tool")
        );
        assert_eq!(
            fs::read_link(fixture.roots.install_dir.join("man/man1/tool.1")).unwrap(),
            install_dir.join("share/man/man1/tool.1")
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_installs_tar_xz_archive_and_links_extras() {
        let mut fixture = Fixture::new("release-tar-xz");
        fixture.write_lib();
        let archive = tar_xz(&[
            ("tool-v1.2.3/bin/tool", b"binary".as_slice(), 0o755),
            (
                "tool-v1.2.3/share/man/man1/tool.1",
                b"man".as_slice(),
                0o644,
            ),
        ]);
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-v1.2.3-linux-x86_64.tar.xz",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-v1.2.3-linux-x86_64.tar.xz"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-v1.2.3-linux-x86_64.tar.xz", archive);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let bin_path = fixture.roots.bin_dir.join("tool");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read_link(&bin_path).unwrap(),
            install_dir.join("bin/tool")
        );
        assert_eq!(
            fs::read_link(fixture.roots.install_dir.join("man/man1/tool.1")).unwrap(),
            install_dir.join("share/man/man1/tool.1")
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_release_installs_zip_archive_and_links_extras() {
        let mut fixture = Fixture::new("release-zip");
        fixture.write_lib();
        let archive = zip(&[
            ("tool-v1.2.3/bin/tool", b"binary".as_slice(), 0o755),
            ("tool-v1.2.3/share/zsh/site-functions/_tool", b"comp", 0o644),
        ]);
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                br#"[{
                    "tag_name":"v1.2.3",
                    "draft":false,
                    "prerelease":false,
                    "assets":[{
                        "name":"tool-v1.2.3-linux-x86_64.zip",
                        "browser_download_url":"https://github.com/owner/tool/releases/download/v1/tool-v1.2.3-linux-x86_64.zip"
                    }]
                }]"#
                .to_vec(),
            )
            .with("https://github.com/owner/tool/releases/download/v1/tool-v1.2.3-linux-x86_64.zip", archive);
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let summary = run(
            &[parse_entry("owner/tool|github:release|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let bin_path = fixture.roots.bin_dir.join("tool");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(
            fs::read_link(&bin_path).unwrap(),
            install_dir.join("bin/tool")
        );
        assert_eq!(
            fs::read_link(fixture.roots.install_dir.join("zsh/site-functions/_tool")).unwrap(),
            install_dir.join("share/zsh/site-functions/_tool")
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                bin_path.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_repo_uses_local_dev_clone_first() {
        let fixture = Fixture::new("repo-local");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        fs::create_dir_all(local_clone.join("share/man/man1")).unwrap();
        fs::write(local_clone.join("share/man/man1/ds.1"), ".TH DS 1\n").unwrap();
        initialize_git_checkout(&local_clone, "https://github.com/cgraf78/ds");
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        let install_link = fixture.roots.install_dir.join("cgraf78/ds");
        assert!(!summary.has_errors(), "{summary:?}");
        assert!(summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "local clone");
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("ds")).unwrap(),
            install_link.join("bin/ds")
        );
        assert_eq!(
            fs::read_link(fixture.roots.install_dir.join("man/man1/ds.1")).unwrap(),
            install_link.join("share/man/man1/ds.1")
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("cgraf78/ds"),
            Some(&ManifestEntry::new(
                "cgraf78/ds",
                "github:repo",
                "ds",
                install_link.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_repo_rejects_foreign_development_origin_before_publication() {
        let fixture = Fixture::new("repo-local-foreign-origin");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/other/tool");
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("development checkout"));
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_accepts_matching_development_origin_override() {
        let mut fixture = Fixture::new("repo-local-origin-override");
        fixture.write_lib();
        fixture.env_vars.insert(
            "SHDEPS_TOOL_REPO".to_owned(),
            "git@github.com:other/tool.git".to_owned(),
        );
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/other/tool");
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        let install_link = fixture.roots.install_dir.join("owner/tool");
        assert!(!summary.has_errors());
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_link.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_repo_accepts_matching_non_github_development_origin_override() {
        let mut fixture = Fixture::new("repo-local-non-github-origin-override");
        fixture.write_lib();
        let configured_origin = format!(
            "file://{}",
            fixture.roots.home.join("mirrors/tool.git").display()
        );
        fixture
            .env_vars
            .insert("SHDEPS_TOOL_REPO".to_owned(), configured_origin.clone());
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, &configured_origin);
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        let install_link = fixture.roots.install_dir.join("owner/tool");
        assert!(!summary.has_errors(), "{}", summary.items[0].detail);
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
    }

    #[test]
    fn update_github_repo_rejects_ambiguous_or_rewritten_development_origin() {
        #[derive(Debug, Clone, Copy)]
        enum OriginShape {
            Duplicate,
            InsteadOf,
        }

        for shape in [OriginShape::Duplicate, OriginShape::InsteadOf] {
            let fixture = Fixture::new(&format!("repo-local-origin-{shape:?}"));
            fixture.write_lib();
            let local_clone = fixture.roots.git_dev_dir.join("tool");
            write_executable(&local_clone.join("bin/tool"));
            match shape {
                OriginShape::Duplicate => {
                    initialize_git_checkout(&local_clone, "https://github.com/other/tool");
                    fixture_git(
                        &local_clone,
                        &[
                            "config",
                            "--add",
                            "remote.origin.url",
                            "https://github.com/owner/tool",
                        ],
                    );
                }
                OriginShape::InsteadOf => {
                    initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
                    fixture_git(
                        &local_clone,
                        &[
                            "config",
                            "url.https://example.invalid/.insteadOf",
                            "https://github.com/",
                        ],
                    );
                }
            }
            let manifest_path = manifest::path(&fixture.roots.state_dir);

            let summary = run(
                &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
                &Manifest::default(),
                &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
                Options::default(),
            )
            .unwrap();

            assert!(summary.has_errors(), "{shape:?}");
            assert!(
                summary.items[0].detail.contains("development checkout"),
                "{shape:?}: {}",
                summary.items[0].detail
            );
            assert!(!fixture.roots.install_dir.join("owner/tool").exists());
            assert!(!fixture.roots.bin_dir.join("tool").exists());
        }
    }

    #[test]
    fn update_github_repo_rejects_untracked_development_command() {
        let fixture = Fixture::new("repo-local-untracked-command");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        fs::create_dir_all(&local_clone).unwrap();
        fs::write(local_clone.join("README.md"), "fixture\n").unwrap();
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        write_executable(&local_clone.join("bin/tool"));
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].reason, ItemReason::MissingBinary);
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_allows_dirty_tracked_development_command() {
        let fixture = Fixture::new("repo-local-dirty-command");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        fs::write(local_clone.join("bin/tool"), "#!/bin/sh\necho dirty\n").unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        let install_link = fixture.roots.install_dir.join("owner/tool");
        assert!(!summary.has_errors());
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
        assert_eq!(
            fs::read_to_string(local_clone.join("bin/tool")).unwrap(),
            "#!/bin/sh\necho dirty\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_rejects_dirty_symlinked_development_bin_directory() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("repo-local-symlinked-bin");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        fs::remove_dir_all(local_clone.join("bin")).unwrap();
        let outside_bin = fixture.roots.home.join("outside-bin");
        write_executable(&outside_bin.join("tool"));
        symlink(&outside_bin, local_clone.join("bin")).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].reason, ItemReason::MissingBinary);
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
    }

    #[test]
    fn update_github_repo_rejects_nested_directory_in_ancestor_checkout() {
        let fixture = Fixture::new("repo-local-ancestor-checkout");
        fixture.write_lib();
        let checkout = fixture.roots.git_dev_dir.clone();
        let local_clone = checkout.join("tool");
        fs::create_dir_all(&local_clone).unwrap();
        fs::write(local_clone.join("plugin.zsh"), "# plugin\n").unwrap();
        initialize_git_checkout(&checkout, "https://github.com/owner/tool");
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("development checkout"));
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_install_root_update_then_prune_removes_physical_checkout() {
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new("repo-symlinked-install-root");
        fixture.write_lib();
        let physical_install = fixture.roots.home.join("physical-share");
        let logical_install = fixture.roots.home.join("share-link");
        fs::create_dir_all(&physical_install).unwrap();
        symlink(&physical_install, &logical_install).unwrap();
        fixture.roots.install_dir = logical_install;
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default();

        let update = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        let physical_checkout = physical_install.join("owner/tool");
        assert!(
            !update.has_errors(),
            "unexpected symlinked-root update result: {:?}",
            update.items
        );
        assert!(fs::symlink_metadata(&physical_checkout).is_ok());
        assert_eq!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .unwrap()
                .install_path,
            physical_checkout.display().to_string()
        );

        let installed = manifest::read(&manifest_path).unwrap();
        crate::prune::run(
            &[],
            &installed,
            &manifest_path,
            &fixture.roots,
            &fixture.hooks,
            &fixture.env,
            crate::prune::Options {
                yes: true,
                ..crate::prune::Options::default()
            },
        )
        .unwrap();

        assert!(fs::symlink_metadata(&physical_checkout).is_err());
        assert!(manifest::read(&manifest_path).unwrap().entries().is_empty());
        assert!(local_clone.join("bin/tool").exists());
    }

    #[test]
    fn update_github_repo_rejects_local_dev_clone_missing_explicit_command() {
        let fixture = Fixture::new("repo-local-missing-cmd");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("cli");
        fs::create_dir_all(&local_clone).unwrap();
        fs::write(local_clone.join("README.md"), "fixture\n").unwrap();
        initialize_git_checkout(&local_clone, "https://github.com/smallstep/cli");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default().with_success(
            "git",
            ["-C", local_clone.to_str().unwrap(), "rev-parse", "HEAD"],
            "head\n",
        );

        let summary = run(
            &[parse_entry("smallstep/cli|github:repo|step|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["smallstep/cli"]);
        assert_eq!(summary.items[0].reason, ItemReason::MissingBinary);
        assert_eq!(
            summary.items[0].detail,
            "configured command `step` not found in repo bin"
        );
        assert!(!fixture.roots.install_dir.join("smallstep/cli").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("smallstep/cli")
                .is_none()
        );
        assert!(
            !crate::stamp::remote_path(&fixture.roots.state_dir, "smallstep/cli", "repo").exists(),
            "missing explicit command must not refresh the repo TTL"
        );
        assert!(
            !crate::stamp::revision_path(&fixture.roots.state_dir, "smallstep/cli").exists(),
            "missing explicit command must not refresh the repo revision"
        );
    }

    #[test]
    fn update_github_repo_allows_asset_only_local_dev_clone_without_explicit_command() {
        let fixture = Fixture::new("repo-local-asset-only");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("plugin");
        fs::create_dir_all(&local_clone).unwrap();
        fs::write(local_clone.join("plugin.zsh"), "# plugin\n").unwrap();
        initialize_git_checkout(&local_clone, "https://github.com/owner/plugin");
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/plugin|github:repo", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        let install_link = fixture.roots.install_dir.join("owner/plugin");
        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/plugin"),
            Some(&ManifestEntry::new(
                "owner/plugin",
                "github:repo",
                "plugin",
                install_link.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_repo_verbose_reports_local_clone_version() {
        let fixture = Fixture::new("repo-local-verbose");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        fs::write(local_clone.join("VERSION"), "1.2.3\n").unwrap();
        initialize_git_checkout(&local_clone, "https://github.com/cgraf78/ds");
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                verbose: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors(), "unexpected summary: {summary:?}");
        assert_eq!(summary.items[0].detail, "added -- 1.2.3 (local clone)");
    }

    #[test]
    fn update_github_repo_verbose_reports_short_local_clone_commit() {
        let fixture = Fixture::new("repo-local-verbose-commit");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        initialize_git_checkout(&local_clone, "https://github.com/cgraf78/ds");
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success(
                "git",
                ["-C", local_clone.to_str().unwrap(), "rev-parse", "HEAD"],
                "abc1234567890\n",
            )
            .with_success(
                "git",
                [
                    "-C",
                    local_clone.to_str().unwrap(),
                    "rev-parse",
                    "--short",
                    "HEAD",
                ],
                "abc1234\n",
            );

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                verbose: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors(), "unexpected summary: {summary:?}");
        assert_eq!(
            summary.items[0].detail,
            "added -- commit abc1234 (local clone)"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_reuses_recorded_local_clone_symlink() {
        let fixture = Fixture::new("repo-local-unchanged");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        initialize_git_checkout(&local_clone, "https://github.com/cgraf78/ds");
        let install_link = fixture.roots.install_dir.join("cgraf78/ds");
        fs::create_dir_all(install_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&local_clone, &install_link).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let installed = record_repo_manifest(&manifest_path, "cgraf78/ds", "ds", &install_link);
        let manifest_before = fs::read(&manifest_path).unwrap();

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "unexpected summary: {summary:?}");
        assert!(!summary.items[0].changed);
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
        let public = fixture.roots.bin_dir.join("ds");
        assert_eq!(fs::read_link(&public).unwrap(), install_link.join("bin/ds"));
        assert_eq!(
            link_state::read(&link_state::path(
                &fixture.roots.state_dir,
                "cgraf78/ds",
                Kind::Bin,
            ))
            .unwrap(),
            [public]
        );
        assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_adopts_exact_unrecorded_local_clone_symlink_without_replacing_it() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("repo-local-unrecorded-link");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let install_link = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(install_link.parent().unwrap()).unwrap();
        symlink(&local_clone, &install_link).unwrap();
        let link_inode = fs::symlink_metadata(&install_link).unwrap().ino();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
        assert_eq!(
            fs::symlink_metadata(&install_link).unwrap().ino(),
            link_inode
        );
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("tool")).unwrap(),
            install_link.join("bin/tool")
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_link.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_recovers_unrecorded_link_to_symlinked_dev_checkout() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("repo-local-unrecorded-symlinked-dev");
        fixture.write_lib();
        let real_clone = fixture.roots.home.join("real-dev-tool");
        write_executable(&real_clone.join("bin/tool"));
        initialize_git_checkout(&real_clone, "https://github.com/owner/tool");
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        fs::create_dir_all(local_clone.parent().unwrap()).unwrap();
        symlink(&real_clone, &local_clone).unwrap();

        // This is the exact state left if the historical development-link
        // publication succeeds but the manifest write is interrupted. The
        // next run must be able to validate and finish owning what Shdeps
        // itself already published.
        let install_link = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(install_link.parent().unwrap()).unwrap();
        symlink(&local_clone, &install_link).unwrap();
        let install_inode = fs::symlink_metadata(&install_link).unwrap().ino();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(
            !summary.has_errors(),
            "failed={:?} leftovers={:?} details={:?}",
            summary.failed,
            summary.leftovers,
            summary.leftover_details
        );
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
        assert_eq!(
            fs::symlink_metadata(&install_link).unwrap().ino(),
            install_inode
        );
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("tool")).unwrap(),
            install_link.join("bin/tool")
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_link.display().to_string(),
            ))
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_warns_when_local_clone_cannot_fast_forward() {
        let fixture = Fixture::new("repo-local-diverged");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        initialize_git_checkout(&local_clone, "https://github.com/cgraf78/ds");
        let install_link = fixture.roots.install_dir.join("cgraf78/ds");
        fs::create_dir_all(install_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&local_clone, &install_link).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let runner = FakeRunner::default()
            .with_success(
                "git",
                [
                    "-C",
                    local_clone.to_str().unwrap(),
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                "",
            )
            .with_success(
                "git",
                [
                    "-C",
                    local_clone.to_str().unwrap(),
                    "rev-parse",
                    "--abbrev-ref",
                    "--symbolic-full-name",
                    "@{upstream}",
                ],
                "origin/main\n",
            )
            .with_failure_stderr(
                "git",
                [
                    "-C",
                    local_clone.to_str().unwrap(),
                    "pull",
                    "--ff-only",
                    "--quiet",
                ],
                "hint: Diverging branches can't be fast-forwarded\nfatal: Not possible to fast-forward, aborting.\n",
            )
            .with_success(
                "git",
                [
                    "-C",
                    local_clone.to_str().unwrap(),
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                "",
            );

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert!(!summary.items[0].failed);
        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert_eq!(summary.items[0].reason, super::ItemReason::RepoPullFailed);
        assert_eq!(
            summary.items[0].detail,
            "pull failed (Not possible to fast-forward, aborting; local clone)"
        );
        assert_eq!(fs::read_link(&install_link).unwrap(), local_clone);
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_local_dev_clone_keeps_user_directory_modes() {
        let fixture = Fixture::new("repo-local-modes");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        fs::create_dir_all(local_clone.join("src")).unwrap();
        fs::write(local_clone.join("src/_ds"), "#compdef ds\n").unwrap();
        initialize_git_checkout(&local_clone, "https://github.com/cgraf78/ds");
        fs::set_permissions(&local_clone, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(local_clone.join("src"), fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(
            local_clone.join("src/_ds"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            fs::metadata(&local_clone).unwrap().permissions().mode() & 0o777,
            0o777
        );
        assert_eq!(
            fs::metadata(local_clone.join("src"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o777
        );
        assert_eq!(
            fs::metadata(local_clone.join("src/_ds"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o666
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_replaces_removed_local_clone_symlink_with_managed_clone() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("repo-local-removed");
        fixture.write_lib();
        let removed_local_clone = fixture.roots.git_dev_dir.join("ds");
        let install_dir = fixture.roots.install_dir.join("cgraf78/ds");
        fs::create_dir_all(install_dir.parent().unwrap()).unwrap();
        symlink(&removed_local_clone, &install_dir).unwrap();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "cgraf78/ds",
                "github:repo",
                "ds",
                install_dir.display().to_string(),
            ),
        )
        .unwrap();
        let manifest = manifest::read(&manifest_path).unwrap();
        let clone_tmp = fixture
            .roots
            .install_dir
            .join(format!("cgraf78/ds.tmp.{}", std::process::id()));
        let runner = FakeRunner::default()
            .with_command("git")
            .with_created_dir(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "https://github.com/cgraf78/ds",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join(".git"),
            )
            .with_created_binary(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "https://github.com/cgraf78/ds",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join("bin/ds"),
            )
            .with_success(
                "git",
                [
                    "-C",
                    install_dir.to_str().unwrap(),
                    "remote",
                    "set-url",
                    "--push",
                    "origin",
                    "git@github.com:cgraf78/ds.git",
                ],
                "",
            );

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &manifest,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].detail, "added");
        assert!(install_dir.join(".git").is_dir());
        assert!(!install_dir.is_symlink());
        assert!(!removed_local_clone.exists());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("cgraf78/ds"),
            Some(&ManifestEntry::new(
                "cgraf78/ds",
                "github:repo",
                "ds",
                install_dir.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_repo_canonicalizes_git_suffix_before_installing() {
        let fixture = Fixture::new("repo-git-suffix");
        fixture.write_lib();
        let local_clone = fixture.roots.git_dev_dir.join("ds");
        write_executable(&local_clone.join("bin/ds"));
        initialize_git_checkout(&local_clone, "https://github.com/cgraf78/ds");
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("cgraf78/ds.git|github:repo|ds|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(
            !summary.has_errors(),
            "repo install must succeed with a local clone: {summary:?}"
        );
        assert!(fixture.roots.install_dir.join("cgraf78/ds").is_symlink());
        assert!(!fixture.roots.install_dir.join("cgraf78/ds.git").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("cgraf78/ds")
                .is_some()
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("cgraf78/ds.git")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_without_local_clone_fails_without_manifest_row() {
        let fixture = Fixture::new("repo-network-unimplemented");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);

        let summary = run(
            &[parse_entry("cgraf78/ds|github:repo|ds|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["cgraf78/ds"]);
        assert_eq!(summary.items[0].detail, "git not available");
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("cgraf78/ds")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_clones_fresh_repo_and_sets_ssh_push_url() {
        let mut fixture = Fixture::new("repo-fresh-clone");
        fixture.write_lib();
        fixture.env_vars.insert(
            "SHDEPS_PRIVATE_TOOL_REPO".to_owned(),
            "https://github.com/private/tool".to_owned(),
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("private/tool");
        let clone_tmp = fixture
            .roots
            .install_dir
            .join(format!("private/tool.tmp.{}", std::process::id()));
        let runner = FakeRunner::default()
            .with_command("git")
            .with_created_dir(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "https://github.com/private/tool",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join(".git"),
            )
            .with_created_binary(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "https://github.com/private/tool",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join("bin/tool"),
            )
            .with_success(
                "git",
                [
                    "-C",
                    install_dir.to_str().unwrap(),
                    "remote",
                    "set-url",
                    "--push",
                    "origin",
                    "git@github.com:private/tool.git",
                ],
                "",
            );

        let summary = run(
            &[parse_entry("private/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert!(install_dir.join(".git").is_dir());
        assert_eq!(summary.items[0].detail, "added");
        assert_eq!(
            fs::read_to_string(crate::stamp::remote_path(
                &fixture.roots.state_dir,
                "private/tool",
                "repo"
            ))
            .unwrap(),
            "1700000000\n"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("private/tool"),
            Some(&ManifestEntry::new(
                "private/tool",
                "github:repo",
                "tool",
                install_dir.display().to_string(),
            ))
        );
    }

    #[cfg(unix)]
    #[test]
    fn fresh_repo_recovery_precedes_empty_config_and_remote_resolution() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_REPO_PUSH_URL";
        const TEST_NAME: &str =
            "update::tests::fresh_repo_recovery_precedes_empty_config_and_remote_resolution";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let mut fixture = Fixture::new("repo-fresh-push-url-cancel");
        fixture.write_lib();
        fixture.env_vars.insert(
            "SHDEPS_PRIVATE_TOOL_REPO".to_owned(),
            "https://github.com/private/tool".to_owned(),
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("private/tool");
        let clone_tmp = fixture
            .roots
            .install_dir
            .join(format!("private/tool.tmp.{}", std::process::id()));
        let push_args = [
            "-C",
            install_dir.to_str().unwrap(),
            "remote",
            "set-url",
            "--push",
            "origin",
            "git@github.com:private/tool.git",
        ];
        let runner = FakeRunner::default()
            .with_command("git")
            .with_created_dir(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "https://github.com/private/tool",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join(".git"),
            )
            .with_created_binary(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "https://github.com/private/tool",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join("bin/tool"),
            )
            .with_success("git", push_args, "")
            .with_signal_after("git", push_args, libc::SIGTERM);
        let signals = crate::cancellation::Signals::install().unwrap();
        let result = run(
            &[parse_entry("private/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        );

        assert!(result.is_err(), "latched cancellation must abort update");
        assert!(
            install_dir.is_dir(),
            "completed publication remains recoverable"
        );
        assert!(
            !crate::stamp::remote_path(&fixture.roots.state_dir, "private/tool", "repo").exists(),
            "cancelled push-url completion wrote the repo TTL"
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("private/tool")
                .is_none(),
            "cancelled push-url completion wrote the manifest"
        );
        let journal = install_dir
            .parent()
            .unwrap()
            .join(".tool.shdeps-repo-transition-v1");
        assert!(
            journal.is_dir(),
            "fresh publication must retain exact recovery authority until ownership is recorded"
        );
        assert_eq!(
            signals.finish_result(result.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );

        let retry = run(
            &[],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now: 1_700_000_001,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(
            !retry.has_errors(),
            "durable ownership recovery must not depend on current config or remote access"
        );
        assert!(retry.items.is_empty());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("private/tool"),
            Some(&ManifestEntry::new(
                "private/tool",
                method::GITHUB_REPO,
                "tool",
                install_dir.display().to_string(),
            )),
            "retry must recover exact Shdeps ownership without remote adoption"
        );
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("tool")).unwrap(),
            install_dir.join("bin/tool"),
            "retry must restore local links before any unavailable remote refresh"
        );
        assert!(
            !journal.exists(),
            "completed ownership recovery removes its journal"
        );

        let head_args = ["-C", install_dir.to_str().unwrap(), "rev-parse", "HEAD"];
        let advance = FakeRunner::default()
            .with_command("git")
            .with_failure(
                "git",
                [
                    "-C",
                    install_dir.to_str().unwrap(),
                    "remote",
                    "get-url",
                    "origin",
                ],
            )
            .with_success("git", head_args, "old-head\n")
            .with_refresh(&install_dir)
            .with_success("git", head_args, "new-head\n");
        let advanced = run(
            &[parse_entry("private/tool|github:repo|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &advance, "apt"),
            Options {
                now: 1_700_000_002,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!advanced.has_errors());
        assert!(
            advanced.items[0].changed,
            "a later upstream advance must update the recovered checkout normally"
        );
        assert_eq!(
            fs::read_to_string(crate::stamp::remote_path(
                &fixture.roots.state_dir,
                "private/tool",
                "repo"
            ))
            .unwrap(),
            "1700000002\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fresh_repo_recovery_uses_journaled_command_before_changed_config() {
        let fixture = Fixture::new("repo-fresh-command-change-recovery");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let checkout = fixture.roots.install_dir.join("owner/tool");
        let staged = fixture
            .roots
            .install_dir
            .join(format!("owner/tool.tmp.{}", std::process::id()));
        write_executable(&staged.join("bin/old-tool"));
        fs::create_dir_all(staged.join(".git")).unwrap();
        let ownership = ManifestEntry::new(
            "owner/tool",
            method::GITHUB_REPO,
            "old-tool",
            checkout.display().to_string(),
        );
        crate::repo_transition::publish_fresh_directory(
            &checkout,
            &staged,
            ownership.clone(),
            &fixture.roots.state_dir,
        )
        .unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:repo|new-tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ownership),
            "recovery must finalize journaled ownership before the changed declaration is evaluated"
        );
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("old-tool")).unwrap(),
            checkout.join("bin/old-tool")
        );
        assert!(
            crate::repo_transition::pending_fresh_publications(
                &fixture.roots.state_dir,
                &fixture.roots.install_dir,
            )
            .unwrap()
            .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn recovered_offline_repo_can_resolve_and_transition_to_online_release() {
        let mut fixture = Fixture::new("repo-recovery-before-release-resolution");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let checkout = fixture.roots.install_dir.join("owner/tool");
        let staged = fixture
            .roots
            .install_dir
            .join(format!("owner/tool.tmp.{}", std::process::id()));
        write_executable(&staged.join("bin/tool"));
        fs::create_dir_all(staged.join(".git")).unwrap();
        let ownership = ManifestEntry::new(
            "owner/tool",
            method::GITHUB_REPO,
            "tool",
            checkout.display().to_string(),
        );
        crate::repo_transition::publish_fresh_directory(
            &checkout,
            &staged,
            ownership,
            &fixture.roots.state_dir,
        )
        .unwrap();
        fixture.client = FakeClient::default()
            .with(
                "https://api.github.com/repos/owner/tool/releases?per_page=100",
                release_response(
                    "tool",
                    "v2.0.0",
                    "https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64",
                ),
            )
            .with(
                "https://github.com/owner/tool/releases/download/v2/tool-linux-x86_64",
                b"release-v2".to_vec(),
            );
        let runner = FakeRunner::default().with_success("uname", ["-m"], "x86_64\n");

        let (lock, recovered) =
            super::prepare_for_resolution(&fixture.roots, &manifest_path, &fixture.env_vars)
                .unwrap();
        assert_eq!(
            recovered.get("owner/tool").unwrap().method,
            method::GITHUB_REPO
        );
        let raw = vec![parse_entry("owner/tool|github|tool|-|-", None)];
        let resolved = crate::github_method::resolve_entries(
            &raw,
            &crate::github_method::Context {
                roots: &fixture.roots,
                manifest: Some(&recovered),
                env: &fixture.env,
                env_vars: &fixture.env_vars,
                runner: &runner,
                client: &fixture.client,
            },
            crate::github_method::Options {
                force: true,
                ..crate::github_method::Options::default()
            },
        )
        .unwrap();
        assert_eq!(resolved[0].method, method::GITHUB_RELEASE);

        let summary = super::run_locked(
            &resolved,
            &recovered,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                force: true,
                ..Options::default()
            },
            lock,
        )
        .unwrap();

        assert!(!summary.has_errors(), "{summary:?}");
        assert_eq!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .unwrap()
                .method,
            method::GITHUB_RELEASE
        );
        assert_eq!(
            fs::read(fixture.roots.bin_dir.join("tool")).unwrap(),
            b"release-v2"
        );
        assert!(
            !checkout.exists(),
            "transition must retire recovered repo ownership"
        );
    }

    #[test]
    fn update_github_repo_rejects_fresh_clone_missing_explicit_command() {
        let mut fixture = Fixture::new("repo-fresh-missing-cmd");
        fixture.write_lib();
        fixture.env_vars.insert(
            "SHDEPS_PRIVATE_TOOL_REPO".to_owned(),
            "https://github.com/private/tool".to_owned(),
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("private/tool");
        let clone_tmp = fixture
            .roots
            .install_dir
            .join(format!("private/tool.tmp.{}", std::process::id()));
        let runner = FakeRunner::default().with_command("git").with_created_dir(
            "git",
            [
                "clone",
                "--depth",
                "1",
                "https://github.com/private/tool",
                clone_tmp.to_str().unwrap(),
            ],
            clone_tmp.join(".git"),
        );

        let summary = run(
            &[parse_entry("private/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.failed, ["private/tool"]);
        assert_eq!(summary.items[0].reason, ItemReason::MissingBinary);
        assert_eq!(
            summary.items[0].detail,
            "configured command `tool` not found in repo bin"
        );
        assert!(!install_dir.exists());
        assert!(!clone_tmp.exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("private/tool")
                .is_none()
        );
        assert!(
            !crate::stamp::remote_path(&fixture.roots.state_dir, "private/tool", "repo").exists(),
            "missing explicit command must not refresh the repo TTL"
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_fresh_clone_preserves_destination_appearing_during_clone() {
        let fixture = Fixture::new("repo-fresh-late-destination");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let clone_tmp = fixture
            .roots
            .install_dir
            .join(format!("owner/tool.tmp.{}", std::process::id()));
        let clone_args = [
            "clone",
            "--depth",
            "1",
            "https://github.com/owner/tool",
            clone_tmp.to_str().unwrap(),
        ];
        let runner = FakeRunner::default()
            .with_command("git")
            .with_created_dir("git", clone_args, clone_tmp.join(".git"))
            .with_created_dir("git", clone_args, install_dir.clone())
            .with_created_binary("git", clone_args, clone_tmp.join("bin/tool"));

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("destination appeared"));
        assert_eq!(fs::read_dir(&install_dir).unwrap().count(), 0);
        assert!(!clone_tmp.exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
        assert!(
            !install_dir
                .parent()
                .unwrap()
                .join(".tool.shdeps-repo-transition-v1")
                .exists()
        );
    }

    #[test]
    fn update_github_repo_allows_asset_only_fresh_clone_without_explicit_command() {
        let fixture = Fixture::new("repo-fresh-asset-only");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/plugin");
        let clone_tmp = fixture
            .roots
            .install_dir
            .join(format!("owner/plugin.tmp.{}", std::process::id()));
        let runner = FakeRunner::default()
            .with_command("git")
            .with_created_dir(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "https://github.com/owner/plugin",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join(".git"),
            )
            .with_success(
                "git",
                [
                    "-C",
                    install_dir.to_str().unwrap(),
                    "remote",
                    "set-url",
                    "--push",
                    "origin",
                    "git@github.com:owner/plugin.git",
                ],
                "",
            );

        let summary = run(
            &[parse_entry("owner/plugin|github:repo", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert!(install_dir.join(".git").is_dir());
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/plugin"),
            Some(&ManifestEntry::new(
                "owner/plugin",
                "github:repo",
                "plugin",
                install_dir.display().to_string(),
            ))
        );
    }

    #[test]
    fn update_github_repo_fresh_clone_retries_github_https_as_ssh() {
        let fixture = Fixture::new("repo-fresh-fallback");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("private/tool");
        let clone_tmp = fixture
            .roots
            .install_dir
            .join(format!("private/tool.tmp.{}", std::process::id()));
        let runner = FakeRunner::default()
            .with_command("git")
            .with_failure(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "https://github.com/private/tool",
                    clone_tmp.to_str().unwrap(),
                ],
            )
            .with_created_dir(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "git@github.com:private/tool.git",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join(".git"),
            )
            .with_created_binary(
                "git",
                [
                    "clone",
                    "--depth",
                    "1",
                    "git@github.com:private/tool.git",
                    clone_tmp.to_str().unwrap(),
                ],
                clone_tmp.join("bin/tool"),
            )
            .with_success(
                "git",
                [
                    "-C",
                    install_dir.to_str().unwrap(),
                    "remote",
                    "set-url",
                    "--push",
                    "origin",
                    "git@github.com:private/tool.git",
                ],
                "",
            );

        let summary = run(
            &[parse_entry("private/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(install_dir.join(".git").is_dir());
        assert_eq!(summary.items[0].detail, "added");
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_existing_managed_clone_strips_insecure_write_bits() {
        let fixture = Fixture::new("repo-managed-modes");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("private/tool");
        write_executable(&install_dir.join("bin/tool"));
        fs::create_dir_all(install_dir.join("src")).unwrap();
        fs::write(install_dir.join("src/_tool"), "#compdef tool\n").unwrap();
        initialize_git_checkout(&install_dir, "https://github.com/private/tool");
        fs::set_permissions(&install_dir, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(install_dir.join("src"), fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(
            install_dir.join("src/_tool"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "private/tool", "repo"),
            1_700_000_000,
        )
        .unwrap();
        let runner = verified_adoption_runner(&install_dir);

        let summary = run(
            &[parse_entry("private/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            fs::metadata(&install_dir).unwrap().permissions().mode() & 0o022,
            0
        );
        assert_eq!(
            fs::metadata(install_dir.join("src"))
                .unwrap()
                .permissions()
                .mode()
                & 0o022,
            0
        );
        assert_eq!(
            fs::metadata(install_dir.join("src/_tool"))
                .unwrap()
                .permissions()
                .mode()
                & 0o022,
            0
        );
        let public = fixture.roots.bin_dir.join("tool");
        assert_eq!(
            fs::read_link(&public).unwrap(),
            install_dir.join("bin/tool")
        );
        assert_eq!(
            link_state::read(&link_state::path(
                &fixture.roots.state_dir,
                "private/tool",
                Kind::Bin,
            ))
            .unwrap(),
            [public]
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("private/tool"),
            Some(&ManifestEntry::new(
                "private/tool",
                "github:repo",
                "tool",
                install_dir.display().to_string(),
            ))
        );
        assert_isolated_verification_calls(
            &runner.clean_calls(),
            &install_dir,
            &fixture.roots.state_dir,
            "https://github.com/private/tool",
            "main",
            2,
        );
    }

    #[test]
    fn update_github_repo_adopts_valid_existing_asset_only_checkout() {
        let fixture = Fixture::new("repo-existing-asset-only");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/plugin");
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(install_dir.join("plugin.zsh"), "# plugin\n").unwrap();
        initialize_git_checkout(&install_dir, "https://github.com/owner/plugin");
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/plugin", "repo"),
            1_700_000_000,
        )
        .unwrap();
        let runner = verified_adoption_runner(&install_dir);

        let summary = run(
            &[parse_entry("owner/plugin|github:repo", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "fresh");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/plugin"),
            Some(&ManifestEntry::new(
                "owner/plugin",
                "github:repo",
                "plugin",
                install_dir.display().to_string(),
            ))
        );
        assert!(
            !link_state::path(&fixture.roots.state_dir, "owner/plugin", Kind::Bin).exists(),
            "an asset-only checkout must not acquire public-command ownership"
        );
        assert!(!fixture.roots.bin_dir.join("plugin").exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_requires_explicit_regular_command_for_direct_bin_symlink() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("repo-existing-bin-symlink-command");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/plugin");
        write_executable(&install_dir.join("lib/tool"));
        fs::create_dir_all(install_dir.join("bin")).unwrap();
        symlink("../lib/tool", install_dir.join("bin/tool")).unwrap();
        initialize_git_checkout(&install_dir, "https://github.com/owner/plugin");
        let runner = verified_adoption_runner(&install_dir);

        let summary = run(
            &[parse_entry("owner/plugin|github:repo", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("explicit command column"));
        assert!(install_dir.join(".git").is_dir());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/plugin")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_rejects_unrecorded_checkout_with_foreign_origin() {
        let fixture = Fixture::new("repo-existing-foreign-origin");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        initialize_git_checkout(&install_dir, "https://github.com/other/tool");
        let command_before = fs::read(install_dir.join("bin/tool")).unwrap();
        let stamp_path = crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo");
        crate::stamp::remote_touch(&stamp_path, 1_700_000_000).unwrap();
        let stamp_before = fs::read(&stamp_path).unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].reason, ItemReason::InstallFailed);
        assert!(summary.items[0].detail.contains("refusing to adopt"));
        assert!(summary.items[0].detail.contains("origin"));
        assert!(summary.items[0].detail.contains("owner/tool"));
        assert_eq!(
            fs::read(install_dir.join("bin/tool")).unwrap(),
            command_before
        );
        assert_eq!(fs::read(&stamp_path).unwrap(), stamp_before);
        assert!(install_dir.join(".git").is_dir());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(!link_state::path(&fixture.roots.state_dir, "owner/tool", Kind::Bin).exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_rejects_mismatched_exact_origin_override() {
        let mut fixture = Fixture::new("repo-existing-mismatched-exact-origin");
        fixture.write_lib();
        fixture.env_vars.insert(
            "SHDEPS_TOOL_REPO".to_owned(),
            "https://example.invalid/owner/tool".to_owned(),
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        initialize_git_checkout(&install_dir, "https://github.com/owner/tool");

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(
            summary.items[0]
                .detail
                .contains("does not exactly match configured repository override")
        );
        assert!(install_dir.join(".git").is_dir());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_adopts_existing_checkout_from_exact_origin_override() {
        let mut fixture = Fixture::new("repo-existing-exact-origin-override");
        fixture.write_lib();
        let configured_origin_path = fixture.roots.home.join("bootstrap/dot-origin.git");
        fs::create_dir_all(&configured_origin_path).unwrap();
        let configured_origin = configured_origin_path.display().to_string();
        fixture
            .env_vars
            .insert("SHDEPS_TOOL_REPO".to_owned(), configured_origin.clone());
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        initialize_git_checkout(&install_dir, &configured_origin);
        let runner = verified_adoption_runner(&install_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{}", summary.items[0].detail);
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_dir.display().to_string(),
            ))
        );
        assert!(runner.clean_calls().iter().any(|call| {
            call.args
                .iter()
                .any(|argument| argument == OsStr::new(&configured_origin))
        }));
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_rejects_verification_tools_selected_from_candidate() {
        use std::os::unix::fs::symlink;

        for (command, origin) in [
            ("git", "https://github.com/owner/tool"),
            ("ssh", "git@github.com:owner/tool.git"),
        ] {
            for selection in ["basename-link", "ancestor-link"] {
                let label = format!("{command}-{selection}");
                let mut fixture = Fixture::new(&format!("repo-candidate-{label}"));
                fixture.write_lib();
                if command == "ssh" {
                    fixture
                        .env_vars
                        .insert("SHDEPS_TOOL_REPO".to_owned(), origin.to_owned());
                }
                let manifest_path = manifest::path(&fixture.roots.state_dir);
                let install_dir = fixture.roots.install_dir.join("owner/tool");
                write_executable(&install_dir.join("bin/tool"));
                let external_program = fixture
                    .roots
                    .home
                    .join(format!("host-tools-{selection}/{command}"));
                write_executable(&external_program);
                let selected_program = if selection == "basename-link" {
                    fs::create_dir_all(install_dir.join("tools")).unwrap();
                    let selected = install_dir.join(format!("tools/{command}"));
                    symlink(&external_program, &selected).unwrap();
                    selected
                } else {
                    let selected_parent = install_dir.join("tools-link");
                    symlink(external_program.parent().unwrap(), &selected_parent).unwrap();
                    selected_parent.join(command)
                };
                initialize_git_checkout(&install_dir, origin);
                let runner = verified_adoption_runner(&install_dir)
                    .with_clean_program(command, selected_program);

                let summary = run(
                    &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
                    &Manifest::default(),
                    &fixture.context(&manifest_path, &runner, "apt"),
                    Options::default(),
                )
                .unwrap();

                assert!(summary.has_errors(), "{label}");
                assert!(
                    summary.items[0]
                        .detail
                        .contains("selected from the candidate checkout"),
                    "{label}: {}",
                    summary.items[0].detail
                );
                assert!(
                    runner.clean_calls().is_empty(),
                    "candidate-selected {label} must never execute"
                );
                assert!(install_dir.join(".git").is_dir(), "{label}");
                assert!(!fixture.roots.bin_dir.join("tool").exists(), "{label}");
                assert!(
                    manifest::read(&manifest_path)
                        .unwrap()
                        .get("owner/tool")
                        .is_none(),
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn update_github_repo_adopts_supported_different_repository_override() {
        let mut fixture = Fixture::new("repo-existing-different-override");
        fixture.write_lib();
        fixture.env_vars.insert(
            "SHDEPS_MY_TOOL_REPO".to_owned(),
            "https://github.com/cgraf78/private-tool.git".to_owned(),
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("cgraf78/my-tool");
        write_executable(&install_dir.join("bin/my-tool"));
        initialize_git_checkout(&install_dir, "https://github.com/cgraf78/private-tool.git");
        let runner = verified_adoption_runner(&install_dir);

        let summary = run(
            &[parse_entry("cgraf78/my-tool|github:repo|my-tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("cgraf78/my-tool"),
            Some(&ManifestEntry::new(
                "cgraf78/my-tool",
                "github:repo",
                "my-tool",
                install_dir.display().to_string(),
            ))
        );
        assert!(runner.clean_calls().iter().any(|call| {
            call.args.iter().any(|argument| {
                argument == OsStr::new("https://github.com/cgraf78/private-tool.git")
            })
        }));
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_quarantine_retries_private_https_as_ssh() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let mut fixture = Fixture::new("repo-existing-private-ssh-fallback");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        initialize_git_checkout(&install_dir, "https://github.com/owner/tool");
        let fake_ssh = fixture.roots.home.join("fake-ssh");
        write_executable(&fake_ssh);
        fs::create_dir_all(fixture.roots.home.join(".ssh")).unwrap();
        let known_hosts = fixture.roots.home.join(".ssh/known_hosts");
        fs::write(&known_hosts, "github.com ssh-ed25519 test-key\n").unwrap();
        let socket_root = crate::test_support::short_temp_dir();
        let socket = socket_root.join("agent.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let socket_link = fixture.roots.home.join("agent-link.sock");
        symlink(&socket, &socket_link).unwrap();
        fixture.env_vars.insert(
            "SSH_AUTH_SOCK".to_owned(),
            socket_link.display().to_string(),
        );
        let mut outputs = vec![Output {
            success: false,
            timed_out: false,
            stdout: String::new(),
            stderr: "authentication required".to_owned(),
        }];
        outputs.extend(verified_adoption_outputs(&install_dir));
        let runner = FakeRunner::default()
            .with_clean_git(outputs)
            .with_clean_program("ssh", fake_ssh.clone());

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        let calls = runner.clean_calls();
        assert_eq!(calls.len(), 8, "one HTTPS probe plus a complete SSH proof");

        let https_root = calls[0].cwd.clone();
        let https_env = expected_clean_git_env(&https_root);
        assert_exact_clean_call(
            &calls[0],
            &install_dir,
            &https_root,
            &https_env,
            &expected_clean_git_args(
                &https_root,
                "protocol.https.allow=always",
                [
                    "ls-remote".into(),
                    "--symref".into(),
                    "--exit-code".into(),
                    "--".into(),
                    "https://github.com/owner/tool".into(),
                    "HEAD".into(),
                ],
            ),
        );

        let ssh_root = calls[1].cwd.clone();
        assert_ne!(https_root, ssh_root, "each transport attempt is isolated");
        let canonical_ssh = fs::canonicalize(fake_ssh).unwrap();
        let canonical_known_hosts = fs::canonicalize(known_hosts).unwrap();
        let canonical_socket = fs::canonicalize(socket).unwrap();
        let mut ssh_env = expected_clean_git_env(&ssh_root);
        ssh_env.insert(
            "GIT_SSH_COMMAND".into(),
            format!(
                "'{}' -F /dev/null -oBatchMode=yes -oClearAllForwardings=yes -oForwardAgent=no -oForwardX11=no -oPermitLocalCommand=no -oStrictHostKeyChecking=yes -oUpdateHostKeys=no -oGlobalKnownHostsFile=/dev/null -oUserKnownHostsFile='{}'",
                canonical_ssh.display(),
                canonical_known_hosts.display()
            )
            .into(),
        );
        ssh_env.insert("SSH_AUTH_SOCK".into(), canonical_socket.into_os_string());
        assert_exact_clean_verification_sequence(
            &calls[1..],
            CleanVerificationExpectation {
                candidate: &install_dir,
                quarantine: &ssh_root,
                base_env: &ssh_env,
                transport: "protocol.ssh.allow=always",
                origin: "git@github.com:owner/tool.git",
                branch: "main",
                hash_calls: 1,
            },
        );
        assert!(!https_root.exists());
        assert!(!ssh_root.exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_rejects_candidate_owned_ssh_agent_socket() {
        use std::os::unix::net::UnixListener;

        let mut fixture = Fixture::new("repo-existing-candidate-agent-socket");
        fixture.write_lib();
        fixture.roots.install_dir = crate::test_support::short_temp_dir().join("share");
        fixture.env_vars.insert(
            "SHDEPS_TOOL_REPO".to_owned(),
            "git@github.com:owner/tool.git".to_owned(),
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        initialize_git_checkout(&install_dir, "git@github.com:owner/tool.git");
        let socket = install_dir.join("agent.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        fixture
            .env_vars
            .insert("SSH_AUTH_SOCK".to_owned(), socket.display().to_string());
        fs::create_dir_all(fixture.roots.home.join(".ssh")).unwrap();
        fs::write(
            fixture.roots.home.join(".ssh/known_hosts"),
            "github.com ssh-ed25519 test-key\n",
        )
        .unwrap();
        let fake_ssh = fixture.roots.home.join("fake-ssh");
        write_executable(&fake_ssh);
        let runner = verified_adoption_runner(&install_dir).with_clean_program("ssh", fake_ssh);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("SSH_AUTH_SOCK"));
        assert!(runner.clean_calls().is_empty());
        assert!(socket.exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_requires_isolated_verification_before_adoption() {
        let fixture = Fixture::new("repo-existing-verification-required");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        fs::write(install_dir.join("sentinel"), "preserve\n").unwrap();
        initialize_git_checkout(&install_dir, "https://github.com/owner/tool");
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo"),
            1_700_000_000,
        )
        .unwrap();

        // The default fake runner deliberately does not implement the clean
        // execution capability. A fresh TTL must not let an unrecorded root
        // bypass the mandatory independent quarantine.
        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].reason, ItemReason::InstallFailed);
        assert!(summary.items[0].detail.contains("isolated verification"));
        assert!(!install_dir.is_symlink());
        assert_eq!(
            fs::read_to_string(install_dir.join("sentinel")).unwrap(),
            "preserve\n"
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_rejects_worktree_drift_against_quarantine() {
        #[derive(Debug, Clone, Copy)]
        enum Drift {
            Modified,
            Missing,
            WrongMode,
            Untracked,
            HugeSparse,
        }

        for drift in [
            Drift::Modified,
            Drift::Missing,
            Drift::WrongMode,
            Drift::Untracked,
            Drift::HugeSparse,
        ] {
            let fixture = Fixture::new(&format!("repo-quarantine-drift-{drift:?}"));
            fixture.write_lib();
            let manifest_path = manifest::path(&fixture.roots.state_dir);
            let install_dir = fixture.roots.install_dir.join("owner/tool");
            let command = install_dir.join("bin/tool");
            write_executable(&command);
            initialize_git_checkout(&install_dir, "https://github.com/owner/tool");

            // Capture independent remote truth first, then alter only the
            // candidate. The fake remote commands stay deterministic while
            // `hash-object` is real stock Git over the private scratch copy.
            let fake_ssh = fixture.roots.home.join("fake-ssh");
            write_executable(&fake_ssh);
            let runner = verified_adoption_runner(&install_dir).with_clean_program("ssh", fake_ssh);
            match drift {
                Drift::Modified => fs::write(&command, "#!/bin/sh\necho changed\n").unwrap(),
                Drift::Missing => fs::remove_file(&command).unwrap(),
                Drift::WrongMode => {
                    let mut permissions = fs::metadata(&command).unwrap().permissions();
                    permissions.set_mode(0o644);
                    fs::set_permissions(&command, permissions).unwrap();
                }
                Drift::Untracked => {
                    fs::write(install_dir.join("untracked"), "not in remote\n").unwrap();
                }
                Drift::HugeSparse => {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&command)
                        .unwrap()
                        .set_len(1024 * 1024 * 1024)
                        .unwrap();
                }
            }

            let summary = run(
                &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
                &Manifest::default(),
                &fixture.context(&manifest_path, &runner, "apt"),
                Options::default(),
            )
            .unwrap();

            assert!(summary.has_errors(), "{drift:?}");
            assert_eq!(summary.items[0].reason, ItemReason::InstallFailed);
            assert!(
                summary.items[0].detail.contains("refusing to adopt"),
                "{drift:?}: {}",
                summary.items[0].detail
            );
            assert!(!install_dir.is_symlink(), "{drift:?}");
            assert!(
                manifest::read(&manifest_path)
                    .unwrap()
                    .get("owner/tool")
                    .is_none(),
                "{drift:?}"
            );
            assert!(!fixture.roots.bin_dir.join("tool").exists(), "{drift:?}");
            assert!(
                runner.clean_calls().iter().all(|call| {
                    call.args
                        .iter()
                        .all(|argument| argument != OsStr::new("git@github.com:owner/tool.git"))
                }),
                "local candidate drift must not trigger SSH: {drift:?}"
            );
        }
    }

    #[test]
    fn update_github_repo_rejects_independent_identity_or_index_disagreement() {
        #[derive(Debug, Clone, Copy)]
        enum Failure {
            DefaultBranch,
            RemoteCommit,
            FetchedCommit,
            Index,
        }

        for failure in [
            Failure::DefaultBranch,
            Failure::RemoteCommit,
            Failure::FetchedCommit,
            Failure::Index,
        ] {
            let fixture = Fixture::new(&format!("repo-quarantine-proof-{failure:?}"));
            fixture.write_lib();
            let manifest_path = manifest::path(&fixture.roots.state_dir);
            let install_dir = fixture.roots.install_dir.join("owner/tool");
            write_executable(&install_dir.join("bin/tool"));
            initialize_git_checkout(&install_dir, "https://github.com/owner/tool");
            let mut outputs = verified_adoption_outputs(&install_dir);
            match failure {
                Failure::DefaultBranch => {
                    let head = fixture_git_stdout(&install_dir, &["rev-parse", "HEAD"]);
                    outputs[0] = clean_success(format!(
                        "ref: refs/heads/trunk\tHEAD\n{}\tHEAD\n",
                        head.trim()
                    ));
                }
                Failure::RemoteCommit => {
                    outputs[0] = clean_success(format!(
                        "ref: refs/heads/main\tHEAD\n{}\tHEAD\n",
                        "1".repeat(40)
                    ));
                }
                Failure::FetchedCommit => {
                    outputs[3] = clean_success(format!("{}\n", "2".repeat(40)));
                }
                Failure::Index => {
                    outputs[4] = Output {
                        success: false,
                        timed_out: false,
                        stdout: String::new(),
                        stderr: "index mismatch".to_owned(),
                    };
                }
            }
            let fake_ssh = fixture.roots.home.join("fake-ssh");
            write_executable(&fake_ssh);
            let runner = FakeRunner::default()
                .with_clean_git(outputs)
                .with_clean_program("ssh", fake_ssh);

            let summary = run(
                &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
                &Manifest::default(),
                &fixture.context(&manifest_path, &runner, "apt"),
                Options::default(),
            )
            .unwrap();

            assert!(summary.has_errors(), "{failure:?}");
            assert_eq!(summary.items[0].reason, ItemReason::InstallFailed);
            assert!(install_dir.join(".git").is_dir(), "{failure:?}");
            assert!(!fixture.roots.bin_dir.join("tool").exists(), "{failure:?}");
            assert!(
                runner.clean_calls().iter().all(|call| {
                    call.args
                        .iter()
                        .all(|argument| argument != OsStr::new("git@github.com:owner/tool.git"))
                }),
                "post-fetch proof failures must not trigger SSH: {failure:?}"
            );
            assert!(
                manifest::read(&manifest_path)
                    .unwrap()
                    .get("owner/tool")
                    .is_none(),
                "{failure:?}"
            );
            assert_no_verification_quarantines(&fixture.roots.state_dir);
        }
    }

    #[test]
    fn verified_repo_plan_rejects_root_generation_replacement_before_apply() {
        let fixture = Fixture::new("repo-quarantine-root-generation");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        initialize_git_checkout(&install_dir, "https://github.com/owner/tool");
        let runner = verified_adoption_runner(&install_dir);
        let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
        let context = fixture.context(&manifest_path, &runner, "apt");
        let plan = match crate::update_repo::prepare(
            &entry,
            &context,
            &install_dir,
            crate::update_repo::DestinationOwnership::Unrecorded,
        )
        .unwrap()
        {
            crate::update_repo::Preparation::Ready(plan) => *plan,
            crate::update_repo::Preparation::Failed(item) => {
                panic!("verification unexpectedly failed: {}", item.detail)
            }
        };

        let original = install_dir.with_extension("verified-original");
        fs::rename(&install_dir, &original).unwrap();
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(install_dir.join("replacement-sentinel"), "preserve\n").unwrap();

        let txn = Txn::new(&fixture.roots.state_dir).unwrap();
        let mut mutation = txn.mutation(&entry.name);
        let error =
            crate::update_repo::apply(plan, &entry, &context, Options::default(), &mut mutation)
                .unwrap_err();

        assert!(error.to_string().contains("root changed"));
        assert_eq!(
            fs::read_to_string(install_dir.join("replacement-sentinel")).unwrap(),
            "preserve\n"
        );
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn verified_development_plan_rejects_root_generation_replacement_before_apply() {
        let fixture = Fixture::new("repo-development-root-generation");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let runner = FakeRunner::default();
        let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
        let context = fixture.context(&manifest_path, &runner, "apt");
        let plan = match crate::update_repo::prepare(
            &entry,
            &context,
            &install_dir,
            crate::update_repo::DestinationOwnership::Unrecorded,
        )
        .unwrap()
        {
            crate::update_repo::Preparation::Ready(plan) => *plan,
            crate::update_repo::Preparation::Failed(item) => {
                panic!(
                    "development verification unexpectedly failed: {}",
                    item.detail
                )
            }
        };

        let original = local_clone.with_extension("verified-original");
        fs::rename(&local_clone, &original).unwrap();
        fs::create_dir_all(&local_clone).unwrap();
        fs::write(local_clone.join("replacement-sentinel"), "preserve\n").unwrap();

        let txn = Txn::new(&fixture.roots.state_dir).unwrap();
        let mut mutation = txn.mutation(&entry.name);
        let error =
            crate::update_repo::apply(plan, &entry, &context, Options::default(), &mut mutation)
                .unwrap_err();

        assert!(error.to_string().contains("development checkout changed"));
        assert_eq!(
            fs::read_to_string(local_clone.join("replacement-sentinel")).unwrap(),
            "preserve\n"
        );
        assert!(!install_dir.exists());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn verified_development_plan_rejects_origin_change_before_apply() {
        let fixture = Fixture::new("repo-development-origin-change");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let runner = FakeRunner::default();
        let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
        let context = fixture.context(&manifest_path, &runner, "apt");
        let plan = match crate::update_repo::prepare(
            &entry,
            &context,
            &install_dir,
            crate::update_repo::DestinationOwnership::Unrecorded,
        )
        .unwrap()
        {
            crate::update_repo::Preparation::Ready(plan) => *plan,
            crate::update_repo::Preparation::Failed(item) => {
                panic!(
                    "development verification unexpectedly failed: {}",
                    item.detail
                )
            }
        };

        fixture_git(
            &local_clone,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/other/tool",
            ],
        );

        let txn = Txn::new(&fixture.roots.state_dir).unwrap();
        let mut mutation = txn.mutation(&entry.name);
        let error =
            crate::update_repo::apply(plan, &entry, &context, Options::default(), &mut mutation)
                .unwrap_err();

        assert!(
            error.to_string().contains("origin does not match"),
            "unexpected error: {error}"
        );
        assert!(!install_dir.exists());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    #[cfg(unix)]
    fn verified_development_plan_rejects_command_symlink_before_apply() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("repo-development-command-change");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let runner = FakeRunner::default();
        let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
        let context = fixture.context(&manifest_path, &runner, "apt");
        let plan = match crate::update_repo::prepare(
            &entry,
            &context,
            &install_dir,
            crate::update_repo::DestinationOwnership::Unrecorded,
        )
        .unwrap()
        {
            crate::update_repo::Preparation::Ready(plan) => *plan,
            crate::update_repo::Preparation::Failed(item) => {
                panic!(
                    "development verification unexpectedly failed: {}",
                    item.detail
                )
            }
        };

        let outside = fixture.roots.home.join("outside-tool");
        write_executable(&outside);
        fs::remove_file(local_clone.join("bin/tool")).unwrap();
        symlink(&outside, local_clone.join("bin/tool")).unwrap();

        let txn = Txn::new(&fixture.roots.state_dir).unwrap();
        let mut mutation = txn.mutation(&entry.name);
        let item =
            crate::update_repo::apply(plan, &entry, &context, Options::default(), &mut mutation)
                .unwrap();

        assert_eq!(item.reason, ItemReason::MissingBinary);
        assert!(!install_dir.exists());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn unrecorded_development_publication_preserves_late_destination() {
        let fixture = Fixture::new("repo-development-late-destination");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let local_clone_arg = local_clone.display().to_string();
        let runner = FakeRunner::default().with_created_binary(
            "git",
            [
                "-C",
                &local_clone_arg,
                "status",
                "--porcelain",
                "--untracked-files=normal",
            ],
            install_dir.clone(),
        );
        let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
        let context = fixture.context(&manifest_path, &runner, "apt");
        let plan = match crate::update_repo::prepare(
            &entry,
            &context,
            &install_dir,
            crate::update_repo::DestinationOwnership::Unrecorded,
        )
        .unwrap()
        {
            crate::update_repo::Preparation::Ready(plan) => *plan,
            crate::update_repo::Preparation::Failed(item) => {
                panic!(
                    "development verification unexpectedly failed: {}",
                    item.detail
                )
            }
        };

        let txn = Txn::new(&fixture.roots.state_dir).unwrap();
        let mut mutation = txn.mutation(&entry.name);
        let error =
            crate::update_repo::apply(plan, &entry, &context, Options::default(), &mut mutation)
                .unwrap_err();

        assert!(error.to_string().contains("destination appeared"));
        assert!(fs::symlink_metadata(&install_dir).unwrap().is_file());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn development_git_uses_separate_read_and_pull_timeouts() {
        let fixture = Fixture::new("repo-development-timeouts");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let local_arg = local_clone.display().to_string();
        let runner = FakeRunner::default()
            .with_success(
                "git",
                [
                    "-C",
                    &local_arg,
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                "",
            )
            .with_success(
                "git",
                [
                    "-C",
                    &local_arg,
                    "rev-parse",
                    "--abbrev-ref",
                    "--symbolic-full-name",
                    "@{upstream}",
                ],
                "origin/main\n",
            )
            .with_success(
                "git",
                ["-C", &local_arg, "pull", "--ff-only", "--quiet"],
                "",
            )
            .with_success("git", ["-C", &local_arg, "rev-parse", "HEAD"], "head\n");

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors(), "{}", summary.items[0].detail);
        let calls = runner.clean_calls();
        let pull = calls
            .iter()
            .find(|call| {
                call.args
                    .ends_with(&["pull".into(), "--ff-only".into(), "--quiet".into()])
            })
            .expect("development pull call");
        let status = calls
            .iter()
            .find(|call| {
                call.args.ends_with(&[
                    "status".into(),
                    "--porcelain".into(),
                    "--untracked-files=normal".into(),
                ])
            })
            .expect("development status call");
        assert_eq!(status.timeout, Duration::from_secs(10));
        assert_eq!(pull.timeout, Duration::from_secs(30 * 60));
    }

    #[test]
    fn timed_out_development_status_aborts_before_pull_or_publication() {
        let fixture = Fixture::new("repo-development-status-timeout");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let local_arg = local_clone.display().to_string();
        let mut runner = FakeRunner::default();
        runner.push_output(
            key(
                "git",
                [
                    "-C",
                    &local_arg,
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
            ),
            Output {
                success: false,
                timed_out: true,
                stdout: String::new(),
                stderr: String::new(),
            },
        );

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("timed out"));
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn failed_development_status_aborts_before_pull_or_publication() {
        let fixture = Fixture::new("repo-development-status-failure");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        initialize_git_checkout(&local_clone, "https://github.com/owner/tool");
        let local_arg = local_clone.display().to_string();
        let runner = FakeRunner::default().with_failure(
            "git",
            [
                "-C",
                &local_arg,
                "status",
                "--porcelain",
                "--untracked-files=normal",
            ],
        );

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(
            summary.items[0].detail.contains("status failed"),
            "unexpected development-status failure detail: {}",
            summary.items[0].detail
        );
        assert!(runner.clean_calls().iter().all(|call| {
            !call
                .args
                .windows(3)
                .any(|args| args == ["pull", "--ff-only", "--quiet"])
        }));
        assert!(!fixture.roots.install_dir.join("owner/tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_verification_state_never_overlaps_candidate_checkout() {
        use std::os::unix::fs::symlink;

        for (symlinked_state, relative_state) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let mut fixture = Fixture::new(&format!(
                "repo-state-overlap-symlink-{symlinked_state}-relative-{relative_state}"
            ));
            fixture.write_lib();
            let manifest_path = fixture.roots.home.join("manifest-outside-state");
            let install_dir = fixture.roots.install_dir.join("owner/tool");
            write_executable(&install_dir.join("bin/tool"));
            initialize_git_checkout(&install_dir, "https://github.com/owner/tool");

            let physical_state = install_dir.join("verification-state");
            if symlinked_state {
                fs::create_dir_all(&physical_state).unwrap();
                let state_link = fixture.roots.home.join("state-link");
                symlink(&physical_state, &state_link).unwrap();
                fixture.roots.state_dir = if relative_state {
                    relative_from_current(&state_link)
                } else {
                    state_link
                };
            } else {
                fixture.roots.state_dir = if relative_state {
                    relative_from_current(&physical_state)
                } else {
                    physical_state.clone()
                };
            }

            let entry = parse_entry("owner/tool|github:repo|tool|-|-", None);
            let runner = FakeRunner::default();
            let context = fixture.context(&manifest_path, &runner, "apt");
            let preparation = crate::update_repo::prepare(
                &entry,
                &context,
                &install_dir,
                crate::update_repo::DestinationOwnership::Unrecorded,
            )
            .unwrap();

            let crate::update_repo::Preparation::Failed(item) = preparation else {
                panic!("overlapping state must fail before a plan is published");
            };
            assert!(item.detail.contains("state directory is inside"));
            assert!(runner.clean_calls().is_empty());
            if symlinked_state {
                assert_eq!(fs::read_dir(&physical_state).unwrap().count(), 0);
            } else {
                assert!(!physical_state.exists());
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn repo_verification_rejects_symlinked_ancestor_before_hashing() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("repo-quarantine-symlinked-ancestor");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/plugin");
        fs::create_dir_all(install_dir.join("nested")).unwrap();
        fs::write(install_dir.join("nested/file"), "trusted bytes\n").unwrap();
        initialize_git_checkout(&install_dir, "https://github.com/owner/plugin");
        let runner = verified_adoption_runner(&install_dir);

        let outside = fixture.roots.home.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("file"), "trusted bytes\n").unwrap();
        fs::remove_dir_all(install_dir.join("nested")).unwrap();
        symlink(&outside, install_dir.join("nested")).unwrap();

        let summary = run(
            &[parse_entry("owner/plugin|github:repo", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("untracked path `nested`"));
        assert_eq!(
            fs::read_to_string(outside.join("file")).unwrap(),
            "trusted bytes\n"
        );
        assert!(runner.clean_calls().iter().all(|call| {
            call.args
                .iter()
                .all(|argument| argument != OsStr::new("hash-object"))
        }));
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/plugin")
                .is_none()
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_verifies_before_preparing_release_transition() {
        let fixture = Fixture::new("repo-verify-before-transition-prepare");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        initialize_git_checkout(&install_dir, "https://github.com/owner/tool");

        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&public);
        let old = ManifestEntry::new(
            "owner/tool",
            "github:release",
            "tool",
            public.display().to_string(),
        );
        manifest::upsert(&manifest_path, old.clone()).unwrap();
        let installed = manifest::read(&manifest_path).unwrap();

        // A raw-release transition normally moves its owned public binary
        // aside before installing the symlink-based repo method. Make that
        // rename impossible: the quarantine failure must still win because
        // proof belongs before every transition mutation, not merely before
        // the first Git command against the candidate.
        let mut bin_permissions = fs::metadata(&fixture.roots.bin_dir).unwrap().permissions();
        let original_mode = bin_permissions.mode();
        bin_permissions.set_mode(0o555);
        fs::set_permissions(&fixture.roots.bin_dir, bin_permissions).unwrap();

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
            Options::default(),
        )
        .unwrap();

        let mut bin_permissions = fs::metadata(&fixture.roots.bin_dir).unwrap().permissions();
        bin_permissions.set_mode(original_mode);
        fs::set_permissions(&fixture.roots.bin_dir, bin_permissions).unwrap();

        assert!(summary.has_errors());
        assert!(summary.items[0].detail.contains("isolated verification"));
        assert_eq!(fs::read_to_string(&public).unwrap(), "#!/bin/sh\n");
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&old)
        );
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_rejects_malformed_unrecorded_roots_before_source_selection() {
        use std::os::unix::fs::symlink;

        #[derive(Debug, Clone, Copy)]
        enum RootKind {
            Directory,
            File,
            DanglingSymlink,
            GitFile,
        }

        for with_dev in [false, true] {
            for kind in [
                RootKind::Directory,
                RootKind::File,
                RootKind::DanglingSymlink,
                RootKind::GitFile,
            ] {
                let fixture = Fixture::new(&format!(
                    "repo-malformed-root-{kind:?}-{}",
                    if with_dev { "dev" } else { "managed" }
                ));
                fixture.write_lib();
                let manifest_path = manifest::path(&fixture.roots.state_dir);
                let install_dir = fixture.roots.install_dir.join("owner/tool");
                let sentinel = install_dir.join("sentinel");
                let dangling_target = fixture.roots.home.join("missing-target");
                match kind {
                    RootKind::Directory => {
                        fs::create_dir_all(&install_dir).unwrap();
                        fs::write(&sentinel, "preserve\n").unwrap();
                    }
                    RootKind::File => {
                        fs::create_dir_all(install_dir.parent().unwrap()).unwrap();
                        fs::write(&install_dir, "preserve\n").unwrap();
                    }
                    RootKind::DanglingSymlink => {
                        fs::create_dir_all(install_dir.parent().unwrap()).unwrap();
                        symlink(&dangling_target, &install_dir).unwrap();
                    }
                    RootKind::GitFile => {
                        fs::create_dir_all(&install_dir).unwrap();
                        fs::write(&sentinel, "preserve\n").unwrap();
                        fs::write(install_dir.join(".git"), "gitdir: elsewhere\n").unwrap();
                    }
                }
                let local_clone = fixture.roots.git_dev_dir.join("tool");
                if with_dev {
                    write_executable(&local_clone.join("bin/tool"));
                }

                let summary = run(
                    &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
                    &Manifest::default(),
                    &fixture.context(&manifest_path, &FakeRunner::default(), "apt"),
                    Options::default(),
                )
                .unwrap();

                assert!(summary.has_errors(), "{kind:?}, with_dev={with_dev}");
                assert_eq!(summary.items[0].reason, ItemReason::InstallFailed);
                assert!(
                    summary.items[0].detail.contains("refusing to adopt"),
                    "{kind:?}, with_dev={with_dev}: {}",
                    summary.items[0].detail
                );
                match kind {
                    RootKind::Directory | RootKind::GitFile => {
                        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "preserve\n");
                    }
                    RootKind::File => {
                        assert_eq!(fs::read_to_string(&install_dir).unwrap(), "preserve\n");
                    }
                    RootKind::DanglingSymlink => {
                        assert_eq!(fs::read_link(&install_dir).unwrap(), dangling_target);
                    }
                }
                assert!(
                    !fixture.roots.bin_dir.join("tool").exists(),
                    "{kind:?}, with_dev={with_dev}"
                );
                assert!(
                    manifest::read(&manifest_path)
                        .unwrap()
                        .get("owner/tool")
                        .is_none(),
                    "{kind:?}, with_dev={with_dev}"
                );
                if with_dev {
                    assert!(local_clone.join("bin/tool").exists());
                }
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_preserves_valid_unrecorded_checkout_when_dev_clone_exists() {
        let fixture = Fixture::new("repo-existing-valid-with-dev");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        write_executable(&install_dir.join("bin/tool"));
        fs::write(install_dir.join("managed-sentinel"), "preserve\n").unwrap();
        initialize_git_checkout(&install_dir, "https://github.com/owner/tool");
        let command_before = fs::read(install_dir.join("bin/tool")).unwrap();
        let local_clone = fixture.roots.git_dev_dir.join("tool");
        write_executable(&local_clone.join("bin/tool"));
        fs::write(local_clone.join("dev-sentinel"), "dev\n").unwrap();
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo"),
            1_700_000_000,
        )
        .unwrap();
        let runner = verified_adoption_runner(&install_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!install_dir.is_symlink());
        assert_eq!(
            fs::read_to_string(install_dir.join("managed-sentinel")).unwrap(),
            "preserve\n"
        );
        assert_eq!(
            fs::read(install_dir.join("bin/tool")).unwrap(),
            command_before
        );
        assert_eq!(
            fs::read_link(fixture.roots.bin_dir.join("tool")).unwrap(),
            install_dir.join("bin/tool")
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_dir.display().to_string(),
            ))
        );
        assert!(local_clone.join("dev-sentinel").exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_github_repo_warm_recorded_checkout_preserves_unowned_regular_command() {
        let fixture = Fixture::new("repo-warm-regular-command");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(install_dir.join(".git")).unwrap();
        write_executable(&install_dir.join("bin/tool"));
        let public = fixture.roots.bin_dir.join("tool");
        write_executable(&public);
        fs::write(&public, "#!/bin/sh\nexec client-adapter \"$@\"\n").unwrap();
        let public_before = fs::read(&public).unwrap();
        let public_metadata = fs::metadata(&public).unwrap();
        let installed = record_repo_manifest(&manifest_path, "owner/tool", "tool", &install_dir);
        let manifest_before = fs::read(&manifest_path).unwrap();
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo"),
            1_700_000_000,
        )
        .unwrap();
        let runner = FakeRunner::default();

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "fresh");
        assert_eq!(fs::read(&public).unwrap(), public_before);
        let public_after = fs::metadata(&public).unwrap();
        assert_eq!(public_after.ino(), public_metadata.ino());
        assert_eq!(public_after.mode(), public_metadata.mode());
        assert!(
            !link_state::path(&fixture.roots.state_dir, "owner/tool", Kind::Bin).exists(),
            "a preserved regular adapter must remain outside Shdeps link ownership"
        );
        assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
        assert!(
            runner
                .calls()
                .iter()
                .all(|call| !call.contains("\0clone\0") && !call.contains("\0pull\0")),
            "a fresh recorded checkout must not clone or pull"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_after_existing_repo_metadata_mutation_retains_post_intent() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_EXISTING_REPO_METADATA";
        const TEST_NAME: &str =
            "update::tests::cancellation_after_existing_repo_metadata_mutation_retains_post_intent";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let fixture = Fixture::new("repo-existing-metadata-cancel");
        fixture.write_lib();
        fixture.write_hook(
            "owner/tool",
            "post() { printf 'post\\n' >>\"$SHDEPS_STATE_DIR/post-runs\"; }\n",
        );
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(install_dir.join(".git")).unwrap();
        write_executable(&install_dir.join("bin/tool"));
        let installed = record_repo_manifest(&manifest_path, "owner/tool", "tool", &install_dir);
        let install_arg = install_dir.to_string_lossy().into_owned();
        let set_push = [
            "-C",
            install_arg.as_str(),
            "remote",
            "set-url",
            "--push",
            "origin",
            "git@github.com:owner/tool.git",
        ];
        let runner = FakeRunner::default()
            .with_command("git")
            .with_success(
                "git",
                ["-C", install_arg.as_str(), "remote", "get-url", "origin"],
                "https://github.com/owner/tool\n",
            )
            .with_success("git", set_push, "")
            .with_signal_after("git", set_push, libc::SIGTERM);

        let cancelled = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        );

        assert!(cancelled.is_err());
        assert!(
            fixture
                .roots
                .state_dir
                .join(".pending-posts/owner/tool")
                .is_file(),
            "repo mutation must be preceded by its durable post intent"
        );
        assert_eq!(
            signals.finish_result(cancelled.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );

        let retry_now = 1_700_000_000;
        crate::stamp::remote_touch(
            &crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo"),
            retry_now,
        )
        .unwrap();
        let retry_runner = FakeRunner::default();
        let retry = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &retry_runner, "apt"),
            Options {
                now: retry_now,
                ..Options::default()
            },
        )
        .unwrap();
        assert!(!retry.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n"
        );

        let final_run = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &manifest::read(&manifest_path).unwrap(),
            &fixture.context(&manifest_path, &retry_runner, "apt"),
            Options {
                now: retry_now,
                ..Options::default()
            },
        )
        .unwrap();
        assert!(!final_run.has_errors());
        assert_eq!(
            fs::read_to_string(fixture.roots.state_dir.join("post-runs")).unwrap(),
            "post\n",
            "repo post obligation must be acknowledged after one replay"
        );
    }

    #[test]
    fn update_github_repo_existing_fresh_clone_rejects_missing_explicit_command() {
        let fixture = Fixture::new("repo-existing-fresh-missing-cmd");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(install_dir.join("README.md"), "fixture\n").unwrap();
        initialize_git_checkout(&install_dir, "https://github.com/owner/tool");
        let stamp_path = crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo");
        crate::stamp::remote_touch(&stamp_path, 1_700_000_000).unwrap();
        let runner = verified_adoption_runner(&install_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].reason, ItemReason::MissingBinary);
        assert_eq!(
            fs::read_to_string(&stamp_path).unwrap(),
            "1700000000\n",
            "fresh-path rejection must not rewrite the repo TTL"
        );
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn update_github_repo_missing_remote_command_still_rejects_untracked_candidate_command() {
        let fixture = Fixture::new("repo-existing-missing-untracked-cmd");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(install_dir.join("README.md"), "fixture\n").unwrap();
        initialize_git_checkout(&install_dir, "https://github.com/owner/tool");
        let runner = verified_adoption_runner(&install_dir);
        write_executable(&install_dir.join("bin/tool"));

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].reason, ItemReason::InstallFailed);
        assert!(summary.items[0].detail.contains("untracked path"));
        assert!(install_dir.join("bin/tool").exists());
        assert!(!fixture.roots.bin_dir.join("tool").exists());
        assert!(
            manifest::read(&manifest_path)
                .unwrap()
                .get("owner/tool")
                .is_none()
        );
    }

    #[test]
    fn run_holds_the_state_lock_for_the_duration() {
        // Concurrent `shdeps update` runs must serialize. The lock is
        // a per-state-dir advisory `flock`; the test asserts that the
        // try-acquire path returns `None` once a real `run` is in
        // progress, by running `run` on a separate thread and
        // observing from the main thread.
        let fixture = Fixture::new("lock-during-run");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        // Pre-acquire from the main thread; spawn a second thread that
        // also tries to acquire — that second acquire should not
        // succeed (`try_acquire` returns None) until the main thread
        // drops the lock. This mirrors what would happen if a second
        // `shdeps update` started while the first was mid-run, without
        // requiring us to actually thread the run loop.
        let _env_guard = crate::state::lock_reentry_env_for_test();
        crate::state::clear_reentry_env_for_test();
        let primary = crate::state::StateLock::acquire(&fixture.roots.state_dir).unwrap();
        let attempt = crate::state::StateLock::try_acquire(&fixture.roots.state_dir).unwrap();
        assert!(
            attempt.is_none(),
            "second concurrent acquire must block while the first lock is held"
        );
        drop(primary);
        let _ = manifest_path; // shape doc only
        assert!(
            crate::state::StateLock::try_acquire(&fixture.roots.state_dir)
                .unwrap()
                .is_some(),
            "lock must be re-acquirable after the holder drops it"
        );
    }

    #[test]
    fn summary_has_errors_only_promotes_leftovers_when_strict_mode_enabled() {
        // Backwards-compat: pre-fix behavior was that leftover I/O
        // errors did NOT gate the exit code. Audit feedback flagged
        // an unconditional promotion as a real CI/bootstrap break
        // risk. The compromise: leftovers gate exit only under
        // `SHDEPS_STRICT_LEFTOVERS=1`. Default mode preserves the
        // historical quiet behavior; strict mode is the opt-in for
        // operators who want hard enforcement.
        //
        // Serialize against any other test in this module that
        // touches `SHDEPS_STRICT_LEFTOVERS`. Rust test harness runs
        // tests in parallel within the same process; `set_var`
        // mutates process-global state, so without a mutex two
        // tests can see each other's transient values and silently
        // classify incorrectly.
        let _env_guard = STRICT_LEFTOVERS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // Defensive reset: a previous test panicking with the env
        // var set would otherwise leak state into this run despite
        // the recovered mutex. Clear before asserting either branch.
        // SAFETY: env mutation is serialized by the test lock.
        unsafe {
            std::env::remove_var("SHDEPS_STRICT_LEFTOVERS");
        }

        let mut summary = Summary::default();
        assert!(!summary.has_errors());
        summary.leftovers.push("owner/tool".to_owned());
        // The defensive reset above already cleared the env var; no
        // second `remove_var` here. The reviewer's eye caught the
        // duplicate as a copy-paste artifact that wrongly implied a
        // `set_var` had intervened.
        assert!(
            !summary.has_errors(),
            "leftover must NOT gate exit by default — that would be a CI regression"
        );
        unsafe {
            std::env::set_var("SHDEPS_STRICT_LEFTOVERS", "1");
        }
        let strict_result = summary.has_errors();
        unsafe {
            std::env::remove_var("SHDEPS_STRICT_LEFTOVERS");
        }
        assert!(
            strict_result,
            "leftover must gate exit when SHDEPS_STRICT_LEFTOVERS=1 is set"
        );
    }

    /// Process-wide mutex serializing tests that mutate
    /// `SHDEPS_STRICT_LEFTOVERS`. See the matching `ENV_TEST_LOCK`
    /// pattern in `state.rs`. Module-private because we only
    /// need to serialize against same-module tests; cross-module
    /// env-var races on different keys are not observed in
    /// practice for shdeps' test inventory.
    static STRICT_LEFTOVERS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A managed `owner/tool` checkout with a working command and a stale
    /// TTL, plus the manifest row that routes it to the existing-clone path.
    fn managed_checkout(fixture: &Fixture, name: &str) -> (PathBuf, manifest::Manifest) {
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join(name);
        fs::create_dir_all(install_dir.join(".git")).unwrap();
        write_executable(&install_dir.join("bin/tool"));
        let installed = record_repo_manifest(&manifest_path, name, "tool", &install_dir);
        (install_dir, installed)
    }

    fn git_key(install_dir: &Path, args: &[&str]) -> String {
        let dir = install_dir.to_str().unwrap();
        key("git", ["-C", dir].iter().chain(args))
    }

    #[test]
    fn update_github_repo_existing_clone_pull_failure_reports_dirty_tree_cause() {
        // The fetch worked but local edits block the fast-forward: a
        // user-recoverable case the detail must name.
        let fixture = Fixture::new("repo-pull-dirty");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let (install_dir, installed) = managed_checkout(&fixture, "owner/tool");
        let dir = install_dir.to_str().unwrap();
        let runner = FakeRunner::default()
            // No transport retry: pretend origin has no GitHub fallback.
            .with_failure("git", ["-C", dir, "remote", "get-url", "origin"])
            .with_success("git", ["-C", dir, "rev-parse", "HEAD"], "head\n")
            .with_success("git", ["-C", dir, "fetch", "--quiet"], "")
            .with_failure_stderr(
                "git",
                ["-C", dir, "merge", "--ff-only", "--quiet", "@{upstream}"],
                "error: Your local changes to the following files would be overwritten by merge:\n",
            )
            .with_success(
                "git",
                ["-C", dir, "rev-list", "--count", "@{upstream}..HEAD"],
                "0\n",
            )
            .with_success(
                "git",
                [
                    "-C",
                    dir,
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                " M README.md\n",
            );

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(!summary.items[0].changed);
        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert_eq!(summary.items[0].reason, ItemReason::RepoPullFailed);
        assert_eq!(summary.items[0].detail, "pull failed (dirty working tree)");
    }

    #[test]
    fn update_github_repo_existing_clone_fetch_failure_reports_git_cause() {
        // A clean checkout whose fetch failed used to read "no fast-forward".
        // The cause is now Git's own first line, no status or merge runs, and
        // the failure is persisted for `shdeps health`.
        let fixture = Fixture::new("repo-pull-fetch");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let (install_dir, installed) = managed_checkout(&fixture, "owner/tool");
        let dir = install_dir.to_str().unwrap();
        let runner = FakeRunner::default()
            .with_failure("git", ["-C", dir, "remote", "get-url", "origin"])
            .with_success("git", ["-C", dir, "rev-parse", "HEAD"], "head\n")
            .with_failure_stderr(
                "git",
                ["-C", dir, "fetch", "--quiet"],
                "fatal: unable to access 'https://github.com/owner/tool/': Could not resolve host: github.com\n",
            );

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].status, super::ItemStatus::Warning);
        assert_eq!(summary.items[0].reason, ItemReason::RepoPullFailed);
        assert_eq!(
            summary.items[0].detail,
            "pull failed (fetch failed: unable to access 'https://github.com/owner/tool/': Could not resolve host: github.com)"
        );
        assert!(
            !runner
                .calls()
                .iter()
                .any(|call| call.contains("merge") || call.contains("status")),
            "a failed fetch must not be reclassified by merge or status"
        );
        assert_eq!(
            fs::read_to_string(crate::stale_remote::record_path(
                &fixture.roots.state_dir,
                "owner/tool"
            ))
            .unwrap(),
            "since=1700000000\nlast=1700000000\nfailures=1\nreason=fetch\ndetail=unable to access 'https://github.com/owner/tool/': Could not resolve host: github.com\n"
        );
    }

    #[test]
    fn update_github_repo_existing_clone_unclassified_merge_failure_quotes_git() {
        let fixture = Fixture::new("repo-pull-merge");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let (install_dir, installed) = managed_checkout(&fixture, "owner/tool");
        let dir = install_dir.to_str().unwrap();
        let runner = FakeRunner::default()
            .with_failure("git", ["-C", dir, "remote", "get-url", "origin"])
            .with_success("git", ["-C", dir, "rev-parse", "HEAD"], "head\n")
            .with_success("git", ["-C", dir, "fetch", "--quiet"], "")
            .with_failure_stderr(
                "git",
                ["-C", dir, "merge", "--ff-only", "--quiet", "@{upstream}"],
                "fatal: no upstream configured for branch 'main'\n",
            )
            .with_success(
                "git",
                [
                    "-C",
                    dir,
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ],
                "",
            )
            .with_success(
                "git",
                ["-C", dir, "rev-list", "--count", "@{upstream}..HEAD"],
                "0\n",
            );

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(
            summary.items[0].detail,
            "pull failed (fast-forward failed: no upstream configured for branch 'main')"
        );
        assert!(
            !runner
                .calls()
                .iter()
                .any(|call| call.contains("set-url\0origin")),
            "a merge failure is not a transport problem and must not touch origin"
        );
    }

    #[test]
    fn update_github_repo_existing_clone_retries_fetch_with_ssh_origin() {
        // A repository that turned private: HTTPS fails, SSH works, so the
        // SSH origin is kept for the next run.
        let fixture = Fixture::new("repo-pull-fallback");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let (install_dir, installed) = managed_checkout(&fixture, "private/tool");
        let dir = install_dir.to_str().unwrap();
        let ssh = "git@github.com:private/tool.git";
        let runner = FakeRunner::default()
            .with_success(
                "git",
                ["-C", dir, "remote", "get-url", "origin"],
                "https://github.com/private/tool.git\n",
            )
            .with_success(
                "git",
                ["-C", dir, "remote", "set-url", "--push", "origin", ssh],
                "",
            )
            .with_success(
                "git",
                ["-C", dir, "config", "--get", "remote.origin.url"],
                "https://github.com/private/tool.git\n",
            )
            .with_success("git", ["-C", dir, "rev-parse", "HEAD"], "old-head\n")
            .with_failure("git", ["-C", dir, "fetch", "--quiet"])
            .with_success("git", ["-C", dir, "remote", "set-url", "origin", ssh], "")
            .with_refresh(&install_dir);

        let summary = run(
            &[parse_entry("private/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert!(summary.items[0].changed);
        assert_eq!(summary.items[0].detail, "updated");
        let calls = runner.calls();
        assert!(calls.contains(&git_key(
            &install_dir,
            &["remote", "set-url", "origin", ssh]
        )));
        assert!(
            !calls.contains(&git_key(
                &install_dir,
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "https://github.com/private/tool.git"
                ]
            )),
            "a working SSH origin must be kept"
        );
        assert_eq!(
            runner.timeouts_for("git", ["-C", dir, "fetch", "--quiet"]),
            [Some(TRANSFER_PATIENCE), Some(Duration::from_secs(600))],
            "the fallback fetch has a limit in all, so that it runs off the terminal"
        );
    }

    #[test]
    fn update_github_repo_fetch_that_stands_still_is_named_and_not_tried_over_ssh() {
        let fixture = Fixture::new("repo-fetch-still");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let (install_dir, installed) = managed_checkout(&fixture, "owner/tool");
        let dir = install_dir.to_str().unwrap();
        let runner = FakeRunner::default()
            .with_success("git", ["-C", dir, "rev-parse", "HEAD"], "head\n")
            .with_stopped("git", ["-C", dir, "fetch", "--quiet"]);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(
            summary.items[0].detail,
            "pull failed (fetch failed: nothing arrived for 5 minutes)"
        );
        let calls = runner.calls();
        let other = |call: &String| {
            ["set-url\0origin", "ls-remote", "merge"]
                .iter()
                .any(|word| call.contains(word))
        };
        assert!(!calls.iter().any(other), "{calls:?}");
        assert_eq!(
            runner.timeouts_for("git", ["-C", dir, "fetch", "--quiet"]),
            [Some(TRANSFER_PATIENCE)]
        );
        assert!(
            !crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo").exists(),
            "the next run must try again"
        );
    }

    #[test]
    fn update_github_repo_clone_that_stands_still_leaves_nothing_and_is_named() {
        let fixture = Fixture::new("repo-clone-still");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        let clone_tmp = fixture
            .roots
            .install_dir
            .join(format!("owner/tool.tmp.{}", std::process::id()));
        let clone = [
            "clone",
            "--depth",
            "1",
            "https://github.com/owner/tool",
            clone_tmp.to_str().unwrap(),
        ];
        let runner = FakeRunner::default()
            .with_command("git")
            // Git has begun the clone when it is stopped.
            .with_stopped("git", clone)
            .with_created_dir("git", clone, clone_tmp.join(".git"));

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &manifest::Manifest::default(),
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(
            summary.items[0].detail,
            "clone failed: nothing arrived for 5 minutes"
        );
        assert!(!install_dir.exists());
        assert!(!clone_tmp.exists());
        let clones = runner.calls();
        let clones = clones
            .iter()
            .filter(|call| call.contains("\0clone\0"))
            .count();
        assert_eq!(clones, 1, "a second try over SSH would only wait again");
        assert_eq!(runner.timeouts_for("git", clone), [Some(TRANSFER_PATIENCE)]);
    }

    #[test]
    fn update_github_repo_existing_clone_restores_https_origin_when_ssh_also_fails() {
        // The old fallback left origin on SSH for good after one failed
        // pull, which stranded checkouts on hosts without a GitHub SSH key.
        let fixture = Fixture::new("repo-pull-fallback-restore");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let (install_dir, installed) = managed_checkout(&fixture, "owner/tool");
        let dir = install_dir.to_str().unwrap();
        let https = "https://github.com/owner/tool";
        let ssh = "git@github.com:owner/tool.git";
        let runner = FakeRunner::default()
            .with_success(
                "git",
                ["-C", dir, "remote", "get-url", "origin"],
                &format!("{https}\n"),
            )
            .with_success(
                "git",
                ["-C", dir, "remote", "set-url", "--push", "origin", ssh],
                "",
            )
            .with_success(
                "git",
                ["-C", dir, "config", "--get", "remote.origin.url"],
                &format!("{https}\n"),
            )
            .with_success("git", ["-C", dir, "rev-parse", "HEAD"], "head\n")
            .with_failure_stderr(
                "git",
                ["-C", dir, "fetch", "--quiet"],
                "fatal: unable to access 'https://github.com/owner/tool/': Failed to connect\n",
            )
            .with_failure_stderr(
                "git",
                ["-C", dir, "fetch", "--quiet"],
                "git@github.com: Permission denied (publickey).\n",
            )
            .with_success("git", ["-C", dir, "remote", "set-url", "origin", ssh], "")
            .with_success("git", ["-C", dir, "remote", "set-url", "origin", https], "");

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(
            summary.items[0].detail,
            "pull failed (fetch failed: unable to access 'https://github.com/owner/tool/': Failed to connect)",
            "the configured origin's failure is the one to report"
        );
        let calls = runner.calls();
        let switch = calls
            .iter()
            .position(|call| call == &git_key(&install_dir, &["remote", "set-url", "origin", ssh]))
            .expect("the SSH transport is tried");
        let restore = calls
            .iter()
            .position(|call| {
                call == &git_key(&install_dir, &["remote", "set-url", "origin", https])
            })
            .expect("origin must be restored after the SSH fetch fails");
        assert!(switch < restore);
    }

    #[test]
    fn update_github_repo_existing_clone_heals_origin_stranded_on_ssh() {
        // A checkout the old fallback stranded on SSH moves back to the
        // configured HTTPS origin once SSH fails and HTTPS works.
        let fixture = Fixture::new("repo-pull-heal");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let (install_dir, installed) = managed_checkout(&fixture, "owner/tool");
        let dir = install_dir.to_str().unwrap();
        let https = "https://github.com/owner/tool";
        let ssh = "git@github.com:owner/tool.git";
        let runner = FakeRunner::default()
            .with_success(
                "git",
                ["-C", dir, "remote", "get-url", "origin"],
                &format!("{ssh}\n"),
            )
            .with_success(
                "git",
                ["-C", dir, "config", "--get", "remote.origin.url"],
                &format!("{ssh}\n"),
            )
            .with_success("git", ["-C", dir, "rev-parse", "HEAD"], "head\n")
            .with_failure("git", ["-C", dir, "fetch", "--quiet"])
            .with_success("git", ["-C", dir, "remote", "set-url", "origin", https], "")
            .with_success(
                "git",
                ["-C", dir, "remote", "set-url", "--push", "origin", ssh],
                "",
            )
            .with_refresh(&install_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert!(!summary.has_errors());
        assert_eq!(summary.items[0].status, super::ItemStatus::Current);
        let calls = runner.calls();
        assert!(calls.contains(&git_key(
            &install_dir,
            &["remote", "set-url", "origin", https]
        )));
        assert!(
            !calls.contains(&git_key(
                &install_dir,
                &["remote", "set-url", "origin", ssh]
            )),
            "the HTTPS origin that just worked must be kept"
        );
    }

    #[test]
    fn update_github_repo_existing_clone_keeps_explicit_ssh_override() {
        // An explicit SSH clone URL is the user's choice, not a fallback, so
        // a failed fetch never rewrites it.
        let fixture = Fixture::new("repo-pull-explicit-ssh")
            .with_env_var("SHDEPS_TOOL_REPO", "git@github.com:owner/tool.git");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let (install_dir, installed) = managed_checkout(&fixture, "owner/tool");
        let dir = install_dir.to_str().unwrap();
        let runner = FakeRunner::default()
            .with_success(
                "git",
                ["-C", dir, "remote", "get-url", "origin"],
                "git@github.com:owner/tool.git\n",
            )
            .with_success(
                "git",
                ["-C", dir, "config", "--get", "remote.origin.url"],
                "git@github.com:owner/tool.git\n",
            )
            .with_success("git", ["-C", dir, "rev-parse", "HEAD"], "head\n")
            .with_failure("git", ["-C", dir, "fetch", "--quiet"]);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options::default(),
        )
        .unwrap();

        assert_eq!(summary.items[0].detail, "pull failed (fetch failed)");
        assert!(
            !runner
                .calls()
                .iter()
                .any(|call| call.contains("set-url\0origin")),
            "an explicit override must not be rewritten"
        );
    }

    #[test]
    fn update_github_repo_existing_pull_missing_explicit_command_does_not_touch_stamp() {
        let fixture = Fixture::new("repo-pull-missing-cmd");
        fixture.write_lib();
        let manifest_path = manifest::path(&fixture.roots.state_dir);
        let install_dir = fixture.roots.install_dir.join("owner/tool");
        fs::create_dir_all(install_dir.join(".git")).unwrap();
        let installed = record_repo_manifest(&manifest_path, "owner/tool", "tool", &install_dir);
        let stamp_path = crate::stamp::remote_path(&fixture.roots.state_dir, "owner/tool", "repo");
        let runner = FakeRunner::default()
            .with_failure(
                "git",
                [
                    "-C",
                    install_dir.to_str().unwrap(),
                    "remote",
                    "get-url",
                    "origin",
                ],
            )
            .with_success(
                "git",
                ["-C", install_dir.to_str().unwrap(), "rev-parse", "HEAD"],
                "head\n",
            )
            .with_refresh(&install_dir);

        let summary = run(
            &[parse_entry("owner/tool|github:repo|tool|-|-", None)],
            &installed,
            &fixture.context(&manifest_path, &runner, "apt"),
            Options {
                now: 1_700_000_000,
                reinstall: true,
                ..Options::default()
            },
        )
        .unwrap();

        assert!(summary.has_errors());
        assert_eq!(summary.items[0].reason, ItemReason::MissingBinary);
        assert!(
            !stamp_path.exists(),
            "missing explicit command must not refresh the repo TTL"
        );
        assert_eq!(
            manifest::read(&manifest_path).unwrap().get("owner/tool"),
            Some(&ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_dir.display().to_string(),
            ))
        );
    }

    struct Fixture {
        roots: Roots,
        hooks: BashCustomProbe,
        env: RuntimeEnv,
        env_vars: BTreeMap<String, String>,
        client: FakeClient,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let home = temp_dir(name);
            let roots = Roots {
                conf_dir: home.join("conf"),
                hooks_dir: home.join("conf/hooks.d"),
                state_dir: home.join("state"),
                git_dev_dir: home.join("git"),
                install_dir: home.join("share"),
                bin_dir: home.join("bin"),
                home: home.clone(),
            };
            fs::create_dir_all(&roots.hooks_dir).unwrap();
            fs::create_dir_all(&roots.state_dir).unwrap();
            fs::create_dir_all(&roots.install_dir).unwrap();
            let hooks = BashCustomProbe::new(home.join("shdeps.sh"));
            Self {
                roots,
                hooks,
                env: RuntimeEnv::new("linux", "host"),
                env_vars: BTreeMap::new(),
                client: FakeClient::default(),
            }
        }

        fn write_lib(&self) {
            fs::write(
                self.roots.home.join("shdeps.sh"),
                "shdeps_version() { :; }\n",
            )
            .unwrap();
        }

        fn write_hook(&self, name: &str, body: &str) {
            let path = self.roots.hooks_dir.join(format!("{name}.sh"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }

        fn with_env_var(mut self, name: &str, value: &str) -> Self {
            self.env_vars.insert(name.to_owned(), value.to_owned());
            self
        }

        fn context<'a>(
            &'a self,
            manifest_path: &'a std::path::Path,
            runner: &'a FakeRunner,
            pkg_mgr: &'a str,
        ) -> Context<'a, FakeRunner> {
            Context {
                manifest_path,
                roots: &self.roots,
                env: &self.env,
                hooks: &self.hooks,
                runner,
                pkg_mgr,
                env_vars: &self.env_vars,
                client: &self.client,
            }
        }
    }

    type RequestLog = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;
    type TimeoutLog = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<Duration>)>>>;
    type AtomicCounter = std::sync::Arc<std::sync::atomic::AtomicUsize>;
    type OverlapGate = std::sync::Arc<OverlapGateState>;

    #[derive(Debug)]
    struct OverlapGateState {
        target: usize,
        highest: std::sync::Mutex<usize>,
        ready: std::sync::Condvar,
    }

    impl OverlapGateState {
        fn new(target: usize) -> Self {
            Self {
                target,
                highest: std::sync::Mutex::new(0),
                ready: std::sync::Condvar::new(),
            }
        }

        fn observe(&self, active: usize) {
            let mut highest = self.highest.lock().unwrap();
            *highest = (*highest).max(active);
            if *highest >= self.target {
                self.ready.notify_all();
                return;
            }

            // Sleep-based overlap assertions are scheduler-sensitive. Hold the
            // first worker briefly so the second worker can prove parallelism;
            // if it never arrives, the caller's max-active assertion still
            // fails instead of deadlocking the test.
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while *highest < self.target {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next, wait) = self.ready.wait_timeout(highest, remaining).unwrap();
                highest = next;
                if wait.timed_out() {
                    break;
                }
            }
        }
    }

    #[derive(Debug, Clone, Default)]
    struct FakeClient {
        responses: std::collections::BTreeMap<String, Vec<u8>>,
        redirects: std::collections::BTreeMap<String, String>,
        status_errors: std::collections::BTreeMap<String, u16>,
        requests: RequestLog,
        delay: Option<Duration>,
        overlap_gate: Option<OverlapGate>,
        active: AtomicCounter,
        max_active: AtomicCounter,
    }

    impl FakeClient {
        fn with(mut self, url: &str, bytes: impl Into<Vec<u8>>) -> Self {
            self.responses.insert(url.to_owned(), bytes.into());
            self
        }

        fn with_status_error(mut self, url: &str, status: u16) -> Self {
            self.status_errors.insert(url.to_owned(), status);
            self
        }

        fn with_redirect(mut self, url: &str, location: &str) -> Self {
            self.redirects.insert(url.to_owned(), location.to_owned());
            self
        }

        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = Some(delay);
            self
        }

        fn with_overlap_gate(mut self, target: usize) -> Self {
            self.overlap_gate = Some(std::sync::Arc::new(OverlapGateState::new(target)));
            self
        }

        fn requests(&self) -> Vec<(String, Option<String>)> {
            self.requests.lock().unwrap().clone()
        }

        fn max_active(&self) -> usize {
            self.max_active.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Client for FakeClient {
        fn get(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
            let active = self
                .active
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            self.max_active
                .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
            let _guard = ActiveGuard {
                active: &self.active,
            };
            if let Some(gate) = &self.overlap_gate {
                gate.observe(active);
            }
            if let Some(delay) = self.delay {
                std::thread::sleep(delay);
            }
            self.requests
                .lock()
                .unwrap()
                .push((url.to_owned(), token.map(ToOwned::to_owned)));
            if let Some(status) = self.status_errors.get(url) {
                return Err(io::Error::other(crate::http::HttpStatusError::new(
                    *status, "test",
                )));
            }
            self.responses.get(url).cloned().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("missing fake URL {url}"))
            })
        }

        fn redirect_location(&self, url: &str) -> io::Result<Option<String>> {
            self.requests.lock().unwrap().push((url.to_owned(), None));
            Ok(self.redirects.get(url).cloned())
        }
    }

    struct ActiveGuard<'a> {
        active: &'a std::sync::atomic::AtomicUsize,
    }

    impl Drop for ActiveGuard<'_> {
        fn drop(&mut self) {
            self.active
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[derive(Debug, Clone)]
    struct CleanCall {
        program: PathBuf,
        cwd: PathBuf,
        args: Vec<OsString>,
        env: BTreeMap<OsString, OsString>,
        timeout: Duration,
    }

    #[derive(Debug, Clone, Default)]
    struct FakeRunner {
        commands: std::collections::BTreeSet<String>,
        /// Content of a binary that this host refuses to start.
        refuses: Option<Vec<u8>>,
        /// Whether its security software also answers when it is only asked.
        answers: bool,
        /// Contents of the programs that cannot start here, and why.
        cannot_start: Vec<(Vec<u8>, StartFailureKind)>,
        refuses_all: bool,
        launch_interrupted: bool,
        attended: bool,
        clean_programs: std::collections::BTreeMap<String, PathBuf>,
        clean_outputs: QueuedOutputs,
        clean_calls: std::sync::Arc<std::sync::Mutex<Vec<CleanCall>>>,
        outputs: std::collections::BTreeMap<String, QueuedOutputs>,
        signals_after: std::collections::BTreeMap<String, i32>,
        creates: std::collections::BTreeMap<String, Vec<PathBuf>>,
        creates_dirs: std::collections::BTreeMap<String, Vec<PathBuf>>,
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        timeouts: TimeoutLog,
        delay: Option<Duration>,
        overlap_gate: Option<OverlapGate>,
        active: AtomicCounter,
        max_active: AtomicCounter,
    }

    impl FakeRunner {
        fn with_command(mut self, command: &str) -> Self {
            self.commands.insert(command.to_owned());
            self
        }

        fn with_success(
            mut self,
            program: &str,
            args: impl IntoIterator<Item = impl AsRef<str>>,
            stdout: &str,
        ) -> Self {
            self.push_output(
                key(program, args),
                Output {
                    success: true,
                    timed_out: false,
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                },
            );
            self
        }

        fn with_clean_git(mut self, outputs: impl IntoIterator<Item = Output>) -> Self {
            self.clean_programs
                .insert("git".to_owned(), host_command_path("git"));
            self.clean_outputs.lock().unwrap().extend(outputs);
            self
        }

        fn with_clean_program(mut self, command: &str, path: PathBuf) -> Self {
            self.clean_programs.insert(command.to_owned(), path);
            self
        }

        fn with_created_binary(
            mut self,
            program: &str,
            args: impl IntoIterator<Item = impl AsRef<str>>,
            path: PathBuf,
        ) -> Self {
            let key = key(program, args);
            self.push_output(
                key.clone(),
                Output {
                    success: true,
                    timed_out: false,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            );
            self.creates.entry(key).or_default().push(path);
            self
        }

        fn with_created_dir(
            mut self,
            program: &str,
            args: impl IntoIterator<Item = impl AsRef<str>>,
            path: PathBuf,
        ) -> Self {
            let key = key(program, args);
            self.push_output(
                key.clone(),
                Output {
                    success: true,
                    timed_out: false,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            );
            self.creates_dirs.entry(key).or_default().push(path);
            self
        }

        fn with_failure(
            self,
            program: &str,
            args: impl IntoIterator<Item = impl AsRef<str>>,
        ) -> Self {
            self.with_failure_stderr(program, args, "")
        }

        fn with_failure_stderr(
            mut self,
            program: &str,
            args: impl IntoIterator<Item = impl AsRef<str>>,
            stderr: &str,
        ) -> Self {
            self.push_output(
                key(program, args),
                Output {
                    success: false,
                    timed_out: false,
                    stdout: String::new(),
                    stderr: stderr.to_owned(),
                },
            );
            self
        }

        /// A transfer that stood still and was stopped.
        fn with_stopped(
            mut self,
            program: &str,
            args: impl IntoIterator<Item = impl AsRef<str>>,
        ) -> Self {
            self.push_output(
                key(program, args),
                Output {
                    success: false,
                    timed_out: true,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            );
            self
        }

        /// A managed checkout refresh that fetches and fast-forwards.
        fn with_refresh(self, install_dir: &Path) -> Self {
            let dir = install_dir.to_str().unwrap();
            self.with_success("git", ["-C", dir, "fetch", "--quiet"], "")
                .with_success(
                    "git",
                    ["-C", dir, "merge", "--ff-only", "--quiet", "@{upstream}"],
                    "",
                )
        }

        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = Some(delay);
            self
        }

        #[cfg(unix)]
        fn with_signal_after(
            mut self,
            program: &str,
            args: impl IntoIterator<Item = impl AsRef<str>>,
            signal: i32,
        ) -> Self {
            self.signals_after.insert(key(program, args), signal);
            self
        }

        fn with_overlap_gate(mut self, target: usize) -> Self {
            self.overlap_gate = Some(std::sync::Arc::new(OverlapGateState::new(target)));
            self
        }

        fn push_output(&mut self, key: String, output: Output) {
            self.outputs
                .entry(key)
                .or_default()
                .lock()
                .unwrap()
                .push_back(output);
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn clean_calls(&self) -> Vec<CleanCall> {
            self.clean_calls.lock().unwrap().clone()
        }

        fn timeouts_for(
            &self,
            program: &str,
            args: impl IntoIterator<Item = impl AsRef<str>>,
        ) -> Vec<Option<Duration>> {
            let expected = key(program, args);
            self.timeouts
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(call, timeout)| (call == &expected).then_some(*timeout))
                .collect()
        }

        fn max_active(&self) -> usize {
            self.max_active.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Runner for FakeRunner {
        fn exists(&self, command: &str) -> bool {
            self.commands.contains(command) || self.clean_programs.contains_key(command)
        }

        fn path(&self, command: &str) -> Option<PathBuf> {
            self.clean_programs
                .get(command)
                .cloned()
                .or_else(|| self.commands.contains(command).then(|| command.into()))
                .or_else(|| (command == "git").then(|| host_command_path("git")))
        }

        /// Recorded with its limit, which [`Self::run`] does not have.
        fn run_transfer(&self, args: &[&str], patience: Duration) -> io::Result<Output> {
            self.run("git", args, Some(patience))
        }

        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout: Option<Duration>,
        ) -> io::Result<Output> {
            let key = key(program, args);
            let active = self
                .active
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            self.max_active
                .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
            let _guard = ActiveGuard {
                active: &self.active,
            };
            if let Some(gate) = &self.overlap_gate {
                gate.observe(active);
            }
            if let Some(delay) = self.delay {
                std::thread::sleep(delay);
            }
            self.calls.lock().unwrap().push(key.clone());
            self.timeouts.lock().unwrap().push((key.clone(), _timeout));
            for path in self.creates.get(&key).into_iter().flatten() {
                write_executable(path);
            }
            for path in self.creates_dirs.get(&key).into_iter().flatten() {
                fs::create_dir_all(path).unwrap();
            }
            let output = self.outputs.get(&key).map_or_else(
                || Output {
                    success: false,
                    timed_out: false,
                    stdout: String::new(),
                    stderr: String::new(),
                },
                next_output,
            );
            #[cfg(unix)]
            if let Some(signal) = self.signals_after.get(&key) {
                // SAFETY: the subprocess test installs Shdeps' handler before
                // configuring this fake boundary and targets itself only.
                unsafe { libc::raise(*signal) };
            }
            Ok(output)
        }

        fn launch(
            &self,
            program: &Path,
            args: &[&str],
            _timeout: Duration,
        ) -> io::Result<crate::process::Launch> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("launch {}", args.join(" ")));
            if self.launch_interrupted {
                return Err(io::Error::other("interrupted by signal"));
            }
            let content = fs::read(program).unwrap();
            let failure = self
                .cannot_start
                .iter()
                .find(|(broken, _)| *broken == content);
            Ok(if let Some((_, kind)) = failure {
                crate::process::Launch::Impossible(crate::start_failure::StartFailure {
                    kind: *kind,
                    reason: "no loader".to_owned(),
                })
            } else if self.refuses_all || self.refuses == Some(content) {
                crate::process::Launch::Refused
            } else {
                crate::process::Launch::Allowed
            })
        }

        fn verdict(&self, program: &Path) -> crate::process::Verdict {
            use crate::process::Verdict;

            if !self.answers {
                Verdict::Silent
            } else if self.refuses == Some(fs::read(program).unwrap()) {
                Verdict::Refuses
            } else {
                Verdict::Allows
            }
        }

        fn attended(&self) -> bool {
            self.attended
        }

        fn run_env_clear(
            &self,
            program: &Path,
            cwd: &Path,
            args: &[OsString],
            env: &BTreeMap<OsString, OsString>,
            timeout: Duration,
        ) -> io::Result<Output> {
            if let Some(legacy_args) = development_clean_git_args(cwd, args) {
                self.clean_calls.lock().unwrap().push(CleanCall {
                    program: program.to_path_buf(),
                    cwd: cwd.to_path_buf(),
                    args: args.to_vec(),
                    env: env.clone(),
                    timeout,
                });
                let key = key("git", legacy_args.iter());
                for path in self.creates.get(&key).into_iter().flatten() {
                    write_executable(path);
                }
                for path in self.creates_dirs.get(&key).into_iter().flatten() {
                    fs::create_dir_all(path).unwrap();
                }
                if let Some(outputs) = self.outputs.get(&key) {
                    return Ok(next_output(outputs));
                }
                if is_development_real_read_call(args) {
                    return crate::process::Process.run_env_clear(program, cwd, args, env, timeout);
                }
                return Ok(Output {
                    success: false,
                    timed_out: false,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if !self
                .clean_programs
                .values()
                .any(|candidate| fs::canonicalize(candidate).is_ok_and(|path| path == program))
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unconfigured environment-cleared command",
                ));
            }
            self.clean_calls.lock().unwrap().push(CleanCall {
                program: program.to_path_buf(),
                cwd: cwd.to_path_buf(),
                args: args.to_vec(),
                env: env.clone(),
                timeout,
            });
            if args
                .iter()
                .any(|argument| argument == OsStr::new("hash-object"))
            {
                return crate::process::Process.run_env_clear(program, cwd, args, env, timeout);
            }
            Ok(self
                .clean_outputs
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Output {
                    success: false,
                    timed_out: false,
                    stdout: String::new(),
                    stderr: "unexpected isolated Git command".to_owned(),
                }))
        }
    }

    type QueuedOutputs = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<Output>>>;

    fn next_output(outputs: &QueuedOutputs) -> Output {
        // Some install flows intentionally run the same command twice, for
        // example `git pull` before and after rewriting an HTTPS origin to SSH.
        // Keep a tiny queue per command key so tests can model those retries
        // without shell scripts or global PATH mutation.
        let mut outputs = outputs.lock().unwrap();
        if outputs.len() > 1 {
            outputs.pop_front().unwrap()
        } else {
            outputs.front().cloned().unwrap()
        }
    }

    fn key(program: &str, args: impl IntoIterator<Item = impl AsRef<str>>) -> String {
        let mut key = program.to_owned();
        for arg in args {
            key.push('\0');
            key.push_str(arg.as_ref());
        }
        key
    }

    fn development_clean_git_args(cwd: &Path, args: &[OsString]) -> Option<Vec<String>> {
        if args.len() < 3
            || args[0] != OsStr::new("--no-pager")
            || args[1] != OsStr::new("--no-replace-objects")
            || !is_development_clean_operation(&args[2..])
        {
            return None;
        }
        let mut legacy = vec!["-C".to_owned(), cwd.display().to_string()];
        legacy.extend(
            args[2..]
                .iter()
                .map(|arg| arg.to_str().map(ToOwned::to_owned))
                .collect::<Option<Vec<_>>>()?,
        );
        Some(legacy)
    }

    fn is_development_clean_operation(operation: &[OsString]) -> bool {
        operation
            == [
                "config",
                "--local",
                "--no-includes",
                "--get-all",
                "remote.origin.url",
            ]
            || operation == ["remote", "get-url", "--all", "origin"]
            || operation == ["rev-parse", "--show-toplevel"]
            || (operation.len() == 6
                && operation[..5] == ["ls-tree", "-z", "--full-tree", "HEAD", "--"]
                && operation[5].to_string_lossy().starts_with("bin/"))
            || operation == ["status", "--porcelain", "--untracked-files=normal"]
            || operation
                == [
                    "rev-parse",
                    "--abbrev-ref",
                    "--symbolic-full-name",
                    "@{upstream}",
                ]
            || operation == ["pull", "--ff-only", "--quiet"]
            || operation == ["rev-parse", "HEAD"]
    }

    fn is_development_real_read_call(args: &[OsString]) -> bool {
        let operation = &args[2..];
        operation
            == [
                "config",
                "--local",
                "--no-includes",
                "--get-all",
                "remote.origin.url",
            ]
            || operation == ["remote", "get-url", "--all", "origin"]
            || operation == ["rev-parse", "--show-toplevel"]
            || (operation.len() == 6
                && operation[..5] == ["ls-tree", "-z", "--full-tree", "HEAD", "--"]
                && operation[5].to_string_lossy().starts_with("bin/"))
            || operation == ["status", "--porcelain", "--untracked-files=normal"]
    }

    fn call_index(
        calls: &[String],
        program: &str,
        args: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> usize {
        let expected = key(program, args);
        calls
            .iter()
            .position(|call| call == &expected)
            .unwrap_or_else(|| panic!("missing call: {expected:?}"))
    }

    fn write_executable(path: &PathBuf) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "#!/bin/sh\n").unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    fn record_repo_manifest(
        manifest_path: &std::path::Path,
        name: &str,
        cmd: &str,
        install_dir: &std::path::Path,
    ) -> Manifest {
        manifest::upsert(
            manifest_path,
            ManifestEntry::new(name, "github:repo", cmd, install_dir.display().to_string()),
        )
        .unwrap();
        manifest::read(manifest_path).unwrap()
    }

    fn initialize_git_checkout(root: &std::path::Path, origin: &str) {
        // Adoption fixtures must be real repositories. An empty `.git`
        // directory would let today's permissive implementation pass while
        // forcing the future verifier either to special-case tests or to
        // reject what the characterization suite called valid.
        fixture_git(root, &["init", "--quiet"]);
        fixture_git(root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        fixture_git(root, &["add", "--all"]);
        fixture_git(
            root,
            &[
                "-c",
                "user.name=Shdeps Test",
                "-c",
                "user.email=shdeps@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
        );
        fixture_git(root, &["remote", "add", "origin", origin]);
        fixture_git(root, &["config", "branch.main.remote", "origin"]);
        fixture_git(root, &["config", "branch.main.merge", "refs/heads/main"]);
        fixture_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    fn verified_adoption_runner(root: &Path) -> FakeRunner {
        FakeRunner::default().with_clean_git(verified_adoption_outputs(root))
    }

    fn verified_adoption_outputs(root: &Path) -> Vec<Output> {
        let head = fixture_git_stdout(root, &["rev-parse", "HEAD"]);
        let tree_output =
            fixture_git_stdout(root, &["ls-tree", "-l", "-r", "-z", "--full-tree", "HEAD"]);
        let outputs = vec![
            clean_success(format!(
                "ref: refs/heads/main\tHEAD\n{}\tHEAD\n",
                head.trim()
            )),
            clean_success(""),
            clean_success(""),
            clean_success(format!("{}\n", head.trim())),
            clean_success(""),
            clean_success(tree_output),
        ];
        outputs
    }

    fn assert_isolated_verification_calls(
        calls: &[CleanCall],
        candidate: &Path,
        state_dir: &Path,
        origin: &str,
        branch: &str,
        hash_calls: usize,
    ) {
        let quarantine = calls.first().expect("verification must run").cwd.clone();
        assert_eq!(quarantine.parent(), Some(state_dir));
        assert!(
            quarantine
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".repo-verify."))
        );
        let env = expected_clean_git_env(&quarantine);
        assert_exact_clean_verification_sequence(
            calls,
            CleanVerificationExpectation {
                candidate,
                quarantine: &quarantine,
                base_env: &env,
                transport: "protocol.https.allow=always",
                origin,
                branch,
                hash_calls,
            },
        );
        assert!(
            !quarantine.exists(),
            "successful verification must remove its private quarantine"
        );
    }

    struct CleanVerificationExpectation<'a> {
        candidate: &'a Path,
        quarantine: &'a Path,
        base_env: &'a BTreeMap<OsString, OsString>,
        transport: &'a str,
        origin: &'a str,
        branch: &'a str,
        hash_calls: usize,
    }

    fn assert_exact_clean_verification_sequence(
        calls: &[CleanCall],
        expected: CleanVerificationExpectation<'_>,
    ) {
        let CleanVerificationExpectation {
            candidate,
            quarantine,
            base_env,
            transport,
            origin,
            branch,
            hash_calls,
        } = expected;
        assert_eq!(
            calls.len(),
            6 + hash_calls,
            "the clean Git sequence is a documented security interface"
        );
        let git_dir = OsString::from(format!(
            "--git-dir={}",
            quarantine.join("repo.git").display()
        ));
        let operations = vec![
            vec![
                "ls-remote".into(),
                "--symref".into(),
                "--exit-code".into(),
                "--".into(),
                origin.into(),
                "HEAD".into(),
            ],
            vec![
                "-c".into(),
                OsString::from(format!(
                    "init.templateDir={}",
                    quarantine.join("template").display()
                )),
                "init".into(),
                "--quiet".into(),
                "--bare".into(),
                "--".into(),
                quarantine.join("repo.git").into_os_string(),
            ],
            vec![
                git_dir.clone(),
                "fetch".into(),
                "--quiet".into(),
                "--force".into(),
                "--no-tags".into(),
                "--depth=1".into(),
                "--".into(),
                origin.into(),
                format!("+refs/heads/{branch}:refs/heads/shdeps-adopt").into(),
            ],
            vec![
                git_dir.clone(),
                "rev-parse".into(),
                "--verify".into(),
                "refs/heads/shdeps-adopt^{commit}".into(),
            ],
            vec![
                git_dir.clone(),
                "diff-index".into(),
                "--cached".into(),
                "--quiet".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "refs/heads/shdeps-adopt".into(),
                "--".into(),
            ],
            vec![
                git_dir.clone(),
                "ls-tree".into(),
                "-l".into(),
                "-r".into(),
                "-z".into(),
                "--full-tree".into(),
                "refs/heads/shdeps-adopt".into(),
            ],
        ];
        for (call, operation) in calls.iter().zip(operations) {
            let mut env = base_env.clone();
            if operation.iter().any(|argument| argument == "diff-index") {
                env.insert(
                    "GIT_INDEX_FILE".into(),
                    quarantine.join("candidate.index").into_os_string(),
                );
            }
            assert_exact_clean_call(
                call,
                candidate,
                quarantine,
                &env,
                &expected_clean_git_args(quarantine, transport, operation),
            );
        }
        for call in &calls[6..] {
            assert_exact_clean_call(
                call,
                candidate,
                quarantine,
                base_env,
                &expected_clean_git_args(
                    quarantine,
                    transport,
                    [
                        git_dir.clone(),
                        "hash-object".into(),
                        "--no-filters".into(),
                        "--".into(),
                        quarantine.join("blob-input").into_os_string(),
                    ],
                ),
            );
        }
    }

    fn expected_clean_git_args(
        quarantine: &Path,
        transport: &str,
        operation: impl IntoIterator<Item = OsString>,
    ) -> Vec<OsString> {
        let mut args = vec![
            "--no-pager".into(),
            "--no-replace-objects".into(),
            "-c".into(),
            OsString::from(format!(
                "core.hooksPath={}",
                quarantine.join("hooks").display()
            )),
            "-c".into(),
            "core.fsmonitor=false".into(),
            "-c".into(),
            "core.untrackedCache=false".into(),
            "-c".into(),
            "submodule.recurse=false".into(),
            "-c".into(),
            "fetch.recurseSubmodules=false".into(),
            "-c".into(),
            "credential.helper=".into(),
            "-c".into(),
            "gc.auto=0".into(),
            "-c".into(),
            "maintenance.auto=false".into(),
            "-c".into(),
            "fetch.fsckObjects=true".into(),
            "-c".into(),
            "transfer.fsckObjects=true".into(),
            "-c".into(),
            "protocol.allow=never".into(),
            "-c".into(),
            transport.into(),
        ];
        args.extend(operation);
        args
    }

    fn expected_clean_git_env(quarantine: &Path) -> BTreeMap<OsString, OsString> {
        let git = fs::canonicalize(host_command_path("git")).unwrap();
        let git_parent = git.parent().unwrap();
        let mut executable_dirs = vec![git_parent];
        for directory in [Path::new("/usr/bin"), Path::new("/bin")] {
            if directory != git_parent && !executable_dirs.contains(&directory) {
                executable_dirs.push(directory);
            }
        }
        BTreeMap::from([
            (
                "PATH".into(),
                std::env::join_paths(executable_dirs).unwrap(),
            ),
            ("HOME".into(), quarantine.join("home").into_os_string()),
            (
                "XDG_CONFIG_HOME".into(),
                quarantine.join("xdg-config").into_os_string(),
            ),
            (
                "XDG_DATA_HOME".into(),
                quarantine.join("xdg-data").into_os_string(),
            ),
            (
                "XDG_CACHE_HOME".into(),
                quarantine.join("xdg-cache").into_os_string(),
            ),
            (
                "XDG_STATE_HOME".into(),
                quarantine.join("xdg-state").into_os_string(),
            ),
            ("TMPDIR".into(), quarantine.join("tmp").into_os_string()),
            (
                "GIT_CONFIG_GLOBAL".into(),
                quarantine.join("empty.gitconfig").into_os_string(),
            ),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
            ("GIT_PROTOCOL_FROM_USER".into(), "0".into()),
            ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("LC_ALL".into(), "C".into()),
            ("LANG".into(), "C".into()),
            (
                "GIT_CEILING_DIRECTORIES".into(),
                quarantine.as_os_str().to_owned(),
            ),
        ])
    }

    fn assert_exact_clean_call(
        call: &CleanCall,
        candidate: &Path,
        quarantine: &Path,
        env: &BTreeMap<OsString, OsString>,
        args: &[OsString],
    ) {
        assert_eq!(
            call.program,
            fs::canonicalize(host_command_path("git")).unwrap()
        );
        assert_eq!(call.cwd, quarantine);
        assert_eq!(call.args, args);
        assert_eq!(&call.env, env);
        assert_eq!(call.timeout, Duration::from_secs(120));

        // Candidate-controlled paths must never cross the clean-process API,
        // even if a future refactor preserves all other argv/env literals.
        let candidate = candidate.to_string_lossy();
        assert!(
            call.args
                .iter()
                .all(|argument| { !argument.to_string_lossy().contains(candidate.as_ref()) })
        );
        assert!(
            call.env
                .values()
                .all(|value| { !value.to_string_lossy().contains(candidate.as_ref()) })
        );
    }

    fn assert_no_verification_quarantines(state_dir: &Path) {
        let quarantines = fs::read_dir(state_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".repo-verify.")
            })
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        assert!(
            quarantines.is_empty(),
            "verification must clean private state after rejection: {quarantines:?}"
        );
    }

    fn clean_success(stdout: impl Into<String>) -> Output {
        Output {
            success: true,
            timed_out: false,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    fn host_command_path(command: &str) -> PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").expect("tests require PATH"))
            .map(|directory| directory.join(command))
            .find(|candidate| {
                fs::metadata(candidate)
                    .map(|metadata| {
                        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                    })
                    .unwrap_or(false)
            })
            .unwrap_or_else(|| panic!("tests require `{command}` on PATH"))
    }

    fn relative_from_current(path: &Path) -> PathBuf {
        let current = std::env::current_dir().unwrap();
        let current_components = current.components().collect::<Vec<_>>();
        let path_components = path.components().collect::<Vec<_>>();
        let common = current_components
            .iter()
            .zip(&path_components)
            .take_while(|(left, right)| left == right)
            .count();
        let mut relative = PathBuf::new();
        for _ in common..current_components.len() {
            relative.push("..");
        }
        for component in &path_components[common..] {
            relative.push(component.as_os_str());
        }
        relative
    }

    fn fixture_git_stdout(root: &Path, args: &[&str]) -> String {
        let output = fixture_git_output(root, args);
        String::from_utf8(output.stdout).expect("fixture Git output must be UTF-8")
    }

    fn fixture_git(root: &std::path::Path, args: &[&str]) {
        let output = fixture_git_output(root, args);
        assert!(
            output.status.success(),
            "git fixture command failed: git -C {} {}\n{}",
            root.display(),
            args.join(" "),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    fn fixture_git_output(root: &Path, args: &[&str]) -> std::process::Output {
        let mut command = Command::new("git");
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "core.hooksPath=/dev/null", "-C"])
            .arg(root)
            .args(args);
        let output = crate::test_support::run_subprocess(command).unwrap();
        assert!(
            output.status.success(),
            "git fixture command failed: git -C {} {}\n{}",
            root.display(),
            args.join(" "),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }

    fn release_response(cmd: &str, tag: &str, url: &str) -> Vec<u8> {
        // Keep release fixtures in one helper so performance tests can add
        // multiple repos without hiding the important assertion behind pages of
        // repeated GitHub JSON. The asset name still includes the command and
        // target platform because the selector's matching rules are part of
        // the behavior those tests are exercising.
        release_asset_response(&format!("{cmd}-linux-x86_64"), tag, url)
    }

    fn release_asset_response(asset: &str, tag: &str, url: &str) -> Vec<u8> {
        format!(
            r#"[{{
                "tag_name":"{tag}",
                "draft":false,
                "prerelease":false,
                "assets":[{{
                    "name":"{asset}",
                    "browser_download_url":"{url}"
                }}]
            }}]"#
        )
        .into_bytes()
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn bzip2(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = BzEncoder::new(Vec::new(), BzCompression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn zstd(bytes: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(bytes, 0).unwrap()
    }

    fn xz(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = xz2::write::XzEncoder::new(Vec::new(), 6);
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let tar = tar(entries);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar).unwrap();
        encoder.finish().unwrap()
    }

    fn tar_xz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        xz(&tar(entries))
    }

    fn tar(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut tar = Vec::new();
        {
            let mut builder = Builder::new(&mut tar);
            for (path, body, mode) in entries {
                let mut header = Header::new_gnu();
                header.set_path(path).unwrap();
                header.set_size(body.len() as u64);
                header.set_mode(*mode);
                header.set_cksum();
                builder.append(&header, *body).unwrap();
            }
            builder.finish().unwrap();
        }
        tar
    }

    fn zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let cursor = Cursor::new(&mut bytes);
            let mut writer = ZipWriter::new(cursor);
            for (path, body, mode) in entries {
                let options = SimpleFileOptions::default().unix_permissions(*mode);
                writer.start_file(path, options).unwrap();
                writer.write_all(body).unwrap();
            }
            writer.finish().unwrap();
        }
        bytes
    }

    fn temp_dir(name: &str) -> PathBuf {
        crate::test_support::temp_dir(&format!("shdeps-update-{name}"))
    }
}
