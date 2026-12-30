//! `github:release` update execution.
//!
//! This module keeps the network/update orchestration separate from the
//! filesystem installer helpers. The flow mirrors Bash's public contract: TTL
//! fast path, release metadata fetch, host asset selection, asset download,
//! install, stamp, and manifest repair.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::Result;
use crate::cancellation;
use crate::config::Entry;
use crate::github;
use crate::github_release;
use crate::github_release_install;
use crate::hooks::MutationIntent;
use crate::http::Client;
use crate::jobs;
use crate::launch_probe::{self, Obstacle, Record};
use crate::manifest::{self, ManifestEntry};
use crate::method;
use crate::platform::RuntimeEnv;
use crate::process::{self, Runner};
use crate::release_asset::AssetKind;
use crate::release_folder;
use crate::runtime::{Env, Roots};
use crate::stamp;
use crate::standalone_layout;
use crate::update::{
    self, Context, Item, ItemReason, Options, Progress, detail_with_action, verbose_enabled,
};

pub(crate) fn install_with_prefetch(
    entry: &Entry,
    context: &Context<'_, impl Runner>,
    options: Options,
    prefetch: &Prefetch,
    mutation: &mut MutationIntent,
) -> Result<Item> {
    cancellation::check()?;
    let bin_path = context.roots.bin_dir.join(&entry.cmd);
    let request = ReleaseRequest {
        name: &entry.name,
        cmd: &entry.cmd,
        repo: &entry.name,
        public_bin: &bin_path,
    };
    let outcome = {
        let mut request_context = RequestContext {
            roots: context.roots,
            runtime_env: context.env,
            env_vars: context.env_vars,
            runner: context.runner,
            client: context.client,
            options,
            prefetch,
            prior_release: github_release::owns_command(
                &manifest::read(context.manifest_path)?,
                &entry.name,
                &entry.cmd,
            ),
            replaced_method: manifest::read(&manifest::path(&context.roots.state_dir))?
                .get(&entry.name)
                .map(|row| row.method.clone())
                .filter(|method| method != method::GITHUB_RELEASE),
            check_launch: !options.reinstall,
            mutation: Some(mutation),
        };
        install_request(&request, &mut request_context)
    };
    cancellation::check()?;
    let outcome = match outcome {
        // Such as a full disk while the release was staged.
        Err(error) if !mutation.started() => failed(&error.to_string()),
        outcome => outcome?,
    };
    // A release that was not installed leaves ownership untouched. A failed
    // metadata check still records the retained command: the manifest is the
    // ownership record, while freshness lives in the stamp, which that path
    // leaves stale so the next run retries.
    let kept_previous = outcome.warning.is_some_and(|reason| {
        reason.installed_nothing() && reason != ItemReason::ReleaseMetadataUnavailable
    });
    if !outcome.failed && !kept_previous {
        // Ordering matters: write the manifest record BEFORE refreshing the
        // TTL stamp. If a crash/SIGINT lands between the two writes, the next
        // shdeps run must see "stamp older than manifest" (re-evaluate) rather
        // than "fresh stamp pointing at a dep the manifest does not know" —
        // the latter shape lets the TTL fast path skip the dep while
        // `manifest.get(name)` keeps returning `None`. The stamp is the
        // freshness gate; the manifest is the durable record. Always write
        // the durable record first.
        write_manifest(entry, context)?;
        if outcome.stamp {
            let stamp_path = stamp::remote_path(&context.roots.state_dir, &entry.name, "release");
            stamp::remote_touch(&stamp_path, options.now)?;
        }
    }
    let started = mutation.started();
    let _ = mutation.resolve(outcome.changed)?;

    if outcome.failed {
        return Ok(Item::failed(
            entry.name.clone(),
            outcome.warning.unwrap_or(if started {
                ItemReason::InstallFailed
            } else {
                ItemReason::InstallNotStarted
            }),
            outcome.detail,
        ));
    }
    if outcome.warning == Some(ItemReason::NotInReleaseFolder) {
        return Ok(Item::current(
            entry.name.clone(),
            ItemReason::NotInReleaseFolder,
            outcome.detail,
        ));
    }
    if let Some(reason) = outcome.warning {
        return Ok(Item::warning(
            entry.name.clone(),
            reason,
            outcome.detail,
            false,
        ));
    }
    Ok(if outcome.changed {
        Item::changed(entry.name.clone(), ItemReason::Installed, outcome.detail)
    } else {
        Item::current(entry.name.clone(), ItemReason::Installed, outcome.detail)
    })
}

#[derive(Debug, Default)]
pub(crate) struct Prefetch {
    releases: BTreeMap<String, Vec<github::Release>>,
    versions: BTreeMap<String, String>,
    current: BTreeSet<String>,
    token: OnceLock<Option<String>>,
}

impl Prefetch {
    fn releases(&self, repo: &str) -> Option<&[github::Release]> {
        self.releases.get(repo).map(Vec::as_slice)
    }

    fn version(&self, name: &str) -> Option<&str> {
        self.versions.get(name).map(String::as_str)
    }

    fn is_current(&self, name: &str) -> bool {
        self.current.contains(name)
    }

    fn token<'a>(&'a self, env: &impl Env, runner: &impl Runner) -> Option<&'a str> {
        self.token
            .get_or_init(|| github::token(env, runner))
            .as_deref()
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    name: String,
    cmd: String,
    repo: String,
    public_bin: PathBuf,
}

pub(crate) fn prefetch<R>(
    entries: &[&Entry],
    context: &Context<'_, R>,
    options: Options,
    progress: &mut dyn Progress,
) -> Result<Prefetch>
where
    R: Runner + Sync,
{
    cancellation::check()?;
    if context.client.is_local() {
        // Nothing to overlap, and stamps say nothing about a folder.
        return Ok(Prefetch::default());
    }
    let candidates = prefetch_candidates(entries, context.roots, options);
    if candidates.is_empty() {
        return Ok(Prefetch::default());
    }

    let env = EnvVars {
        vars: context.env_vars,
        runtime: context.env,
    };
    let mut prefetch = Prefetch {
        releases: BTreeMap::new(),
        versions: BTreeMap::new(),
        current: BTreeSet::new(),
        token: OnceLock::new(),
    };
    let jobs = jobs::github_max(context.env_vars);
    if jobs <= 1 || candidates.len() <= 1 {
        for candidate in &candidates {
            cancellation::check()?;
            if let Some(releases) = cached_releases(&candidate.repo, context.roots, options) {
                prefetch.releases.insert(candidate.repo.clone(), releases);
            }
        }
        // The shared lazy token remains available to the sequential install
        // path. It is resolved only if the public redirect cannot prove an
        // installed release current, then reused for every API request.
        return Ok(prefetch);
    }

    let version_candidates = candidates
        .iter()
        .filter(|candidate| process::executable_path(&candidate.public_bin))
        .collect::<Vec<_>>();
    if !version_candidates.is_empty() {
        // Version probes are local-only and cached only when they succeed; a
        // missing or odd tool gets the old serial second chance during install.
        for fetched in jobs::parallel_map_with_progress(
            &version_candidates,
            jobs,
            |candidate| {
                process::dep_version(context.runner, &candidate.cmd)
                    .map(|version| (candidate.name.clone(), version))
            },
            |done| {
                progress.phase(update::running_phase(
                    update::PHASE_GITHUB_RELEASE_VERSIONS,
                    done,
                    version_candidates.len(),
                ))
            },
        )? {
            cancellation::check()?;
            let Some((name, version)) = fetched else {
                continue;
            };
            prefetch.versions.insert(name, version);
        }
    }

    // Each remote worker first asks GitHub's public redirect for the latest
    // tag. When that tag matches the installed command version, no REST API
    // request is needed. New installs, changed tags, private repositories, and
    // malformed redirects fall through to the existing authoritative release
    // JSON request in the same worker. One result per candidate keeps progress
    // totals stable even though a fallback worker can perform two HTTP calls.
    let versions = &prefetch.versions;
    let token = &prefetch.token;
    for probe in jobs::parallel_map_with_progress(
        &candidates,
        jobs,
        |candidate| {
            if let Some(releases) = cached_releases(&candidate.repo, context.roots, options) {
                return Some(RemoteProbe::Releases(candidate.repo.clone(), releases));
            }

            if !options.reinstall
                && versions.get(&candidate.name).is_some_and(|version| {
                    github::latest_release_matches(&candidate.repo, version, context.client)
                        .unwrap_or(false)
                })
            {
                return Some(RemoteProbe::Current(candidate.name.clone()));
            }

            {
                let token = token
                    .get_or_init(|| github::token(&env, context.runner))
                    .as_deref();
                github::fetch_releases_with_token(&candidate.repo, context.client, token).ok()
            }
            .map(|releases| RemoteProbe::Releases(candidate.repo.clone(), releases))
        },
        |done| {
            progress.phase(update::running_phase(
                update::PHASE_GITHUB_RELEASE_METADATA,
                done,
                candidates.len(),
            ))
        },
    )?
    .into_iter()
    .flatten()
    {
        cancellation::check()?;
        match probe {
            RemoteProbe::Current(name) => {
                prefetch.current.insert(name);
            }
            RemoteProbe::Releases(repo, releases) => {
                prefetch.releases.insert(repo, releases);
            }
        }
    }

    Ok(prefetch)
}

enum RemoteProbe {
    Current(String),
    Releases(String, Vec<github::Release>),
}

pub(crate) fn prefetch_progress_total(
    entries: &[&Entry],
    roots: &Roots,
    options: Options,
) -> usize {
    prefetch_candidates(entries, roots, options).len()
}

fn prefetch_candidates(entries: &[&Entry], roots: &Roots, options: Options) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in entries {
        let public_bin = roots.bin_dir.join(&entry.cmd);
        let stamp_path = stamp::remote_path(&roots.state_dir, &entry.name, "release");
        if process::executable_path(&public_bin)
            && (stamp::remote_fresh(&stamp_path, options.freshness())
                || checked_this_run(&stamp_path, options))
        {
            continue;
        }
        // Duplicate repo rows are unusual but legal enough that the optimizer
        // should be defensive. Fetching once preserves install behavior while
        // preventing the prefetch phase from multiplying GitHub API pressure.
        if seen.insert(entry.name.clone()) {
            candidates.push(Candidate {
                name: entry.name.clone(),
                cmd: entry.cmd.clone(),
                repo: entry.name.clone(),
                public_bin,
            });
        }
    }
    candidates
}

pub(crate) struct ReleaseRequest<'a> {
    pub(crate) name: &'a str,
    pub(crate) cmd: &'a str,
    pub(crate) repo: &'a str,
    pub(crate) public_bin: &'a Path,
}

pub(crate) struct RequestContext<'a, R: Runner> {
    pub(crate) roots: &'a Roots,
    pub(crate) runtime_env: &'a RuntimeEnv,
    pub(crate) env_vars: &'a BTreeMap<String, String>,
    pub(crate) runner: &'a R,
    pub(crate) client: &'a dyn Client,
    pub(crate) options: Options,
    pub(crate) prefetch: &'a Prefetch,
    pub(crate) prior_release: bool,
    /// The other method that installed the current command, if there is one.
    pub(crate) replaced_method: Option<String>,
    /// Whether an installed command is kept when the new one does not start.
    pub(crate) check_launch: bool,
    pub(crate) mutation: Option<&'a mut MutationIntent>,
}

pub(crate) struct ReleaseOutcome {
    pub(crate) changed: bool,
    pub(crate) failed: bool,
    /// Why a usable installation was retained without confirming it current.
    /// Together with `failed`, why the installation of another method stays.
    pub(crate) warning: Option<ItemReason>,
    pub(crate) detail: String,
    /// True when the caller should refresh the TTL stamp after writing the
    /// manifest record. Set to `true` only for paths that confirmed the
    /// remote check (either a fresh install or a `--force`-triggered
    /// re-check that found the latest tag already installed). The
    /// TTL-fast-path ("fresh") and all failure paths leave this `false` so
    /// the stamp remains exactly as observed.
    pub(crate) stamp: bool,
}

pub(crate) fn install_request(
    request: &ReleaseRequest<'_>,
    context: &mut RequestContext<'_, impl Runner>,
) -> Result<ReleaseOutcome> {
    cancellation::check()?;
    // A release folder is asked every time and leaves no trace of a check: what
    // it holds says nothing about GitHub, and what was learned from GitHub says
    // nothing about the folder.
    let local = context.client.is_local();
    // An install root of another method does not become a release because its
    // command has the same version. The next update would take the root for one.
    let replaces_root = context
        .replaced_method
        .as_deref()
        .is_some_and(method::is_symlink_install_root);
    let stamp_path = stamp::remote_path(&context.roots.state_dir, request.name, "release");
    // Marker repair precedes every fast return. Existing installs can therefore
    // gain durable archive ownership without a download, while read-only
    // commands remain side-effect free. The result is also the pre-install
    // snapshot used to make archive/raw format changes fail closed.
    let archive = if context.prior_release {
        github_release_install::repair_archive_marker(
            &context.roots.state_dir,
            &context.roots.install_dir,
            request.public_bin,
            request.name,
        )?
    } else {
        // A repo install uses the same root and symlink shape as a legacy
        // release archive. Method-transition cleanup owns that old state; never
        // write release markers into a checkout before the new method succeeds.
        github_release_install::explicit_archive_state(&context.roots.install_dir, request.name)?
    };
    cancellation::check()?;
    // Only an unproven root can be the standalone installer's. A marked root
    // is Shdeps' own, and the inert control directory left beside it must not
    // influence it again: a stale `lock` there would otherwise block every
    // later update of a correctly adopted install.
    let standalone = if archive == github_release_install::ArchiveState::Proven {
        standalone_layout::Standalone::None
    } else {
        standalone_layout::classify(&context.roots.install_dir, request.name, request.public_bin)
    };
    // Adopt as soon as the layout is recognized, even when the installed
    // release is current. The installer never publishes the companions a
    // dependency hook adds (dot's `~/.local/lib/dot`), so waiting for the next
    // upstream release would leave a freshly bootstrapped host half-working.
    // Adoption therefore bypasses every "already current" shortcut below and
    // reinstalls the selected release into the Shdeps root; once the root is
    // marked this is false and the shortcuts apply again.
    let adopting = standalone == standalone_layout::Standalone::Adoptable;
    if !adopting
        && !local
        && !replaces_root
        && process::executable_path(request.public_bin)
        && (stamp::remote_fresh(&stamp_path, context.options.freshness())
            || checked_this_run(&stamp_path, context.options))
    {
        // A prior phase can verify this release through the public redirect in
        // the same ordinary update. Forced and reinstall runs deliberately do
        // not share persisted state: a prior invocation can write the same
        // second-level timestamp, which is indistinguishable on disk from an
        // in-run check and can otherwise mask stale release metadata.
        // Bash relinks extras even on the TTL fast path. That idempotent repair
        // matters when a user prunes a completion/manpage symlink by hand while
        // keeping the binary; a fresh stamp should skip the network, not leave
        // related shell integration broken until the next forced reinstall.
        let detail = if verbose_enabled(context.options, context.env_vars) {
            process::dep_version(context.runner, request.cmd).unwrap_or_else(|| "fresh".to_owned())
        } else {
            "fresh".to_owned()
        };
        cancellation::check()?;
        if let Some(mutation) = context.mutation.as_deref_mut() {
            mutation.begin()?;
        }
        let install_dir = context.roots.install_dir.join(request.name);
        crate::extras::link(
            &context.roots.state_dir,
            &context.roots.install_dir,
            request.name,
            &install_dir,
        )?;
        cancellation::check()?;
        if let Some(mutation) = context.mutation.as_deref_mut() {
            let _ = mutation.resolve(false)?;
        }
        return Ok(ReleaseOutcome {
            changed: false,
            failed: false,
            warning: None,
            detail,
            // The TTL stamp is already fresh in this branch; nothing to
            // refresh.
            stamp: false,
        });
    }

    let current_version = if context.prior_release {
        // Freshness decisions need the same evidence as retaining an older
        // tool. PATH lookup and nonzero version text are display conveniences,
        // not proof that the release command itself still works.
        github_release_install::usable_version(
            &context.roots.state_dir,
            &context.roots.install_dir,
            request.public_bin,
            request.name,
            request.cmd,
            context.runner,
        )
    } else {
        context
            .prefetch
            .version(request.name)
            .map(ToOwned::to_owned)
            .or_else(|| {
                process::executable_path(request.public_bin)
                    .then(|| process::dep_version(context.runner, request.cmd))
                    .flatten()
            })
    };
    cancellation::check()?;

    let redirect_confirms_current = !adopting
        && !replaces_root
        && ((context.prefetch.is_current(request.name)
            && (!context.prior_release
                || (current_version.is_some()
                    && context.prefetch.version(request.name) == current_version.as_deref())))
            || (!context.options.reinstall
                && !context.prefetch.releases.contains_key(request.repo)
                && current_version.as_deref().is_some_and(|current| {
                    github::latest_release_matches(request.repo, current, context.client)
                        .unwrap_or(false)
                })));
    cancellation::check()?;
    if redirect_confirms_current {
        if let Some(mutation) = context.mutation.as_deref_mut() {
            mutation.begin()?;
        }
        link_existing_extras(context.roots, request.name)?;
        Record::new(&context.roots.state_dir, request.name).forget();
        cancellation::check()?;
        if let Some(mutation) = context.mutation.as_deref_mut() {
            let _ = mutation.resolve(false)?;
        }
        return Ok(ReleaseOutcome {
            changed: false,
            failed: false,
            warning: None,
            detail: current_version.unwrap_or_else(|| "current".to_owned()),
            // The public redirect proved the installed tag is still GitHub's
            // latest stable release, so this is a successful remote check.
            stamp: true,
        });
    }

    let env = EnvVars {
        vars: context.env_vars,
        runtime: context.runtime_env,
    };
    let fetched_releases;
    let releases = if let Some(releases) = context.prefetch.releases(request.repo) {
        releases
    } else {
        fetched_releases = match (!local)
            .then(|| cached_releases(request.repo, context.roots, context.options))
            .flatten()
            .map(Ok)
            .unwrap_or_else(|| {
                fetch_releases_with_prefetch_token(
                    request.repo,
                    &env,
                    context.runner,
                    context.client,
                    context.prefetch,
                )
            }) {
            Ok(releases) => releases,
            Err(crate::Error::Io(error)) if release_folder::is_not_in_folder(&error) => {
                return not_in_folder(request, context, current_version.as_deref());
            }
            Err(error) if local => return Ok(failed(&error.to_string())),
            Err(error) => {
                let failure = github::fetch_failure(&error);
                if process::executable_path(request.public_bin) && !context.options.reinstall {
                    // GitHub metadata is a freshness check, not proof that an
                    // already-installed binary disappeared. Fleet updates can
                    // exhaust unauthenticated API quota long before anything
                    // is actually stale, so preserve the working tool and try
                    // again on the next run instead of turning a transient API
                    // failure into a broken `dot update`. The check still
                    // failed, though: report a warning rather than a current
                    // row, or a host whose shared unauthenticated quota is
                    // exhausted every interval keeps an old release while
                    // each update claims everything is current.
                    let detail = match (current_version, failure) {
                        (Some(version), github::FetchFailure::RateLimited) => {
                            format!("{version} (update check rate-limited)")
                        }
                        (Some(version), _) => format!("{version} (update check failed)"),
                        (None, github::FetchFailure::RateLimited) => {
                            "update check rate-limited".to_owned()
                        }
                        (None, _) => "release metadata unavailable".to_owned(),
                    };
                    cancellation::check()?;
                    if let Some(mutation) = context.mutation.as_deref_mut() {
                        mutation.begin()?;
                    }
                    link_existing_extras(context.roots, request.name)?;
                    cancellation::check()?;
                    if let Some(mutation) = context.mutation.as_deref_mut() {
                        let _ = mutation.resolve(false)?;
                    }
                    return Ok(ReleaseOutcome {
                        changed: false,
                        failed: false,
                        warning: Some(ItemReason::ReleaseMetadataUnavailable),
                        detail,
                        // Transient metadata failure: preserve the working
                        // binary but do NOT refresh the TTL stamp so the
                        // next run will retry the network check.
                        stamp: false,
                    });
                }
                return Ok(failed(&match failure {
                    github::FetchFailure::RateLimited => {
                        "GitHub API rate limit exceeded; retry after the window resets or set GH_TOKEN"
                            .to_owned()
                    }
                    github::FetchFailure::NotFound => {
                        "no GitHub release metadata (repo missing, private, or unreleased)"
                            .to_owned()
                    }
                    github::FetchFailure::Other => format!(
                        "release metadata fetch failed: {}",
                        github::fetch_failure_cause(&error)
                    ),
                }));
            }
        };
        cancellation::check()?;
        &fetched_releases
    };
    if let Some(latest) = github_release::latest_stable(releases) {
        if !context.options.reinstall
            && !adopting
            && !replaces_root
            && current_version
                .as_deref()
                .is_some_and(|current| github::installed_matches_tag(current, &latest.tag))
        {
            // `--force` deliberately bypasses the TTL so users can ask GitHub
            // "is there anything newer?" immediately. It must not imply a
            // reinstall loop: release downloads are the most expensive shdeps
            // path, and post hooks should only run when the dependency really
            // changed. Bash compared the probed command version to the latest
            // release tag before asset selection, so keep that no-op path even
            // if the release has no asset we would install from scratch today.
            cancellation::check()?;
            if let Some(mutation) = context.mutation.as_deref_mut() {
                mutation.begin()?;
            }
            link_existing_extras(context.roots, request.name)?;
            if !local {
                Record::new(&context.roots.state_dir, request.name).forget();
            }
            cancellation::check()?;
            if let Some(mutation) = context.mutation.as_deref_mut() {
                let _ = mutation.resolve(false)?;
            }
            return Ok(ReleaseOutcome {
                changed: false,
                failed: false,
                warning: None,
                detail: current_version.unwrap_or_else(|| latest.tag.clone()),
                // The remote was checked and confirms the installed tag is
                // current. Refresh the stamp — but only after the caller
                // has upserted the manifest record, so that a crash
                // between manifest and stamp can never leave a fresh
                // stamp paired with a stale or missing manifest entry.
                stamp: !local,
            });
        }
        // GitHub's latest release is what its publisher wants everybody to
        // have, whatever its number is. A folder can simply be old.
        let installed = (local && !context.options.reinstall)
            .then(|| {
                current_version.clone().or_else(|| {
                    command_elsewhere(request, context)
                        .and_then(|_| process::dep_version(context.runner, request.cmd))
                })
            })
            .flatten();
        if let Some(current) =
            installed.filter(|current| github::tag_is_older(&latest.tag, current))
        {
            return Ok(ReleaseOutcome {
                changed: false,
                failed: false,
                warning: Some(ItemReason::ReleaseFolderOlder),
                detail: format!(
                    "keeping {current}; the release folder has the older {}",
                    latest.tag
                ),
                stamp: false,
            });
        }
    }
    let Some(selection) =
        github_release::select(request.cmd, releases, context.runtime_env, context.runner)
    else {
        cancellation::check()?;
        if !local {
            github::invalidate_release_checks(&context.roots.state_dir, request.name)?;
        }
        let latest = github_release::latest_stable(releases);
        let same_version = replaces_root
            && latest
                .zip(current_version.as_deref())
                .is_some_and(|(latest, current)| {
                    github::installed_matches_tag(current, &latest.tag)
                });
        if (context.prior_release || same_version)
            && !context.options.reinstall
            && process::executable_path(request.public_bin)
        {
            // A successful local version probe proves there is still a tool
            // to keep. Missing assets are an upstream publication condition,
            // not a local install failure or a reason to downgrade to an older
            // release. Keep ownership and post obligations unchanged, and let
            // the next update recheck instead of stamping this as current.
            if let Some(version) = current_version {
                let latest = latest.map_or("latest release", |release| release.tag.as_str());
                return Ok(ReleaseOutcome {
                    changed: false,
                    failed: false,
                    warning: Some(ItemReason::ReleaseAssetUnavailable),
                    detail: format!(
                        "keeping {version}; {latest} has no compatible release asset; update pending, retry later"
                    ),
                    stamp: false,
                });
            }
        }
        return Ok(failed("no matching release asset"));
    };
    cancellation::check()?;
    // An orchestrator can require a publisher's checksum for every newly
    // installed artifact. The native selector already binds its checksum
    // candidates to the actual host-compatible asset; enforce this before
    // downloading, testing, or publishing any bytes. Current-version fast
    // paths above require no download and are intentionally unaffected.
    if context
        .env_vars
        .get("SHDEPS_REQUIRE_RELEASE_CHECKSUM")
        .is_some_and(|value| value == "1")
        && selection.checksum_assets.is_empty()
    {
        return Ok(failed(&format!(
            "{}: no published checksum for release asset {}",
            selection.tag, selection.asset_name
        )));
    }
    let Some(asset_kind) = crate::release_asset::install_kind(&selection.url) else {
        return Ok(failed("release asset type is not implemented yet"));
    };
    // A root published by the shared standalone release installer is not a
    // Shdeps archive, but it is provably that installer's and holds the same
    // archive payload. Recognizing it lets the archive switch below adopt the
    // root instead of failing closed on every host bootstrapped that way.
    #[cfg(unix)]
    if let standalone_layout::Standalone::Locked(lock) = &standalone {
        // Never race an installer publication, and never guess whether a lock
        // is stale: say exactly what blocks the update instead.
        return Ok(failed(&format!(
            "standalone installer lock present at {}; remove it if no install.sh is running",
            lock.display()
        )));
    }
    let format_changed = (!is_archive(asset_kind)
        && (archive != github_release_install::ArchiveState::None || adopting))
        || (is_archive(asset_kind)
            && context.prior_release
            && archive != github_release_install::ArchiveState::Proven
            && !adopting
            && github_release_install::path_entry_exists(request.public_bin)?
            && !github_release_install::missing_root_is_repairable(
                &context.roots.state_dir,
                &context.roots.install_dir,
                request.public_bin,
                request.name,
            )?);
    if format_changed {
        // Switching between archive and single-file releases is not a normal
        // update: each layout owns different paths, and making the conversion
        // crash-safe would require a durable multi-path transaction journal.
        // Upstream release formats are normally stable, so fail before the
        // download and require a manual layout migration rather than risk
        // overwriting a launcher or stranding half-converted ownership state.
        // The standalone installer only publishes archives, so a raw asset
        // over its root is the same refusal.
        return Ok(failed(
            "release asset format changed; manual layout migration is required",
        ));
    }
    // A command that is already here must survive a new release that does not
    // start on this host (see `launch_probe`). An explicit reinstall overrides
    // that. A warning needs a release that is already owned, or a standalone
    // install that no method owns yet. Otherwise this is a method change, which
    // must fail so that the other method keeps its command and manifest row.
    let elsewhere = command_elsewhere(request, context);
    let replaces_command = context.check_launch
        && (process::executable_path(request.public_bin) || elsewhere.is_some());
    let record = Record::new(&context.roots.state_dir, request.name);
    let kept = current_version
        .clone()
        .unwrap_or_else(|| "the installed version".to_owned());
    let recorded = manifest::read(&manifest::path(&context.roots.state_dir))?
        .get(request.name)
        .is_some();
    let owned = context.prior_release || (adopting && !recorded);
    let keep = |obstacle: &Obstacle| {
        let detail = launch_probe::detail(&kept, &selection.tag, obstacle, "update again");
        ReleaseOutcome {
            changed: false,
            failed: !owned,
            warning: Some(match obstacle {
                Obstacle::Refused { .. } => ItemReason::ReleaseRefused,
                Obstacle::CannotStart { .. } => ItemReason::ReleaseCannotStart,
            }),
            detail,
            stamp: false,
        }
    };
    if replaces_command && !local {
        if let Some(obstacle) = record.recent(&selection.tag, context.options.now, context.runner) {
            return Ok(keep(&obstacle));
        }
    }
    let asset_token = if local {
        None
    } else {
        github_token(&env, context)
    };
    let bytes = match github::download_asset(
        context.client,
        &selection.url,
        selection.api_url.as_deref(),
        asset_token.as_deref(),
    ) {
        Ok(bytes) => bytes,
        Err(error) if local => return Ok(failed(&error.to_string())),
        Err(_)
            if adopting
                && !context.options.reinstall
                && github_release_install::path_entry_exists(
                    &context.roots.install_dir.join(request.name),
                )?
                && current_version.as_deref().is_some_and(|current| {
                    github::installed_matches_tag(current, &selection.tag)
                }) =>
        {
            // Adopting a current, intact standalone install is a layout
            // repair, not a missing tool. A download failure keeps the working
            // command and retries on the next run (no stamp refresh) instead
            // of turning a healthy host's update red. A real upgrade, an
            // explicit reinstall, or a root left missing by an interrupted
            // switch still fail visibly below.
            return Ok(ReleaseOutcome {
                changed: false,
                failed: false,
                warning: None,
                detail: current_version
                    .map(|version| format!("{version} (standalone adoption pending)"))
                    .unwrap_or_else(|| "standalone adoption pending".to_owned()),
                stamp: false,
            });
        }
        Err(_) => return Ok(failed("release asset download failed")),
    };
    cancellation::check()?;
    // Best-effort integrity verification: when the release publishes a
    // recognized checksum asset, verify the downloaded bytes against the
    // expected digest before letting the binary touch the install dir.
    // Verification binds to the asset filename so a multi-asset release cannot
    // accidentally accept a digest computed for a different platform's binary.
    // When no checksum asset exists, the default permits installation — many
    // older third-party releases do not ship one. Strict mode rejects this
    // case before the asset download.
    // The shdeps self-update path (`release_stage`) uses a stricter
    // contract that requires the checksum and rejects on download failure;
    // the third-party path here intentionally diverges in failure mode.
    if !selection.checksum_assets.is_empty() {
        let mut verified = false;
        for checksum_asset in &selection.checksum_assets {
            let checksum_bytes = match github::download_asset(
                context.client,
                &checksum_asset.url,
                checksum_asset.api_url.as_deref(),
                asset_token.as_deref(),
            ) {
                Ok(checksum_bytes) => checksum_bytes,
                Err(error) if local => return Ok(failed(&error.to_string())),
                Err(_) => {
                    // The checksum asset was advertised in the release JSON
                    // but not retrievable. No install ran (we are NOT going
                    // to land an unverified binary), but we also do not
                    // refresh the TTL stamp so the next run retries the
                    // verification.
                    //
                    // Failure-mode: report as `failed: true` rather than the
                    // earlier soft `failed: false`. The earlier shape let
                    // the caller's unconditional `write_manifest` run on
                    // the success path, recording a manifest row pointing
                    // at a `bin_dir/cmd` that does not exist on disk for
                    // first-time installs. Treating the unavailable
                    // checksum as a real failure keeps the manifest from
                    // advertising a binary the user does not have.
                    return Ok(failed(&format!("{}: checksum unavailable", selection.tag)));
                }
            };
            cancellation::check()?;
            let checksum_text = String::from_utf8_lossy(&checksum_bytes);
            if crate::checksum::verify_any(&checksum_text, &selection.asset_name, &bytes) {
                verified = true;
                break;
            }
            if crate::checksum::has_named_checksum(&checksum_text, &selection.asset_name) {
                eprintln!(
                    "shdeps: checksum mismatch: asset={} bytes={} sha256={} checksum={}",
                    selection.asset_name,
                    bytes.len(),
                    crate::checksum::sha256_hex(&bytes),
                    checksum_asset.url.rsplit('/').next().unwrap_or("checksum")
                );
                return Ok(failed(&checksum_mismatch_detail(
                    &selection.asset_name,
                    &bytes,
                )));
            }
        }
        if !verified {
            eprintln!(
                "shdeps: checksum mismatch: asset={} bytes={} sha256={} checksum has no named entry",
                selection.asset_name,
                bytes.len(),
                crate::checksum::sha256_hex(&bytes)
            );
            return Ok(failed(&checksum_mismatch_detail(
                &selection.asset_name,
                &bytes,
            )));
        }
    }
    cancellation::check()?;
    let mut met = None;
    let published = publish(asset_kind, request, context.roots, &bytes, |staged| {
        if replaces_command {
            let args = &process::version_args(request.cmd)[..1];
            // A launcher in front of an archive's command may set up what the
            // command needs, so compare the commands themselves.
            let old = if elsewhere.is_some() {
                elsewhere
            } else if is_archive(asset_kind) {
                github_release_install::replaced_by_archive(
                    &context.roots.state_dir,
                    &context.roots.install_dir,
                    request.public_bin,
                    request.name,
                    request.cmd,
                    recorded && !context.prior_release,
                )
            } else {
                Some(request.public_bin.to_path_buf())
            };
            met = launch_probe::obstacle(
                context.runner,
                staged,
                old.as_deref(),
                args,
                (!local).then_some(&record),
            )?;
            if met.is_some() {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
            }
        }
        // Nothing live has changed so far, and from here on it can: this is
        // the last point to honor a signal and the first to owe a post hook.
        cancellation::check()?;
        if let Some(mutation) = context.mutation.as_deref_mut() {
            mutation.begin()?;
        }
        Ok(())
    });
    if let Some(obstacle) = met {
        if local {
            return Ok(keep(&obstacle));
        }
        record.remember(&selection.tag, &obstacle, context.options.now);
        // A stamp from an earlier check must not report the kept version as
        // fresh while the newer one waits.
        if owned {
            github::invalidate_release_checks(&context.roots.state_dir, request.name)?;
        } else {
            github::invalidate_release_check(&context.roots.state_dir, request.name)?;
        }
        return Ok(keep(&obstacle));
    }
    published?;
    record.forget();
    if local {
        // An older answer from GitHub would take the new version back.
        github::invalidate_release_checks(&context.roots.state_dir, request.name)?;
    }
    if !is_archive(asset_kind) {
        clear_archive_bin_links(context, request);
    }
    // The TTL stamp is intentionally NOT refreshed here. The caller writes
    // the manifest record first and then touches the stamp, so a crash in
    // between leaves the dep "needs work" rather than "fresh but unknown".
    // See the matching comment in `install_with_prefetch`.
    let _ = stamp_path;

    let detail = if verbose_enabled(context.options, context.env_vars) {
        match current_version {
            Some(current) if github::installed_matches_tag(&current, &selection.tag) => {
                detail_with_action("reinstalled", selection.tag.clone())
            }
            Some(current) => format!("updated -- {current} -> {}", selection.tag),
            None => detail_with_action("added", selection.tag.clone()),
        }
    } else {
        selection.tag.clone()
    };

    Ok(ReleaseOutcome {
        changed: true,
        failed: false,
        warning: None,
        detail: if local {
            format!("{detail} (release folder)")
        } else {
            detail
        },
        stamp: !local,
    })
}

/// Returns the working command of another method that is not at the public path,
/// as with packages.
fn command_elsewhere(
    request: &ReleaseRequest<'_>,
    context: &RequestContext<'_, impl Runner>,
) -> Option<PathBuf> {
    (context.replaced_method.is_some() && !process::executable_path(request.public_bin))
        .then(|| context.runner.path(request.cmd))
        .flatten()
}

/// Keeps a command that the release folder has no release of. A missing one is
/// a failure, because nothing else may provide it.
fn not_in_folder(
    request: &ReleaseRequest<'_>,
    context: &mut RequestContext<'_, impl Runner>,
    current_version: Option<&str>,
) -> Result<ReleaseOutcome> {
    if !process::executable_path(request.public_bin)
        && command_elsewhere(request, context).is_none()
    {
        return Ok(failed("not installed and not in the release folder"));
    }
    if context.prior_release {
        cancellation::check()?;
        if let Some(mutation) = context.mutation.as_deref_mut() {
            mutation.begin()?;
        }
        link_existing_extras(context.roots, request.name)?;
        if let Some(mutation) = context.mutation.as_deref_mut() {
            let _ = mutation.resolve(false)?;
        }
    }
    Ok(ReleaseOutcome {
        changed: false,
        failed: false,
        warning: Some(ItemReason::NotInReleaseFolder),
        detail: format!(
            "{} (not in the release folder)",
            current_version.unwrap_or("kept")
        ),
        stamp: false,
    })
}

/// Stages a downloaded asset and makes it live once `ready` accepts the staged
/// executable.
fn publish(
    kind: AssetKind,
    request: &ReleaseRequest<'_>,
    roots: &Roots,
    bytes: &[u8],
    ready: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let (state, base) = (&roots.state_dir, &roots.install_dir);
    let (public, name, cmd) = (request.public_bin, request.name, request.cmd);
    match kind {
        AssetKind::Plain => github_release_install::install_plain_to(public, bytes, ready),
        AssetKind::Gz => github_release_install::install_gz_to(public, bytes, ready),
        AssetKind::Bz2 => github_release_install::install_bz2_to(public, bytes, ready),
        AssetKind::Xz => github_release_install::install_xz_to(public, bytes, ready),
        AssetKind::Zst => github_release_install::install_zst_to(public, bytes, ready),
        AssetKind::TarGz => {
            github_release_install::install_tar_gz_to(state, base, public, name, cmd, bytes, ready)
        }
        AssetKind::Tar => {
            github_release_install::install_tar_to(state, base, public, name, cmd, bytes, ready)
        }
        AssetKind::TarBz2 => {
            github_release_install::install_tar_bz2_to(state, base, public, name, cmd, bytes, ready)
        }
        AssetKind::TarZst => {
            github_release_install::install_tar_zst_to(state, base, public, name, cmd, bytes, ready)
        }
        AssetKind::TarXz => {
            github_release_install::install_tar_xz_to(state, base, public, name, cmd, bytes, ready)
        }
        AssetKind::Zip => {
            github_release_install::install_zip_to(state, base, public, name, cmd, bytes, ready)
        }
    }
    .map(|_| ())
}

fn checksum_mismatch_detail(asset_name: &str, bytes: &[u8]) -> String {
    format!(
        "release asset checksum mismatch ({asset_name}, {} bytes, sha256 {})",
        bytes.len(),
        crate::checksum::sha256_hex(bytes)
    )
}

fn clear_archive_bin_links(
    context: &RequestContext<'_, impl Runner>,
    request: &ReleaseRequest<'_>,
) {
    let _ = github_release_install::clear_archive_bin_links(
        &context.roots.state_dir,
        request.name,
        request.public_bin,
    );
}

fn is_archive(kind: AssetKind) -> bool {
    matches!(
        kind,
        AssetKind::TarGz
            | AssetKind::Tar
            | AssetKind::TarBz2
            | AssetKind::TarZst
            | AssetKind::TarXz
            | AssetKind::Zip
    )
}

fn cached_releases(repo: &str, roots: &Roots, options: Options) -> Option<Vec<github::Release>> {
    if options.force || options.reinstall {
        // `remote_checked_at` is persisted at second resolution, so it cannot
        // prove that a stamp came from this invocation. Force is an explicit
        // request to refresh the complete release decision, including assets
        // and checksums, rather than merely bypassing the normal TTL.
        return None;
    }

    let stamp_path = stamp::remote_path(&roots.state_dir, repo, method::GITHUB);
    if !stamp::remote_fresh(&stamp_path, options.freshness())
        && !checked_this_run(&stamp_path, options)
    {
        return None;
    }

    github::read_cached_releases(&roots.state_dir, repo)
}

/// Returns whether a non-forced update can reuse a remote fact written during
/// its current invocation.
///
/// Stamps contain only seconds, not a run identifier. A forced/reinstall run
/// must therefore never treat an equal timestamp as in-run proof: the stamp
/// might instead belong to a just-finished prior invocation with stale assets.
fn checked_this_run(path: &Path, options: Options) -> bool {
    !options.force && !options.reinstall && stamp::remote_checked_at(path, options.now)
}

fn fetch_releases_with_prefetch_token(
    repo: &str,
    env: &impl Env,
    runner: &impl Runner,
    client: &dyn Client,
    prefetch: &Prefetch,
) -> Result<Vec<github::Release>> {
    let token = if client.is_local() {
        None
    } else {
        prefetch.token(env, runner)
    };
    github::fetch_releases_with_token(repo, client, token)
}

fn github_token(env: &impl Env, context: &RequestContext<'_, impl Runner>) -> Option<String> {
    context
        .prefetch
        .token(env, context.runner)
        .map(ToOwned::to_owned)
}

fn link_existing_extras(roots: &Roots, name: &str) -> Result<()> {
    let install_dir = roots.install_dir.join(name);
    crate::extras::link(&roots.state_dir, &roots.install_dir, name, &install_dir)?;
    Ok(())
}

fn write_manifest(entry: &Entry, context: &Context<'_, impl Runner>) -> Result<()> {
    manifest::upsert(
        context.manifest_path,
        ManifestEntry::new(
            &entry.name,
            method::GITHUB_RELEASE,
            &entry.cmd,
            context.roots.bin_dir.join(&entry.cmd).display().to_string(),
        ),
    )
}

fn failed(detail: &str) -> ReleaseOutcome {
    ReleaseOutcome {
        changed: false,
        failed: true,
        warning: None,
        detail: detail.to_owned(),
        // A failed run must not refresh the TTL stamp; otherwise the next
        // run's fast path could mask the persistent failure.
        stamp: false,
    }
}

struct EnvVars<'a> {
    vars: &'a std::collections::BTreeMap<String, String>,
    runtime: &'a RuntimeEnv,
}

impl Env for EnvVars<'_> {
    fn var_os(&self, name: &str) -> Option<OsString> {
        self.vars.get(name).map(OsString::from)
    }

    fn command_output(&self, command: &str, args: &[&str]) -> Option<String> {
        match (command, args) {
            ("uname", ["-s"]) => Some(self.runtime.platform().to_owned()),
            ("hostname", ["-s"] | []) => Some(self.runtime.host().to_owned()),
            _ => None,
        }
    }

    fn read_to_string(&self, _path: &std::path::Path) -> Option<String> {
        None
    }
}
