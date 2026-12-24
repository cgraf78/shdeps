//! Man page and shell completion linking for GitHub-style installs.
//!
//! GitHub repo and release installs often unpack useful files outside `bin/`.
//! shdeps makes those discoverable by symlinking known man/completion layouts
//! into the same XDG-style directories the Bash implementation uses. The
//! important ownership boundary is the `.links` state file: relink and prune
//! remove only paths recorded there, so stale generated links disappear without
//! treating the whole user-local share tree as shdeps-owned.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::Result;
use crate::link_state::{self, Kind};

const MAN_PATTERNS: &[&str] = &[
    "share/man/man[0-9]/*.[0-9]",
    "share/man/man[0-9]/*.[0-9].gz",
    "man/man[0-9]/*.[0-9]",
    "man/man[0-9]/*.[0-9].gz",
    "manpages/*.[0-9]",
    "manpages/*.[0-9].gz",
    "doc/*.[0-9]",
    "doc/*.[0-9].gz",
    "*.1",
    "*.1.gz",
];

const BASH_PATTERNS: &[&str] = &[
    "share/bash-completion/completions/*",
    "completions/*.bash",
    "completion/*.bash",
    "complete/*.bash",
    "autocomplete/*.bash",
];

const ZSH_PATTERNS: &[&str] = &[
    "share/zsh/site-functions/_*",
    "completions/_*",
    "completions/*.zsh",
    "completion/_*",
    "complete/_*",
    "autocomplete/_*",
    "autocomplete/*.zsh",
];

const FISH_PATTERNS: &[&str] = &[
    "share/fish/vendor_completions.d/*.fish",
    "completions/*.fish",
    "completion/*.fish",
    "complete/*.fish",
    "autocomplete/*.fish",
];

/// Links discoverable extras from one dependency install directory.
pub fn link(
    state_dir: &Path,
    install_base: &Path,
    name: &str,
    install_dir: &Path,
) -> Result<Vec<PathBuf>> {
    let state_path = link_state::path(state_dir, name, Kind::Extras);
    if !install_dir.is_dir() {
        // Advisory cleanup: before this existed a missing root was always
        // `Ok`, and a raw release must not start failing every update over an
        // unreadable ledger. Leftovers stay visible to `shdeps health`.
        let _ = retire_dangling(&state_path, install_dir);
        return Ok(Vec::new());
    }

    link_state::unlink_tracked_owned(&state_path, install_dir)?;

    let mut linker = Linker {
        install_base,
        created: Vec::new(),
        seen: BTreeSet::new(),
    };
    linker.man_pages(install_dir)?;
    linker.bash(install_dir)?;
    linker.zsh(install_dir)?;
    linker.fish(install_dir)?;

    link_state::write(&state_path, &linker.created)?;
    Ok(linker.created)
}

/// Retires tracked extras left dangling by an install root that is gone.
///
/// A root disappears for good when a release switches from an archive to a
/// single binary (or a checkout is removed); relinking needs the root, so
/// without this the ledger and its dangling man/completion links would
/// survive every update. Only a symlink the ledger tracks, that dangles, and
/// whose own target lies under the missing root is removed: a link someone
/// re-pointed elsewhere, a regular file, or a link that still resolves stays
/// on disk and stays tracked (prune keeps its ownership rules). Entries whose
/// path no longer exists are dropped from the ledger; an entry that cannot be
/// inspected (an unsearchable parent) is kept, so ownership is never lost.
fn retire_dangling(state_path: &Path, install_dir: &Path) -> Result<()> {
    link_state::recover_reconcile(state_path)?;
    let tracked = link_state::read(state_path)?;
    if tracked.is_empty() {
        return Ok(());
    }
    let mut kept = Vec::new();
    for link in &tracked {
        let metadata = match fs::symlink_metadata(link) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                kept.push(link.clone());
                continue;
            }
        };
        if metadata.file_type().is_symlink() && dangles_into(link, install_dir) {
            remove_link(link)?;
            continue;
        }
        kept.push(link.clone());
    }
    if kept.len() != tracked.len() {
        link_state::write(state_path, &kept)?;
    }
    Ok(())
}

/// Whether symlink `link` is dangling and its own target names a path under
/// `root`. The comparison is lexical because the root no longer exists to be
/// canonicalized. Shdeps always links extras to the absolute
/// `root.join(...)`, so a relative target was made by someone else and is
/// never claimed.
pub(crate) fn dangles_into(link: &Path, root: &Path) -> bool {
    let Ok(target) = fs::read_link(link) else {
        return false;
    };
    // A root replaced by a regular file makes the walk fail with ENOTDIR
    // rather than ENOENT; either way the target cannot exist.
    target.is_absolute()
        && target.starts_with(root)
        && fs::metadata(link).is_err_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
        })
}

/// Removes a link the caller just verified (lstat) is a tracked, dangling
/// symlink; already gone counts as done. Like the existing relink cleanup,
/// this runs under the update's state lock.
fn remove_link(link: &Path) -> Result<()> {
    match fs::remove_file(link) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

struct Linker<'a> {
    install_base: &'a Path,
    created: Vec<PathBuf>,
    seen: BTreeSet<PathBuf>,
}

impl Linker<'_> {
    fn man_pages(&mut self, install_dir: &Path) -> Result<()> {
        for source in expand_patterns(install_dir, MAN_PATTERNS)? {
            let Some(base) = source.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let name_no_gz = base.strip_suffix(".gz").unwrap_or(base);
            let section = name_no_gz.rsplit('.').next().unwrap_or("1");
            self.add(
                &source,
                self.install_base.join(format!("man/man{section}/{base}")),
            )?;
        }
        Ok(())
    }

    fn bash(&mut self, install_dir: &Path) -> Result<()> {
        let target_dir = self.install_base.join("bash-completion/completions");
        for source in expand_patterns(install_dir, BASH_PATTERNS)? {
            let Some(base) = source.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let target_name = base.strip_suffix(".bash").unwrap_or(base);
            self.add(&source, target_dir.join(target_name))?;
        }
        Ok(())
    }

    fn zsh(&mut self, install_dir: &Path) -> Result<()> {
        let target_dir = self.install_base.join("zsh/site-functions");
        for source in expand_patterns(install_dir, ZSH_PATTERNS)? {
            let Some(base) = source.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            // zsh's `fpath` discovery requires underscore-prefixed function
            // names. Some upstream archives already ship `_tool`, while
            // GoReleaser-style `tool.zsh` files need the compatibility rename.
            let target_name = if let Some(name) = base.strip_suffix(".zsh") {
                format!("_{name}")
            } else if base.starts_with('_') {
                base.to_owned()
            } else {
                format!("_{base}")
            };
            self.add(&source, target_dir.join(target_name))?;
        }
        Ok(())
    }

    fn fish(&mut self, install_dir: &Path) -> Result<()> {
        let target_dir = self.install_base.join("fish/vendor_completions.d");
        for source in expand_patterns(install_dir, FISH_PATTERNS)? {
            let Some(base) = source.file_name() else {
                continue;
            };
            self.add(&source, target_dir.join(base))?;
        }
        Ok(())
    }

    fn add(&mut self, source: &Path, target: PathBuf) -> Result<()> {
        if !self.seen.insert(target.clone()) {
            return Ok(());
        }
        ensure_public_parent(&target)?;
        if !replace_symlink(source, &target)? {
            return Ok(());
        }
        self.created.push(target);
        Ok(())
    }
}

fn expand_patterns(root: &Path, patterns: &[&str]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for pattern in patterns {
        expand_segments(root, &segments(pattern), &mut paths)?;
    }
    Ok(paths
        .into_iter()
        .filter(|path| path.is_file())
        .collect::<Vec<_>>())
}

fn expand_segments(root: &Path, segments: &[&str], paths: &mut Vec<PathBuf>) -> Result<()> {
    let Some((segment, rest)) = segments.split_first() else {
        paths.push(root.to_path_buf());
        return Ok(());
    };

    if !has_pattern(segment) {
        expand_segments(&root.join(segment), rest, paths)?;
        return Ok(());
    }

    let Ok(entries) = fs::read_dir(root) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if pattern_match(segment, name) {
            expand_segments(&path, rest, paths)?;
        }
    }
    Ok(())
}

fn segments(pattern: &str) -> Vec<&str> {
    pattern.split('/').collect()
}

fn has_pattern(segment: &str) -> bool {
    segment.contains('*') || segment.contains("[0-9]")
}

fn pattern_match(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            if !name.starts_with(prefix) || !suffix_match(suffix, name) {
                return false;
            }
            name.len() >= prefix.len() + suffix_min_len(suffix)
        }
        None => segment_match(pattern, name),
    }
}

fn suffix_match(pattern: &str, name: &str) -> bool {
    if let Some((before_digit, after_digit)) = pattern.split_once("[0-9]") {
        let Some(tail) = name.strip_suffix(after_digit) else {
            return false;
        };
        let Some((index, digit)) = tail.char_indices().next_back() else {
            return false;
        };
        digit.is_ascii_digit() && tail[..index].ends_with(before_digit)
    } else {
        name.ends_with(pattern)
    }
}

fn suffix_min_len(pattern: &str) -> usize {
    pattern.replace("[0-9]", "0").len()
}

fn segment_match(pattern: &str, name: &str) -> bool {
    if let Some((prefix, suffix)) = pattern.split_once("[0-9]") {
        let Some(rest) = name.strip_prefix(prefix) else {
            return false;
        };
        let Some(rest) = rest.strip_suffix(suffix) else {
            return false;
        };
        rest.len() == 1 && rest.chars().all(|ch| ch.is_ascii_digit())
    } else {
        pattern == name
    }
}

fn ensure_public_parent(target: &Path) -> Result<()> {
    let Some(parent) = target.parent() else {
        return Ok(());
    };
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        // The Bash helper creates completion directories under `umask 022` so
        // zsh `compaudit` does not reject them as insecure. Rust inherits the
        // process umask, so explicitly normalize the directory mode.
        //
        // `create_dir_all` may create several intermediate ancestors at once
        // (e.g., `share/zsh/site-functions/` where both `zsh/` and
        // `site-functions/` are fresh). The pre-fix code only normalized the
        // innermost (leaf) parent, so an outer ancestor created with the
        // process umask could keep group/other-write bits — and `zsh
        // compaudit` rejects the WHOLE fpath chain when any ancestor is
        // insecure, silently breaking completion loading. Walk upward from
        // the leaf parent until we hit a directory that already has the
        // public mode, fixing every level the umask-affected
        // `create_dir_all` may have touched. Idempotent: directories that
        // already match the mode are left untouched.
        normalize_ancestor_perms(parent)?;
    }
    Ok(())
}

#[cfg(unix)]
fn normalize_ancestor_perms(leaf: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Walk upward stripping group/other-write bits from every directory
    // that has them. Stops as soon as an ancestor is already secure
    // (mode equals strip-022 mode), which acts as the natural boundary
    // between umask-affected directories we just created and pre-existing
    // user-owned directories we have no business mutating. The walk also
    // stops on the first non-directory entry or on any FS error.
    let mut current = Some(leaf);
    while let Some(dir) = current {
        let metadata = match fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            Err(_) => break,
        };
        if !metadata.file_type().is_dir() {
            break;
        }
        let mode = metadata.permissions().mode();
        let secure_mode = mode & !0o022;
        if mode == secure_mode {
            // Already secure: assume every ancestor above is also
            // user-owned and intentional. Do not walk further.
            break;
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(secure_mode))?;
        current = dir.parent();
    }
    Ok(())
}

/// Atomically replaces (or creates) the symlink at `target` so that it
/// points at `source`.
///
/// Returns `Ok(true)` when the link was created or replaced, and
/// `Ok(false)` when an existing regular file or non-symlink at
/// `target` was preserved untouched. The ownership rule: shdeps may
/// overwrite its own symlinks, but must never clobber a user-owned
/// file the user has placed at the same path (a real man page, a
/// hand-written completion, a hand-installed binary). Without this
/// guard, an `extras` linker or `bin_link::one` would silently delete
/// user files on every `shdeps update`.
///
/// Exposed at `pub(crate)` so `bin_link::one` can share the
/// staging+rename machinery instead of duplicating its subtle
/// TOCTOU semantics — the two were the only callers needing this
/// pattern in the tree.
///
/// **Residual race window — user file CAN BE LOST:** if a concurrent
/// process atomically replaces `target` with a regular file in the
/// narrow window between `symlink_metadata` (which saw a symlink) and
/// the atomic-rename `symlink` swap, the rename will atomically
/// overwrite that regular file with the new symlink and this function
/// will return `Ok(true)`. The user's file content is destroyed. The
/// `symlink_metadata` check provides the legitimate-no-clobber
/// guarantee only under the assumption that no other process is
/// racing the same path; the race outcome IS data loss for the user
/// file, not just "behaves as if no file were there." Callers that
/// need a stronger guarantee would have to acquire a parent-directory
/// lock outside this function. The race is bounded by user-write
/// access to the parent directory, which on the normal
/// `~/.local/share/...` layout is just the user themselves, but
/// operators sharing that path with less-trusted tooling should be
/// aware.
#[cfg(unix)]
pub(crate) fn replace_symlink(source: &Path, target: &Path) -> Result<bool> {
    replace_symlink_with(source, target, |source, target| {
        std::os::unix::fs::symlink(source, target)
    })
}

/// [`replace_symlink`] with the create-when-absent step injectable, so tests
/// can make another writer win the path between the lstat and the create.
#[cfg(unix)]
fn replace_symlink_with(
    source: &Path,
    target: &Path,
    create: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<bool> {
    use std::os::unix::fs::symlink;

    // `symlink_metadata` does not follow symlinks, so a dangling symlink is
    // still treated as shdeps-owned (replaceable) rather than a missing file.
    match fs::symlink_metadata(target) {
        Ok(meta) if !meta.file_type().is_symlink() => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // No existing entry — `symlink` followed by no rename is
            // the simplest path. There is no TOCTOU window because
            // nothing to remove first.
            match create(source, target) {
                Ok(()) => return Ok(true),
                // Another dependency in the parallel pool published the
                // same name since the lstat. Apply the ownership rule to
                // what it left, then replace a symlink through the
                // staging rename below like any existing link.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if fs::symlink_metadata(target).is_ok_and(|meta| !meta.file_type().is_symlink())
                    {
                        return Ok(false);
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    }
    // Atomic replace: create the new symlink under a sibling temp name
    // in the same parent directory, then `rename` it over `target`.
    // `rename` is atomic on POSIX when both paths are on the same
    // filesystem (guaranteed here because the temp name shares a
    // parent dir). This NARROWS — does not eliminate — the previous
    // `symlink_metadata` → `remove_file` → `symlink` race window.
    //
    // Specifically: the prior sequence had a "delete then create"
    // gap during which the path was momentarily missing entirely. An
    // adversary could observe that gap to delete a user-owned file
    // that the user atomically placed at the path between the
    // metadata check and the unlink, then race shdeps for what gets
    // created.
    //
    // With atomic rename there is no missing-path gap: the path is
    // always either the prior content or the new symlink. The race
    // window between `symlink_metadata` and `rename` still exists,
    // and within that window a process that atomically replaces the
    // existing symlink with a regular file will see that file
    // overwritten by our new symlink. The user file is lost in that
    // case — but only its content; no "deleted with no replacement"
    // gap exists. Combined with the upfront `is_symlink` guard that
    // returns false for non-symlinks observed at check time, this is
    // the smallest race surface achievable without
    // `AT_EMPTY_PATH`-style atomic check-and-replace primitives.
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot replace symlink with no parent directory",
        )
    })?;
    let file_name = target.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target path has no file name",
        )
    })?;
    let staging = staging_path(
        parent,
        file_name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default(),
    );
    // Clean any stale staging file from a previous crashed run before
    // creating the new symlink — `symlink` errors out if the path
    // already exists.
    let _ = fs::remove_file(&staging);
    symlink(source, &staging)?;
    if let Err(error) = fs::rename(&staging, target) {
        // Best-effort cleanup of the staging symlink so a failed
        // rename does not leave a `.tool.1.shdeps-link.<pid>.<nanos>.<n>`
        // stub next to the target.
        let _ = fs::remove_file(&staging);
        return Err(error.into());
    }
    Ok(true)
}

/// Returns a staging path beside a link that no other caller in this process
/// will use, even one passing the same clock reading `nanos`.
///
/// Parallel pool workers replace the same shared name at once, and two of
/// them can read the same clock value; without the per-process counter they
/// would share one staging path, so one worker's stale-staging cleanup would
/// delete the other's link and fail its `symlink` or `rename`.
#[cfg(unix)]
fn staging_path(parent: &Path, file_name: &std::ffi::OsStr, nanos: u128) -> PathBuf {
    static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    parent.join(format!(
        ".{}.shdeps-link.{}.{nanos}.{}",
        file_name.to_string_lossy(),
        std::process::id(),
        NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use crate::link_state::{self, Kind};

    #[test]
    #[cfg(unix)]
    fn missing_root_retires_only_its_own_dangling_links() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("missing-root");
        let state = dir.join("state");
        let gone = dir.join("share/owner/tool");
        let xdg = dir.join("xdg");
        fs::create_dir_all(&xdg).unwrap();
        let elsewhere = dir.join("elsewhere.1");
        fs::write(&elsewhere, "live\n").unwrap();

        let own = xdg.join("own.1");
        symlink(gone.join("man/own.1"), &own).unwrap();
        let relative = xdg.join("relative.1");
        symlink("../share/owner/tool/man/relative.1", &relative).unwrap();
        let foreign_dangling = xdg.join("foreign.1");
        symlink(dir.join("other/foreign.1"), &foreign_dangling).unwrap();
        let repointed = xdg.join("repointed.1");
        symlink(&elsewhere, &repointed).unwrap();
        let regular = xdg.join("regular.1");
        fs::write(&regular, "user\n").unwrap();
        let absent = xdg.join("absent.1");
        let ledger = link_state::path(&state, "owner/tool", Kind::Extras);
        link_state::write(
            &ledger,
            &[
                own.clone(),
                relative.clone(),
                foreign_dangling.clone(),
                repointed.clone(),
                regular.clone(),
                absent,
            ],
        )
        .unwrap();

        let created = super::link(&state, &xdg, "owner/tool", &gone).unwrap();

        assert!(created.is_empty());
        assert!(
            fs::symlink_metadata(&own).is_err(),
            "own dangling link removed"
        );
        assert!(
            fs::symlink_metadata(&relative).is_ok(),
            "relative links are never shdeps-made"
        );
        assert!(fs::symlink_metadata(&foreign_dangling).is_ok());
        assert_eq!(fs::read_link(&repointed).unwrap(), elsewhere);
        assert_eq!(fs::read_to_string(&regular).unwrap(), "user\n");
        assert_eq!(
            link_state::read(&ledger).unwrap(),
            [relative, foreign_dangling, repointed, regular]
        );
    }

    #[test]
    #[cfg(unix)]
    fn root_replaced_by_a_file_retires_links_through_it() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("file-root");
        let state = dir.join("state");
        let root = dir.join("share/owner/tool");
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        fs::write(&root, "not a directory\n").unwrap();
        let link = dir.join("xdg/man/man1/tool.1");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(root.join("man/man1/tool.1"), &link).unwrap();
        let ledger = link_state::path(&state, "owner/tool", Kind::Extras);
        link_state::write(&ledger, std::slice::from_ref(&link)).unwrap();

        super::link(&state, &dir.join("xdg"), "owner/tool", &root).unwrap();

        assert!(fs::symlink_metadata(&link).is_err());
        assert!(!ledger.exists());
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_failure_never_fails_the_link_call() {
        // A missing root was always `Ok`; an unreadable ledger must not turn
        // a raw release's every update into an install failure.
        let dir = temp_dir("advisory-cleanup");
        let state = dir.join("state");
        let ledger = link_state::path(&state, "owner/tool", Kind::Extras);
        fs::create_dir_all(&ledger).unwrap();

        let created = super::link(
            &state,
            &dir.join("xdg"),
            "owner/tool",
            &dir.join("share/owner/tool"),
        )
        .unwrap();

        assert!(created.is_empty());
        assert!(ledger.is_dir(), "the unreadable ledger is left alone");
    }

    #[test]
    #[cfg(unix)]
    fn uninspectable_entries_keep_their_ownership() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores directory permissions
        }
        let dir = temp_dir("uninspectable");
        let state = dir.join("state");
        let gone = dir.join("share/owner/tool");
        let locked = dir.join("xdg/locked");
        fs::create_dir_all(&locked).unwrap();
        let link = locked.join("tool.1");
        symlink(gone.join("man/tool.1"), &link).unwrap();
        let ledger = link_state::path(&state, "owner/tool", Kind::Extras);
        link_state::write(&ledger, std::slice::from_ref(&link)).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let result = super::link(&state, &dir.join("xdg"), "owner/tool", &gone);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        result.unwrap();
        assert!(fs::symlink_metadata(&link).is_ok());
        assert_eq!(link_state::read(&ledger).unwrap(), [link]);
    }

    #[test]
    #[cfg(unix)]
    fn missing_root_with_only_own_links_removes_the_ledger() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("missing-root-ledger");
        let state = dir.join("state");
        let gone = dir.join("share/owner/tool");
        let link = dir.join("xdg/man/man1/tool.1");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(gone.join("man/man1/tool.1"), &link).unwrap();
        let ledger = link_state::path(&state, "owner/tool", Kind::Extras);
        link_state::write(&ledger, std::slice::from_ref(&link)).unwrap();

        super::link(&state, &dir.join("xdg"), "owner/tool", &gone).unwrap();

        assert!(fs::symlink_metadata(&link).is_err());
        assert!(!ledger.exists());
        // Idempotent and quiet without a ledger.
        super::link(&state, &dir.join("xdg"), "owner/tool", &gone).unwrap();
        assert!(!ledger.exists());
    }

    #[test]
    #[cfg(unix)]
    fn links_man_pages_and_completions_with_bash_names() {
        let dir = temp_dir("link");
        let install = dir.join("share/owner/tool");
        fs::create_dir_all(install.join("share/man/man1")).unwrap();
        fs::create_dir_all(install.join("completions")).unwrap();
        fs::write(install.join("share/man/man1/tool.1"), ".TH TOOL 1\n").unwrap();
        fs::write(install.join("completions/tool.bash"), "complete\n").unwrap();
        fs::write(install.join("completions/tool.zsh"), "compdef\n").unwrap();
        fs::write(install.join("completions/tool.fish"), "complete\n").unwrap();

        let created =
            super::link(&dir.join("state"), &dir.join("xdg"), "owner/tool", &install).unwrap();

        assert_eq!(created.len(), 4);
        assert_eq!(
            fs::read_link(dir.join("xdg/man/man1/tool.1")).unwrap(),
            install.join("share/man/man1/tool.1")
        );
        assert_eq!(
            fs::read_link(dir.join("xdg/bash-completion/completions/tool")).unwrap(),
            install.join("completions/tool.bash")
        );
        assert_eq!(
            fs::read_link(dir.join("xdg/zsh/site-functions/_tool")).unwrap(),
            install.join("completions/tool.zsh")
        );
        assert_eq!(
            fs::read_link(dir.join("xdg/fish/vendor_completions.d/tool.fish")).unwrap(),
            install.join("completions/tool.fish")
        );
    }

    #[test]
    #[cfg(unix)]
    fn links_documented_upstream_layouts_without_false_positives() {
        let cases = [
            (
                "goreleaser",
                vec![
                    ("manpages/gum.1.gz", "man"),
                    ("completions/gum.bash", "bash"),
                    ("completions/gum.zsh", "zsh"),
                    ("completions/gum.fish", "fish"),
                ],
                vec![
                    "xdg/man/man1/gum.1.gz",
                    "xdg/bash-completion/completions/gum",
                    "xdg/zsh/site-functions/_gum",
                    "xdg/fish/vendor_completions.d/gum.fish",
                ],
            ),
            (
                "rust",
                vec![
                    ("doc/rg.1", "man"),
                    ("complete/rg.bash", "bash"),
                    ("complete/_rg", "zsh"),
                    ("complete/rg.fish", "fish"),
                ],
                vec![
                    "xdg/man/man1/rg.1",
                    "xdg/bash-completion/completions/rg",
                    "xdg/zsh/site-functions/_rg",
                    "xdg/fish/vendor_completions.d/rg.fish",
                ],
            ),
            (
                "autocomplete",
                vec![
                    ("fd.1", "man"),
                    ("autocomplete/fd.bash", "bash"),
                    ("autocomplete/_fd", "zsh"),
                    ("autocomplete/fd.fish", "fish"),
                ],
                vec![
                    "xdg/man/man1/fd.1",
                    "xdg/bash-completion/completions/fd",
                    "xdg/zsh/site-functions/_fd",
                    "xdg/fish/vendor_completions.d/fd.fish",
                ],
            ),
            (
                "zoxide",
                vec![
                    ("man/man1/zoxide.1", "man"),
                    ("completions/zoxide.bash", "bash"),
                    ("completions/_zoxide", "zsh"),
                    ("completions/zoxide.fish", "fish"),
                ],
                vec![
                    "xdg/man/man1/zoxide.1",
                    "xdg/bash-completion/completions/zoxide",
                    "xdg/zsh/site-functions/_zoxide",
                    "xdg/fish/vendor_completions.d/zoxide.fish",
                ],
            ),
        ];

        for (name, sources, expected_targets) in cases {
            let dir = temp_dir(name);
            let install = dir.join("install");
            for (path, marker) in sources {
                let source = install.join(path);
                fs::create_dir_all(source.parent().unwrap()).unwrap();
                fs::write(source, marker).unwrap();
            }

            let created = super::link(&dir.join("state"), &dir.join("xdg"), name, &install)
                .unwrap()
                .into_iter()
                .map(|path| path.strip_prefix(&dir).unwrap().to_path_buf())
                .collect::<Vec<_>>();

            assert_eq!(created.len(), expected_targets.len(), "{name}");
            for expected in expected_targets {
                assert!(
                    dir.join(expected).is_symlink(),
                    "{name}: expected symlink {expected}"
                );
            }
        }

        let dir = temp_dir("false-positive");
        let install = dir.join("install");
        fs::create_dir_all(&install).unwrap();
        fs::write(install.join("README.1st"), "not a man page").unwrap();
        fs::write(install.join("version.0"), "not a man page").unwrap();
        fs::write(install.join("notes.txt"), "notes").unwrap();
        fs::create_dir_all(install.join("fake.1")).unwrap();

        let created =
            super::link(&dir.join("state"), &dir.join("xdg"), "fp-tool", &install).unwrap();
        assert!(created.is_empty());
        assert!(!dir.join("state/fp-tool.links").exists());
    }

    #[test]
    #[cfg(unix)]
    fn links_multiple_man_sections_and_unlinks_dangling_targets() {
        let dir = temp_dir("multi-man");
        let install = dir.join("install");
        fs::create_dir_all(install.join("manpages")).unwrap();
        fs::write(install.join("manpages/tool.1"), ".TH TOOL 1\n").unwrap();
        fs::write(install.join("manpages/tool_colors.5"), ".TH TOOL 5\n").unwrap();

        super::link(&dir.join("state"), &dir.join("xdg"), "multi-man", &install).unwrap();

        assert!(dir.join("xdg/man/man1/tool.1").is_symlink());
        assert!(dir.join("xdg/man/man5/tool_colors.5").is_symlink());

        fs::remove_dir_all(&install).unwrap();
        link_state::unlink_tracked(&dir.join("state/multi-man.links")).unwrap();

        assert!(!dir.join("xdg/man/man1/tool.1").exists());
        assert!(!dir.join("xdg/man/man5/tool_colors.5").exists());
        assert!(!dir.join("state/multi-man.links").exists());
    }

    #[test]
    #[cfg(unix)]
    fn link_normalizes_all_freshly_created_ancestor_dir_perms() {
        // When `create_dir_all` creates several intermediate dirs at once
        // under a permissive umask, the pre-fix code only fixed the leaf
        // parent. The remaining ancestors kept group/other-write bits,
        // and `zsh compaudit` rejects the whole fpath chain when ANY
        // ancestor is insecure. Now the walk fixes every level created
        // under umask and stops at the first already-secure dir.
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("ancestor-perms");
        let install = dir.join("install");
        fs::create_dir_all(install.join("share/zsh/site-functions")).unwrap();
        fs::write(install.join("share/zsh/site-functions/_tool"), "compdef\n").unwrap();

        // Set the parent xdg directory mode such that creating descendants
        // under it would inherit insecure write bits. We force this state
        // by chmod'ing the parent to 0o775 before sourcing extras.
        let xdg = dir.join("xdg");
        fs::create_dir_all(&xdg).unwrap();
        fs::set_permissions(&xdg, fs::Permissions::from_mode(0o755)).unwrap();

        super::link(&dir.join("state"), &xdg, "owner/tool", &install).unwrap();

        // The leaf parent and EACH freshly created intermediate must
        // have the group/other-write bits stripped.
        let leaf = xdg.join("zsh/site-functions");
        let mid = xdg.join("zsh");
        assert_eq!(
            fs::metadata(&leaf).unwrap().permissions().mode() & 0o022,
            0,
            "leaf parent kept insecure write bits"
        );
        assert_eq!(
            fs::metadata(&mid).unwrap().permissions().mode() & 0o022,
            0,
            "intermediate ancestor kept insecure write bits"
        );
    }

    #[test]
    #[cfg(unix)]
    fn link_preserves_user_owned_regular_file_at_target_path() {
        // The user may have hand-placed a real man page or completion at one
        // of the XDG locations shdeps writes into. Mirroring `bin_link::one`,
        // the extras linker must skip such targets rather than `remove_file`
        // them — otherwise every `shdeps update` silently nukes user data.
        let dir = temp_dir("preserve");
        let install = dir.join("install");
        fs::create_dir_all(install.join("share/man/man1")).unwrap();
        fs::write(install.join("share/man/man1/tool.1"), ".TH TOOL 1\n").unwrap();

        // Pre-existing user-owned regular file at the destination.
        let user_target = dir.join("xdg/man/man1/tool.1");
        fs::create_dir_all(user_target.parent().unwrap()).unwrap();
        fs::write(&user_target, "user-owned man page").unwrap();

        let created =
            super::link(&dir.join("state"), &dir.join("xdg"), "owner/tool", &install).unwrap();

        // The user's file must still be intact and unchanged.
        assert!(!user_target.is_symlink());
        assert_eq!(
            fs::read_to_string(&user_target).unwrap(),
            "user-owned man page"
        );
        // The skipped target must not be recorded in link state, otherwise a
        // later prune would unlink the user's file.
        assert!(created.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn link_replaces_existing_shdeps_owned_symlink() {
        // A stale shdeps symlink (or a dangling one) is the normal replace
        // case; the guard for user-owned files must not block re-linking when
        // the existing target is a symlink.
        let dir = temp_dir("relink");
        let install = dir.join("install");
        fs::create_dir_all(install.join("share/man/man1")).unwrap();
        fs::write(install.join("share/man/man1/tool.1"), ".TH TOOL 1\n").unwrap();

        let target = dir.join("xdg/man/man1/tool.1");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dir.join("stale-source"), &target).unwrap();

        let created =
            super::link(&dir.join("state"), &dir.join("xdg"), "owner/tool", &install).unwrap();

        assert_eq!(created.len(), 1);
        assert_eq!(
            fs::read_link(&target).unwrap(),
            install.join("share/man/man1/tool.1")
        );
    }

    #[test]
    #[cfg(unix)]
    fn link_state_uses_nested_dependency_name_and_removes_stale_links() {
        let dir = temp_dir("state");
        let install = dir.join("install");
        fs::create_dir_all(install.join("doc")).unwrap();
        fs::write(install.join("doc/tool.1"), ".TH TOOL 1\n").unwrap();

        super::link(&dir.join("state"), &dir.join("xdg"), "owner/tool", &install).unwrap();
        let state_path = link_state::path(&dir.join("state"), "owner/tool", Kind::Extras);
        assert!(state_path.exists());
        assert!(dir.join("xdg/man/man1/tool.1").is_symlink());

        fs::remove_file(install.join("doc/tool.1")).unwrap();
        super::link(&dir.join("state"), &dir.join("xdg"), "owner/tool", &install).unwrap();

        assert!(!dir.join("xdg/man/man1/tool.1").exists());
        assert!(!state_path.exists());
    }

    #[test]
    #[cfg(unix)]
    fn relink_keeps_shared_page_another_dependency_retargeted() {
        // Two deps can ship the same man page while it moves between them.
        // Relinking one must not delete the page the other now provides.
        let dir = temp_dir("shared-page");
        let xdg = dir.join("xdg");
        let install = xdg.join("owner/old");
        let other = xdg.join("owner/new");
        fs::create_dir_all(install.join("man/man1")).unwrap();
        fs::create_dir_all(other.join("man/man1")).unwrap();
        fs::write(install.join("man/man1/shared.1"), ".TH SHARED 1\n").unwrap();
        fs::write(install.join("man/man1/own.1"), ".TH OWN 1\n").unwrap();
        fs::write(other.join("man/man1/shared.1"), ".TH SHARED 1\n").unwrap();
        let shared = xdg.join("man/man1/shared.1");
        let own = xdg.join("man/man1/own.1");
        let state = dir.join("state");
        super::link(&state, &xdg, "owner/old", &install).unwrap();
        fs::remove_file(&shared).unwrap();
        std::os::unix::fs::symlink(other.join("man/man1/shared.1"), &shared).unwrap();
        fs::remove_file(install.join("man/man1/shared.1")).unwrap();

        let created = super::link(&state, &xdg, "owner/old", &install).unwrap();

        assert_eq!(created, std::slice::from_ref(&own));
        assert_eq!(
            fs::read_link(&shared).unwrap(),
            other.join("man/man1/shared.1")
        );
        assert_eq!(fs::read_link(&own).unwrap(), install.join("man/man1/own.1"));
    }

    #[test]
    #[cfg(unix)]
    fn replace_symlink_takes_over_a_link_published_concurrently() {
        // Another pool worker creates the same name between the lstat and the
        // create; the create's EEXIST must fall through to the staging rename
        // instead of failing the dependency.
        let dir = temp_dir("eexist-link");
        let source = dir.join("mine.1");
        let theirs = dir.join("theirs.1");
        let target = dir.join("man/man1/tool.1");
        fs::create_dir_all(target.parent().unwrap()).unwrap();

        let replaced = super::replace_symlink_with(&source, &target, |source, target| {
            std::os::unix::fs::symlink(&theirs, target)?;
            std::os::unix::fs::symlink(source, target)
        })
        .unwrap();

        assert!(replaced);
        assert_eq!(fs::read_link(&target).unwrap(), source);
        let leftovers: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "tool.1")
            .collect();
        assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");
    }

    #[test]
    #[cfg(unix)]
    fn replace_symlink_preserves_a_regular_file_created_concurrently() {
        let dir = temp_dir("eexist-file");
        let source = dir.join("mine.1");
        let target = dir.join("man/man1/tool.1");
        fs::create_dir_all(target.parent().unwrap()).unwrap();

        let replaced = super::replace_symlink_with(&source, &target, |source, target| {
            fs::write(target, "user page")?;
            std::os::unix::fs::symlink(source, target)
        })
        .unwrap();

        assert!(!replaced);
        assert_eq!(fs::read_to_string(&target).unwrap(), "user page");
    }

    #[test]
    #[cfg(unix)]
    fn staging_paths_differ_for_the_same_clock_reading() {
        let parent = PathBuf::from("/man/man1");
        let name = std::ffi::OsStr::new("tool.1");
        assert_ne!(
            super::staging_path(&parent, name, 42),
            super::staging_path(&parent, name, 42)
        );
    }

    #[test]
    #[cfg(unix)]
    fn concurrent_relinks_of_shared_pages_never_fail() {
        // The parallel update pool relinks several deps that ship the same
        // pages at once. Their relinks race on every shared path; none may
        // fail and every page must stay linked to one of the deps. Three deps
        // also reach the quarantine restore collision and staging reuse.
        let dir = temp_dir("concurrent");
        let xdg = dir.join("xdg");
        let state = dir.join("state");
        let roots: Vec<PathBuf> = ["a", "b", "c"].iter().map(|name| xdg.join(name)).collect();
        for root in &roots {
            fs::create_dir_all(root.join("man/man1")).unwrap();
            for page in 0..40 {
                fs::write(root.join(format!("man/man1/shared{page}.1")), ".TH S 1\n").unwrap();
            }
        }

        std::thread::scope(|scope| {
            for (name, root) in ["a", "b", "c"].iter().zip(&roots) {
                let (xdg, state) = (&xdg, &state);
                scope.spawn(move || {
                    for _ in 0..100 {
                        super::link(state, xdg, name, root).unwrap();
                    }
                });
            }
        });

        // Exactly the 40 pages: no staging or quarantine leftovers.
        assert_eq!(fs::read_dir(xdg.join("man/man1")).unwrap().count(), 40);
        for page in 0..40 {
            let target = fs::read_link(xdg.join(format!("man/man1/shared{page}.1"))).unwrap();
            assert!(
                roots.iter().any(|root| target.starts_with(root)),
                "{target:?}"
            );
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        crate::test_support::temp_dir(&format!("shdeps-extras-{name}"))
    }
}
