//! Method-transition helpers for `shdeps update`.
//!
//! Update methods write new artifacts into the same public paths and state
//! files that old methods used. This module snapshots old ownership before the
//! install starts, then cleans only that snapshot after the new method succeeds.
//! Keeping the transaction-sensitive code here prevents each installer from
//! learning a partial version of the same migration rules.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Result;
use crate::cleanup;
use crate::config::{self, Entry};
use crate::github_release_install::{self, ArchiveState};
use crate::link_state::{self, Kind};
use crate::manifest::{self, Manifest, ManifestEntry};
use crate::method;
#[cfg(unix)]
use crate::persisted_identity::{self, Journaled};
use crate::platform::{self, RuntimeEnv};
use crate::runtime::Roots;
use crate::update::Item;

static MANIFEST_STAGE_NONCE: AtomicU64 = AtomicU64::new(0);
#[cfg(unix)]
static PUBLIC_TRANSITION_NONCE: AtomicU64 = AtomicU64::new(0);
#[cfg(unix)]
const PUBLIC_TRANSITION_FORMAT: &str = "shdeps public command transition v1";
#[cfg(unix)]
const MAX_PUBLIC_TRANSITION_RECORD_BYTES: u64 = 64 * 1024;
const DURABLE_TRANSITION_DIR: &str = ".method-transitions-v1";
const DURABLE_TRANSITION_FORMAT: &str = "shdeps method transition v1";
const MAX_DURABLE_TRANSITION_RECORD_BYTES: u64 = 4 * 1024 * 1024;

/// Pre-install snapshot for a configured method transition.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Transition {
    old: ManifestEntry,
    bin_links: Vec<PathBuf>,
    extra_links: Vec<PathBuf>,
    archive_state: ArchiveState,
    archive_root_identity: Option<FileIdentity>,
    cleanup_evidence: cleanup::Evidence,
}

#[cfg(unix)]
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicTransitionRecord {
    format: String,
    public: PathBuf,
    swap: PathBuf,
    source: PathBuf,
    old: ManifestEntry,
    new: ManifestEntry,
    expected: cleanup::FileIdentity,
}

#[derive(Debug)]
enum PublicPublication {
    None,
    Warning(String),
    #[cfg(unix)]
    Pending(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    #[serde(skip)]
    journaled: Journaled,
}

impl FileIdentity {
    /// Whether the real directory at `path` is still this generation.
    /// Platforms without a stable inode API never match, so an identity
    /// without fields cannot become ownership evidence.
    fn matches(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            fs::symlink_metadata(path).is_ok_and(|metadata| {
                metadata.is_dir()
                    && !metadata.file_type().is_symlink()
                    && persisted_identity::matches(
                        self.device,
                        self.inode,
                        path,
                        &metadata,
                        self.journaled,
                    )
            })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    }
}

impl Transition {
    /// Binds every recorded identity to the durable record it was just read
    /// from (see `persisted_identity`), before anything validates it.
    fn bind_to_journal(&mut self, journal: &Path) {
        #[cfg(unix)]
        {
            let journaled = Journaled::at(journal);
            if let Some(identity) = self.archive_root_identity.as_mut() {
                identity.journaled = journaled;
            }
            self.cleanup_evidence.bind(journaled);
        }
        #[cfg(not(unix))]
        let _ = journal;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum DurableTransitionPhase {
    Prepared,
    Installing,
    Installed,
    ManifestCommitted,
}

/// Exact package-installer identity bound to a `pkg` method journal.
///
/// Raw `aliases` re-resolve against the current manager and runtime, so an
/// interrupted install must record the normalized operation it started.
/// Retrying under a different manager, Android selector, or resolved package
/// would query, install, or verify a different package: the retry fails
/// closed instead.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PkgInstallerIdentity {
    manager: String,
    android: bool,
    package: String,
}

impl PkgInstallerIdentity {
    /// Resolves the installer identity for a `pkg` target under the live environment.
    pub(crate) fn for_target(name: &str, aliases: &str, manager: &str, android: bool) -> Self {
        Self {
            manager: manager.to_owned(),
            android,
            package: config::resolve_override_for_runtime(name, aliases, Some(manager), android),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DurableTransitionRecord {
    format: String,
    manifest: PathBuf,
    prepared_manifest: PathBuf,
    target_method: String,
    target_cmd: String,
    target_cmd_explicit: bool,
    target_aliases: String,
    target_filter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_pkg: Option<PkgInstallerIdentity>,
    phase: DurableTransitionPhase,
    transition: Transition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    new: Option<ManifestEntry>,
}

/// Durable ownership handoff retained until publication and old cleanup finish.
#[derive(Debug)]
pub(crate) struct DurableTransition {
    path: PathBuf,
    record: DurableTransitionRecord,
}

/// One committed handoff which startup recovery must finish under any old
/// repository lock before ordinary method resolution resumes.
#[derive(Debug)]
pub(crate) struct PendingCleanup {
    durable: DurableTransition,
}

impl PendingCleanup {
    /// Returns the old ownership row whose cleanup lock must be held.
    pub(crate) fn old(&self) -> &ManifestEntry {
        &self.durable.record.transition.old
    }

    /// Returns the configured shape of the committed replacement.
    pub(crate) fn entry(&self) -> Entry {
        entry_from_record(&self.durable.record)
    }

    /// Finishes exact-evidence cleanup and retires the durable handoff.
    pub(crate) fn finish(
        self,
        roots: &Roots,
        locked_repo_root: Option<&Path>,
    ) -> Result<Option<String>> {
        let entry = self.entry();
        if let Err(error) = cleanup_snapshot(
            &entry,
            &self.durable.record.transition,
            roots,
            locked_repo_root,
        ) {
            return Ok(Some(error.to_string()));
        }
        match self.durable.finish(roots) {
            Ok(()) => Ok(None),
            Err(error) => Ok(Some(format!(
                "old provider cleanup completed, but retiring its transition record failed: {error}"
            ))),
        }
    }
}

fn entry_from_record(record: &DurableTransitionRecord) -> Entry {
    Entry {
        name: record.transition.old.name.clone(),
        method: record.target_method.clone(),
        cmd: record.target_cmd.clone(),
        cmd_explicit: record.target_cmd_explicit,
        aliases: record.target_aliases.clone(),
        filter: record.target_filter.clone(),
    }
}

/// Builds the fail-closed error for a package retry under another installer.
///
/// The journal records the exact operation the interrupted install started.
/// Re-resolving the raw aliases under a different manager, Android selector,
/// or resolved package would operate on a different package, so the retry is
/// refused before any package query. A legacy journal without installer
/// binding is refused the same way: verify the package state with the
/// original manager, remove the stale transition record, and retry.
fn pkg_identity_error(
    name: &str,
    record: &Path,
    stored: Option<&PkgInstallerIdentity>,
    current: &PkgInstallerIdentity,
) -> crate::Error {
    match stored {
        Some(stored) => std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "package installer identity for {name} changed since the interrupted install (was {}/{}{}, now {}/{}{}); retry with the original installer",
                stored.manager,
                stored.package,
                if stored.android { " android" } else { "" },
                current.manager,
                current.package,
                if current.android { " android" } else { "" },
            ),
        )
        .into(),
        None => std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "package installer journal for {name} predates installer binding and cannot be resumed safely; verify the package state with the original manager, remove {}, then retry",
                stale_record(record),
            ),
        )
        .into(),
    }
}

impl DurableTransition {
    /// Returns the private manifest on which an installer may stage ownership.
    pub(crate) fn manifest_path(&self) -> &Path {
        &self.record.prepared_manifest
    }

    /// Persists the ambiguity boundary immediately before an installer may
    /// perform an irreversible side effect.
    pub(crate) fn mark_installing(&mut self, roots: &Roots) -> Result<()> {
        if self.record.target_method == method::CUSTOM && self.record.target_fingerprint.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "custom method transition has no stable installer fingerprint",
            )
            .into());
        }
        if self.record.phase == DurableTransitionPhase::Prepared {
            self.record.phase = DurableTransitionPhase::Installing;
            write_durable_transition(&self.path, &self.record, roots, true)?;
        }
        Ok(())
    }

    /// Returns whether this invocation is retrying an ambiguous installer.
    pub(crate) fn is_retry(&self) -> bool {
        self.record.phase == DurableTransitionPhase::Installing
    }

    /// Captures the exact staged ownership row after the installer succeeds.
    pub(crate) fn mark_installed(&mut self, entry: &Entry, roots: &Roots) -> Result<()> {
        let new = installed_entry(&self.record.prepared_manifest, entry)?;
        self.record.new = Some(new);
        self.record.phase = DurableTransitionPhase::Installed;
        write_durable_transition(&self.path, &self.record, roots, true)
    }

    /// Atomically publishes the recorded ownership row and completes any
    /// public-command exchange.  The journal deliberately remains until old
    /// ownership cleanup is acknowledged.
    pub(crate) fn commit(
        &mut self,
        entry: &Entry,
        roots: &Roots,
        manifest_path: &Path,
    ) -> Result<Option<String>> {
        let publication = self.commit_with(entry, roots, manifest_path, manifest::upsert)?;
        finish_publication(publication, manifest_path, roots)
    }

    /// Publishes the exact recorded row, preserving recovery evidence until
    /// old ownership has been retired.
    fn commit_with(
        &mut self,
        entry: &Entry,
        roots: &Roots,
        manifest_path: &Path,
        commit_manifest: impl FnOnce(&Path, ManifestEntry) -> Result<()>,
    ) -> Result<PublicPublication> {
        let new = self.record.new.clone().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "method transition has no installed ownership row",
            )
        })?;
        if installed_entry(&self.record.prepared_manifest, entry)? != new {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "prepared method-transition manifest changed before publication",
            )
            .into());
        }
        crate::hooks::mark_pending_post(&roots.state_dir, &entry.name)?;
        crate::cancellation::check()?;
        let publication = publish_replacement_public_bin(
            entry,
            Some(&self.record.transition),
            roots,
            manifest_path,
            &self.record.prepared_manifest,
        )?;
        if let Err(error) = commit_manifest(manifest_path, new) {
            #[cfg(unix)]
            if let PublicPublication::Pending(public) = &publication {
                if let Err(recovery) = recover_public_transition(manifest_path, public, roots) {
                    return Err(std::io::Error::other(format!(
                        "manifest commit failed ({error}); public command recovery also failed ({recovery})"
                    ))
                    .into());
                }
            }
            return Err(error);
        }
        if let Some(parent) = manifest_path.parent() {
            sync_directory(parent)?;
        }
        self.record.phase = DurableTransitionPhase::ManifestCommitted;
        write_durable_transition(&self.path, &self.record, roots, true)?;
        Ok(publication)
    }

    /// Removes a prepared handoff that provably never entered an installer.
    pub(crate) fn abandon(self, roots: &Roots) -> Result<()> {
        if self.record.phase != DurableTransitionPhase::Prepared {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "cannot abandon a method transition after installation began",
            )
            .into());
        }
        self.finish(roots)
    }

    /// Retires the prepared manifest and journal after cleanup is acknowledged.
    pub(crate) fn finish(self, roots: &Roots) -> Result<()> {
        remove_durable_transition(&self.path, &self.record, roots)
    }
}

/// Names what an operator has to remove to give up an interrupted change.
///
/// The record alone is not enough: recovery refuses a prepared manifest whose
/// record is gone, and with it every later update.
fn stale_record(record: &Path) -> String {
    format!(
        "the stale transition record at {} together with {} (if it exists)",
        record.display(),
        record.with_extension("manifest").display()
    )
}

/// Reason for refusing a prepared manifest without its record.
///
/// Shdeps writes the record first and removes it last, so this is what is left
/// when somebody removed only the record. The live manifest names the old
/// install, or the new one if the change was already committed; the file has no
/// further use, but only a person can say that.
fn unindexed_manifest(path: &Path) -> String {
    format!(
        "unindexed prepared method-transition manifest exists: {}; its record is gone, so verify installed state, remove this file and retry",
        path.display()
    )
}

fn durable_transition_dir(roots: &Roots) -> PathBuf {
    transition_dir(&roots.state_dir)
}

/// Returns the durable method-transition directory under a state directory.
pub(crate) fn transition_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(DURABLE_TRANSITION_DIR)
}

/// Reports whether method-transition state exists without validating it.
///
/// Prune uses this pre-lock probe to decide whether an otherwise orphan-free
/// run must still take the state lock and retry post-swap cleanup.  Strict
/// validation happens under the lock inside [`recover_pending_transitions`],
/// so malformed state fails closed there rather than here.
pub(crate) fn has_pending_durable_transitions(roots: &Roots) -> bool {
    match fs::read_dir(durable_transition_dir(roots)) {
        Ok(entries) => entries.filter_map(|entry| entry.ok()).next().is_some(),
        Err(_) => false,
    }
}

fn durable_transition_stem(name: &str) -> String {
    crate::checksum::sha256_hex(name.as_bytes())
}

fn durable_transition_path(roots: &Roots, name: &str) -> PathBuf {
    durable_transition_dir(roots).join(format!("{}.json", durable_transition_stem(name)))
}

/// Whether an update was interrupted while it changed `entry` to a release.
///
/// Only another release install can finish that change. While nobody can say
/// what the dependency has now, resolving `github` to anything else would fail
/// until the release comes up again. The other direction needs no such rule:
/// going back to an owned release retires the record.
///
/// A record that cannot be read says nothing here. The update that has to deal
/// with it reports what is wrong.
pub(crate) fn interrupted_change_to_release(entry: &Entry, roots: &Roots) -> bool {
    read_durable_transition(&durable_transition_path(roots, &entry.name), roots).is_ok_and(
        |record| record.target_method == method::GITHUB_RELEASE && record.target_cmd == entry.cmd,
    )
}

fn durable_prepared_manifest_path(roots: &Roots, name: &str) -> PathBuf {
    durable_transition_dir(roots).join(format!("{}.manifest", durable_transition_stem(name)))
}

fn cleanup_roots(roots: &Roots) -> cleanup::Roots {
    cleanup::Roots {
        state_dir: roots.state_dir.clone(),
        install_dir: roots.install_dir.clone(),
        bin_dir: roots.bin_dir.clone(),
    }
}

fn ensure_durable_transition_dir(roots: &Roots) -> Result<PathBuf> {
    fs::create_dir_all(&roots.state_dir)?;
    let path = durable_transition_dir(roots);
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(&path) {
        Ok(()) => {
            #[cfg(unix)]
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            sync_directory(&roots.state_dir)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    validate_private_transition_dir(&path)?;
    Ok(path)
}

fn validate_private_transition_dir(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "method transition state is not a private directory: {}",
                path.display()
            ),
        )
        .into());
    }
    #[cfg(unix)]
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o7777 != 0o700 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "method transition state has unsafe ownership or mode: {}",
                path.display()
            ),
        )
        .into());
    }
    Ok(())
}

fn validate_private_transition_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "method transition state is not a regular file: {}",
                path.display()
            ),
        )
        .into());
    }
    #[cfg(unix)]
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "method transition state has unsafe ownership, mode, or links: {}",
                path.display()
            ),
        )
        .into());
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn write_private_durable(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "method transition state has no parent directory",
        )
    })?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "method transition state has no UTF-8 basename",
            )
        })?;
    let (temp, mut file) = loop {
        let nonce = MANIFEST_STAGE_NONCE.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".{name}.tmp.{}.{}", std::process::id(), nonce));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    #[cfg(unix)]
    fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if replace {
            fs::rename(&temp, path)?;
        } else {
            crate::repo_transition::rename_noreplace(&temp, path)?;
        }
        sync_directory(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_durable_transition(
    path: &Path,
    record: &DurableTransitionRecord,
    roots: &Roots,
    replace: bool,
) -> Result<()> {
    validate_durable_transition(path, record, roots)?;
    let mut encoded = serde_json::to_vec_pretty(record)?;
    encoded.push(b'\n');
    if u64::try_from(encoded.len()).unwrap_or(u64::MAX) > MAX_DURABLE_TRANSITION_RECORD_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "method transition record exceeds the supported size",
        )
        .into());
    }
    write_private_durable(path, &encoded, replace)
}

fn read_durable_transition(path: &Path, roots: &Roots) -> Result<DurableTransitionRecord> {
    validate_private_transition_file(path)?;
    let bytes = crate::state::read_private_bounded(path, MAX_DURABLE_TRANSITION_RECORD_BYTES)?;
    if bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "method transition record contains a NUL byte",
        )
        .into());
    }
    let mut record: DurableTransitionRecord = serde_json::from_slice(&bytes).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("malformed method transition record: {error}"),
        )
    })?;
    record.transition.bind_to_journal(path);
    validate_durable_transition(path, &record, roots)?;
    Ok(record)
}

fn validate_durable_transition(
    path: &Path,
    record: &DurableTransitionRecord,
    roots: &Roots,
) -> Result<()> {
    let old = &record.transition.old;
    let expected_path = durable_transition_path(roots, &old.name);
    let expected_prepared = durable_prepared_manifest_path(roots, &old.name);
    let valid_phase = match record.phase {
        DurableTransitionPhase::Prepared | DurableTransitionPhase::Installing => {
            record.new.is_none()
        }
        DurableTransitionPhase::Installed | DurableTransitionPhase::ManifestCommitted => {
            record.new.is_some()
        }
    };
    let valid_new = record.new.as_ref().is_none_or(|new| {
        new.name == old.name
            && new.method == record.target_method
            && new.cmd == record.target_cmd
            && cleanup::validate_manifest_artifact_entry(new).is_ok()
    });
    let valid_fingerprint = match record.target_method.as_str() {
        method::CUSTOM => record.target_fingerprint.as_deref().is_some_and(|digest| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        }),
        _ => record.target_fingerprint.is_none(),
    };
    // Installer binding is written only for `pkg` targets. A binding on any
    // other method is corrupt; a missing binding on a `pkg` target is a legacy
    // record that resume and retry refuse (retirement paths still accept it so
    // a prepared legacy handoff cannot wedge recovery).
    let valid_pkg_binding = record.target_method == method::PKG || record.target_pkg.is_none();
    if record.format != DURABLE_TRANSITION_FORMAT
        || !config::valid_dep_name(&old.name)
        || !config::valid_cmd_basename(&old.cmd)
        || !config::valid_cmd_basename(&record.target_cmd)
        || record.target_method.is_empty()
        || record.target_method == old.method
        || record.manifest != manifest::path(&roots.state_dir)
        || record.prepared_manifest != expected_prepared
        || path != expected_path
        || !valid_phase
        || !valid_new
        || !valid_fingerprint
        || !valid_pkg_binding
        || record
            .transition
            .bin_links
            .iter()
            .chain(&record.transition.extra_links)
            .any(|path| !path.is_absolute() || path.to_string_lossy().contains(['\n', '\r']))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("method transition record does not belong to {}", old.name),
        )
        .into());
    }
    record
        .transition
        .cleanup_evidence
        .validate_for(old, &cleanup_roots(roots))?;
    Ok(())
}

fn write_prepared_manifest(path: &Path, old: &ManifestEntry, replace: bool) -> Result<()> {
    let content = format!("{}\n", old.line());
    write_private_durable(path, content.as_bytes(), replace)
}

pub(crate) fn begin_durable_transition(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    manifest_path: &Path,
    pkg_identity: Option<PkgInstallerIdentity>,
) -> Result<Option<DurableTransition>> {
    begin_durable_transition_with_fingerprint(
        entry,
        transition,
        roots,
        manifest_path,
        None,
        pkg_identity,
    )
}

/// Starts or resumes a custom transition bound to the exact hook inputs.
pub(crate) fn begin_custom_durable_transition(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    manifest_path: &Path,
    fingerprint: Option<&str>,
) -> Result<Option<DurableTransition>> {
    begin_durable_transition_with_fingerprint(
        entry,
        transition,
        roots,
        manifest_path,
        fingerprint,
        None,
    )
}

fn begin_durable_transition_with_fingerprint(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    manifest_path: &Path,
    fingerprint: Option<&str>,
    pkg_identity: Option<PkgInstallerIdentity>,
) -> Result<Option<DurableTransition>> {
    let Some(transition) = transition else {
        return Ok(None);
    };
    if (entry.method == method::PKG) != pkg_identity.is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "package installer identity is required exactly for pkg transitions: {}",
                entry.name
            ),
        )
        .into());
    }
    if !crate::repo_transition::renameat2_allowed()
        && transition
            .cleanup_evidence
            .public_regular_identity()
            .is_some()
    {
        // Replacing a raw release command with a symlink-based install needs
        // the atomic public-command exchange, which Android never attempts.
        // Refuse before any installer runs or durable record exists: failing
        // later would leave an `Installed` record that every subsequent
        // update and prune retries and aborts on.
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "raw-command method transition needs an atomic exchange, which is disabled on Android; remove {} and rerun",
                roots.bin_dir.join(&entry.cmd).display()
            ),
        )
        .into());
    }
    if transition.old.method == method::GITHUB_RELEASE
        && transition.old.cmd == entry.cmd
        && method::is_symlink_install_root(&entry.method)
        && transition.archive_state == ArchiveState::Ambiguous
    {
        return Err(std::io::Error::other(format!(
            "refusing to replace ambiguous legacy release command: {}",
            roots.bin_dir.join(&entry.cmd).display()
        ))
        .into());
    }
    if manifest_path != manifest::path(&roots.state_dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "method transition manifest is outside the configured state root",
        )
        .into());
    }
    let directory = ensure_durable_transition_dir(roots)?;
    let path = durable_transition_path(roots, &entry.name);
    let prepared_manifest = durable_prepared_manifest_path(roots, &entry.name);
    let existing = match fs::symlink_metadata(&path) {
        Ok(_) => Some(read_durable_transition(&path, roots)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let record = if let Some(record) = existing {
        if entry.method == method::PKG {
            let current = pkg_identity
                .as_ref()
                .expect("pkg transitions carry installer identity");
            if record.target_pkg.as_ref() != Some(current) {
                return Err(pkg_identity_error(
                    &entry.name,
                    &path,
                    record.target_pkg.as_ref(),
                    current,
                ));
            }
        }
        let live = manifest::read(manifest_path)?;
        if record.transition != *transition
            || record.target_method != entry.method
            || record.target_cmd != entry.cmd
            || record.target_cmd_explicit != entry.cmd_explicit
            || record.target_aliases != entry.aliases
            || record.target_filter != entry.filter
            || record.target_fingerprint.as_deref() != fingerprint
            || live.get(&entry.name) != Some(&record.transition.old)
            || !matches!(
                record.phase,
                DurableTransitionPhase::Prepared | DurableTransitionPhase::Installing
            )
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "existing method transition for {} cannot be resumed",
                    entry.name
                ),
            )
            .into());
        }
        write_prepared_manifest(&prepared_manifest, &transition.old, true)?;
        record
    } else {
        if fs::symlink_metadata(&prepared_manifest).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                unindexed_manifest(&prepared_manifest),
            )
            .into());
        }
        let record = DurableTransitionRecord {
            format: DURABLE_TRANSITION_FORMAT.to_owned(),
            manifest: manifest_path.to_path_buf(),
            prepared_manifest: prepared_manifest.clone(),
            target_method: entry.method.clone(),
            target_cmd: entry.cmd.clone(),
            target_cmd_explicit: entry.cmd_explicit,
            target_aliases: entry.aliases.clone(),
            target_filter: entry.filter.clone(),
            target_fingerprint: fingerprint.map(str::to_owned),
            target_pkg: pkg_identity,
            phase: DurableTransitionPhase::Prepared,
            transition: transition.clone(),
            new: None,
        };
        write_durable_transition(&path, &record, roots, false)?;
        write_prepared_manifest(&prepared_manifest, &transition.old, false)?;
        record
    };
    sync_directory(&directory)?;
    Ok(Some(DurableTransition { path, record }))
}

fn remove_durable_transition(
    path: &Path,
    record: &DurableTransitionRecord,
    roots: &Roots,
) -> Result<()> {
    validate_durable_transition(path, record, roots)?;
    match fs::symlink_metadata(&record.prepared_manifest) {
        Ok(_) => {
            validate_private_transition_file(&record.prepared_manifest)?;
            fs::remove_file(&record.prepared_manifest)?;
            sync_directory(
                record
                    .prepared_manifest
                    .parent()
                    .expect("validated prepared manifest has a parent"),
            )?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match fs::remove_file(path) {
        Ok(()) => sync_directory(
            path.parent()
                .expect("validated method transition has a parent"),
        )?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let directory = durable_transition_dir(roots);
    if fs::read_dir(&directory)?.next().is_none() {
        fs::remove_dir(&directory)?;
        sync_directory(&roots.state_dir)?;
    }
    Ok(())
}

fn durable_transitions(roots: &Roots) -> Result<Vec<DurableTransition>> {
    let directory = durable_transition_dir(roots);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    validate_private_transition_dir(&directory)?;
    let mut records = Vec::new();
    let mut prepared = BTreeSet::new();
    let mut removed_temp = false;
    for path in entries {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("json") => {
                records.push(DurableTransition {
                    record: read_durable_transition(&path, roots)?,
                    path,
                });
            }
            Some("manifest") => {
                validate_private_transition_file(&path)?;
                prepared.insert(path);
            }
            _ if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_durable_transition_temp_name) =>
            {
                validate_private_transition_file(&path)?;
                if fs::metadata(&path)?.len() > MAX_DURABLE_TRANSITION_RECORD_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "oversized method transition staging file: {}",
                            path.display()
                        ),
                    )
                    .into());
                }
                fs::remove_file(&path)?;
                removed_temp = true;
            }
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "unexpected entry in method transition state: {}",
                        path.display()
                    ),
                )
                .into());
            }
        }
    }
    if removed_temp {
        sync_directory(&directory)?;
    }
    for durable in &records {
        prepared.remove(&durable.record.prepared_manifest);
    }
    if let Some(path) = prepared.into_iter().next() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            unindexed_manifest(&path),
        )
        .into());
    }
    records.sort_by(|left, right| {
        left.record
            .transition
            .old
            .name
            .cmp(&right.record.transition.old.name)
    });
    Ok(records)
}

fn is_durable_transition_temp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    let Some((digest, suffix)) = rest.split_once('.') else {
        return false;
    };
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    let suffix = suffix
        .strip_prefix("json.tmp.")
        .or_else(|| suffix.strip_prefix("manifest.tmp."));
    let Some((pid, nonce)) = suffix.and_then(|suffix| suffix.split_once('.')) else {
        return false;
    };
    !pid.is_empty()
        && !nonce.is_empty()
        && pid.bytes().all(|byte| byte.is_ascii_digit())
        && nonce.bytes().all(|byte| byte.is_ascii_digit())
}

fn configured_target_matches(
    record: &DurableTransitionRecord,
    entries: &[Entry],
    custom_fingerprints: &HashMap<String, Option<String>>,
) -> bool {
    let entry_matches = entries
        .iter()
        .any(|entry| entry_matches_target(record, entry));
    entry_matches
        && (record.target_method != method::CUSTOM
            || record.target_fingerprint.is_some()
                && custom_fingerprints
                    .get(&record.transition.old.name)
                    .is_some_and(|fingerprint| {
                        fingerprint.as_ref() == record.target_fingerprint.as_ref()
                    }))
}

fn entry_matches_target(record: &DurableTransitionRecord, entry: &Entry) -> bool {
    entry.name == record.transition.old.name
        && entry.method == record.target_method
        && entry.cmd == record.target_cmd
        && entry.cmd_explicit == record.target_cmd_explicit
        && entry.aliases == record.target_aliases
        && entry.filter == record.target_filter
}

/// Returns whether `entry` is the recorded target's config line resolved back
/// to the old installed method (or edited back to it by hand).
///
/// The old manifest row carries only name, method, and command, so the
/// remaining configured fields are compared against the recorded target: an
/// entry qualifies only when the method is the *sole* difference from the
/// interrupted intent and it names the old install exactly. Any other edit is
/// a genuine configuration change and keeps failing closed.
#[cfg(unix)]
fn entry_reverts_to_old(record: &DurableTransitionRecord, entry: &Entry) -> bool {
    let old = &record.transition.old;
    entry.name == old.name
        && entry.method == old.method
        && entry.cmd == old.cmd
        && entry.cmd == record.target_cmd
        && entry.cmd_explicit == record.target_cmd_explicit
        && entry.aliases == record.target_aliases
        && entry.filter == record.target_filter
}

/// Returns the untouched old release root when an `Installing`
/// release-to-repo handoff is provably moot, so retiring its journal changes
/// nothing on disk.
///
/// This is the `github` auto-resolution flip: one run transiently resolved
/// `github` to `github:repo`, the repo install failed (which leaves the journal
/// in `Installing` just like an interruption does) or was interrupted, and
/// later runs resolve back to the recorded `github:release`. Only this method
/// pair qualifies because only it was audited: the repo installer clones into
/// a sibling `<root>.tmp.<pid>` (or reuses a development checkout) and changes
/// nothing shared until it publishes over the managed root under a sibling
/// journal, then relinks commands and stages its manifest row. Every check
/// below must hold, otherwise the caller keeps failing closed:
///
/// - some configured entry is the recorded target resolved back to the old
///   method ([`entry_reverts_to_old`]);
/// - the old release owned a proven archive root, whose captured
///   generation (inode, timestamps, mode, tree fingerprint) and install base
///   still match, so no publication replaced or edited it;
/// - neither repository transaction format is pending at that root;
/// - the public command still resolves into that root;
/// - the prepared manifest still holds only the old row (or is already gone
///   after an interrupted retirement), so the installer never staged new
///   ownership.
///
/// Probe errors mean "not proven" rather than a new failure mode.
#[cfg(unix)]
fn moot_installing_root(
    record: &DurableTransitionRecord,
    entries: &[Entry],
    roots: &Roots,
) -> Option<PathBuf> {
    let old = &record.transition.old;
    if old.method != method::GITHUB_RELEASE
        || record.target_method != method::GITHUB_REPO
        || record.transition.archive_state != ArchiveState::Proven
        || !entries
            .iter()
            .any(|entry| entry_reverts_to_old(record, entry))
    {
        return None;
    }
    let evidence = &record.transition.cleanup_evidence;
    let root = cleanup::safe_repo_root(old, &cleanup_roots(roots))?;
    let untouched = evidence.managed_install_root() == Some(root.as_path())
        && evidence.install_base_matches()
        && evidence.managed_root_matches()
        && crate::repo_transition::has_pending_transaction(&root).ok() == Some(false)
        && points_into(&roots.bin_dir.join(&old.cmd), &root)
        && prepared_manifest_is_unstaged(&record.prepared_manifest, old);
    untouched.then_some(root)
}

/// Returns whether the prepared manifest still holds exactly what
/// [`write_prepared_manifest`] wrote, so no installer staged ownership.
///
/// A missing file also counts: installers replace it atomically and only
/// [`remove_durable_transition`] deletes it, before the journal itself, so a
/// crash while retiring a moot journal must not re-wedge the next run. The
/// root, link, and journal checks still prove nothing was published.
#[cfg(unix)]
fn prepared_manifest_is_unstaged(path: &Path, old: &ManifestEntry) -> bool {
    match fs::symlink_metadata(path) {
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        Ok(_) => {
            validate_private_transition_file(path).is_ok()
                && crate::state::read_private_bounded(path, MAX_DURABLE_TRANSITION_RECORD_BYTES)
                    .is_ok_and(|bytes| bytes == format!("{}\n", old.line()).as_bytes())
        }
    }
}

/// Lists interrupted repo clones (`<root>.tmp.<pid>`) beside `root`.
///
/// The repo installer removes its own clone on every failure it can observe,
/// so a survivor means a process died mid-clone. Nothing proves such a
/// directory is unused or Shdeps-owned, so recovery never removes it; the
/// caller keeps failing closed and names it for the operator instead.
#[cfg(unix)]
fn interrupted_clones(root: &Path) -> Result<Vec<PathBuf>> {
    let (Some(parent), Some(name)) = (root.parent(), root.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(Vec::new());
    };
    let prefix = format!("{name}.tmp.");
    let mut clones = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let is_clone = entry.file_name().to_str().is_some_and(|file| {
            file.strip_prefix(&prefix)
                .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
        });
        if is_clone {
            clones.push(entry.path());
        }
    }
    clones.sort();
    Ok(clones)
}

/// What recovery does with an `Installing` record whose manifest row is still
/// the old ownership.
#[derive(Debug)]
enum InstallingDisposition {
    /// The configured target still matches: the next update retries its
    /// installer (prune leaves the record for that update).
    Retry,
    /// Configuration resolved back to the untouched old install; recovery
    /// retires the record without running anything.
    Moot,
    /// Recovery refuses the record until an operator resolves it: update fails
    /// that dependency, and prune fails as a whole.
    Blocked(InstallingBlocker),
}

/// Why recovery refuses an `Installing` record.
#[derive(Debug)]
enum InstallingBlocker {
    /// No configured entry is the recorded target (or its custom hook changed).
    NoLongerConfigured,
    /// The record would be moot, but an interrupted clone remains beside the
    /// root and nothing proves it unused.
    InterruptedClones(Vec<PathBuf>),
    /// A `pkg` retry would run under a different installer identity.
    PkgIdentity {
        stored: Option<PkgInstallerIdentity>,
        current: PkgInstallerIdentity,
    },
}

impl InstallingBlocker {
    /// Operator-facing reason, shared by the recovery error and `shdeps
    /// health` so both name the same record and the same fix.
    fn message(&self, name: &str, record: &Path) -> String {
        match self {
            Self::NoLongerConfigured => format!(
                "ambiguous interrupted method transition for {name} no longer matches configuration; restore the matching config entry and retry, or verify installed state, remove {} and retry",
                stale_record(record)
            ),
            Self::InterruptedClones(clones) => {
                let clones = clones
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "interrupted method transition for {name} resolves back to its unchanged old install, but an interrupted clone remains at {clones}; remove it and retry"
                )
            }
            Self::PkgIdentity { stored, current } => {
                pkg_identity_error(name, record, stored.as_ref(), current).to_string()
            }
        }
    }
}

/// Decides, without changing anything, how recovery treats an `Installing`
/// record whose manifest row is still the old ownership.
///
/// Recovery and `shdeps health` both call this so the report can never drift
/// from what the next update actually does. `custom_fingerprints` is `None`
/// for read-only callers that cannot reproduce a hook fingerprint (it depends
/// on the caller's quiet mode and library path); a matching custom target
/// then reads as retryable. `pkg` follows [`recover_pending_transitions`].
fn installing_disposition(
    record: &DurableTransitionRecord,
    entries: &[Entry],
    custom_fingerprints: Option<&HashMap<String, Option<String>>>,
    roots: &Roots,
    pkg: Option<(&str, bool)>,
) -> Result<InstallingDisposition> {
    let old = &record.transition.old;
    let target_matches = match custom_fingerprints {
        Some(fingerprints) => configured_target_matches(record, entries, fingerprints),
        None => entries
            .iter()
            .any(|entry| entry_matches_target(record, entry)),
    };
    if !target_matches {
        #[cfg(unix)]
        if let Some(root) = moot_installing_root(record, entries, roots) {
            let clones = interrupted_clones(&root)?;
            return Ok(if clones.is_empty() {
                InstallingDisposition::Moot
            } else {
                InstallingDisposition::Blocked(InstallingBlocker::InterruptedClones(clones))
            });
        }
        #[cfg(not(unix))]
        let _ = roots;
        return Ok(InstallingDisposition::Blocked(
            InstallingBlocker::NoLongerConfigured,
        ));
    }
    if record.target_method == method::PKG {
        if let Some((pkg_manager, android)) = pkg {
            let current = PkgInstallerIdentity::for_target(
                &old.name,
                &record.target_aliases,
                pkg_manager,
                android,
            );
            if record.target_pkg.as_ref() != Some(&current) {
                return Ok(InstallingDisposition::Blocked(
                    InstallingBlocker::PkgIdentity {
                        stored: record.target_pkg.clone(),
                        current,
                    },
                ));
            }
        }
    }
    Ok(InstallingDisposition::Retry)
}

/// Read-only verdict on one pending method-transition record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingVerdict {
    /// The next update finishes, retries, or retires it by itself.
    Recoverable,
    /// Recovery refuses it, so every update and prune fails until an operator
    /// acts; the string is the same reason recovery reports.
    Blocked(String),
    /// Whether recovery retries or refuses it depends on configuration the
    /// caller could not read.
    Undetermined,
}

/// One record found by [`classify_pending`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingRecord {
    /// Dependency the record belongs to, when it could be read.
    pub(crate) name: Option<String>,
    /// The record (or unexpected entry) recovery would act on or refuse.
    pub(crate) path: PathBuf,
    /// What the next update does with it.
    pub(crate) verdict: PendingVerdict,
}

/// Classifies every durable method-transition record the way
/// [`recover_pending_transitions`] would treat it, without writing anything,
/// taking locks, or running installers.
///
/// `entries` are the active configured entries with bare `github` already
/// resolved, as update passes them, or `None` when the config could not be
/// read completely: an `Installing` record is then `Undetermined`, because
/// against a partial entry list every one would look "no longer configured"
/// and its fix text would delete a record the next working update retries.
/// Each record is judged against the
/// manifest read after the record, as recovery reads it, so a commit racing
/// the classification cannot make a record look unclassifiable; a file that
/// vanishes meanwhile was retired and is skipped. Valid staging temp files
/// are skipped (recovery deletes them); every other unreadable, unsafe, or
/// unexpected entry is `Blocked` because recovery fails closed on it before
/// looking at any record. Only a failure to list the directory itself is
/// returned as an error.
pub(crate) fn classify_pending(
    entries: Option<&[Entry]>,
    manifest_path: &Path,
    roots: &Roots,
    pkg: Option<(&str, bool)>,
) -> Result<Vec<PendingRecord>> {
    let directory = durable_transition_dir(roots);
    let mut paths = match fs::read_dir(&directory) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    paths.sort();
    let blocked = |name: Option<String>, path: PathBuf, reason: String| PendingRecord {
        name,
        path,
        verdict: PendingVerdict::Blocked(reason),
    };
    // Recovery validates the directory even when it is empty.
    if let Err(error) = validate_private_transition_dir(&directory) {
        return Ok(vec![blocked(None, directory, error.to_string())]);
    }
    let snapshot = manifest::read(manifest_path).unwrap_or_default();
    // Files are named by a digest of the dependency name, so a record that
    // cannot be read can still be attributed to a configured or installed
    // dependency.
    let owner = |path: &Path| {
        let stem = path.file_stem().and_then(|stem| stem.to_str())?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        // Staging temps are `.<digest>.<kind>.tmp.<pid>.<nonce>`.
        let stem = name
            .strip_prefix('.')
            .and_then(|rest| rest.split_once('.'))
            .map_or(stem, |(digest, _)| digest);
        entries
            .into_iter()
            .flatten()
            .map(|entry| entry.name.as_str())
            .chain(snapshot.entries().iter().map(|row| row.name.as_str()))
            .find(|name| durable_transition_stem(name) == stem)
            .map(str::to_owned)
    };

    let mut verdicts = Vec::new();
    let mut records = Vec::new();
    let mut prepared = BTreeSet::new();
    let mut unreadable = Vec::new();
    for path in paths {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("json") => match read_durable_transition(&path, roots) {
                Ok(record) => records.push((path, record)),
                Err(error) if error.is_not_found() => {}
                // Recovery refuses an unreadable record before acting on any.
                // Its prepared manifest is not without a record, and may be
                // needed once the record can be read again.
                Err(error) => {
                    unreadable.push(path.with_extension("manifest"));
                    verdicts.push(blocked(owner(&path), path, error.to_string()));
                }
            },
            Some("manifest") => match validate_private_transition_file(&path) {
                Ok(()) => {
                    prepared.insert(path);
                }
                Err(error) if error.is_not_found() => {}
                Err(error) => verdicts.push(blocked(owner(&path), path, error.to_string())),
            },
            _ if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_durable_transition_temp_name) =>
            {
                // Recovery deletes a valid staging file but refuses an unsafe
                // or oversized one.
                let checked = validate_private_transition_file(&path).and_then(|()| {
                    if fs::metadata(&path)?.len() > MAX_DURABLE_TRANSITION_RECORD_BYTES {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "oversized method transition staging file: {}",
                                path.display()
                            ),
                        )
                        .into());
                    }
                    Ok(())
                });
                match checked {
                    Ok(()) => {}
                    Err(error) if error.is_not_found() => {}
                    Err(error) => verdicts.push(blocked(owner(&path), path, error.to_string())),
                }
            }
            _ => {
                let reason = format!(
                    "unexpected entry in method transition state: {}",
                    path.display()
                );
                verdicts.push(blocked(owner(&path), path, reason));
            }
        }
    }

    for (path, record) in records {
        prepared.remove(&record.prepared_manifest);
        let verdict = match manifest::read(manifest_path) {
            Ok(manifest) => pending_verdict(&record, &path, entries, &manifest, roots, pkg),
            Err(error) => PendingVerdict::Blocked(error.to_string()),
        };
        verdicts.push(PendingRecord {
            name: Some(record.transition.old.name.clone()),
            path,
            verdict,
        });
    }
    for path in prepared
        .into_iter()
        .filter(|path| !unreadable.contains(path))
    {
        let reason = unindexed_manifest(&path);
        verdicts.push(blocked(owner(&path), path, reason));
    }
    Ok(verdicts)
}

/// Mirrors one record's branch of [`recover_pending_transitions`].
fn pending_verdict(
    record: &DurableTransitionRecord,
    path: &Path,
    entries: Option<&[Entry]>,
    manifest: &Manifest,
    roots: &Roots,
    pkg: Option<(&str, bool)>,
) -> PendingVerdict {
    let old = &record.transition.old;
    let current = manifest.get(&old.name);
    let is_old = current == Some(old);
    let is_new = record.new.as_ref().is_some_and(|new| current == Some(new));
    let blocked = |reason: String| PendingVerdict::Blocked(reason);
    match record.phase {
        DurableTransitionPhase::Prepared if is_old => PendingVerdict::Recoverable,
        DurableTransitionPhase::Installing if is_old => {
            let Some(entries) = entries else {
                return PendingVerdict::Undetermined;
            };
            match installing_disposition(record, entries, None, roots, pkg) {
                Ok(InstallingDisposition::Retry | InstallingDisposition::Moot) => {
                    PendingVerdict::Recoverable
                }
                Ok(InstallingDisposition::Blocked(blocker)) => {
                    blocked(blocker.message(&old.name, path))
                }
                Err(error) => blocked(error.to_string()),
            }
        }
        DurableTransitionPhase::Installed if is_old => {
            let entry = entry_from_record(record);
            match installed_entry(&record.prepared_manifest, &entry) {
                Ok(staged) if Some(&staged) == record.new.as_ref() => PendingVerdict::Recoverable,
                Ok(_) => blocked(format!(
                    "prepared method-transition manifest changed before recovery for {}",
                    entry.name
                )),
                Err(error) => blocked(error.to_string()),
            }
        }
        _ if is_new => PendingVerdict::Recoverable,
        _ => blocked(format!(
            "method transition cannot classify manifest ownership for {}",
            old.name
        )),
    }
}

/// Recovers committed ownership before current configuration can hide it.
///
/// Returned records require caller-coordinated old-repository locking before
/// exact-evidence cleanup.  An `Installing` record is deliberately never
/// inferred successful from current files: only the same configured target may
/// retry its installer, while a removed or changed target fails closed. The one
/// exception is a release-to-repo handoff whose configuration resolved back to
/// the provably untouched old release (see [`moot_installing_root`]): that
/// journal is retired without running any installer or cleanup. An
/// interrupted clone it may have left is never removed: recovery fails closed
/// naming it instead.
///
/// `pkg` carries the live installer identity (manager, Android selector) for
/// resume-capable callers: a `pkg` retry additionally requires the exact
/// normalized identity (manager, Android selector, resolved package) so an
/// interrupted apt install can never resume under brew, and a legacy journal
/// without that binding fails closed.  Commit-only callers (prune) pass `None`
/// and defer matching `Installing` records untouched: they never re-resolve
/// aliases or run installers, so no identity check is needed to leave those
/// journals for a same-installer update. The moot retirement above applies to
/// every caller, since it only deletes journal state.
///
/// Stops at the first refused record. [`recover_pending_transitions_with`]
/// lets update fail only the dependency that owns it.
pub(crate) fn recover_pending_transitions(
    entries: &[Entry],
    custom_fingerprints: &HashMap<String, Option<String>>,
    manifest_path: &Path,
    roots: &Roots,
    pkg: Option<(&str, bool)>,
) -> Result<Vec<PendingCleanup>> {
    recover_pending_transitions_with(
        entries,
        custom_fingerprints,
        manifest_path,
        roots,
        pkg,
        |refused| Err(std::io::Error::new(std::io::ErrorKind::InvalidData, refused.reason).into()),
    )
}

/// An `Installing` record that recovery refuses and leaves untouched.
#[derive(Debug)]
pub(crate) struct RefusedTransition {
    /// Dependency whose method change was interrupted.
    pub(crate) name: String,
    /// Method the interrupted change was installing.
    pub(crate) target_method: String,
    /// Command the interrupted change was installing.
    pub(crate) target_cmd: String,
    /// Operator-facing reason that names the record and the remedy.
    pub(crate) reason: String,
}

/// [`recover_pending_transitions`] with the caller deciding what a refused
/// `Installing` record means for the other dependencies.
///
/// Such a record concerns one dependency: its manifest row still names the old
/// install, and its journal is kept. `refused` returns an error to stop here,
/// or `Ok` to go on with the next record, and must then keep that dependency
/// out of the run. Every other inconsistency (an unreadable record, a changed
/// prepared manifest, an unknown manifest row) stays an error, because it says
/// nothing reliable about which dependency it affects.
pub(crate) fn recover_pending_transitions_with(
    entries: &[Entry],
    custom_fingerprints: &HashMap<String, Option<String>>,
    manifest_path: &Path,
    roots: &Roots,
    pkg: Option<(&str, bool)>,
    mut refused: impl FnMut(RefusedTransition) -> Result<()>,
) -> Result<Vec<PendingCleanup>> {
    let mut pending = Vec::new();
    for mut durable in durable_transitions(roots)? {
        let live = manifest::read(manifest_path)?;
        let old = &durable.record.transition.old;
        let current = live.get(&old.name);
        let is_old = current == Some(old);
        let is_new = durable
            .record
            .new
            .as_ref()
            .is_some_and(|new| current == Some(new));

        if is_old && durable.record.phase == DurableTransitionPhase::Prepared {
            durable.finish(roots)?;
            continue;
        }
        if is_old && durable.record.phase == DurableTransitionPhase::Installing {
            match installing_disposition(
                &durable.record,
                entries,
                Some(custom_fingerprints),
                roots,
                pkg,
            )? {
                InstallingDisposition::Retry => {}
                // The journal exists to retry the target installer and, after
                // commit, to clean the old provider. Once configuration
                // resolves back to the untouched old install neither job
                // remains, so retire it exactly like a `Prepared` record
                // instead of wedging every later update.
                InstallingDisposition::Moot => durable.finish(roots)?,
                InstallingDisposition::Blocked(blocker) => refused(RefusedTransition {
                    name: old.name.clone(),
                    target_method: durable.record.target_method.clone(),
                    target_cmd: durable.record.target_cmd.clone(),
                    reason: blocker.message(&old.name, &durable.path),
                })?,
            }
            continue;
        }

        if is_old && durable.record.phase == DurableTransitionPhase::Installed {
            let entry = entry_from_record(&durable.record);
            let expected = durable
                .record
                .new
                .as_ref()
                .expect("installed phase has new row");
            if installed_entry(&durable.record.prepared_manifest, &entry)? != *expected {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "prepared method-transition manifest changed before recovery for {}",
                        entry.name
                    ),
                )
                .into());
            }
            crate::hooks::mark_pending_post(&roots.state_dir, &entry.name)?;
            crate::cancellation::check()?;
            let publication = publish_replacement_public_bin(
                &entry,
                Some(&durable.record.transition),
                roots,
                manifest_path,
                &durable.record.prepared_manifest,
            )?;
            let new = durable
                .record
                .new
                .clone()
                .expect("installed phase has new row");
            // Unlike commit_with, recovery does not eagerly roll back the
            // Pending publication when the manifest upsert fails: the public
            // journal is durable, so the next run re-reads it and converges.
            // Eager rollback here would discard evidence a retry needs.
            manifest::upsert(manifest_path, new)?;
            durable.record.phase = DurableTransitionPhase::ManifestCommitted;
            write_durable_transition(&durable.path, &durable.record, roots, true)?;
            finish_publication(publication, manifest_path, roots)?;
            pending.push(PendingCleanup { durable });
            continue;
        }

        if is_new {
            crate::hooks::mark_pending_post(&roots.state_dir, &old.name)?;
            if durable.record.phase != DurableTransitionPhase::ManifestCommitted {
                durable.record.phase = DurableTransitionPhase::ManifestCommitted;
                write_durable_transition(&durable.path, &durable.record, roots, true)?;
            }
            recover_pending_publications(entries, &live, manifest_path, roots)?;
            pending.push(PendingCleanup { durable });
            continue;
        }

        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "method transition cannot classify manifest ownership for {}",
                old.name
            ),
        )
        .into());
    }
    Ok(pending)
}

fn finish_publication(
    publication: PublicPublication,
    manifest_path: &Path,
    roots: &Roots,
) -> Result<Option<String>> {
    match publication {
        PublicPublication::None => Ok(None),
        PublicPublication::Warning(warning) => Ok(Some(warning)),
        #[cfg(unix)]
        PublicPublication::Pending(public) => {
            recover_public_transition(manifest_path, &public, roots)?;
            Ok(None)
        }
    }
}

/// Finds configured dependencies blocked by an unsupported command handoff.
///
/// Method transitions are transactional only when the logical dependency name
/// stays stable. A differently named config entry can otherwise mistake the
/// old command for proof that its new provider is installed, while later prune
/// treats the old manifest row as unrelated. Require the operator to prune the
/// old identity first instead of guessing replacement intent from a command
/// collision alone.
///
/// Returns the blocked dependency names mapped to an operator-facing reason.
/// The caller fails only those dependencies so one unresolved rename does not
/// block every unrelated update on the host.
pub(crate) fn identity_handoff_conflicts(
    manifest: &Manifest,
    entries: &[Entry],
    env: &RuntimeEnv,
    pkg_mgr: &str,
) -> BTreeMap<String, String> {
    let active_entries = entries
        .iter()
        .filter(|entry| {
            matches!(
                platform::filter_match(&entry.filter, env),
                platform::FilterMatch::Match
            ) && !(entry.method == method::PKG
                && config::resolve_override_for_runtime(
                    &entry.name,
                    &entry.aliases,
                    Some(pkg_mgr),
                    env.is_android(),
                ) == "NONE")
        })
        .collect::<Vec<_>>();
    let mut conflicts = BTreeMap::new();
    let mut command_claims = HashMap::<&str, &str>::new();
    for entry in &active_entries {
        if entry.cmd.is_empty() {
            continue;
        }
        if let Some(previous) = command_claims.insert(&entry.cmd, &entry.name) {
            if previous != entry.name {
                // Neither claimant can be installed safely: parallel installers
                // define no winner for a shared public command.
                let reason = format!(
                    "duplicate active command claim for `{}`: configured `{previous}` conflicts with `{}`; give each dependency a distinct command",
                    entry.cmd, entry.name
                );
                conflicts
                    .entry(previous.to_owned())
                    .or_insert_with(|| reason.clone());
                conflicts.entry(entry.name.clone()).or_insert(reason);
            }
        }
    }

    for old in manifest.effective_entries() {
        if old.cmd.is_empty() {
            continue;
        }
        if let Some(new) = active_entries
            .iter()
            .copied()
            .find(|entry| entry.name != old.name && entry.cmd == old.cmd)
        {
            // A prior Shdeps version may already have completed and recorded
            // this provider change while retaining a configured-but-inactive
            // platform row (or the old command spelling for another active
            // dependency). In that state there is no rename left to infer:
            // the manifest already names the sole active owner of the exact
            // command. Let the normal method-specific ownership checks verify
            // it and let same-name updates refresh any stale old row.
            //
            // Do not extend this to name-only or method-only matches. Without
            // the exact recorded command, a newly configured provider could
            // still mistake the old provider's executable for its own proof.
            if configured_identity_relinquished_command(old, entries, env, pkg_mgr)
                && manifest
                    .get(&new.name)
                    .is_some_and(|installed| installed.cmd == new.cmd)
            {
                continue;
            }
            conflicts.entry(new.name.clone()).or_insert_with(|| {
                format!(
                    "unsupported dependency identity handoff for command `{}`: manifest `{}` conflicts with configured `{}`; remove the old declaration, run `shdeps prune`, then retry the replacement",
                    old.cmd, old.name, new.name
                )
            });
        }
    }

    conflicts
}

/// Builds a transition map keyed by dependency name.
pub(crate) fn by_name(
    manifest: &Manifest,
    entries: &[Entry],
    roots: &Roots,
) -> Result<HashMap<String, Transition>> {
    let mut durable = durable_transitions(roots)?
        .into_iter()
        .map(|pending| (pending.record.transition.old.name.clone(), pending.record))
        .collect::<HashMap<_, _>>();
    cleanup::method_transitions(manifest, entries)
        .into_iter()
        .map(|entry| {
            // A saved row is human-editable state. Validate it before its name
            // or command participates in link-state and public-bin paths.
            cleanup::validate_manifest_artifact_entry(&entry)?;
            if let Some(record) = durable.remove(&entry.name) {
                let target = entries
                    .iter()
                    .find(|candidate| candidate.name == entry.name);
                if record.transition.old != entry
                    || !matches!(
                        record.phase,
                        DurableTransitionPhase::Prepared | DurableTransitionPhase::Installing
                    )
                    || target.is_none_or(|target| !entry_matches_target(&record, target))
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "pending method transition for {} does not match live ownership",
                            entry.name
                        ),
                    )
                    .into());
                }
                return Ok((entry.name.clone(), record.transition));
            }

            let bin_state = link_state::path(&roots.state_dir, &entry.name, Kind::Bin);
            // A method change may be the first operation after a killed repo
            // relink. Recover prepublication command ownership before taking
            // the old-method snapshot so cleanup cannot strand a newly live
            // symlink merely because the repo disappeared from configuration.
            link_state::recover_reconcile(&bin_state)?;
            let bin_links = link_state::read(&bin_state)?;
            let extra_links = link_state::read(&link_state::path(
                &roots.state_dir,
                &entry.name,
                Kind::Extras,
            ))?;
            let archive_state = if entry.method == method::GITHUB_RELEASE {
                github_release_install::archive_state(
                    &roots.state_dir,
                    &roots.install_dir,
                    &roots.bin_dir.join(&entry.cmd),
                    &entry.name,
                )?
            } else {
                ArchiveState::None
            };
            let archive_root_identity = if entry.method == method::GITHUB_RELEASE {
                file_identity(&roots.install_dir.join(&entry.name))?
            } else {
                None
            };
            let cleanup_evidence = cleanup::capture_evidence(
                &entry,
                &cleanup::Roots {
                    state_dir: roots.state_dir.clone(),
                    install_dir: roots.install_dir.clone(),
                    bin_dir: roots.bin_dir.clone(),
                },
            )?;
            cleanup_evidence.validate_for(
                &entry,
                &cleanup::Roots {
                    state_dir: roots.state_dir.clone(),
                    install_dir: roots.install_dir.clone(),
                    bin_dir: roots.bin_dir.clone(),
                },
            )?;
            Ok((
                entry.name.clone(),
                Transition {
                    old: entry,
                    bin_links,
                    extra_links,
                    archive_state,
                    archive_root_identity,
                    cleanup_evidence,
                },
            ))
        })
        .collect()
}

/// Returns the old manifest row for a transition.
pub(crate) fn old(transition: &Transition) -> &ManifestEntry {
    &transition.old
}

/// Returns whether the previous built-in method proves ownership of the
/// canonical install root that a new `github:repo` install will reuse.
///
/// External toolchains always install beneath that managed root. A GitHub
/// release owns it only when archive evidence is proven; raw release binaries,
/// packages, and custom hooks do not authorize deleting a coincidental path.
pub(crate) fn owns_repo_destination(transition: &Transition) -> bool {
    method::is_external(&transition.old.method)
        || (transition.old.method == method::GITHUB_RELEASE
            && transition.archive_state == ArchiveState::Proven)
}

/// Refreshes filesystem-derived transition evidence under the checkout lock.
///
/// `by_name` runs before workers acquire dependency checkout locks. Structural
/// state in the manifest remains valid across that wait, but an installer may
/// legally replace a release root while holding the shared lock. Re-reading the
/// archive marker and live links from the lock-normalized physical root keeps a
/// stale pre-worker snapshot from authorizing deletion of the new generation.
pub(crate) fn revalidate_for_repo_install(
    transition: Option<&Transition>,
    roots: &Roots,
    locked_repo_root: &Path,
) -> Result<Option<Transition>> {
    let Some(transition) = transition else {
        return Ok(None);
    };
    let mut refreshed = transition.clone();
    if refreshed.old.method == method::GITHUB_RELEASE {
        let install_base = cleanup::install_root_for_repo(locked_repo_root, &refreshed.old.name)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cannot derive install root from acquired checkout-lock path",
                )
            })?;
        let explicit =
            github_release_install::explicit_archive_state(&install_base, &refreshed.old.name)?;
        let recorded_root_matches = refreshed
            .archive_root_identity
            .is_some_and(|identity| identity.matches(locked_repo_root));
        let checkout_metadata_present = path_entry_exists(&locked_repo_root.join(".git"))?;
        refreshed.archive_state = if explicit == ArchiveState::Proven {
            ArchiveState::Proven
        } else if !checkout_metadata_present
            && refreshed.archive_state == ArchiveState::Proven
            && recorded_root_matches
        {
            github_release_install::archive_state(
                &roots.state_dir,
                &install_base,
                &roots.bin_dir.join(&refreshed.old.cmd),
                &refreshed.old.name,
            )?
        } else {
            // Legacy archive proof is path-based: a public symlink can keep
            // resolving after another writer replaces the directory at the
            // same name. It authorizes only the exact root generation whose
            // identity was observed before waiting for the checkout lock.
            ArchiveState::None
        };
        // A recorded identity that still names this root stays as recorded:
        // a reboot may have renumbered its device, and a resumed handoff
        // must present the snapshot its durable record holds.
        if !recorded_root_matches {
            refreshed.archive_root_identity = file_identity(locked_repo_root)?;
        }
    }
    Ok(Some(refreshed))
}

// Snapshot one real directory generation on Unix; platforms without a stable
// inode API intentionally cannot retain legacy path-only archive proof.
fn file_identity(path: &Path) -> Result<Option<FileIdentity>> {
    #[cfg(not(unix))]
    {
        let _ = path;
        return Ok(None);
    }

    #[cfg(unix)]
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            Ok(Some(FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
                journaled: Journaled::default(),
            }))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// Returns whether the still-configured old identity no longer owns its saved command here.
fn configured_identity_relinquished_command(
    old: &ManifestEntry,
    entries: &[Entry],
    env: &RuntimeEnv,
    pkg_mgr: &str,
) -> bool {
    entries.iter().any(|entry| {
        entry.name == old.name
            && (entry.cmd != old.cmd
                || platform::filter_match(&entry.filter, env) != platform::FilterMatch::Match
                || (entry.method == method::PKG
                    && config::resolve_override_for_runtime(
                        &entry.name,
                        &entry.aliases,
                        Some(pkg_mgr),
                        env.is_android(),
                    ) == "NONE"))
    })
}

// Probe a no-follow ownership marker while preserving all errors except true
// absence; a malformed .git entry must still disqualify legacy archive proof.
fn path_entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Recovers any interrupted raw-release command publication visible to this run.
pub(crate) fn recover_pending_publications(
    entries: &[Entry],
    manifest: &Manifest,
    manifest_path: &Path,
    roots: &Roots,
) -> Result<()> {
    #[cfg(unix)]
    {
        let mut commands = BTreeSet::new();
        commands.extend(
            entries
                .iter()
                .filter(|entry| !entry.cmd.is_empty())
                .map(|entry| entry.cmd.as_str()),
        );
        commands.extend(
            manifest
                .effective_entries()
                .into_iter()
                .filter(|entry| !entry.cmd.is_empty())
                .map(|entry| entry.cmd.as_str()),
        );
        for command in commands {
            if config::valid_cmd_basename(command) {
                recover_public_transition(manifest_path, &roots.bin_dir.join(command), roots)?;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = (entries, manifest, manifest_path, roots);
    }
    Ok(())
}

#[cfg(unix)]
fn public_transition_path(public: &Path) -> Result<PathBuf> {
    let parent = public.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "public command has no parent directory",
        )
    })?;
    let name = public
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "public command has no UTF-8 basename",
            )
        })?;
    Ok(parent.join(format!(".{name}.shdeps-public-transition-v1")))
}

#[cfg(unix)]
fn expected_public_source(entry: &ManifestEntry) -> PathBuf {
    if entry.method == method::GITHUB_REPO {
        PathBuf::from(&entry.install_path)
            .join("bin")
            .join(&entry.cmd)
    } else {
        PathBuf::from(&entry.install_path)
    }
}

#[cfg(unix)]
fn public_symlink_matches(path: &Path, source: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_symlink()
            && fs::read_link(path).is_ok_and(|target| target == source)
    })
}

#[cfg(unix)]
fn remove_recorded_transition_symlink(path: &Path, source: &Path) -> Result<bool> {
    if !public_symlink_matches(path, source) {
        return Ok(false);
    }
    // Transition swap names are unique and, once journaled, are already the
    // recovery location. Moving one through the generic unlink quarantine
    // would create an unrecorded second crash state.
    fs::remove_file(path)?;
    Ok(true)
}

#[cfg(unix)]
fn read_public_transition(public: &Path) -> Result<Option<(PathBuf, PublicTransitionRecord)>> {
    let journal = public_transition_path(public)?;
    let metadata = match fs::symlink_metadata(&journal) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "public command transition is not a private record: {}",
                journal.display()
            ),
        )
        .into());
    }
    let bytes = crate::state::read_private_bounded(&journal, MAX_PUBLIC_TRANSITION_RECORD_BYTES)?;
    let mut record: PublicTransitionRecord = serde_json::from_slice(&bytes).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("malformed public command transition record: {error}"),
        )
    })?;
    record.expected.bind(Journaled::at(&journal));
    validate_public_transition(public, &journal, &record)?;
    Ok(Some((journal, record)))
}

#[cfg(unix)]
fn validate_public_transition(
    public: &Path,
    journal: &Path,
    record: &PublicTransitionRecord,
) -> Result<()> {
    if record.format != PUBLIC_TRANSITION_FORMAT
        || record.public != public
        || record.old.name != record.new.name
        || record.old.cmd != record.new.cmd
        || record.old.cmd
            != public
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
        || record.old.method != method::GITHUB_RELEASE
        || !method::is_symlink_install_root(&record.new.method)
        || expected_public_source(&record.new) != record.source
        || public_transition_path(public)? != journal
        || record.swap.parent() != public.parent()
        || record
            .swap
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| {
                !name.starts_with(&format!(".{}.shdeps-public-swap.", record.old.cmd))
            })
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "public command transition does not belong to {}",
                public.display()
            ),
        )
        .into());
    }
    cleanup::validate_manifest_artifact_entry(&record.old)?;
    cleanup::validate_manifest_artifact_entry(&record.new)?;
    Ok(())
}

#[cfg(unix)]
fn remove_public_transition_journal(journal: &Path) -> Result<()> {
    match fs::remove_file(journal) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if let Some(parent) = journal.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_transitioned_binlink(record: &PublicTransitionRecord, roots: &Roots) -> Result<()> {
    if record.new.method != method::GITHUB_REPO {
        return Ok(());
    }
    let state_path = link_state::path(&roots.state_dir, &record.new.name, Kind::Bin);
    let mut links = link_state::read(&state_path)?;
    if !links.contains(&record.public) {
        links.push(record.public.clone());
        links.sort();
        links.dedup();
        link_state::write(&state_path, &links)?;
    }
    Ok(())
}

/// Moves the journal-validated generation at `swap` onto `public` during
/// recovery.
///
/// Both recovery branches keep only the generation at `swap` and then discard
/// whatever ends up at `swap`, so where the atomic exchange is unavailable
/// (Android never calls `renameat2`, see `repo_transition::RENAMEAT2_ALLOWED`)
/// one plain rename reaches the same end state atomically: it replaces the
/// displaced generation that recovery would delete anyway and leaves `swap`
/// absent, a state the same recovery already accepts on a rerun. This lets a
/// journal written by an older Shdeps that could still exchange be finished.
#[cfg(unix)]
fn settle_public_swap(public: &Path, swap: &Path) -> Result<()> {
    if crate::repo_transition::renameat2_allowed() {
        crate::repo_transition::rename_exchange(public, swap)?;
    } else {
        fs::rename(swap, public)?;
    }
    Ok(())
}

/// Which side of a public-command exchange recovery keeps.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct PublicRecoveryPlan {
    /// The manifest still records the old release, so the old file returns.
    restore_old: bool,
    /// The two generations must be exchanged before the journal retires.
    settle: bool,
}

/// Decides, without touching disk, how [`recover_public_transition`] finishes
/// one journal, or returns the error it fails closed with.
///
/// Shared with `shdeps health` so a record the next update refuses is
/// reported as blocking rather than as routine pending state.
#[cfg(unix)]
fn plan_public_recovery(
    installed: &Manifest,
    public: &Path,
    record: &PublicTransitionRecord,
) -> Result<PublicRecoveryPlan> {
    let current = installed.get(&record.old.name);
    let manifest_is_old = current == Some(&record.old);
    let manifest_is_new = current == Some(&record.new);
    if !manifest_is_old && !manifest_is_new {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "public command transition cannot classify manifest row for {}",
                record.old.name
            ),
        )
        .into());
    }

    let swap = &record.swap;
    let public_is_old = cleanup::regular_file_matches_after_rename(public, &record.expected)?;
    let public_is_new = public_symlink_matches(public, &record.source);
    let swap_is_old = cleanup::regular_file_matches_after_rename(swap, &record.expected)?;
    let swap_is_new = public_symlink_matches(swap, &record.source);
    let swap_exists = fs::symlink_metadata(swap).is_ok();

    if manifest_is_old {
        let settle = public_is_new && swap_is_old;
        if !settle && !public_is_old {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "public command transition found an unrecognized live path at {}",
                    public.display()
                ),
            )
            .into());
        }
        // Settling moves the new link into `swap`; otherwise `swap` must
        // already be that link or absent.
        if !settle && !swap_is_new && swap_exists {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "public command transition preserved an unexpected rollback object at {}",
                    swap.display()
                ),
            )
            .into());
        }
        return Ok(PublicRecoveryPlan {
            restore_old: true,
            settle,
        });
    }

    let settle = public_is_old && swap_is_new;
    if !settle && !public_is_new {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "committed public command transition found an unrecognized live path at {}",
                public.display()
            ),
        )
        .into());
    }
    // Settling moves the old file into `swap`; otherwise `swap` must already
    // be one of the two recorded generations or absent.
    if !settle && swap_exists && !swap_is_old && !swap_is_new {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "public command transition preserved an unexpected commit object at {}",
                swap.display()
            ),
        )
        .into());
    }
    Ok(PublicRecoveryPlan {
        restore_old: false,
        settle,
    })
}

#[cfg(unix)]
fn recover_public_transition(manifest_path: &Path, public: &Path, roots: &Roots) -> Result<()> {
    let Some((journal, record)) = read_public_transition(public)? else {
        return Ok(());
    };
    let swap = record.swap.clone();
    let installed = manifest::read(manifest_path)?;
    let plan = plan_public_recovery(&installed, public, &record)?;

    if plan.restore_old {
        if plan.settle {
            settle_public_swap(public, &swap)?;
            if !cleanup::regular_file_matches_after_rename(public, &record.expected)? {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "restored public command does not match its transition record",
                )
                .into());
            }
        }

        if public_symlink_matches(&swap, &record.source) {
            remove_recorded_transition_symlink(&swap, &record.source)?;
        } else if fs::symlink_metadata(&swap).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "public command transition preserved an unexpected rollback object at {}",
                    swap.display()
                ),
            )
            .into());
        }
        if let Some(parent) = public.parent() {
            sync_directory(parent)?;
        }
        remove_public_transition_journal(&journal)?;
        return Ok(());
    }

    if plan.settle {
        settle_public_swap(public, &swap)?;
    }
    if !public_symlink_matches(public, &record.source) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "committed public command does not match its transition record",
        )
        .into());
    }
    ensure_transitioned_binlink(&record, roots)?;
    let swap_exists = fs::symlink_metadata(&swap).is_ok();
    let swap_is_new = public_symlink_matches(&swap, &record.source);
    if cleanup::regular_file_matches_after_rename(&swap, &record.expected)? {
        // `swap` is already a unique, journal-recorded recovery path whose
        // exact file generation was validated above. Moving it through the
        // generic cleanup quarantine would create a second, unjournaled crash
        // window, so retire the recorded generation in place.
        fs::remove_file(&swap)?;
    } else if swap_exists && !swap_is_new {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "public command transition preserved an unexpected commit object at {}",
                swap.display()
            ),
        )
        .into());
    } else if swap_is_new {
        remove_recorded_transition_symlink(&swap, &record.source)?;
    }
    if let Some(parent) = public.parent() {
        sync_directory(parent)?;
    }
    remove_public_transition_journal(&journal)?;
    Ok(())
}

/// Read-only verdict on the public-command journal beside `public`, or
/// `None` when there is none.
#[cfg(unix)]
pub(crate) fn classify_public_transition(
    manifest_path: &Path,
    public: &Path,
) -> Option<PendingRecord> {
    let (journal, record) = match read_public_transition(public) {
        Ok(None) => return None,
        Ok(Some(found)) => found,
        // Retired between the existence check and the read.
        Err(error) if error.is_not_found() => return None,
        Err(error) => {
            return Some(PendingRecord {
                name: None,
                path: public_transition_path(public).unwrap_or_else(|_| public.to_path_buf()),
                verdict: PendingVerdict::Blocked(error.to_string()),
            });
        }
    };
    // Read after the journal, as recovery does.
    let verdict = match manifest::read(manifest_path)
        .and_then(|manifest| plan_public_recovery(&manifest, public, &record))
    {
        Ok(_) => PendingVerdict::Recoverable,
        Err(error) => PendingVerdict::Blocked(error.to_string()),
    };
    Some(PendingRecord {
        name: Some(record.old.name),
        path: journal,
        verdict,
    })
}

#[cfg(unix)]
fn write_public_transition_record(journal: &Path, record: &PublicTransitionRecord) -> Result<()> {
    let parent = journal.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "public command transition has no parent directory",
        )
    })?;
    let name = journal
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "public command transition has no UTF-8 basename",
            )
        })?;
    let mut encoded = serde_json::to_string_pretty(record)?;
    encoded.push('\n');
    for _ in 0..16 {
        let nonce = PUBLIC_TRANSITION_NONCE.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".{name}.tmp.{}.{}", std::process::id(), nonce));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut file = match options.open(&temp) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let write = file
            .write_all(encoded.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        let publish = crate::repo_transition::rename_noreplace(&temp, journal)
            .and_then(|()| File::open(parent)?.sync_all());
        let _ = fs::remove_file(&temp);
        return publish.map_err(Into::into);
    }
    Err(std::io::Error::other("could not allocate public transition record staging path").into())
}

#[cfg(unix)]
fn begin_public_transition(
    transition: &Transition,
    new: ManifestEntry,
    roots: &Roots,
    manifest_path: &Path,
) -> Result<PathBuf> {
    let public = roots.bin_dir.join(&new.cmd);
    recover_public_transition(manifest_path, &public, roots)?;
    let expected = transition
        .cleanup_evidence
        .public_regular_identity()
        .cloned()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "raw release transition has no public command identity",
            )
        })?;
    if !cleanup::regular_file_unchanged(&public, &expected)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "public command changed before transition publication",
        )
        .into());
    }
    let source = expected_public_source(&new);
    let journal = public_transition_path(&public)?;
    let mut swap = None;
    for _ in 0..16 {
        let nonce = PUBLIC_TRANSITION_NONCE.fetch_add(1, Ordering::Relaxed);
        let candidate = public.with_file_name(format!(
            ".{}.shdeps-public-swap.{}.{}",
            new.cmd,
            std::process::id(),
            nonce
        ));
        match fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                swap = Some(candidate);
                break;
            }
            Ok(_) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let swap = swap
        .ok_or_else(|| std::io::Error::other("could not allocate public transition swap path"))?;
    let record = PublicTransitionRecord {
        format: PUBLIC_TRANSITION_FORMAT.to_owned(),
        public: public.clone(),
        swap: swap.clone(),
        source: source.clone(),
        old: transition.old.clone(),
        new,
        expected,
    };
    write_public_transition_record(&journal, &record)?;
    if let Err(error) = std::os::unix::fs::symlink(&source, &swap) {
        return match recover_public_transition(manifest_path, &public, roots) {
            Ok(()) => Err(error.into()),
            Err(recovery) => Err(std::io::Error::other(format!(
                "public command staging failed ({error}); recovery also failed ({recovery})"
            ))
            .into()),
        };
    }
    sync_directory(
        public
            .parent()
            .expect("validated public command has a parent"),
    )?;
    if let Err(error) = crate::repo_transition::rename_exchange(&public, &swap) {
        return match recover_public_transition(manifest_path, &public, roots) {
            Ok(()) => Err(error.into()),
            Err(recovery) => Err(std::io::Error::other(format!(
                "public command exchange failed ({error}); recovery also failed ({recovery})"
            ))
            .into()),
        };
    }
    sync_directory(
        public
            .parent()
            .expect("validated public command has a parent"),
    )?;
    if !cleanup::regular_file_matches_after_rename(&swap, &record.expected)? {
        let recovery = recover_public_transition(manifest_path, &public, roots);
        return Err(std::io::Error::other(match recovery {
            Ok(()) => "public command changed during atomic publication; restored it".to_owned(),
            Err(error) => format!(
                "public command changed during atomic publication; recovery failed: {error}"
            ),
        })
        .into());
    }
    Ok(public)
}

/// Runs an installer with transition-only public-bin preparation.
pub(crate) fn install_with_prepared(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    manifest_path: &Path,
    install: impl FnOnce(&Path) -> Result<Item>,
) -> Result<Item> {
    install_with_prepared_and_commit(
        entry,
        transition,
        roots,
        manifest_path,
        install,
        manifest::upsert,
    )
}

fn install_with_prepared_and_commit(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    manifest_path: &Path,
    install: impl FnOnce(&Path) -> Result<Item>,
    commit_manifest: impl FnOnce(&Path, ManifestEntry) -> Result<()>,
) -> Result<Item> {
    crate::cancellation::check()?;
    // Built-in installers never target `pkg` (the package phase journals
    // those directly), so no installer identity is bound here.
    let Some(mut durable) =
        begin_durable_transition(entry, transition, roots, manifest_path, None)?
    else {
        let item = install(manifest_path)?;
        crate::cancellation::check()?;
        return Ok(item);
    };
    let retry = durable.is_retry();
    durable.mark_installing(roots)?;
    let mut item = install(durable.manifest_path())?;
    crate::cancellation::check()?;
    // With nothing installed, the old method keeps its command and manifest
    // row. An open record would only make a later run fail in which `github`
    // resolves to the old method again. What an earlier, interrupted attempt
    // changed is not known here, so its record stays.
    if item.reason.installed_nothing() {
        if !retry {
            durable.finish(roots)?;
        }
        return Ok(item);
    }
    if item.failed {
        return Ok(item);
    }
    durable.mark_installed(entry, roots)?;
    crate::cancellation::check()?;
    let publication = durable.commit_with(entry, roots, manifest_path, commit_manifest)?;
    match finish_publication(publication, manifest_path, roots) {
        Ok(Some(warning)) => {
            item.status = crate::update::ItemStatus::Warning;
            item.reason = crate::update::ItemReason::Other;
            item.detail = format!("{}; {warning}", item.detail);
        }
        Ok(None) => {}
        Err(error) => {
            item.status = crate::update::ItemStatus::Warning;
            item.reason = crate::update::ItemReason::Other;
            item.detail = format!(
                "{}; committed the new provider but public command finalization needs recovery: {error}",
                item.detail
            );
        }
    }
    Ok(item)
}

#[cfg(test)]
fn prepare_manifest_with_nonce(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    manifest_path: &Path,
    mut next_nonce: impl FnMut() -> u64,
) -> Result<Option<PathBuf>> {
    let Some(transition) = transition else {
        return Ok(None);
    };
    if transition.old.method != method::GITHUB_RELEASE
        || transition.old.cmd != entry.cmd
        || !method::is_symlink_install_root(&entry.method)
    {
        return Ok(None);
    }
    if transition.archive_state == ArchiveState::Ambiguous {
        return Err(std::io::Error::other(format!(
            "refusing to replace ambiguous legacy release command: {}",
            roots.bin_dir.join(&entry.cmd).display()
        ))
        .into());
    }

    let parent = manifest_path.parent().unwrap_or(&roots.state_dir);
    let name = manifest_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("manifest");
    for _ in 0..16 {
        let nonce = next_nonce();
        let prepared = parent.join(format!(
            ".{name}.shdeps-transition.{}.{}",
            std::process::id(),
            nonce
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&prepared) {
            Ok(mut file) => {
                let content = format!("{}\n", transition.old.line());
                let write = file
                    .write_all(content.as_bytes())
                    .and_then(|()| file.sync_all());
                drop(file);
                if let Err(error) = write {
                    let _ = fs::remove_file(&prepared);
                    return Err(error.into());
                }
                return Ok(Some(prepared));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(std::io::Error::other("could not allocate prepared manifest path").into())
}

fn installed_entry(manifest_path: &Path, entry: &Entry) -> Result<ManifestEntry> {
    validate_private_transition_file(manifest_path)?;
    let bytes =
        crate::state::read_private_bounded(manifest_path, MAX_DURABLE_TRANSITION_RECORD_BYTES)?;
    if bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "prepared method-transition manifest contains a NUL byte",
        )
        .into());
    }
    let content = std::str::from_utf8(&bytes).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("prepared method-transition manifest is not UTF-8: {error}"),
        )
    })?;
    let installed = Manifest::parse(content);
    let current = installed.get(&entry.name).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "successful transition did not record a manifest row",
        )
    })?;
    if current.method != entry.method || current.cmd != entry.cmd {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "successful transition recorded an unexpected manifest row",
        )
        .into());
    }
    if installed.entries().len() != 1 || installed.count(&entry.name) != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "successful transition recorded unexpected extra manifest rows",
        )
        .into());
    }
    cleanup::validate_manifest_artifact_entry(current)?;
    Ok(current.clone())
}

/// Cleans old artifacts after a new method has successfully recorded itself.
pub(crate) fn cleanup_successful(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    locked_repo_root: Option<&Path>,
) -> Result<Option<String>> {
    let Some(transition) = transition else {
        return Ok(None);
    };
    if transition.old.method == method::GITHUB_REPO && locked_repo_root.is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "github:repo transition cleanup requires an acquired checkout-lock root",
        )
        .into());
    }

    if let Err(error) = cleanup_snapshot(entry, transition, roots, locked_repo_root) {
        return Ok(Some(error.to_string()));
    }
    if let Err(error) = finish_committed_transition(entry, transition, roots) {
        return Ok(Some(format!(
            "old provider cleanup completed, but retiring its transition record failed: {error}"
        )));
    }
    Ok(None)
}

fn finish_committed_transition(
    entry: &Entry,
    transition: &Transition,
    roots: &Roots,
) -> Result<()> {
    let path = durable_transition_path(roots, &entry.name);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let record = read_durable_transition(&path, roots)?;
    if record.transition != *transition
        || record.target_method != entry.method
        || record.target_cmd != entry.cmd
        || record.target_cmd_explicit != entry.cmd_explicit
        || record.target_aliases != entry.aliases
        || record.target_filter != entry.filter
        || record.phase != DurableTransitionPhase::ManifestCommitted
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "committed method transition for {} changed before cleanup acknowledgement",
                entry.name
            ),
        )
        .into());
    }
    DurableTransition { path, record }.finish(roots)
}

/// Finishes a custom transition by exact-cleaning only the old snapshot paths
/// that still match the saved pre-install state. A custom provider's arbitrary
/// output can collide with old built-in paths, so changed or ambiguous paths
/// are preserved and the journal is retained for a later retry; the record is
/// retired only once every safe snapshot path is gone.
pub(crate) fn finish_custom_transition(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    locked_repo_root: Option<&Path>,
) -> Result<Option<String>> {
    let Some(transition) = transition else {
        return Ok(None);
    };
    cleanup_successful(entry, Some(transition), roots, locked_repo_root)
}

fn publish_replacement_public_bin(
    entry: &Entry,
    transition: Option<&Transition>,
    roots: &Roots,
    real_manifest_path: &Path,
    install_manifest_path: &Path,
) -> Result<PublicPublication> {
    let Some(transition) = transition else {
        return Ok(PublicPublication::None);
    };

    if transition.old.method != method::GITHUB_RELEASE
        || transition.old.cmd != entry.cmd
        || !method::is_symlink_install_root(&entry.method)
    {
        return Ok(PublicPublication::None);
    }

    let original = roots.bin_dir.join(&entry.cmd);
    match transition.archive_state {
        ArchiveState::Proven if github_release_install::is_non_symlink(&original) => {
            // Archive installs never own a regular launcher they preserved.
            // Moving it aside here would let the new method replace it and the
            // success path would then discard the only copy.
            return Ok(PublicPublication::None);
        }
        ArchiveState::Ambiguous => {
            return Err(std::io::Error::other(format!(
                "refusing to replace ambiguous legacy release command: {}",
                original.display()
            ))
            .into());
        }
        ArchiveState::None | ArchiveState::Proven => {}
    }
    let installed = manifest::read(install_manifest_path)?;
    let current = installed.get(&entry.name).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "successful transition did not record a manifest row",
        )
    })?;
    if current.method != entry.method || current.cmd != entry.cmd {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "successful transition recorded an unexpected manifest row",
        )
        .into());
    }
    let source = if entry.method == method::GITHUB_REPO {
        PathBuf::from(&current.install_path)
            .join("bin")
            .join(&entry.cmd)
    } else {
        PathBuf::from(&current.install_path)
    };
    if !crate::process::executable_path(&source) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "successful transition produced no executable command at {}",
                source.display()
            ),
        )
        .into());
    }

    let Some(expected) = transition.cleanup_evidence.public_regular_identity() else {
        if public_symlink_matches(&original, &source) {
            return Ok(PublicPublication::None);
        }
        return Ok(PublicPublication::Warning(format!(
            "public command is no longer the snapshotted raw release; preserved it at {}",
            original.display()
        )));
    };
    if !cleanup::regular_file_unchanged(&original, expected)? {
        return Ok(PublicPublication::Warning(format!(
            "public command changed during method transition; preserved replacement at {}",
            original.display()
        )));
    }

    #[cfg(not(unix))]
    {
        let _ = source;
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic raw-command transition is unsupported on this platform",
        )
        .into());
    }

    #[cfg(unix)]
    {
        let public =
            begin_public_transition(transition, current.clone(), roots, real_manifest_path)?;
        Ok(PublicPublication::Pending(public))
    }
}

fn cleanup_snapshot(
    entry: &Entry,
    transition: &Transition,
    roots: &Roots,
    locked_repo_root: Option<&Path>,
) -> Result<()> {
    let preserve = preserve_paths(entry, roots, locked_repo_root)?;

    match transition.old.method.as_str() {
        method::PKG => {
            // System packages are not shdeps-owned. Once another method has
            // succeeded, the manifest swap is enough; the OS package remains
            // available for anything else on the machine that might use it.
            crate::package_proof::remove(&roots.state_dir, &transition.old.name)?;
        }
        method::GITHUB_REPO => {
            let install_path = locked_repo_root.ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "github:repo transition cleanup requires an acquired checkout-lock root",
                )
            })?;
            let preserves_replacement_root = preserve.contains(install_path);
            if !preserves_replacement_root
                && !transition
                    .cleanup_evidence
                    .authorizes_managed_root(&roots.install_dir, install_path)
            {
                return Err(std::io::Error::other(format!(
                    "repository root changed after transition evidence was captured: {}",
                    install_path.display()
                ))
                .into());
            }
            let logical_root = roots.install_dir.join(config::canonical_name(
                &transition.old.name,
                method::GITHUB_REPO,
            ));
            let owner_roots = if preserves_replacement_root {
                let mut roots_for_links = vec![install_path.to_path_buf()];
                if transition
                    .cleanup_evidence
                    .logical_base_matches(&roots.install_dir)
                {
                    roots_for_links.push(logical_root);
                }
                roots_for_links
            } else {
                transition
                    .cleanup_evidence
                    .owner_roots(&roots.install_dir, logical_root)
            };
            unlink_snapshot(
                &roots.state_dir,
                &transition.old.name,
                Kind::Bin,
                &transition.bin_links,
                &preserve,
                &owner_roots,
            )?;
            unlink_snapshot(
                &roots.state_dir,
                &transition.old.name,
                Kind::Extras,
                &transition.extra_links,
                &preserve,
                &owner_roots,
            )?;

            // Repository ownership comes from the validated dependency name,
            // never the human-editable recorded install path.
            if !preserve.contains(install_path)
                && transition.cleanup_evidence.remove_managed_root()?
            {
                if let Some(install_root) = transition.cleanup_evidence.physical_install_base() {
                    remove_empty_install_parents(install_path, install_root)?;
                }
            }

            let legacy_bin = roots.bin_dir.join(config::short_name(&transition.old.name));
            if !preserve.contains(&legacy_bin) {
                let cleanup_roots = crate::cleanup::Roots {
                    state_dir: roots.state_dir.clone(),
                    install_dir: roots.install_dir.clone(),
                    bin_dir: roots.bin_dir.clone(),
                };
                crate::cleanup::remove_legacy_repo_command(
                    &transition.old,
                    &cleanup_roots,
                    &owner_roots,
                )?;
            }
            remove_stamps(&roots.state_dir, &transition.old.name)?;
        }
        binary if method::is_binary_install_root(binary) => {
            let public_bin = roots.bin_dir.join(&transition.old.cmd);
            let logical_root = roots.install_dir.join(&transition.old.name);
            let owner_roots = transition
                .cleanup_evidence
                .owner_roots(&roots.install_dir, logical_root);
            let preserve_public_launcher = binary == method::GITHUB_RELEASE
                && transition.archive_state != ArchiveState::None
                && github_release_install::is_non_symlink(&public_bin);
            if binary == method::GITHUB_RELEASE {
                let links = std::iter::once(&public_bin)
                    .chain(&transition.bin_links)
                    .chain(&transition.extra_links)
                    .filter(|link| !preserve.contains(*link))
                    .cloned()
                    .collect::<Vec<_>>();
                let root = roots.install_dir.join(&transition.old.name);
                cleanup::retire_links_into_missing_root(&links, &root);
            }
            unlink_snapshot(
                &roots.state_dir,
                &transition.old.name,
                Kind::Bin,
                &transition.bin_links,
                &preserve,
                &owner_roots,
            )?;
            unlink_snapshot(
                &roots.state_dir,
                &transition.old.name,
                Kind::Extras,
                &transition.extra_links,
                &preserve,
                &owner_roots,
            )?;
            if !preserve_public_launcher && !preserve.contains(&public_bin) {
                let removed = cleanup::unlink_owned_symlink(&public_bin, &owner_roots)?;
                if !removed && binary == method::GITHUB_RELEASE {
                    if let Some(identity) = transition.cleanup_evidence.public_regular_identity() {
                        cleanup::remove_owned_regular_file(&public_bin, identity)?;
                    }
                }
            }

            let owns_install_root = binary != method::GITHUB_RELEASE
                || transition.archive_state == ArchiveState::Proven;
            if owns_install_root
                && !owner_roots.iter().any(|root| preserve.contains(root))
                && transition.cleanup_evidence.remove_managed_root()?
            {
                if let (Some(install_root), Some(install_base)) = (
                    transition.cleanup_evidence.managed_install_root(),
                    transition.cleanup_evidence.physical_install_base(),
                ) {
                    remove_empty_install_parents(install_root, install_base)?;
                }
            }
            remove_stamps(&roots.state_dir, &transition.old.name)?;
        }
        method::CUSTOM => remove_stamps(&roots.state_dir, &transition.old.name)?,
        _ => {}
    }

    if entry.method == method::CUSTOM {
        if let Some(path) = transition.cleanup_evidence.unresolved_managed_root()? {
            return Err(std::io::Error::other(format!(
                "preserved an old managed root changed by custom installation: {}",
                path.display()
            ))
            .into());
        }
        if transition.old.method == method::GITHUB_RELEASE
            && transition.archive_state != ArchiveState::Proven
        {
            let path = roots.install_dir.join(&transition.old.name);
            if fs::symlink_metadata(&path).is_ok() {
                return Err(std::io::Error::other(format!(
                    "preserved an ambiguous legacy release root after custom installation: {}",
                    path.display()
                ))
                .into());
            }
        }
    }

    Ok(())
}

fn preserve_paths(
    entry: &Entry,
    roots: &Roots,
    locked_repo_root: Option<&Path>,
) -> Result<BTreeSet<PathBuf>> {
    let mut preserve = BTreeSet::new();

    // New-method link state may live at the same `<name>.links` path as the
    // old method. Read it after the install succeeds so transition cleanup can
    // remove only pre-existing links without deleting the freshly linked public
    // command, man page, or completion.
    if matches!(
        entry.method.as_str(),
        method::GITHUB_REPO | method::GITHUB_RELEASE
    ) {
        for kind in [Kind::Bin, Kind::Extras] {
            if let Ok(links) =
                link_state::read(&link_state::path(&roots.state_dir, &entry.name, kind))
            {
                preserve.extend(links);
            }
        }
    }

    match entry.method.as_str() {
        symlink if method::is_symlink_install_root(symlink) => {
            preserve.insert(roots.bin_dir.join(&entry.cmd));
            preserve.insert(roots.install_dir.join(&entry.name));
            preserve.insert(locked_repo_root.map_or_else(
                || crate::cleanup::physical_install_root(&roots.install_dir).join(&entry.name),
                Path::to_path_buf,
            ));
        }
        method::GITHUB_RELEASE => {
            let public_bin = roots.bin_dir.join(&entry.cmd);
            preserve.insert(public_bin.clone());

            // A repo-to-release transition holds the checkout lock for one
            // physical root. Treat that path as the ownership authority all
            // the way through cleanup: the configured install directory may be
            // a symlink that is retargeted after the release installer writes
            // the new archive but before this preservation check runs.
            let install_base = match locked_repo_root {
                Some(repo_root) => crate::cleanup::install_root_for_repo(repo_root, &entry.name)
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "cannot derive install root from acquired checkout-lock path",
                        )
                    })?,
                None => crate::cleanup::physical_install_root(&roots.install_dir),
            };
            let install_root = locked_repo_root
                .map(Path::to_path_buf)
                .unwrap_or_else(|| install_base.join(&entry.name));
            if github_release_install::archive_state(
                &roots.state_dir,
                &install_base,
                &public_bin,
                &entry.name,
            )? == ArchiveState::Proven
                || release_install_root_is_owned(&install_root, &public_bin)
            {
                preserve.insert(roots.install_dir.join(&entry.name));
                preserve.insert(install_root);
            }
        }
        _ => {}
    }

    Ok(preserve)
}

fn release_install_root_is_owned(path: &Path, public_bin: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };

    // `github:release` has two ownership modes. Raw/compressed single-file
    // assets own only the public binary, while archive assets replace the
    // managed install root with a real directory and then symlink the public
    // command into it. During a method transition from `github:repo`, that same
    // path may still be a symlink to a local development checkout. Preserving
    // the symlink would leave stale repo state behind and make `dep-root` point
    // at a clone even though the configured method is now release-based. A real
    // directory is only safe to keep when the public command actually resolves
    // into it. A repo -> raw-release transition can leave an old real checkout
    // directory at the same path; preserving it would make the manifest say
    // release while `dep-root` and cleanup still see stale repo-owned files.
    // The public command is the legacy proof of archive ownership because raw
    // release installs write a regular bin file, while old archive installs
    // exposed the selected binary from inside the extracted root. New archives
    // carry an explicit marker handled by `archive_state` above.
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }

    points_into(public_bin, path)
}

fn points_into(path: &Path, root: &Path) -> bool {
    // Fully resolve all symlink levels so chained symlinks (e.g. bin/tool ->
    // share/name/current -> share/name/v1.2.3/bin/tool) are handled correctly.
    // canonicalize fails for broken symlinks or targets that don't exist yet
    // during concurrent installs, so fall back to single-level read_link in
    // that case — the one-level result is still useful for the primary check.
    let resolved = match fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) => {
            if !fs::symlink_metadata(path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                path.to_path_buf()
            } else {
                match fs::read_link(path) {
                    Ok(target) if target.is_absolute() => target,
                    Ok(target) => path.parent().unwrap_or_else(|| Path::new("/")).join(target),
                    Err(_) => return false,
                }
            }
        }
    };

    // Canonicalize root as well — intermediate path components (e.g. a home
    // directory exposed through a /home -> /usr/home symlink) would otherwise
    // make the starts_with prefix check fail even for a correct containment.
    let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    resolved.starts_with(canonical_root)
}

fn unlink_snapshot(
    state_dir: &Path,
    name: &str,
    kind: Kind,
    snapshot: &[PathBuf],
    preserve: &BTreeSet<PathBuf>,
    owner_roots: &[PathBuf],
) -> Result<()> {
    for link in snapshot {
        if preserve.contains(link) {
            continue;
        }
        cleanup::unlink_owned_symlink(link, owner_roots)?;
    }

    // Clear the snapshot entries from the link-state file rather than
    // requiring byte-exact equality. The pre-fix code only cleared when
    // the on-disk state matched the snapshot exactly; if any entry in
    // the snapshot had been deleted externally (manual edit, partial
    // failure of a prior run, parallel install), the comparison failed
    // and the state file kept stale entries pointing at paths that no
    // longer exist. Recompute the remainder by filtering the snapshot
    // out of the current state and writing only what is left.
    let state_path = link_state::path(state_dir, name, kind);
    let current = link_state::read(&state_path)?;
    let snapshot_set: BTreeSet<&PathBuf> = snapshot
        .iter()
        .filter(|link| !preserve.contains(*link))
        .collect();
    let remainder: Vec<PathBuf> = current
        .into_iter()
        .filter(|link| !snapshot_set.contains(link))
        .collect();
    link_state::write(&state_path, &remainder)?;
    Ok(())
}

fn remove_stamps(state_dir: &Path, name: &str) -> Result<()> {
    cleanup::remove_stamps(state_dir, name, &mut cleanup::Summary::default())
}

fn remove_empty_install_parents(path: &Path, install_dir: &Path) -> Result<()> {
    let mut parent = path.parent();
    while let Some(dir) = parent {
        if dir == install_dir || dir == Path::new("/") {
            break;
        }
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
        parent = dir.parent();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_DURABLE_TRANSITION_RECORD_BYTES, PkgInstallerIdentity, Transition,
        begin_custom_durable_transition, begin_durable_transition, begin_public_transition,
        by_name, cleanup_snapshot, durable_transitions, ensure_durable_transition_dir,
        identity_handoff_conflicts, install_with_prepared, install_with_prepared_and_commit,
        points_into, prepare_manifest_with_nonce, public_transition_path, read_public_transition,
        recover_pending_transitions, recover_public_transition, unlink_snapshot,
    };
    #[cfg(unix)]
    use super::{
        PendingVerdict, classify_pending, classify_public_transition, durable_transition_path,
        revalidate_for_repo_install,
    };
    use crate::config::{Entry, parse_entry};
    use crate::github_release_install::{self, ArchiveState};
    use crate::link_state::{self, Kind, ReconcileLink};
    use crate::manifest::{Manifest, ManifestEntry};
    use crate::platform::RuntimeEnv;
    use crate::runtime::Roots;
    use crate::update::{Item, ItemReason};
    use std::collections::{BTreeSet, HashMap};
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};
    #[cfg(unix)]
    use std::path::Path;
    use std::path::PathBuf;

    fn cleanup_snapshot_for_test(
        entry: &Entry,
        transition: &Transition,
        roots: &Roots,
    ) -> crate::Result<()> {
        let cleanup_roots = crate::cleanup::Roots {
            state_dir: roots.state_dir.clone(),
            install_dir: roots.install_dir.clone(),
            bin_dir: roots.bin_dir.clone(),
        };
        let mut transition = transition.clone();
        transition.cleanup_evidence =
            crate::cleanup::capture_evidence(&transition.old, &cleanup_roots)?;
        let repo_root = (transition.old.method == crate::method::GITHUB_REPO)
            .then(|| crate::cleanup::safe_repo_root(&transition.old, &cleanup_roots))
            .flatten();
        cleanup_snapshot(entry, &transition, roots, repo_root.as_deref())
    }

    #[cfg(unix)]
    fn run_signal_boundary_subprocess(test_name: &str, child_env: &str) {
        crate::test_support::run_signal_boundary_subprocess(test_name, child_env);
    }

    // Collapses the per-dependency conflict map into the historical
    // accept/reject shape so guard cases stay compact.
    fn reject_identity_handoffs(
        manifest: &Manifest,
        entries: &[Entry],
        env: &RuntimeEnv,
        pkg_mgr: &str,
    ) -> Result<(), String> {
        let conflicts = identity_handoff_conflicts(manifest, entries, env, pkg_mgr);
        if conflicts.is_empty() {
            return Ok(());
        }
        Err(conflicts
            .iter()
            .map(|(name, reason)| format!("{name}: {reason}"))
            .collect::<Vec<_>>()
            .join("\n"))
    }

    #[test]
    fn identity_handoff_conflicts_name_only_the_blocked_dependencies() {
        let manifest = Manifest::parse("owner/old|github:release|tool|/tmp/old\n");
        let entries = [
            parse_entry("replacement|pkg|tool|-|-", Some("apt")),
            parse_entry("first|custom|shared|-|-", Some("apt")),
            parse_entry("second|custom|shared|-|-", Some("apt")),
            parse_entry("unrelated|custom|other|-|-", Some("apt")),
        ];

        let conflicts = identity_handoff_conflicts(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        );

        assert_eq!(
            conflicts.keys().map(String::as_str).collect::<Vec<_>>(),
            ["first", "replacement", "second"]
        );
        assert!(conflicts["replacement"].contains("shdeps prune"));
        assert!(conflicts["first"].contains("duplicate active command claim"));
        assert!(conflicts["second"].contains("duplicate active command claim"));
    }

    #[test]
    fn identity_handoff_guard_ignores_inactive_replacement() {
        let manifest = Manifest::parse("owner/old|github:release|tool|/tmp/old\n");
        let entries = [parse_entry("replacement|pkg|tool|-|os:macos", Some("apt"))];

        reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap();
    }

    #[test]
    fn identity_handoff_guard_allows_same_name_method_transition() {
        let manifest = Manifest::parse("tool|github:release|tool|/tmp/tool\n");
        let entries = [parse_entry("tool|pkg|tool|-|-", Some("apt"))];

        reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap();
    }

    #[test]
    fn identity_handoff_guard_rejects_inactive_old_name_with_active_replacement() {
        let manifest = Manifest::parse("owner/old|github:release|tool|/tmp/old\n");
        let entries = [
            parse_entry("owner/old|github:release|tool|-|os:macos", Some("apt")),
            parse_entry("replacement|pkg|tool|-|-", Some("apt")),
        ];

        let error = reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap_err();

        assert!(error.to_string().contains("owner/old"));
        assert!(error.to_string().contains("replacement"));
        assert!(error.to_string().contains("remove the old declaration"));
        assert!(error.to_string().contains("shdeps prune"));
    }

    #[test]
    fn identity_handoff_guard_allows_recorded_platform_replacement() {
        let manifest = Manifest::parse(
            "platform-package|pkg|tool|\n\
             owner/tool|github:release|tool|/tmp/tool\n",
        );
        let entries = [
            parse_entry("platform-package|pkg|tool|-|os:macos", Some("apt")),
            parse_entry("owner/tool|github|tool|-|os:!macos", Some("apt")),
        ];

        reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap();
    }

    #[test]
    fn identity_handoff_guard_allows_recorded_command_reassignment() {
        let manifest = Manifest::parse(
            "python|pkg|python3|\n\
             python-minimum|custom|python3|\n",
        );
        let entries = [
            parse_entry("python|pkg|python|-|-", Some("apt")),
            parse_entry("python-minimum|custom|python3|-|-", Some("apt")),
        ];

        reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap();
    }

    #[test]
    fn identity_handoff_guard_rejects_mismatched_recorded_replacement() {
        let manifest = Manifest::parse(
            "owner/old|github:release|tool|/tmp/old\n\
             replacement|custom|other|\n",
        );
        let entries = [
            parse_entry("owner/old|github:release|tool|-|os:macos", Some("apt")),
            parse_entry("replacement|custom|tool|-|-", Some("apt")),
        ];

        let error = reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap_err();

        assert!(error.to_string().contains("owner/old"));
        assert!(error.to_string().contains("replacement"));
    }

    #[test]
    fn identity_handoff_guard_rejects_recorded_rename_after_old_declaration_is_removed() {
        let manifest = Manifest::parse(
            "owner/old|github:release|tool|/tmp/old\n\
             replacement|custom|tool|\n",
        );
        let entries = [parse_entry("replacement|custom|tool|-|-", Some("apt"))];

        let error = reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap_err();

        assert!(error.to_string().contains("owner/old"));
        assert!(error.to_string().contains("replacement"));
        assert!(error.to_string().contains("shdeps prune"));
    }

    #[test]
    fn identity_handoff_guard_rejects_reuse_after_same_name_command_change() {
        let manifest = Manifest::parse("owner/old|github:release|tool|/tmp/old\n");
        let entries = [
            parse_entry("owner/old|github:release|other|-|-", Some("apt")),
            parse_entry("replacement|pkg|tool|-|-", Some("apt")),
        ];

        let error = reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap_err();

        assert!(error.to_string().contains("owner/old"));
        assert!(error.to_string().contains("replacement"));
    }

    #[test]
    fn identity_handoff_guard_rejects_two_new_active_command_claims() {
        let entries = [
            parse_entry("first|pkg|tool|-|-", Some("apt")),
            parse_entry("second|custom|tool|-|-", Some("apt")),
        ];

        let error = reject_identity_handoffs(
            &Manifest::default(),
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap_err();

        assert!(error.to_string().contains("duplicate active command claim"));
        assert!(error.to_string().contains("first"));
        assert!(error.to_string().contains("second"));
    }

    #[test]
    fn identity_handoff_guard_ignores_package_manager_override_skip() {
        let entries = [
            parse_entry("disabled|pkg|tool|apt:NONE|-", Some("apt")),
            parse_entry("provider|custom|tool|-|-", Some("apt")),
        ];

        reject_identity_handoffs(
            &Manifest::default(),
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap();
    }

    #[test]
    fn identity_handoff_guard_ignores_superseded_duplicate_manifest_row() {
        let manifest = Manifest::parse(
            "owner/old|github:release|tool|/tmp/tool\n\
             owner/old|github:release|other|/tmp/other\n",
        );
        let entries = [
            parse_entry("owner/old|github:release|other|-|-", Some("apt")),
            parse_entry("replacement|pkg|tool|-|-", Some("apt")),
        ];

        reject_identity_handoffs(
            &manifest,
            &entries,
            &RuntimeEnv::new("linux", "host"),
            "apt",
        )
        .unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn points_into_follows_direct_symlink() {
        let dir = temp_dir("direct");
        let target = dir.join("root/bin/tool");
        let link = dir.join("bin/tool");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"binary").unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&target, &link).unwrap();

        assert!(points_into(&link, &dir.join("root")));
        assert!(!points_into(&link, &dir.join("other")));
    }

    #[test]
    #[cfg(unix)]
    fn points_into_follows_chained_symlinks() {
        // Two-hop chain: bin/tool -> middle/tool -> root/bin/tool. The old
        // single-level read_link would resolve to `middle/tool` and then check
        // starts_with("root"), which is false — incorrectly treating the archive
        // install root as unowned and deleting it during a method transition.
        let dir = temp_dir("chained");
        let final_target = dir.join("root/bin/tool");
        let intermediate = dir.join("middle/tool");
        let link = dir.join("bin/tool");
        fs::create_dir_all(final_target.parent().unwrap()).unwrap();
        fs::write(&final_target, b"binary").unwrap();
        fs::create_dir_all(intermediate.parent().unwrap()).unwrap();
        symlink(&final_target, &intermediate).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&intermediate, &link).unwrap();

        assert!(points_into(&link, &dir.join("root")));
        assert!(!points_into(&link, &dir.join("middle")));
    }

    #[test]
    #[cfg(unix)]
    fn points_into_returns_false_for_broken_symlink() {
        let dir = temp_dir("broken");
        let link = dir.join("bin/tool");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(dir.join("nonexistent"), &link).unwrap();

        assert!(!points_into(&link, &dir.join("root")));
    }

    #[test]
    #[cfg(unix)]
    fn unlink_snapshot_clears_only_snapshot_entries_keeping_others_intact() {
        // The pre-fix code only cleared the state file when its
        // contents matched the snapshot byte-for-byte. If anything
        // had diverged externally — entries appended by a later
        // install, entries trimmed by manual cleanup, etc. — the
        // equality failed and the file kept stale snapshot entries
        // pointing at links that were just deleted. Filtering out
        // snapshot entries from the current state always converges
        // toward the correct remainder.
        let dir = temp_dir("clear-semantics");
        let state_dir = dir.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let state_path = link_state::path(&state_dir, "owner/tool", Kind::Extras);

        let snapshot = vec![dir.join("a"), dir.join("b")];
        // External addition: state file contains snapshot + an extra
        // link that does NOT belong to this transition.
        let extra = dir.join("external-other-dep-link");
        let mut on_disk = snapshot.clone();
        on_disk.push(extra.clone());
        link_state::write(&state_path, &on_disk).unwrap();

        // Pre-create the snapshot symlinks so the unlinker has
        // something to remove (its inner is_symlink check is also
        // exercised here).
        let target = dir.join("target");
        fs::write(&target, "x").unwrap();
        for link in &snapshot {
            symlink(&target, link).unwrap();
        }
        symlink(&target, &extra).unwrap();

        unlink_snapshot(
            &state_dir,
            "owner/tool",
            Kind::Extras,
            &snapshot,
            &BTreeSet::new(),
            std::slice::from_ref(&target),
        )
        .unwrap();

        let remaining = link_state::read(&state_path).unwrap();
        assert_eq!(
            remaining,
            vec![extra.clone()],
            "snapshot entries removed; foreign entries preserved"
        );
        assert!(extra.is_symlink(), "foreign link must still exist on disk");
    }

    #[test]
    #[cfg(unix)]
    fn transition_snapshot_recovers_prepublished_repo_command() {
        let dir = temp_dir("prepublished-repo-command");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let source = roots.install_dir.join("owner/tool/bin/tool");
        let public = roots.bin_dir.join("tool");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        fs::write(&source, "#!/bin/sh\n").unwrap();
        let bin_state = link_state::path(&roots.state_dir, "owner/tool", Kind::Bin);
        link_state::begin_reconcile(
            &bin_state,
            &[ReconcileLink::new(public.clone(), source.clone())],
        )
        .unwrap();
        symlink(&source, &public).unwrap();
        let manifest = Manifest::parse(&format!(
            "owner/tool|github:repo|tool|{}\n",
            roots.install_dir.join("owner/tool").display()
        ));
        let entry = parse_entry("owner/tool|cargo|tool|-|-", None);

        let transitions = by_name(&manifest, std::slice::from_ref(&entry), &roots).unwrap();
        let transition = transitions.get("owner/tool").unwrap();

        assert_eq!(transition.bin_links, [public]);
        assert!(
            !bin_state
                .with_file_name("tool.binlinks.reconcile-v1")
                .exists()
        );
    }

    #[test]
    #[cfg(unix)]
    fn unlink_snapshot_clears_state_even_when_external_entry_was_deleted() {
        // The complementary case: state file is missing one of the
        // snapshot entries (a prior partial cleanup removed it from
        // the file by hand). The byte-equality gate of the pre-fix
        // code would refuse to clear the file in this case, leaving
        // a stale entry pointing at a link the unlinker just removed.
        let dir = temp_dir("clear-with-missing");
        let state_dir = dir.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let state_path = link_state::path(&state_dir, "owner/tool", Kind::Extras);

        let snapshot = vec![dir.join("a"), dir.join("b")];
        // State file only has one of the two snapshot links.
        link_state::write(&state_path, std::slice::from_ref(&snapshot[0])).unwrap();
        let target = dir.join("target");
        fs::write(&target, "x").unwrap();
        symlink(&target, &snapshot[0]).unwrap();

        unlink_snapshot(
            &state_dir,
            "owner/tool",
            Kind::Extras,
            &snapshot,
            &BTreeSet::new(),
            std::slice::from_ref(&target),
        )
        .unwrap();

        // After clearing snapshot[0] from a state that only contained
        // snapshot[0], the file should be empty and (per
        // link_state::write semantics) removed entirely.
        assert!(
            !state_path.exists(),
            "state file should be removed once no entries remain"
        );
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_ignores_tampered_repo_install_path() {
        // The `github:repo` cleanup path once trusted the recorded manifest
        // path. A transition with a tampered
        // `old.install_path = /<bystander>` would therefore remove that
        // bystander. Cleanup authority now comes from the validated dependency
        // name and the checkout-lock root, so the recorded path is inert.
        //
        // Beyond the bystander assertion, this test also verifies that the
        // rest of the `github:repo` cleanup branch still runs. Ignoring the
        // recorded path must not skip legacy public-bin reconciliation or
        // stamp cleanup.
        let dir = temp_dir("tampered-install-path");
        let bystander = dir.join("bystander");
        fs::create_dir_all(&bystander).unwrap();
        fs::write(bystander.join("data"), "user-owned").unwrap();

        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        fs::create_dir_all(&roots.bin_dir).unwrap();
        // Per `cleanup_snapshot` for `github:repo`, the legacy public
        // bin lives at `<bin_dir>/<short_name>`. `short_name` of
        // `owner/tool` is `tool`, so seed that file and expect it to
        // be removed once cleanup runs to completion.
        let legacy_bin = roots.bin_dir.join("tool");
        fs::write(&legacy_bin, "old-bin").unwrap();

        // Stamps live next to the owner directory: `remove_stamps`
        // resolves `state_dir/<name>.parent()` → `state_dir/owner`
        // and removes `<base_name>.<kind>.stamp` files there.
        let stamp_dir = roots.state_dir.join("owner");
        fs::create_dir_all(&stamp_dir).unwrap();
        let stamp_file = stamp_dir.join("tool.repo.stamp");
        fs::write(&stamp_file, "stamp").unwrap();

        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                bystander.to_string_lossy(),
            ),
            bin_links: Vec::new(),
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "github:release".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert!(bystander.exists(), "bystander dir must be preserved");
        assert!(
            bystander.join("data").exists(),
            "bystander contents must be preserved"
        );
        // `legacy_bin` is `<bin_dir>/tool`, which equals
        // `preserve_paths` for the new `github:release` entry
        // (`bin_dir/<entry.cmd>` = `bin_dir/tool`). The preserve set
        // protects this file — that's the correct behavior because
        // the new method's freshly installed bin lives at that path.
        // So the file should remain, untouched, after cleanup.
        assert!(
            legacy_bin.exists(),
            "preserved public bin must not be removed during transition"
        );
        // The stamp belongs to the old method and is not preserved;
        // it must be removed by `remove_stamps`. If a regression skipped the
        // rest of cleanup while ignoring the tampered path, this assertion
        // would catch it.
        assert!(
            !stamp_file.exists(),
            "old-method stamp must be removed even when install_path is tampered"
        );
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_removes_binary_method_tracked_binlinks() {
        let dir = temp_dir("binary-binlinks");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::create_dir_all(roots.state_dir.join("owner")).unwrap();
        let install_root = roots.install_dir.join("owner/tool");
        let target = install_root.join("bin/tool");
        let helper_target = install_root.join("bin/tool-helper");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "old").unwrap();
        fs::write(&helper_target, "old helper").unwrap();
        let public = roots.bin_dir.join("tool");
        let helper = roots.bin_dir.join("tool-helper");
        symlink(&target, &public).unwrap();
        symlink(&helper_target, &helper).unwrap();
        link_state::write(
            &link_state::path(&roots.state_dir, "owner/tool", Kind::Bin),
            &[public.clone(), helper.clone()],
        )
        .unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.to_string_lossy(),
            ),
            bin_links: vec![public.clone(), helper.clone()],
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "pkg".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert!(!public.exists());
        assert!(!helper.exists());
        assert!(!link_state::path(&roots.state_dir, "owner/tool", Kind::Bin).exists());
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_preserves_regular_path_from_symlink_only_method() {
        let dir = temp_dir("binary-regular-replacement");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let install_root = roots.install_dir.join("owner/tool");
        let public = roots.bin_dir.join("tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("sentinel"), "preserve").unwrap();
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::write(&public, "replacement command").unwrap();
        link_state::write(
            &link_state::path(&roots.state_dir, "owner/tool", Kind::Bin),
            std::slice::from_ref(&public),
        )
        .unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "cargo",
                "tool",
                install_root.display().to_string(),
            ),
            bin_links: vec![public.clone()],
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "pkg".to_owned(),
            cmd: "other".to_owned(),
            cmd_explicit: true,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert_eq!(fs::read_to_string(public).unwrap(), "replacement command");
        assert!(!install_root.exists());
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_preserves_raw_command_replaced_after_transition_snapshot() {
        let dir = temp_dir("release-regular-replacement-after-snapshot");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let install_root = roots.install_dir.join("owner/tool");
        let public = roots.bin_dir.join("tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("sentinel"), "preserve").unwrap();
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::write(&public, "old raw release").unwrap();
        let manifest = Manifest::parse(&format!(
            "owner/tool|github:release|tool|{}\n",
            public.display()
        ));
        let new_entry = parse_entry("owner/tool|pkg|other|-|-", Some("apt"));
        let transitions = by_name(&manifest, std::slice::from_ref(&new_entry), &roots).unwrap();
        let replacement = roots.bin_dir.join(".tool.replacement");
        fs::write(&replacement, "foreign replacement").unwrap();
        fs::rename(&replacement, &public).unwrap();

        cleanup_snapshot_for_test(&new_entry, &transitions["owner/tool"], &roots).unwrap();

        assert_eq!(fs::read_to_string(public).unwrap(), "foreign replacement");
        assert_eq!(
            fs::read_to_string(install_root.join("sentinel")).unwrap(),
            "preserve"
        );
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_removes_links_into_a_release_root_that_is_gone() {
        let dir = temp_dir("release-missing-root");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let public = roots.bin_dir.join("tool");
        let link = dir.join("completions/_tool");
        fs::create_dir_all(&roots.install_dir).unwrap();
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::write(&public, "raw release").unwrap();
        symlink(
            roots.install_dir.join("owner/tool/completions/_tool"),
            &link,
        )
        .unwrap();
        let ledger = link_state::path(&roots.state_dir, "owner/tool", Kind::Extras);
        link_state::write(&ledger, std::slice::from_ref(&link)).unwrap();
        let manifest = Manifest::parse(&format!(
            "owner/tool|github:release|tool|{}\n",
            public.display()
        ));
        let new_entry = parse_entry("owner/tool|pkg|other|-|-", Some("apt"));
        let transitions = by_name(&manifest, std::slice::from_ref(&new_entry), &roots).unwrap();

        cleanup_snapshot_for_test(&new_entry, &transitions["owner/tool"], &roots).unwrap();

        assert!(fs::symlink_metadata(&link).is_err());
        assert!(!ledger.exists());
        assert!(!public.exists());
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_preserves_retargeted_old_command_symlink() {
        let dir = temp_dir("binary-retargeted-replacement");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let install_root = roots.install_dir.join("owner/tool");
        let replacement = roots.install_dir.join("replacement/bin/tool");
        let public = roots.bin_dir.join("tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::create_dir_all(replacement.parent().unwrap()).unwrap();
        fs::write(&replacement, "replacement command").unwrap();
        fs::create_dir_all(&roots.bin_dir).unwrap();
        symlink(&replacement, &public).unwrap();
        link_state::write(
            &link_state::path(&roots.state_dir, "owner/tool", Kind::Bin),
            std::slice::from_ref(&public),
        )
        .unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "cargo",
                "tool",
                install_root.display().to_string(),
            ),
            bin_links: vec![public.clone()],
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "pkg".to_owned(),
            cmd: "other".to_owned(),
            cmd_explicit: true,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert_eq!(fs::read_link(public).unwrap(), replacement);
        assert!(!install_root.exists());
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_preserves_new_root_through_symlinked_install_dir() {
        let dir = temp_dir("binary-symlinked-install-dir");
        let physical = dir.join("physical-install");
        let logical = dir.join("logical-install");
        fs::create_dir_all(&physical).unwrap();
        symlink(&physical, &logical).unwrap();
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: logical.clone(),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let new_root = physical.join("owner/tool");
        let new_target = new_root.join("bin/tool");
        let public = roots.bin_dir.join("tool");
        fs::create_dir_all(new_target.parent().unwrap()).unwrap();
        fs::write(&new_target, "new command").unwrap();
        fs::write(new_root.join("sentinel"), "preserve").unwrap();
        fs::create_dir_all(&roots.bin_dir).unwrap();
        symlink(&new_target, &public).unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.display().to_string(),
            ),
            bin_links: vec![public.clone()],
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "cargo".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert_eq!(
            fs::read_to_string(new_root.join("sentinel")).unwrap(),
            "preserve"
        );
        assert_eq!(fs::read_link(public).unwrap(), new_target);
        assert_eq!(fs::read_link(logical).unwrap(), physical);
    }

    #[test]
    fn cleanup_snapshot_retires_old_package_proof() {
        let dir = temp_dir("retire-package-proof");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        crate::package_proof::write(&roots.state_dir, "tool", "apt", "tool", "tool").unwrap();
        let transition = Transition {
            old: ManifestEntry::new("tool", "pkg", "tool", ""),
            bin_links: Vec::new(),
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "tool".to_owned(),
            method: "custom".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert!(!crate::package_proof::path(&roots.state_dir, "tool").exists());
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_preserves_archive_regular_launcher() {
        let dir = temp_dir("preserve-archive-launcher");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let public = roots.bin_dir.join("tool");
        let install_root = roots.install_dir.join("owner/tool");
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::create_dir_all(&install_root).unwrap();
        fs::create_dir_all(roots.state_dir.join("owner")).unwrap();
        fs::write(&public, "user launcher").unwrap();
        fs::write(install_root.join("tool"), "archive binary").unwrap();
        fs::write(
            github_release_install::archive_layout_path(&roots.install_dir, "owner/tool"),
            "v1 archive\n",
        )
        .unwrap();
        link_state::write(
            &link_state::path(&roots.state_dir, "owner/tool", Kind::Bin),
            std::slice::from_ref(&public),
        )
        .unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.to_string_lossy(),
            ),
            bin_links: vec![public.clone()],
            extra_links: Vec::new(),
            archive_state: ArchiveState::Proven,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "pkg".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert_eq!(fs::read_to_string(&public).unwrap(), "user launcher");
        assert!(!install_root.exists());
        assert!(!link_state::path(&roots.state_dir, "owner/tool", Kind::Bin).exists());
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_preserves_archive_symlink_launcher_chain() {
        // A tracked overlay link that reaches the payload through its own
        // chain is the client's link: ownership follows the immediate target,
        // so moving off the archive release must not delete it.
        let dir = temp_dir("preserve-archive-symlink-launcher");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let public = roots.bin_dir.join("tool");
        let overlay = dir.join("overlay/tool");
        let install_root = roots.install_dir.join("owner/tool");
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        fs::create_dir_all(&install_root).unwrap();
        fs::create_dir_all(roots.state_dir.join("owner")).unwrap();
        fs::write(install_root.join("tool"), "archive binary").unwrap();
        std::os::unix::fs::symlink(install_root.join("tool"), &overlay).unwrap();
        std::os::unix::fs::symlink(&overlay, &public).unwrap();
        fs::write(
            github_release_install::archive_layout_path(&roots.install_dir, "owner/tool"),
            "v1 archive\n",
        )
        .unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:release",
                "tool",
                public.to_string_lossy(),
            ),
            bin_links: vec![public.clone()],
            extra_links: Vec::new(),
            archive_state: ArchiveState::Proven,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "pkg".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert_eq!(fs::read_link(&public).unwrap(), overlay);
        assert!(!install_root.exists());
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_snapshot_keeps_preserved_binlinks_in_state() {
        let dir = temp_dir("preserve-binlink-state");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::create_dir_all(roots.state_dir.join("owner")).unwrap();
        let target = dir.join("target");
        let old_helper = roots.install_dir.join("owner/tool/bin/tool-helper");
        fs::create_dir_all(old_helper.parent().unwrap()).unwrap();
        fs::write(&target, "new").unwrap();
        fs::write(&old_helper, "old helper").unwrap();
        let public = roots.bin_dir.join("tool");
        let helper = roots.bin_dir.join("tool-helper");
        symlink(&target, &public).unwrap();
        symlink(&old_helper, &helper).unwrap();
        link_state::write(
            &link_state::path(&roots.state_dir, "owner/tool", Kind::Bin),
            std::slice::from_ref(&public),
        )
        .unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                roots.install_dir.join("owner/tool").to_string_lossy(),
            ),
            bin_links: vec![public.clone(), helper.clone()],
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "github:release".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert!(public.exists());
        assert!(!helper.exists());
        assert_eq!(
            link_state::read(&link_state::path(&roots.state_dir, "owner/tool", Kind::Bin)).unwrap(),
            vec![public]
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_transition_preserves_unowned_regular_command() {
        use std::os::unix::fs::MetadataExt;

        let dir = temp_dir("repo-unowned-regular-command");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let install_root = roots.install_dir.join("owner/tool");
        let public = roots.bin_dir.join("tool");
        fs::create_dir_all(install_root.join("bin")).unwrap();
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::write(install_root.join("bin/tool"), "managed command").unwrap();
        fs::write(&public, "generated client adapter").unwrap();
        let before = fs::metadata(&public).unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_root.to_string_lossy(),
            ),
            bin_links: Vec::new(),
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "pkg".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: true,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert_eq!(
            fs::read_to_string(&public).unwrap(),
            "generated client adapter"
        );
        let after = fs::metadata(&public).unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.mode(), before.mode());
        assert!(!install_root.exists());
    }

    #[test]
    fn repo_transition_cleanup_rejects_missing_lock_authority() {
        let dir = temp_dir("repo-transition-missing-lock");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let install_root = roots.install_dir.join("owner/tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("artifact"), "preserve\n").unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_root.display().to_string(),
            ),
            bin_links: Vec::new(),
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "pkg".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: true,
            aliases: String::new(),
            filter: String::new(),
        };

        let error = cleanup_snapshot(&new_entry, &transition, &roots, None).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("requires an acquired checkout-lock root")
        );
        assert!(install_root.join("artifact").exists());
    }

    #[test]
    #[cfg(unix)]
    fn repo_transition_preserves_new_root_through_symlinked_install_dir() {
        let dir = temp_dir("repo-transition-symlinked-install-root");
        let physical_install = dir.join("physical-install");
        let logical_install = dir.join("install-link");
        fs::create_dir_all(&physical_install).unwrap();
        symlink(&physical_install, &logical_install).unwrap();
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: logical_install.clone(),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let physical_root = physical_install.join("owner/tool");
        fs::create_dir_all(&physical_root).unwrap();
        fs::write(physical_root.join("new-artifact"), "preserve\n").unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                physical_root.display().to_string(),
            ),
            bin_links: Vec::new(),
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "cargo".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: true,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert_eq!(
            fs::read_to_string(physical_root.join("new-artifact")).unwrap(),
            "preserve\n"
        );
        assert!(physical_install.exists());
        assert!(
            fs::symlink_metadata(logical_install)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_to_archive_transition_preserves_root_behind_regular_launcher() {
        let dir = temp_dir("archive-regular-launcher");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let install_root = roots.install_dir.join("owner/tool");
        let public = roots.bin_dir.join("tool");
        fs::create_dir_all(&install_root).unwrap();
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::create_dir_all(roots.state_dir.join("owner")).unwrap();
        fs::write(install_root.join("tool"), "archive binary").unwrap();
        fs::write(
            github_release_install::archive_layout_path(&roots.install_dir, "owner/tool"),
            "v1 archive\n",
        )
        .unwrap();
        fs::write(&public, "user launcher").unwrap();
        link_state::write(
            &link_state::path(&roots.state_dir, "owner/tool", Kind::Bin),
            std::slice::from_ref(&public),
        )
        .unwrap();
        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                install_root.to_string_lossy(),
            ),
            bin_links: Vec::new(),
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "github:release".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        cleanup_snapshot_for_test(&new_entry, &transition, &roots).unwrap();

        assert_eq!(fs::read_to_string(&public).unwrap(), "user launcher");
        assert_eq!(
            fs::read_to_string(install_root.join("tool")).unwrap(),
            "archive binary"
        );
    }

    #[test]
    #[cfg(unix)]
    fn repo_to_archive_transition_uses_locked_root_after_install_alias_retarget() {
        let dir = temp_dir("archive-locked-root-retarget");
        let physical_a = dir.join("physical-a");
        let physical_b = dir.join("physical-b");
        let logical_install = dir.join("install-link");
        fs::create_dir_all(&physical_a).unwrap();
        fs::create_dir_all(&physical_b).unwrap();
        symlink(&physical_a, &logical_install).unwrap();

        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: logical_install.clone(),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let locked_root = physical_a.join("owner/tool");
        fs::create_dir_all(&locked_root).unwrap();
        fs::create_dir_all(&roots.bin_dir).unwrap();
        fs::write(locked_root.join("tool"), "archive binary\n").unwrap();
        fs::write(
            github_release_install::archive_layout_path(&physical_a, "owner/tool"),
            "v1 archive\n",
        )
        .unwrap();
        let public = roots.bin_dir.join("tool");
        fs::write(&public, "user launcher\n").unwrap();

        let transition = Transition {
            old: ManifestEntry::new(
                "owner/tool",
                "github:repo",
                "tool",
                locked_root.to_string_lossy(),
            ),
            bin_links: Vec::new(),
            extra_links: Vec::new(),
            archive_state: ArchiveState::None,
            archive_root_identity: None,
            cleanup_evidence: crate::cleanup::Evidence::default(),
        };
        let new_entry = Entry {
            name: "owner/tool".to_owned(),
            method: "github:release".to_owned(),
            cmd: "tool".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        };

        fs::remove_file(&logical_install).unwrap();
        symlink(&physical_b, &logical_install).unwrap();

        cleanup_snapshot(&new_entry, &transition, &roots, Some(&locked_root)).unwrap();

        assert_eq!(
            fs::read_to_string(locked_root.join("tool")).unwrap(),
            "archive binary\n"
        );
        assert_eq!(fs::read_to_string(public).unwrap(), "user launcher\n");
        assert!(!physical_b.join("owner/tool").try_exists().unwrap());
        assert_eq!(fs::read_link(logical_install).unwrap(), physical_b);
    }

    #[test]
    #[cfg(unix)]
    fn raw_release_transition_commits_manifest_after_atomic_publication() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("manifest-last-success");

        let item = install_with_prepared(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                Ok(Item::changed(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "installed",
                ))
            },
        )
        .unwrap();

        assert!(item.changed);
        assert_eq!(fs::read_link(&public).unwrap(), source);
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            entry.method
        );
        assert_eq!(fs::read_dir(&roots.bin_dir).unwrap().count(), 1);
    }

    #[test]
    fn every_method_transition_stages_the_manifest_before_commit() {
        let dir = temp_dir("all-methods-stage-manifest");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let manifest_path = crate::manifest::path(&roots.state_dir);
        let old = ManifestEntry::new("tool", crate::method::PKG, "tool", "");
        crate::manifest::upsert(&manifest_path, old.clone()).unwrap();
        let entry = parse_entry("tool|cargo|tool|-|-", Some("apt"));
        let manifest = crate::manifest::read(&manifest_path).unwrap();
        let transition = by_name(&manifest, std::slice::from_ref(&entry), &roots)
            .unwrap()
            .remove("tool")
            .unwrap();

        let error = install_with_prepared_and_commit(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                assert_ne!(prepared, manifest_path);
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        "tool",
                        crate::method::CARGO,
                        "tool",
                        roots
                            .install_dir
                            .join("tool/bin/tool")
                            .display()
                            .to_string(),
                    ),
                )?;
                Ok(Item::changed("tool", ItemReason::Installed, "installed"))
            },
            |path, new| {
                crate::manifest::upsert(path, new)?;
                Err(std::io::Error::other("injected crash after manifest commit").into())
            },
        )
        .unwrap_err();

        assert!(error.to_string().contains("injected crash"));
        let committed = ManifestEntry::new(
            "tool",
            crate::method::CARGO,
            "tool",
            roots
                .install_dir
                .join("tool/bin/tool")
                .display()
                .to_string(),
        );
        assert_eq!(
            crate::manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&committed)
        );
        let pending = recover_pending_transitions(
            &[entry],
            &HashMap::new(),
            &manifest_path,
            &roots,
            Some(("apt", false)),
        )
        .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending
                .into_iter()
                .next()
                .unwrap()
                .finish(&roots, None)
                .unwrap(),
            None
        );
        assert!(durable_transitions(&roots).unwrap().is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn prepared_manifest_replacements_fail_closed_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        for replacement in ["fifo", "symlink", "oversized", "hardlink", "mode"] {
            let (dir, roots, manifest_path, entry, transition) =
                simple_transition(&format!("prepared-{replacement}"), crate::method::CARGO);
            let mut durable =
                begin_durable_transition(&entry, Some(&transition), &roots, &manifest_path, None)
                    .unwrap()
                    .unwrap();
            durable.mark_installing(&roots).unwrap();
            let prepared = durable.manifest_path().to_path_buf();
            fs::remove_file(&prepared).unwrap();
            match replacement {
                "fifo" => {
                    let path = CString::new(prepared.as_os_str().as_bytes()).unwrap();
                    // SAFETY: the path points inside this test's private directory.
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                }
                "symlink" => {
                    let target = dir.join("replacement");
                    fs::write(&target, "tool|cargo|tool|/tmp/tool\n").unwrap();
                    symlink(target, &prepared).unwrap();
                }
                "oversized" => {
                    let file = std::fs::File::create(&prepared).unwrap();
                    file.set_len(MAX_DURABLE_TRANSITION_RECORD_BYTES + 1)
                        .unwrap();
                    fs::set_permissions(&prepared, fs::Permissions::from_mode(0o600)).unwrap();
                }
                "hardlink" => {
                    let target = dir.join("replacement");
                    fs::write(&target, "tool|cargo|tool|/tmp/tool\n").unwrap();
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
                    fs::hard_link(target, &prepared).unwrap();
                }
                "mode" => {
                    fs::write(&prepared, "tool|cargo|tool|/tmp/tool\n").unwrap();
                    fs::set_permissions(&prepared, fs::Permissions::from_mode(0o644)).unwrap();
                }
                _ => unreachable!(),
            }

            let started = std::time::Instant::now();
            let result = durable.mark_installed(&entry, &roots);
            assert!(result.is_err(), "replacement={replacement}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(1),
                "replacement={replacement} blocked instead of failing closed"
            );
            assert_eq!(
                crate::manifest::read(&manifest_path).unwrap().get("tool"),
                Some(&transition.old)
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn interrupted_transition_requires_the_complete_normalized_intent() {
        for changed in [
            "tool|cargo|tool|feature|-",
            "tool|cargo|tool|-|host:different",
        ] {
            let (_dir, roots, manifest_path, entry, transition) =
                simple_transition("normalized-intent", crate::method::CARGO);
            let mut durable =
                begin_durable_transition(&entry, Some(&transition), &roots, &manifest_path, None)
                    .unwrap()
                    .unwrap();
            durable.mark_installing(&roots).unwrap();

            let changed = parse_entry(changed, Some("apt"));
            let error = recover_pending_transitions(
                &[changed],
                &HashMap::new(),
                &manifest_path,
                &roots,
                Some(("apt", false)),
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("no longer matches configuration")
            );
        }
    }

    /// Live state of an abandoned release-to-repo handoff fixture.
    #[cfg(unix)]
    struct AbandonedHandoff {
        roots: Roots,
        manifest_path: PathBuf,
        old: ManifestEntry,
        root: PathBuf,
        source: PathBuf,
        public: PathBuf,
        record: PathBuf,
        prepared: PathBuf,
    }

    /// Old provider shape for an abandoned-handoff fixture.
    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum OldProvider {
        /// `github:release` archive with a layout marker and a public link.
        ProvenRelease,
        /// `github:release` raw binary written directly as the public command.
        RawRelease,
        /// External `cargo` install beneath the same managed root.
        Cargo,
    }

    /// Models the `github` auto-resolution flip: a proven `github:release`
    /// archive install whose `github:repo` replacement entered `Installing`
    /// and then failed before publishing anything.
    #[cfg(unix)]
    fn abandoned_handoff(name: &str, target: &str) -> AbandonedHandoff {
        abandoned_handoff_from(name, OldProvider::ProvenRelease, target)
    }

    /// Builds an `Installing` journal from the given old provider to `target`.
    #[cfg(unix)]
    fn abandoned_handoff_from(name: &str, provider: OldProvider, target: &str) -> AbandonedHandoff {
        let dir = temp_dir(name);
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let root = roots.install_dir.join("owner/tool");
        let source = root.join("bin/tool");
        let public = roots.bin_dir.join("tool");
        fs::create_dir_all(&roots.bin_dir).unwrap();
        let method = match provider {
            OldProvider::ProvenRelease => {
                write_executable(&source, b"old release");
                fs::write(
                    github_release_install::archive_layout_path(&roots.install_dir, "owner/tool"),
                    "v1 archive\n",
                )
                .unwrap();
                symlink(&source, &public).unwrap();
                crate::method::GITHUB_RELEASE
            }
            OldProvider::RawRelease => {
                write_executable(&public, b"old release");
                crate::method::GITHUB_RELEASE
            }
            OldProvider::Cargo => {
                write_executable(&source, b"old release");
                symlink(&source, &public).unwrap();
                crate::method::CARGO
            }
        };
        let manifest_path = crate::manifest::path(&roots.state_dir);
        let install_path = if provider == OldProvider::Cargo {
            source.to_string_lossy()
        } else {
            public.to_string_lossy()
        };
        let old = ManifestEntry::new("owner/tool", method, "tool", install_path);
        crate::manifest::upsert(&manifest_path, old.clone()).unwrap();
        let entry = parse_entry(target, Some("apt"));
        let transition = by_name(
            &crate::manifest::read(&manifest_path).unwrap(),
            std::slice::from_ref(&entry),
            &roots,
        )
        .unwrap()
        .remove("owner/tool")
        .unwrap();
        if provider == OldProvider::ProvenRelease {
            assert_eq!(transition.archive_state, ArchiveState::Proven);
        }
        let pkg_identity = (entry.method == crate::method::PKG)
            .then(|| PkgInstallerIdentity::for_target(&entry.name, &entry.aliases, "apt", false));
        let mut durable = begin_durable_transition(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            pkg_identity,
        )
        .unwrap()
        .unwrap();
        durable.mark_installing(&roots).unwrap();
        AbandonedHandoff {
            roots,
            manifest_path,
            old,
            root,
            source,
            public,
            record: durable.path.clone(),
            prepared: durable.manifest_path().to_path_buf(),
        }
    }

    /// Runs update-style recovery against one configured entry.
    #[cfg(unix)]
    fn recover_with(fixture: &AbandonedHandoff, configured: &str) -> crate::Result<usize> {
        recover_pending_transitions(
            &[parse_entry(configured, Some("apt"))],
            &HashMap::new(),
            &fixture.manifest_path,
            &fixture.roots,
            Some(("apt", false)),
        )
        .map(|pending| pending.len())
    }

    /// Asserts recovery refused the journal and changed nothing on disk.
    #[cfg(unix)]
    fn assert_fails_closed(fixture: &AbandonedHandoff, configured: &str, expected: &str) {
        let error = recover_with(fixture, configured).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        assert!(fixture.record.exists());
        assert!(fixture.prepared.exists());
        assert_eq!(
            crate::manifest::read(&fixture.manifest_path)
                .unwrap()
                .get("owner/tool"),
            Some(&fixture.old)
        );
    }

    const RELEASE_ENTRY: &str = "owner/tool|github:release|tool|-|-";
    const REPO_ENTRY: &str = "owner/tool|github:repo|tool|-|-";
    const NO_LONGER_MATCHES: &str = "no longer matches configuration";

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_is_retired_when_github_resolves_back_to_release() {
        use std::os::unix::fs::MetadataExt as _;

        let fixture = abandoned_handoff("moot-flip-back", REPO_ENTRY);
        let root_inode = fs::symlink_metadata(&fixture.root).unwrap().ino();

        assert_eq!(recover_with(&fixture, RELEASE_ENTRY).unwrap(), 0);

        assert!(durable_transitions(&fixture.roots).unwrap().is_empty());
        assert!(!fixture.record.exists());
        assert!(!fixture.prepared.exists());
        assert_eq!(
            crate::manifest::read(&fixture.manifest_path)
                .unwrap()
                .get("owner/tool"),
            Some(&fixture.old)
        );
        assert_eq!(
            fs::symlink_metadata(&fixture.root).unwrap().ino(),
            root_inode
        );
        assert_eq!(fs::read(&fixture.source).unwrap(), b"old release");
        assert_eq!(fs::read_link(&fixture.public).unwrap(), fixture.source);
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_is_retired_after_a_renumbered_device() {
        let fixture = abandoned_handoff("moot-flip-back-renumbered", REPO_ENTRY);
        assert!(crate::test_support::renumber_journal_devices(&fixture.record) > 0);
        if !crate::persisted_identity::reports_birth_time(&fixture.root) {
            // Without birth times the exact rule still refuses the record.
            assert!(recover_with(&fixture, RELEASE_ENTRY).is_err());
            return;
        }

        assert_eq!(recover_with(&fixture, RELEASE_ENTRY).unwrap(), 0);

        assert!(!fixture.record.exists());
        assert_eq!(fs::read(&fixture.source).unwrap(), b"old release");
        assert_eq!(fs::read_link(&fixture.public).unwrap(), fixture.source);
    }

    #[test]
    #[cfg(unix)]
    fn installing_repo_handoff_resumes_after_a_renumbered_device() {
        // The retry revalidates the release root under the checkout lock and
        // must still present the snapshot its record holds.
        let fixture = abandoned_handoff("resume-renumbered", REPO_ENTRY);
        assert!(crate::test_support::renumber_journal_devices(&fixture.record) > 0);
        if !crate::persisted_identity::reports_birth_time(&fixture.root) {
            return;
        }
        let entry = parse_entry(REPO_ENTRY, Some("apt"));
        let manifest = crate::manifest::read(&fixture.manifest_path).unwrap();
        let transition = by_name(&manifest, std::slice::from_ref(&entry), &fixture.roots)
            .unwrap()
            .remove("owner/tool")
            .unwrap();
        let refreshed =
            revalidate_for_repo_install(Some(&transition), &fixture.roots, &fixture.root)
                .unwrap()
                .unwrap();
        assert_eq!(refreshed.archive_state, ArchiveState::Proven);

        let durable = begin_durable_transition(
            &entry,
            Some(&refreshed),
            &fixture.roots,
            &fixture.manifest_path,
            None,
        )
        .unwrap()
        .unwrap();

        assert!(durable.is_retry());
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_still_retries_when_target_is_configured() {
        let fixture = abandoned_handoff("moot-target-still-configured", REPO_ENTRY);

        assert_eq!(recover_with(&fixture, REPO_ENTRY).unwrap(), 0);

        // The configured target keeps its journal so the installer retries.
        assert!(fixture.record.exists());
        assert!(fixture.prepared.exists());
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_for_another_method() {
        let fixture = abandoned_handoff("moot-other-method", REPO_ENTRY);
        assert_fails_closed(&fixture, "owner/tool|cargo|tool|-|-", NO_LONGER_MATCHES);
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_for_an_edited_config_line() {
        let fixture = abandoned_handoff("moot-edited-line", REPO_ENTRY);
        assert_fails_closed(
            &fixture,
            "owner/tool|github:release|tool|-|os:linux",
            NO_LONGER_MATCHES,
        );
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_when_old_root_changed() {
        let fixture = abandoned_handoff("moot-root-changed", REPO_ENTRY);
        fs::write(fixture.root.join("partial"), "written in place\n").unwrap();
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
        assert!(fixture.root.join("partial").exists());
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_when_root_was_replaced() {
        let fixture = abandoned_handoff("moot-root-replaced", REPO_ENTRY);
        // Model a publication that swapped a checkout in at the same path.
        let parked = fixture.root.with_file_name("parked");
        fs::rename(&fixture.root, &parked).unwrap();
        write_executable(&fixture.source, b"old release");
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
        assert!(parked.exists());
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_when_installer_staged_ownership() {
        let fixture = abandoned_handoff("moot-staged-row", REPO_ENTRY);
        crate::manifest::upsert(
            &fixture.prepared,
            ManifestEntry::new(
                "owner/tool",
                crate::method::GITHUB_REPO,
                "tool",
                fixture.root.to_string_lossy(),
            ),
        )
        .unwrap();
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_while_repo_journal_is_pending() {
        let fixture = abandoned_handoff("moot-repo-journal", REPO_ENTRY);
        let journal = fixture
            .root
            .with_file_name(".tool.shdeps-repo-transition-v1");
        fs::create_dir(&journal).unwrap();
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
        assert!(journal.exists());
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_when_public_command_moved() {
        let fixture = abandoned_handoff("moot-public-moved", REPO_ENTRY);
        fs::remove_file(&fixture.public).unwrap();
        write_executable(&fixture.public, b"foreign");
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
        assert_eq!(fs::read(&fixture.public).unwrap(), b"foreign");
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_names_an_interrupted_clone_without_removing_it() {
        let fixture = abandoned_handoff("moot-interrupted-clone", REPO_ENTRY);
        let clone = fixture.root.with_file_name("tool.tmp.4242");
        fs::create_dir_all(clone.join(".git")).unwrap();
        assert_fails_closed(
            &fixture,
            RELEASE_ENTRY,
            &format!("interrupted clone remains at {}", clone.display()),
        );
        assert!(clone.join(".git").exists());
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_retirement_survives_a_crash_after_prepared_removal() {
        let fixture = abandoned_handoff("moot-retire-crash", REPO_ENTRY);
        // `remove_durable_transition` deletes the prepared manifest first; a
        // crash before the journal goes must not re-wedge the next run.
        fs::remove_file(&fixture.prepared).unwrap();

        assert_eq!(recover_with(&fixture, RELEASE_ENTRY).unwrap(), 0);

        assert!(!fixture.record.exists());
        assert_eq!(fs::read(&fixture.source).unwrap(), b"old release");
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_when_root_changed_deep_inside() {
        let fixture = abandoned_handoff("moot-deep-change", REPO_ENTRY);
        // Only the tree fingerprint sees this: the root's own timestamps stay.
        fs::write(fixture.root.join("bin/partial"), "written in place\n").unwrap();
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_while_installer_transaction_is_pending() {
        let fixture = abandoned_handoff("moot-installer-transaction", REPO_ENTRY);
        let transaction = fixture.root.with_file_name(".tool.install.transaction");
        fs::write(&transaction, "pending\n").unwrap();
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
        assert!(transaction.exists());
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_without_a_proven_release_archive() {
        // A raw release owns only its public binary, so no root generation
        // proves the repo installer never published at the managed root.
        let fixture =
            abandoned_handoff_from("moot-raw-release", OldProvider::RawRelease, REPO_ENTRY);
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
        assert_eq!(fs::read(&fixture.public).unwrap(), b"old release");
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_repo_handoff_fails_closed_when_the_old_provider_is_not_a_release() {
        let fixture = abandoned_handoff_from("moot-old-cargo", OldProvider::Cargo, REPO_ENTRY);
        assert_fails_closed(&fixture, "owner/tool|cargo|tool|-|-", NO_LONGER_MATCHES);
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_pkg_handoff_fails_closed_when_config_reverts_to_release() {
        // Package installs have system-wide side effects no recorded identity
        // covers, so reverting the config never retires a `pkg` journal.
        let fixture = abandoned_handoff("moot-pkg-target", "owner/tool|pkg|tool|-|-");
        assert_fails_closed(&fixture, RELEASE_ENTRY, NO_LONGER_MATCHES);
    }

    #[test]
    #[cfg(unix)]
    fn abandoned_pkg_handoff_still_checks_installer_identity() {
        let fixture = abandoned_handoff("moot-pkg-identity", "owner/tool|pkg|tool|-|-");
        let error = recover_pending_transitions(
            &[parse_entry("owner/tool|pkg|tool|-|-", Some("brew"))],
            &HashMap::new(),
            &fixture.manifest_path,
            &fixture.roots,
            Some(("brew", false)),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("package installer identity"), "{error}");
        assert!(fixture.record.exists());
    }

    #[test]
    fn interrupted_custom_transition_requires_the_same_hook_fingerprint() {
        let (_dir, roots, manifest_path, entry, transition) =
            simple_transition("custom-fingerprint", crate::method::CUSTOM);
        let first = "a".repeat(64);
        let changed = "b".repeat(64);
        let mut durable = begin_custom_durable_transition(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            Some(&first),
        )
        .unwrap()
        .unwrap();
        durable.mark_installing(&roots).unwrap();

        let error = recover_pending_transitions(
            std::slice::from_ref(&entry),
            &HashMap::from([(entry.name.clone(), Some(changed))]),
            &manifest_path,
            &roots,
            Some(("apt", false)),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no longer matches configuration")
        );

        recover_pending_transitions(
            std::slice::from_ref(&entry),
            &HashMap::from([(entry.name.clone(), Some(first.clone()))]),
            &manifest_path,
            &roots,
            Some(("apt", false)),
        )
        .unwrap();
        let retry = begin_custom_durable_transition(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            Some(&first),
        )
        .unwrap()
        .unwrap();
        assert!(retry.is_retry());
    }

    #[test]
    #[cfg(unix)]
    fn interrupted_cleanup_is_idempotent_and_independent_of_current_config() {
        let dir = temp_dir("cleanup-before-journal-unlink");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let old_root = roots.install_dir.join("tool");
        let old_target = old_root.join("bin/tool");
        let public = roots.bin_dir.join("tool");
        write_executable(&old_target, b"old");
        fs::create_dir_all(&roots.bin_dir).unwrap();
        symlink(&old_target, &public).unwrap();
        link_state::write(
            &link_state::path(&roots.state_dir, "tool", Kind::Bin),
            std::slice::from_ref(&public),
        )
        .unwrap();
        let manifest_path = crate::manifest::path(&roots.state_dir);
        crate::manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                crate::method::CARGO,
                "tool",
                old_root.display().to_string(),
            ),
        )
        .unwrap();
        let entry = parse_entry("tool|pkg|tool|-|-", Some("apt"));
        let transition = by_name(
            &crate::manifest::read(&manifest_path).unwrap(),
            std::slice::from_ref(&entry),
            &roots,
        )
        .unwrap()
        .remove("tool")
        .unwrap();
        let pkg_identity =
            PkgInstallerIdentity::for_target(&entry.name, &entry.aliases, "apt", false);
        let mut durable = begin_durable_transition(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            Some(pkg_identity),
        )
        .unwrap()
        .unwrap();
        durable.mark_installing(&roots).unwrap();
        crate::manifest::upsert(
            durable.manifest_path(),
            ManifestEntry::new("tool", crate::method::PKG, "tool", ""),
        )
        .unwrap();
        durable.mark_installed(&entry, &roots).unwrap();
        durable.commit(&entry, &roots, &manifest_path).unwrap();

        cleanup_snapshot(&entry, &transition, &roots, None).unwrap();
        assert!(!old_root.exists());
        assert!(!public.exists());

        let pending = recover_pending_transitions(
            &[],
            &HashMap::new(),
            &manifest_path,
            &roots,
            Some(("apt", false)),
        )
        .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending
                .into_iter()
                .next()
                .unwrap()
                .finish(&roots, None)
                .unwrap(),
            None
        );
        assert!(durable_transitions(&roots).unwrap().is_empty());
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get("tool")
                .unwrap()
                .method,
            crate::method::PKG
        );
    }

    /// Commits a cargo-to-pkg transition whose old managed root still awaits
    /// cleanup, as a process killed right after the manifest commit leaves
    /// it. Returns the roots, the manifest, and the old root.
    #[cfg(unix)]
    fn committed_cargo_to_pkg(name: &str) -> (Roots, PathBuf, PathBuf) {
        let (_dir, roots, manifest_path, entry, transition) = pkg_transition_fixture(name, "-");
        let mut durable = begin_durable_transition(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            Some(PkgInstallerIdentity::for_target(
                &entry.name,
                &entry.aliases,
                "apt",
                false,
            )),
        )
        .unwrap()
        .unwrap();
        durable.mark_installing(&roots).unwrap();
        crate::manifest::upsert(
            durable.manifest_path(),
            ManifestEntry::new("tool", crate::method::PKG, "tool", ""),
        )
        .unwrap();
        durable.mark_installed(&entry, &roots).unwrap();
        durable.commit(&entry, &roots, &manifest_path).unwrap();
        let old_root = roots.install_dir.join("tool");
        (roots, manifest_path, old_root)
    }

    /// Finishes every committed cleanup the way the next update does.
    #[cfg(unix)]
    fn finish_committed_cleanups(roots: &Roots, manifest_path: &Path) -> crate::Result<()> {
        let pending = recover_pending_transitions(
            &[],
            &HashMap::new(),
            manifest_path,
            roots,
            Some(("apt", false)),
        )?;
        for cleanup in pending {
            assert_eq!(cleanup.finish(roots, None)?, None);
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn committed_cleanup_survives_a_renumbered_device() {
        // A reboot renumbered the filesystem between the commit and the
        // cleanup: the recorded devices no longer match, the inodes do.
        let (roots, manifest_path, old_root) = committed_cargo_to_pkg("renumbered-cleanup");
        let journal = durable_transition_path(&roots, "tool");
        assert!(crate::test_support::renumber_journal_devices(&journal) > 0);
        if !crate::persisted_identity::reports_birth_time(&old_root) {
            // Without birth times the exact rule still refuses the record.
            assert!(finish_committed_cleanups(&roots, &manifest_path).is_err());
            assert!(old_root.exists());
            return;
        }

        finish_committed_cleanups(&roots, &manifest_path).unwrap();

        assert!(!old_root.exists());
        assert!(durable_transitions(&roots).unwrap().is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn renumbered_cleanup_preserves_a_recreated_root() {
        let (roots, manifest_path, old_root) = committed_cargo_to_pkg("renumbered-recreated");
        let journal = durable_transition_path(&roots, "tool");
        assert!(crate::test_support::renumber_journal_devices(&journal) > 0);
        // The install base must pass the renumbering rule for cleanup to
        // judge the root at all.
        if !crate::persisted_identity::reports_birth_time(&roots.install_dir) {
            return;
        }
        fs::remove_dir_all(&old_root).unwrap();
        write_executable(&old_root.join("bin/tool"), b"recreated");

        finish_committed_cleanups(&roots, &manifest_path).unwrap();

        assert_eq!(fs::read(old_root.join("bin/tool")).unwrap(), b"recreated");
    }

    #[test]
    #[cfg(unix)]
    fn renumbered_cleanup_preserves_a_copied_root() {
        // A time-preserving copy keeps every timestamp but not the inode.
        let (roots, manifest_path, old_root) = committed_cargo_to_pkg("renumbered-copied");
        let journal = durable_transition_path(&roots, "tool");
        assert!(crate::test_support::renumber_journal_devices(&journal) > 0);
        // The install base must pass the renumbering rule for cleanup to
        // judge the root at all.
        if !crate::persisted_identity::reports_birth_time(&roots.install_dir) {
            return;
        }
        let copy = roots.install_dir.join("tool.copy");
        let copied = std::process::Command::new("cp")
            .arg("-pR")
            .arg(&old_root)
            .arg(&copy)
            .status()
            .unwrap();
        assert!(copied.success());
        fs::remove_dir_all(&old_root).unwrap();
        fs::rename(&copy, &old_root).unwrap();

        finish_committed_cleanups(&roots, &manifest_path).unwrap();

        assert_eq!(fs::read(old_root.join("bin/tool")).unwrap(), b"old");
    }

    #[test]
    #[cfg(unix)]
    fn renumbered_cleanup_refuses_objects_born_after_the_journal() {
        // An object that reuses a recorded inode number on the renumbered
        // device but was created after the journal was written is not the
        // recorded one. Placing the journal before every object's birth
        // models exactly that, so the install root itself is refused.
        let (roots, manifest_path, old_root) = committed_cargo_to_pkg("renumbered-born-later");
        let journal = durable_transition_path(&roots, "tool");
        assert!(crate::test_support::renumber_journal_devices(&journal) > 0);
        crate::test_support::set_journal_time(
            &journal,
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000),
        );

        let error = finish_committed_cleanups(&roots, &manifest_path).unwrap_err();

        assert!(error.to_string().contains("no longer matches"), "{error}");
        assert!(old_root.exists());
        assert!(journal.exists());
    }

    /// Builds a cargo-to-pkg transition fixture with the given raw aliases.
    #[cfg(unix)]
    fn pkg_transition_fixture(
        name: &str,
        aliases: &str,
    ) -> (PathBuf, Roots, PathBuf, Entry, Transition) {
        let dir = temp_dir(name);
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let old_root = roots.install_dir.join("tool");
        write_executable(&old_root.join("bin/tool"), b"old");
        let manifest_path = crate::manifest::path(&roots.state_dir);
        crate::manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "tool",
                crate::method::CARGO,
                "tool",
                old_root.display().to_string(),
            ),
        )
        .unwrap();
        let entry = parse_entry(&format!("tool|pkg|tool|{aliases}|-"), Some("apt"));
        let transition = by_name(
            &crate::manifest::read(&manifest_path).unwrap(),
            std::slice::from_ref(&entry),
            &roots,
        )
        .unwrap()
        .remove("tool")
        .unwrap();
        (dir, roots, manifest_path, entry, transition)
    }

    #[test]
    #[cfg(unix)]
    fn pkg_journal_binds_and_rechecks_the_exact_installer_identity() {
        let (_dir, roots, manifest_path, entry, transition) =
            pkg_transition_fixture("pkg-identity-bind", "-");
        let apt = PkgInstallerIdentity::for_target(&entry.name, &entry.aliases, "apt", false);
        let mut durable =
            begin_durable_transition(&entry, Some(&transition), &roots, &manifest_path, Some(apt))
                .unwrap()
                .unwrap();
        durable.mark_installing(&roots).unwrap();

        // The exact same tuple remains retryable through both gates.
        recover_pending_transitions(
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &manifest_path,
            &roots,
            Some(("apt", false)),
        )
        .unwrap();
        let retry = begin_durable_transition(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            Some(PkgInstallerIdentity::for_target(
                &entry.name,
                &entry.aliases,
                "apt",
                false,
            )),
        )
        .unwrap()
        .unwrap();
        assert!(retry.is_retry());

        // A different manager, runtime, or resolved package fails closed.
        for (manager, android) in [("brew", false), ("apt", true)] {
            let changed =
                PkgInstallerIdentity::for_target(&entry.name, &entry.aliases, manager, android);
            let error = recover_pending_transitions(
                std::slice::from_ref(&entry),
                &HashMap::new(),
                &manifest_path,
                &roots,
                Some((manager, android)),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("installer identity"),
                "unexpected error: {error}"
            );
            let error = begin_durable_transition(
                &entry,
                Some(&transition),
                &roots,
                &manifest_path,
                Some(changed),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("installer identity"),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn pkg_journal_records_the_resolved_package_not_raw_aliases() {
        let (_dir, roots, manifest_path, entry, transition) =
            pkg_transition_fixture("pkg-identity-resolved", "apt:tool-deb,brew:tool-brew");
        let apt = PkgInstallerIdentity::for_target(&entry.name, &entry.aliases, "apt", false);
        assert_eq!(apt.package, "tool-deb");
        let mut durable =
            begin_durable_transition(&entry, Some(&transition), &roots, &manifest_path, Some(apt))
                .unwrap()
                .unwrap();
        durable.mark_installing(&roots).unwrap();

        // Identical raw aliases under another manager resolve a different
        // package and must not resume the journal.
        let error = recover_pending_transitions(
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &manifest_path,
            &roots,
            Some(("brew", false)),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("installer identity"),
            "unexpected error: {error}"
        );
        assert!(
            error.to_string().contains("tool-deb") && error.to_string().contains("tool-brew"),
            "the error must name both resolved packages: {error}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn legacy_pkg_journal_without_installer_binding_fails_closed() {
        let (_dir, roots, manifest_path, entry, transition) =
            pkg_transition_fixture("pkg-identity-legacy", "-");
        let apt = PkgInstallerIdentity::for_target(&entry.name, &entry.aliases, "apt", false);
        let mut durable = begin_durable_transition(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            Some(apt.clone()),
        )
        .unwrap()
        .unwrap();
        durable.mark_installing(&roots).unwrap();
        // Rewrite the journal without the binding to simulate a record that
        // predates installer identity.
        let journal = durable_transitions(&roots)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .path;
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        record
            .as_object_mut()
            .unwrap()
            .remove("target_pkg")
            .unwrap();
        fs::write(&journal, serde_json::to_vec_pretty(&record).unwrap()).unwrap();

        let error = recover_pending_transitions(
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &manifest_path,
            &roots,
            Some(("apt", false)),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("predates installer binding"),
            "unexpected error: {error}"
        );
        for path in [&journal, &journal.with_extension("manifest")] {
            assert!(
                error.to_string().contains(path.to_str().unwrap()),
                "the remedy names both files: {error}"
            );
        }
        let error =
            begin_durable_transition(&entry, Some(&transition), &roots, &manifest_path, Some(apt))
                .unwrap_err();
        assert!(
            error.to_string().contains("predates installer binding"),
            "unexpected error: {error}"
        );
        for path in [&journal, &journal.with_extension("manifest")] {
            assert!(
                error.to_string().contains(path.to_str().unwrap()),
                "the remedy names both files: {error}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn committed_pkg_cleanup_does_not_re_resolve_the_installer() {
        let (_dir, roots, manifest_path, entry, transition) =
            pkg_transition_fixture("pkg-identity-committed", "-");
        let apt = PkgInstallerIdentity::for_target(&entry.name, &entry.aliases, "apt", false);
        let mut durable =
            begin_durable_transition(&entry, Some(&transition), &roots, &manifest_path, Some(apt))
                .unwrap()
                .unwrap();
        durable.mark_installing(&roots).unwrap();
        crate::manifest::upsert(
            durable.manifest_path(),
            ManifestEntry::new("tool", crate::method::PKG, "tool", ""),
        )
        .unwrap();
        durable.mark_installed(&entry, &roots).unwrap();
        durable.commit(&entry, &roots, &manifest_path).unwrap();

        // Post-commit cleanup operates on recorded rows, not re-resolved
        // aliases, so it proceeds even when the live environment changed.
        let pending = recover_pending_transitions(
            &[],
            &HashMap::new(),
            &manifest_path,
            &roots,
            Some(("brew", true)),
        )
        .unwrap();
        assert_eq!(pending.len(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn installer_binding_is_rejected_for_non_pkg_targets() {
        let (_dir, roots, manifest_path, entry, transition) =
            simple_transition("pkg-identity-non-pkg", crate::method::CARGO);
        let identity = PkgInstallerIdentity::for_target(&entry.name, &entry.aliases, "apt", false);
        let error = begin_durable_transition(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            Some(identity),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("required exactly for pkg transitions")
        );

        let (_dir, roots, manifest_path, entry, transition) =
            pkg_transition_fixture("pkg-identity-missing", "-");
        let error =
            begin_durable_transition(&entry, Some(&transition), &roots, &manifest_path, None)
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("required exactly for pkg transitions")
        );
    }

    #[test]
    #[cfg(unix)]
    fn stale_private_transition_temps_are_scavenged_but_unknown_entries_are_preserved() {
        let dir = temp_dir("stale-transition-temp");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let transition_dir = ensure_durable_transition_dir(&roots).unwrap();
        let digest = "a".repeat(64);
        for suffix in ["json.tmp.42.1", "manifest.tmp.42.2"] {
            let path = transition_dir.join(format!(".{digest}.{suffix}"));
            fs::write(&path, "partial").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(durable_transitions(&roots).unwrap().is_empty());
        assert_eq!(fs::read_dir(&transition_dir).unwrap().count(), 0);

        let foreign = transition_dir.join("foreign");
        fs::write(&foreign, "preserve").unwrap();
        fs::set_permissions(&foreign, fs::Permissions::from_mode(0o600)).unwrap();
        let error = durable_transitions(&roots).unwrap_err();
        assert!(error.to_string().contains("unexpected entry"));
        assert_eq!(fs::read_to_string(foreign).unwrap(), "preserve");
    }

    #[test]
    #[cfg(unix)]
    fn transition_temp_crash_artifacts_scavenge_per_crash_point() {
        // A crash at create leaves an empty temp, a crash during write or
        // fsync leaves a partial temp, and a crash before rename leaves a
        // complete but unrenamed temp. Recovery must scavenge every class
        // without touching live ownership.
        for (point, content) in [
            ("create", Vec::new()),
            ("write", b"{\"partial\": ".to_vec()),
            ("fsync", b"{\"partial\": ".to_vec()),
            (
                "pre-rename",
                b"{\"format\": \"shdeps method transition v1\"}".to_vec(),
            ),
        ] {
            let dir = temp_dir(&format!("temp-crash-{point}"));
            let roots = Roots {
                conf_dir: dir.join("conf"),
                hooks_dir: dir.join("hooks"),
                state_dir: dir.join("state"),
                git_dev_dir: dir.join("git-dev"),
                install_dir: dir.join("install"),
                bin_dir: dir.join("bin"),
                home: dir.join("home"),
            };
            fs::create_dir_all(&roots.state_dir).unwrap();
            let manifest_path = crate::manifest::path(&roots.state_dir);
            let old = ManifestEntry::new("tool", "cargo", "tool", "tool-root");
            crate::manifest::upsert(&manifest_path, old.clone()).unwrap();
            let transition_dir = ensure_durable_transition_dir(&roots).unwrap();
            let digest = "a".repeat(64);
            let temp = transition_dir.join(format!(
                ".{digest}.json.tmp.{}.{}",
                std::process::id(),
                1000 + point.len()
            ));
            fs::write(&temp, content).unwrap();
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o600)).unwrap();

            let pending =
                recover_pending_transitions(&[], &HashMap::new(), &manifest_path, &roots, None)
                    .unwrap();
            assert!(pending.is_empty(), "point={point}");
            assert_eq!(
                fs::read_dir(&transition_dir).unwrap().count(),
                0,
                "point={point} must not strand its crash temp"
            );
            assert_eq!(
                crate::manifest::read(&manifest_path).unwrap().get("tool"),
                Some(&old),
                "point={point} must preserve live ownership"
            );
            fs::remove_dir_all(dir).unwrap();
        }

        // An oversized temp fails closed instead of being scavenged: silently
        // dropping unbounded staging state could hide disk exhaustion or
        // tampering from the operator.
        let dir = temp_dir("temp-crash-oversized");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        fs::create_dir_all(&roots.state_dir).unwrap();
        let manifest_path = crate::manifest::path(&roots.state_dir);
        let old = ManifestEntry::new("tool", "cargo", "tool", "tool-root");
        crate::manifest::upsert(&manifest_path, old.clone()).unwrap();
        let transition_dir = ensure_durable_transition_dir(&roots).unwrap();
        let digest = "b".repeat(64);
        let temp = transition_dir.join(format!(".{digest}.manifest.tmp.{}.1", std::process::id()));
        let file = std::fs::File::create(&temp).unwrap();
        file.set_len(MAX_DURABLE_TRANSITION_RECORD_BYTES + 1)
            .unwrap();
        drop(file);
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600)).unwrap();

        let error = recover_pending_transitions(&[], &HashMap::new(), &manifest_path, &roots, None)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("oversized method transition staging file")
        );
        assert!(
            temp.exists(),
            "an oversized temp must fail closed, never silently dropped"
        );
        assert_eq!(
            crate::manifest::read(&manifest_path).unwrap().get("tool"),
            Some(&old)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn private_durable_write_failures_leave_no_temp_and_preserve_target() {
        // Pre-rename failure: the destination already exists while replace is
        // refused, so the staged temp must be removed and the target kept.
        let dir = temp_dir("private-write-failure");
        let target = dir.join("record.json");
        fs::write(&target, b"original").unwrap();
        let error = super::write_private_durable(&target, b"replacement", false).unwrap_err();
        assert!(!error.to_string().is_empty());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "a failed replace must not strand its staging temp"
        );

        // Create failure: the parent is a file, so temp creation fails before
        // anything is staged.
        let parent_file = dir.join("parent");
        fs::write(&parent_file, b"not a directory").unwrap();
        super::write_private_durable(&parent_file.join("record.json"), b"staged", false)
            .unwrap_err();
        assert_eq!(fs::read(&parent_file).unwrap(), b"not a directory");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn raw_release_transition_rolls_back_when_real_manifest_commit_fails() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("manifest-commit-failure");
        let old_bytes = fs::read(&public).unwrap();

        let error = install_with_prepared_and_commit(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                Ok(Item::changed(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "installed",
                ))
            },
            |_, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected manifest commit failure",
                )
                .into())
            },
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("injected manifest commit failure")
        );
        assert_eq!(fs::read(&public).unwrap(), old_bytes);
        assert!(
            fs::symlink_metadata(public_transition_path(&public).unwrap()).is_err(),
            "rollback must retire its durable publication journal"
        );
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            crate::method::GITHUB_RELEASE
        );
    }

    #[test]
    #[cfg(unix)]
    fn method_transition_refuses_publication_when_post_intent_is_not_durable() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("pending-post-storage-failure");
        let old_bytes = fs::read(&public).unwrap();
        fs::write(roots.state_dir.join(".pending-posts"), "not a directory\n").unwrap();

        let result = install_with_prepared(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                Ok(Item::current(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "current",
                ))
            },
        );

        assert!(result.is_err());
        assert_eq!(fs::read(&public).unwrap(), old_bytes);
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            crate::method::GITHUB_RELEASE
        );
    }

    #[test]
    #[cfg(unix)]
    fn cancellation_after_prepared_installer_preserves_old_publication() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_AFTER_PREPARED_INSTALLER";
        const TEST_NAME: &str = "update_transition::tests::cancellation_after_prepared_installer_preserves_old_publication";
        if std::env::var_os(CHILD_ENV).is_none() {
            run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("cancel-after-prepared-installer");
        let old_bytes = fs::read(&public).unwrap();
        let result = install_with_prepared_and_commit(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                // Model a successful installer that latches cancellation at
                // the exact return boundary before public/manifest commit.
                // SAFETY: this subprocess installed Shdeps' handler above.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
                Ok(Item::changed(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "installed",
                ))
            },
            |_, _| panic!("manifest commit ran after cancellation"),
        );

        assert!(result.is_err());
        assert_eq!(fs::read(&public).unwrap(), old_bytes);
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            crate::method::GITHUB_RELEASE
        );
        assert_eq!(
            signals.finish_result(result.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );
    }

    #[test]
    #[cfg(unix)]
    fn interrupted_publication_rolls_back_or_commits_from_manifest_state() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("public-journal-recovery");
        let new = ManifestEntry::new(
            &entry.name,
            &entry.method,
            &entry.cmd,
            source.to_string_lossy(),
        );
        let old_bytes = fs::read(&public).unwrap();

        begin_public_transition(&transition, new.clone(), &roots, &manifest_path).unwrap();
        assert_eq!(fs::read_link(&public).unwrap(), source);
        recover_public_transition(&manifest_path, &public, &roots).unwrap();
        assert_eq!(fs::read(&public).unwrap(), old_bytes);
        assert!(fs::symlink_metadata(public_transition_path(&public).unwrap()).is_err());
        assert_eq!(fs::read_dir(&roots.bin_dir).unwrap().count(), 1);

        let manifest = crate::manifest::read(&manifest_path).unwrap();
        let refreshed = by_name(&manifest, std::slice::from_ref(&entry), &roots)
            .unwrap()
            .remove(&entry.name)
            .unwrap();
        begin_public_transition(&refreshed, new.clone(), &roots, &manifest_path).unwrap();
        crate::manifest::upsert(&manifest_path, new).unwrap();
        recover_public_transition(&manifest_path, &public, &roots).unwrap();
        assert_eq!(fs::read_link(&public).unwrap(), source);
        assert!(fs::symlink_metadata(public_transition_path(&public).unwrap()).is_err());
        assert_eq!(fs::read_dir(&roots.bin_dir).unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn interrupted_publication_recovers_after_a_renumbered_device() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("public-journal-renumbered");
        let new = ManifestEntry::new(
            &entry.name,
            &entry.method,
            &entry.cmd,
            source.to_string_lossy(),
        );
        let old_bytes = fs::read(&public).unwrap();
        begin_public_transition(&transition, new, &roots, &manifest_path).unwrap();
        let journal = public_transition_path(&public).unwrap();
        assert!(crate::test_support::renumber_journal_devices(&journal) > 0);
        let (_, record) = read_public_transition(&public).unwrap().unwrap();
        if !crate::persisted_identity::reports_birth_time(&record.swap) {
            // Without birth times the exact rule still refuses the record.
            assert!(recover_public_transition(&manifest_path, &public, &roots).is_err());
            return;
        }

        recover_public_transition(&manifest_path, &public, &roots).unwrap();

        assert_eq!(fs::read(&public).unwrap(), old_bytes);
        assert!(fs::symlink_metadata(&journal).is_err());
        assert_eq!(fs::read_dir(&roots.bin_dir).unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn renumbered_publication_refuses_a_copied_old_command() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("public-journal-renumbered-copy");
        let new = ManifestEntry::new(
            &entry.name,
            &entry.method,
            &entry.cmd,
            source.to_string_lossy(),
        );
        begin_public_transition(&transition, new, &roots, &manifest_path).unwrap();
        let journal = public_transition_path(&public).unwrap();
        assert!(crate::test_support::renumber_journal_devices(&journal) > 0);
        let (_, record) = read_public_transition(&public).unwrap().unwrap();
        // Replace the parked old generation with a time-preserving copy.
        let copy = roots.bin_dir.join("copy");
        let copied = std::process::Command::new("cp")
            .arg("-p")
            .arg(&record.swap)
            .arg(&copy)
            .status()
            .unwrap();
        assert!(copied.success());
        fs::rename(&copy, &record.swap).unwrap();

        assert!(recover_public_transition(&manifest_path, &public, &roots).is_err());
        assert!(journal.exists());
    }

    #[test]
    #[cfg(unix)]
    fn public_transition_never_clobbers_foreign_recovery_record() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("public-record-collision");
        let journal = public_transition_path(&public).unwrap();
        fs::write(&journal, b"foreign\n").unwrap();
        let old_bytes = fs::read(&public).unwrap();

        let error = install_with_prepared(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                Ok(Item::changed(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "installed",
                ))
            },
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("malformed public command transition")
        );
        assert_eq!(fs::read(&journal).unwrap(), b"foreign\n");
        assert_eq!(fs::read(&public).unwrap(), old_bytes);
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            crate::method::GITHUB_RELEASE
        );
    }

    #[test]
    #[cfg(unix)]
    fn ambiguous_release_transition_rejects_before_installer_runs() {
        let dir = temp_dir("ambiguous-preflight");
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let public = roots.bin_dir.join("tool");
        let root = roots.install_dir.join("owner/tool");
        write_executable(&public, b"old release");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("sentinel"), b"preserve").unwrap();
        let manifest_path = roots.state_dir.join("manifest");
        crate::manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                crate::method::GITHUB_RELEASE,
                "tool",
                public.to_string_lossy(),
            ),
        )
        .unwrap();
        let entry = parse_entry("owner/tool|cargo|tool|-|-", Some("apt"));
        let manifest = crate::manifest::read(&manifest_path).unwrap();
        let mut transitions = by_name(&manifest, std::slice::from_ref(&entry), &roots).unwrap();
        let transition = transitions.remove(&entry.name).unwrap();
        let called = std::cell::Cell::new(false);

        let error =
            install_with_prepared(&entry, Some(&transition), &roots, &manifest_path, |_| {
                called.set(true);
                Ok(Item::changed(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "installed",
                ))
            })
            .unwrap_err();

        assert!(error.to_string().contains("ambiguous legacy release"));
        assert!(!called.get());
        assert_eq!(fs::read(root.join("sentinel")).unwrap(), b"preserve");
    }

    #[test]
    #[cfg(unix)]
    fn raw_release_transition_preserves_replacement_written_after_snapshot() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("manifest-last-replacement");
        let replacement = roots.bin_dir.join("replacement");

        let item = install_with_prepared(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                write_executable(&replacement, b"replacement");
                fs::rename(&replacement, &public)?;
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                Ok(Item::changed(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "installed",
                ))
            },
        )
        .unwrap();

        assert_eq!(item.status, crate::update::ItemStatus::Warning);
        assert!(item.detail.contains("public command changed"));
        assert_eq!(fs::read(&public).unwrap(), b"replacement");
        assert_eq!(fs::read_dir(&roots.bin_dir).unwrap().count(), 1);
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            entry.method
        );

        let manifest = crate::manifest::read(&manifest_path).unwrap();
        assert!(
            by_name(&manifest, std::slice::from_ref(&entry), &roots)
                .unwrap()
                .is_empty(),
            "the preserved replacement must not be reclassified as the old release on retry"
        );
        install_with_prepared(&entry, None, &roots, &manifest_path, |_| {
            Ok(Item::current(
                entry.name.clone(),
                ItemReason::Fresh,
                "fresh",
            ))
        })
        .unwrap();
        assert_eq!(fs::read(&public).unwrap(), b"replacement");
    }

    #[test]
    #[cfg(unix)]
    fn raw_release_transition_preserves_directory_written_after_snapshot() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("manifest-last-directory");

        let item = install_with_prepared(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                fs::remove_file(&public)?;
                fs::create_dir(&public)?;
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                Ok(Item::changed(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "installed",
                ))
            },
        )
        .unwrap();

        assert_eq!(item.status, crate::update::ItemStatus::Warning);
        assert!(public.is_dir());
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            entry.method
        );
    }

    #[test]
    #[cfg(unix)]
    fn failed_raw_release_transition_preserves_installer_replacement() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("manifest-last-failure");
        let replacement = roots.bin_dir.join("replacement");

        let item = install_with_prepared(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                write_executable(&replacement, b"replacement");
                fs::rename(&replacement, &public)?;
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                Ok(Item::failed(
                    entry.name.clone(),
                    ItemReason::InstallFailed,
                    "failed",
                ))
            },
        )
        .unwrap();

        assert!(item.failed);
        assert_eq!(fs::read(&public).unwrap(), b"replacement");
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            crate::method::GITHUB_RELEASE
        );
    }

    #[test]
    #[cfg(unix)]
    fn raw_release_transition_is_refused_before_install_under_android_policy() {
        // Without an atomic exchange the public command cannot be published
        // safely, so the transition must stop before the installer runs or a
        // durable record exists that later runs would keep retrying.
        let (roots, manifest_path, entry, transition, public, _source) =
            raw_release_transition("android-raw-transition-refused");
        let mut installer_ran = false;

        let error = crate::repo_transition::with_android_rename_policy(|| {
            install_with_prepared(&entry, Some(&transition), &roots, &manifest_path, |_| {
                installer_ran = true;
                Ok(Item::changed(
                    entry.name.clone(),
                    ItemReason::Installed,
                    "installed",
                ))
            })
        })
        .unwrap_err();

        assert!(!installer_ran);
        assert!(error.to_string().contains("disabled on Android"), "{error}");
        assert_eq!(fs::read(&public).unwrap(), b"old release");
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            crate::method::GITHUB_RELEASE
        );
        let leftovers: Vec<_> = fs::read_dir(&roots.state_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "manifest")
            .collect();
        assert!(leftovers.is_empty(), "no durable record: {leftovers:?}");
    }

    #[test]
    #[cfg(unix)]
    fn android_policy_finishes_journals_written_with_an_exchange() {
        // An older Shdeps that could still exchange died right after
        // publishing (public = new symlink, swap = old file, manifest old).
        // Recovery under the Android policy must roll back with one rename,
        // and the committed-side journal must also finish.
        for committed in [false, true] {
            let (roots, manifest_path, entry, transition, public, source) =
                raw_release_transition(&format!("android-journal-recovery-{committed}"));
            let new = ManifestEntry::new(
                &entry.name,
                &entry.method,
                &entry.cmd,
                source.to_string_lossy(),
            );
            begin_public_transition(&transition, new.clone(), &roots, &manifest_path).unwrap();
            assert_eq!(fs::read_link(&public).unwrap(), source);
            if committed {
                crate::manifest::upsert(&manifest_path, new).unwrap();
                // Committed-side recovery expects the old file back at public
                // and the new link parked at swap, its own crash state.
                let journal = public_transition_path(&public).unwrap();
                let (_, record) = read_public_transition(&public).unwrap().unwrap();
                crate::repo_transition::rename_exchange(&public, &record.swap).unwrap();
                assert!(journal.exists());
            }

            crate::repo_transition::with_android_rename_policy(|| {
                recover_public_transition(&manifest_path, &public, &roots)
            })
            .unwrap();

            if committed {
                assert_eq!(fs::read_link(&public).unwrap(), source, "committed");
            } else {
                assert_eq!(fs::read(&public).unwrap(), b"old release", "rolled back");
            }
            let mut names: Vec<_> = fs::read_dir(&roots.bin_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            assert_eq!(names, ["tool"], "committed={committed}");
            assert!(read_public_transition(&public).unwrap().is_none());
        }
    }

    #[test]
    #[cfg(unix)]
    fn raw_release_transition_recovers_publication_before_manifest_commit() {
        let (roots, manifest_path, entry, _transition, public, source) =
            raw_release_transition("manifest-last-crash");
        fs::remove_file(&public).unwrap();
        symlink(&source, &public).unwrap();
        let manifest = crate::manifest::read(&manifest_path).unwrap();
        let mut transitions = by_name(&manifest, std::slice::from_ref(&entry), &roots).unwrap();
        let transition = transitions.remove(&entry.name).unwrap();

        install_with_prepared(
            &entry,
            Some(&transition),
            &roots,
            &manifest_path,
            |prepared| {
                crate::manifest::upsert(
                    prepared,
                    ManifestEntry::new(
                        &entry.name,
                        &entry.method,
                        &entry.cmd,
                        source.to_string_lossy(),
                    ),
                )?;
                Ok(Item::current(
                    entry.name.clone(),
                    ItemReason::Fresh,
                    "fresh",
                ))
            },
        )
        .unwrap();

        assert_eq!(fs::read_link(&public).unwrap(), source);
        assert_eq!(
            crate::manifest::read(&manifest_path)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            entry.method
        );
    }

    #[test]
    #[cfg(unix)]
    fn prepared_manifest_never_clobbers_existing_candidate() {
        let (roots, manifest_path, entry, transition, _public, _source) =
            raw_release_transition("manifest-stage-collision");
        let collision = roots.state_dir.join(format!(
            ".manifest.shdeps-transition.{}.41",
            std::process::id()
        ));
        fs::write(&collision, b"foreign").unwrap();
        let mut nonces = [41, 42].into_iter();

        let prepared =
            prepare_manifest_with_nonce(&entry, Some(&transition), &roots, &manifest_path, || {
                nonces.next().unwrap()
            })
            .unwrap()
            .unwrap();

        assert_eq!(fs::read(&collision).unwrap(), b"foreign");
        assert_eq!(
            crate::manifest::read(&prepared)
                .unwrap()
                .get(&entry.name)
                .unwrap()
                .method,
            crate::method::GITHUB_RELEASE
        );
        assert!(prepared.ends_with(format!(
            ".manifest.shdeps-transition.{}.42",
            std::process::id()
        )));
    }

    #[cfg(unix)]
    fn raw_release_transition(name: &str) -> (Roots, PathBuf, Entry, Transition, PathBuf, PathBuf) {
        let dir = temp_dir(name);
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        fs::create_dir_all(&roots.bin_dir).unwrap();
        let public = roots.bin_dir.join("tool");
        write_executable(&public, b"old release");
        let source = roots.install_dir.join("owner/tool/bin/tool");
        let manifest_path = roots.state_dir.join("manifest");
        crate::manifest::upsert(
            &manifest_path,
            ManifestEntry::new(
                "owner/tool",
                crate::method::GITHUB_RELEASE,
                "tool",
                public.to_string_lossy(),
            ),
        )
        .unwrap();
        let entry = parse_entry("owner/tool|cargo|tool|-|-", Some("apt"));
        let manifest = crate::manifest::read(&manifest_path).unwrap();
        let mut transitions = by_name(&manifest, std::slice::from_ref(&entry), &roots).unwrap();
        let transition = transitions.remove(&entry.name).unwrap();
        write_executable(&source, b"new provider");
        (roots, manifest_path, entry, transition, public, source)
    }

    fn simple_transition(
        name: &str,
        target_method: &str,
    ) -> (PathBuf, Roots, PathBuf, Entry, Transition) {
        let dir = temp_dir(name);
        let roots = Roots {
            conf_dir: dir.join("conf"),
            hooks_dir: dir.join("hooks"),
            state_dir: dir.join("state"),
            git_dev_dir: dir.join("git-dev"),
            install_dir: dir.join("install"),
            bin_dir: dir.join("bin"),
            home: dir.join("home"),
        };
        let manifest_path = crate::manifest::path(&roots.state_dir);
        crate::manifest::upsert(
            &manifest_path,
            ManifestEntry::new("tool", crate::method::PKG, "tool", ""),
        )
        .unwrap();
        let entry = parse_entry(&format!("tool|{target_method}|tool|-|-"), Some("apt"));
        let transition = by_name(
            &crate::manifest::read(&manifest_path).unwrap(),
            std::slice::from_ref(&entry),
            &roots,
        )
        .unwrap()
        .remove("tool")
        .unwrap();
        (dir, roots, manifest_path, entry, transition)
    }

    #[cfg(unix)]
    fn write_executable(path: &std::path::Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    /// Classifies the fixture's journal read-only, then runs recovery, and
    /// asserts the verdict predicted exactly what recovery did.
    #[cfg(unix)]
    fn assert_classify_predicts_recovery(
        fixture: &AbandonedHandoff,
        configured: &str,
        pkg_mgr: &str,
    ) -> PendingVerdict {
        let entries = [parse_entry(configured, Some(pkg_mgr))];
        let verdicts = classify_pending(
            Some(&entries),
            &fixture.manifest_path,
            &fixture.roots,
            Some((pkg_mgr, false)),
        )
        .unwrap();
        assert_eq!(verdicts.len(), 1, "{verdicts:?}");
        assert_eq!(verdicts[0].name.as_deref(), Some("owner/tool"));
        assert_eq!(verdicts[0].path, fixture.record);
        let recovered = recover_pending_transitions(
            &entries,
            &HashMap::new(),
            &fixture.manifest_path,
            &fixture.roots,
            Some((pkg_mgr, false)),
        );
        match (&verdicts[0].verdict, recovered) {
            (PendingVerdict::Recoverable, Ok(_)) => {}
            (PendingVerdict::Blocked(reason), Err(error)) => {
                assert_eq!(*reason, error.to_string());
            }
            (verdict, result) => panic!("classified {verdict:?} but recovery returned {result:?}"),
        }
        verdicts[0].verdict.clone()
    }

    #[test]
    #[cfg(unix)]
    fn classify_pending_predicts_every_installing_outcome() {
        let recoverable = PendingVerdict::Recoverable;
        let blocked = |verdict: PendingVerdict| matches!(verdict, PendingVerdict::Blocked(_));

        let moot = abandoned_handoff("classify-moot", REPO_ENTRY);
        assert_eq!(
            assert_classify_predicts_recovery(&moot, RELEASE_ENTRY, "apt"),
            recoverable
        );
        let retry = abandoned_handoff("classify-retry", REPO_ENTRY);
        assert_eq!(
            assert_classify_predicts_recovery(&retry, REPO_ENTRY, "apt"),
            recoverable
        );
        let other = abandoned_handoff("classify-other-method", REPO_ENTRY);
        assert!(blocked(assert_classify_predicts_recovery(
            &other,
            "owner/tool|cargo|tool|-|-",
            "apt"
        )));
        let edited = abandoned_handoff("classify-edited", REPO_ENTRY);
        assert!(blocked(assert_classify_predicts_recovery(
            &edited,
            "owner/tool|github:release|tool|-|os:linux",
            "apt"
        )));
        let changed = abandoned_handoff("classify-root-changed", REPO_ENTRY);
        fs::write(changed.root.join("partial"), "written in place\n").unwrap();
        assert!(blocked(assert_classify_predicts_recovery(
            &changed,
            RELEASE_ENTRY,
            "apt"
        )));
        let cloned = abandoned_handoff("classify-clone", REPO_ENTRY);
        let clone = cloned.root.with_file_name("tool.tmp.4242");
        fs::create_dir_all(&clone).unwrap();
        let PendingVerdict::Blocked(reason) =
            assert_classify_predicts_recovery(&cloned, RELEASE_ENTRY, "apt")
        else {
            panic!("an interrupted clone must block");
        };
        assert!(reason.contains(&clone.display().to_string()), "{reason}");
        let transaction = abandoned_handoff("classify-installer-transaction", REPO_ENTRY);
        fs::write(
            transaction.root.with_file_name(".tool.install.transaction"),
            "pending\n",
        )
        .unwrap();
        assert!(blocked(assert_classify_predicts_recovery(
            &transaction,
            RELEASE_ENTRY,
            "apt"
        )));
        let pkg_same = abandoned_handoff("classify-pkg-same", "owner/tool|pkg|tool|-|-");
        assert_eq!(
            assert_classify_predicts_recovery(&pkg_same, "owner/tool|pkg|tool|-|-", "apt"),
            recoverable
        );
        let pkg_other = abandoned_handoff("classify-pkg-other", "owner/tool|pkg|tool|-|-");
        let PendingVerdict::Blocked(reason) =
            assert_classify_predicts_recovery(&pkg_other, "owner/tool|pkg|tool|-|-", "brew")
        else {
            panic!("a different package installer must block");
        };
        assert!(reason.contains("package installer identity"), "{reason}");
    }

    #[test]
    #[cfg(unix)]
    fn classify_pending_reports_a_stale_record_with_the_recovery_fix() {
        let fixture = abandoned_handoff("classify-stale-text", REPO_ENTRY);
        let PendingVerdict::Blocked(reason) =
            assert_classify_predicts_recovery(&fixture, "owner/tool|cargo|tool|-|-", "apt")
        else {
            panic!("a record no config entry matches must block");
        };
        assert!(
            reason.contains("no longer matches configuration"),
            "{reason}"
        );
        assert!(
            reason.contains(&fixture.record.display().to_string()),
            "{reason}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn classify_pending_reads_without_writing() {
        let fixture = abandoned_handoff("classify-read-only", REPO_ENTRY);
        let temp = fixture.record.with_file_name(format!(
            ".{}.json.tmp.1.2",
            fixture
                .record
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap()
        ));
        fs::write(&temp, "{}").unwrap();
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600)).unwrap();

        // Moot, so recovery would retire it; the classifier must not.
        let verdicts = classify_pending(
            Some(&[parse_entry(RELEASE_ENTRY, Some("apt"))]),
            &fixture.manifest_path,
            &fixture.roots,
            Some(("apt", false)),
        )
        .unwrap();

        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].verdict, PendingVerdict::Recoverable);
        assert!(fixture.record.exists());
        assert!(fixture.prepared.exists());
        assert!(temp.exists());
    }

    #[test]
    #[cfg(unix)]
    fn classify_public_transition_predicts_recovery() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("classify-public");
        let new = ManifestEntry::new(
            &entry.name,
            &entry.method,
            &entry.cmd,
            source.to_string_lossy(),
        );
        let journal = public_transition_path(&public).unwrap();
        let predict = |public: &std::path::Path| {
            let record = classify_public_transition(&manifest_path, public).unwrap();
            assert_eq!(record.path, journal);
            assert_eq!(record.name.as_deref(), Some(entry.name.as_str()));
            let recovered = recover_public_transition(&manifest_path, public, &roots);
            match (&record.verdict, recovered) {
                (PendingVerdict::Recoverable, Ok(())) => {}
                (PendingVerdict::Blocked(reason), Err(error)) => {
                    assert_eq!(*reason, error.to_string());
                }
                (verdict, result) => {
                    panic!("classified {verdict:?} but recovery returned {result:?}")
                }
            }
            record.verdict
        };

        assert!(classify_public_transition(&manifest_path, &public).is_none());
        // Manifest still old: recovery restores the old command.
        begin_public_transition(&transition, new.clone(), &roots, &manifest_path).unwrap();
        assert_eq!(predict(&public), PendingVerdict::Recoverable);

        // A foreign command replaced the published link: recovery refuses.
        let manifest = crate::manifest::read(&manifest_path).unwrap();
        let refreshed = by_name(&manifest, std::slice::from_ref(&entry), &roots)
            .unwrap()
            .remove(&entry.name)
            .unwrap();
        begin_public_transition(&refreshed, new.clone(), &roots, &manifest_path).unwrap();
        fs::remove_file(&public).unwrap();
        write_executable(&public, b"foreign");
        let PendingVerdict::Blocked(reason) = predict(&public) else {
            panic!("an unrecognized live command must block");
        };
        assert!(reason.contains("unrecognized live path"), "{reason}");

        // The manifest names neither side: recovery refuses.
        crate::manifest::upsert(
            &manifest_path,
            ManifestEntry::new(&entry.name, crate::method::CARGO, &entry.cmd, ""),
        )
        .unwrap();
        let PendingVerdict::Blocked(reason) = predict(&public) else {
            panic!("an unclassifiable manifest row must block");
        };
        assert!(reason.contains("cannot classify manifest row"), "{reason}");
    }

    #[test]
    #[cfg(unix)]
    fn classify_public_transition_predicts_a_committed_handoff() {
        let (roots, manifest_path, entry, transition, public, source) =
            raw_release_transition("classify-public-committed");
        let new = ManifestEntry::new(
            &entry.name,
            &entry.method,
            &entry.cmd,
            source.to_string_lossy(),
        );
        begin_public_transition(&transition, new.clone(), &roots, &manifest_path).unwrap();
        crate::manifest::upsert(&manifest_path, new).unwrap();

        let record = classify_public_transition(&manifest_path, &public).unwrap();

        assert_eq!(record.verdict, PendingVerdict::Recoverable);
        recover_public_transition(&manifest_path, &public, &roots).unwrap();
        assert_eq!(fs::read_link(&public).unwrap(), source);
    }

    #[test]
    #[cfg(unix)]
    fn classify_pending_predicts_prepared_and_unclassifiable_records() {
        // Prepared: recovery retires it without running anything.
        let (_dir, roots, manifest_path, entry, transition) =
            simple_transition("classify-prepared", crate::method::CARGO);
        let durable =
            begin_durable_transition(&entry, Some(&transition), &roots, &manifest_path, None)
                .unwrap()
                .unwrap();
        let verdicts = classify_pending(
            Some(std::slice::from_ref(&entry)),
            &manifest_path,
            &roots,
            Some(("apt", false)),
        )
        .unwrap();
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].verdict, PendingVerdict::Recoverable);
        recover_pending_transitions(
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &manifest_path,
            &roots,
            Some(("apt", false)),
        )
        .unwrap();
        assert!(!durable.path.exists());

        // The manifest names neither side of the handoff: recovery refuses.
        let fixture = abandoned_handoff("classify-unclassifiable", REPO_ENTRY);
        crate::manifest::upsert(
            &fixture.manifest_path,
            ManifestEntry::new("owner/tool", crate::method::CARGO, "tool", ""),
        )
        .unwrap();
        let PendingVerdict::Blocked(reason) =
            assert_classify_predicts_recovery(&fixture, REPO_ENTRY, "apt")
        else {
            panic!("an unclassifiable manifest row must block");
        };
        assert!(
            reason.contains("cannot classify manifest ownership"),
            "{reason}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn classify_pending_blocks_on_unsafe_staging_files_like_recovery() {
        let fixture = abandoned_handoff("classify-unsafe-staging", REPO_ENTRY);
        let stem = fixture
            .record
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap()
            .to_owned();
        let temp = fixture
            .record
            .with_file_name(format!(".{stem}.json.tmp.1.2"));
        fs::write(&temp, "{}").unwrap();
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o644)).unwrap();

        let verdicts = classify_pending(
            Some(&[parse_entry(REPO_ENTRY, Some("apt"))]),
            &fixture.manifest_path,
            &fixture.roots,
            Some(("apt", false)),
        )
        .unwrap();
        let blocked = verdicts
            .iter()
            .find(|record| record.path == temp)
            .expect("unsafe staging file is reported");
        assert_eq!(blocked.name.as_deref(), Some("owner/tool"));
        let PendingVerdict::Blocked(reason) = &blocked.verdict else {
            panic!("an unsafe staging file must block");
        };
        let error = recover_with(&fixture, REPO_ENTRY).unwrap_err();
        assert_eq!(*reason, error.to_string());
    }

    #[test]
    #[cfg(unix)]
    fn classify_pending_leaves_installs_undetermined_without_entries() {
        // Recovery would refuse this record against the current config, but
        // without a complete entry list that cannot be known.
        let fixture = abandoned_handoff("classify-no-entries", REPO_ENTRY);

        let verdicts = classify_pending(
            None,
            &fixture.manifest_path,
            &fixture.roots,
            Some(("apt", false)),
        )
        .unwrap();

        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].name.as_deref(), Some("owner/tool"));
        assert_eq!(verdicts[0].verdict, PendingVerdict::Undetermined);
    }

    #[test]
    #[cfg(unix)]
    fn health_does_not_judge_pending_installs_without_a_readable_config() {
        // With the config unreadable every record would look "no longer
        // configured", and the fix text would delete a record the next
        // working update retries.
        let fixture = abandoned_handoff("health-config-unreadable", REPO_ENTRY);
        fs::create_dir_all(&fixture.roots.conf_dir).unwrap();
        fs::write(
            fixture.roots.conf_dir.join("10-deps.conf"),
            "owner/tool github:repo tool\n",
        )
        .unwrap();
        symlink(
            fixture.roots.conf_dir.join("missing-overlay.conf"),
            fixture.roots.conf_dir.join("20-overlay.conf"),
        )
        .unwrap();
        let env = RuntimeEnv::new("linux", "test-host").with_package_manager("apt");

        let problems = crate::health::check(&fixture.roots, &env, "apt").problems;

        assert!(
            problems
                .iter()
                .any(|problem| problem.kind == crate::health::ProblemKind::UnreadableState),
            "{problems:?}"
        );
        let record = problems
            .iter()
            .find(|problem| problem.path.as_ref() == Some(&fixture.record))
            .expect("the pending record is still reported");
        assert_eq!(record.kind, crate::health::ProblemKind::RecoveryState);
        assert_eq!(record.package.as_deref(), Some("owner/tool"));
        assert!(record.detail.contains("config"), "{}", record.detail);
        assert!(!record.detail.contains("remove"), "{}", record.detail);
        assert!(fixture.record.exists());
    }

    #[test]
    #[cfg(unix)]
    fn health_reports_the_github_flip_by_its_recovery_outcome() {
        // The watchexec shape: a bare `github` entry whose repo replacement
        // entered `Installing`, after which the resolver cache flipped back.
        let health_rows = |fixture: &AbandonedHandoff| {
            fs::create_dir_all(&fixture.roots.conf_dir).unwrap();
            fs::write(
                fixture.roots.conf_dir.join("deps.conf"),
                "owner/tool github tool\n",
            )
            .unwrap();
            let env = RuntimeEnv::new("linux", "test-host").with_package_manager("apt");
            crate::health::check(&fixture.roots, &env, "apt")
                .problems
                .into_iter()
                .filter(|problem| {
                    matches!(
                        problem.kind,
                        crate::health::ProblemKind::BlockedTransition
                            | crate::health::ProblemKind::RecoveryState
                    )
                })
                .map(|problem| (problem.kind, problem.package, problem.path))
                .collect::<Vec<_>>()
        };
        let cache = |fixture: &AbandonedHandoff, method: &str| {
            let path = fixture.roots.state_dir.join("owner/tool.github.method");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("{method}\ncmd=tool\n")).unwrap();
        };

        // Resolves back to the untouched release: the next update retires it.
        let moot = abandoned_handoff("health-flip-moot", REPO_ENTRY);
        cache(&moot, crate::method::GITHUB_RELEASE);
        assert_eq!(
            health_rows(&moot),
            [(
                crate::health::ProblemKind::RecoveryState,
                Some("owner/tool".to_owned()),
                Some(moot.record.clone())
            )]
        );

        // Same flip, but the old root changed: every update aborts.
        let wedged = abandoned_handoff("health-flip-wedged", REPO_ENTRY);
        cache(&wedged, crate::method::GITHUB_RELEASE);
        fs::write(wedged.root.join("partial"), "written in place\n").unwrap();
        let rows = health_rows(&wedged);
        assert_eq!(
            rows,
            [(
                crate::health::ProblemKind::BlockedTransition,
                Some("owner/tool".to_owned()),
                Some(wedged.record.clone())
            )]
        );
        // Health names the record in its path column, so the detail drops
        // it; recovery's error has no such column and keeps it.
        let env = RuntimeEnv::new("linux", "test-host").with_package_manager("apt");
        let detail = crate::health::check(&wedged.roots, &env, "apt")
            .problems
            .into_iter()
            .find(|problem| problem.kind == crate::health::ProblemKind::BlockedTransition)
            .expect("the wedged record is reported")
            .detail;
        let record = wedged.record.display().to_string();
        assert!(!detail.contains(&record), "{detail}");
        assert!(
            detail.contains(&format!(
                "remove the stale transition record together with {} (if it exists) and retry;",
                wedged.record.with_extension("manifest").display()
            )),
            "{detail}"
        );
        let error = recover_with(&wedged, RELEASE_ENTRY)
            .expect_err("health must agree with recovery")
            .to_string();
        assert!(
            error.contains(&format!(
                "remove the stale transition record at {record} together with {} (if it exists) and retry",
                wedged.record.with_extension("manifest").display()
            )),
            "{error}"
        );

        // Still resolving to the repo target: the next update retries it.
        let retry = abandoned_handoff("health-flip-retry", REPO_ENTRY);
        cache(&retry, "github:repo:no-compatible-release");
        assert_eq!(
            health_rows(&retry),
            [(
                crate::health::ProblemKind::RecoveryState,
                Some("owner/tool".to_owned()),
                Some(retry.record.clone())
            )]
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        crate::test_support::temp_dir(&format!("shdeps-transition-{name}"))
    }
}
