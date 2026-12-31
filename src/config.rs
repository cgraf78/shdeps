//! Config parsing and dependency identity rules.
//!
//! This module owns the grammar for `*.conf` lines and the canonical
//! dependency name used by manifests, state paths, hooks, and install roots.
//! Keeping those rules here avoids subtle drift where one caller strips
//! `.git`, another uses the raw config spelling, and cleanup logic later looks
//! in the wrong path.

use std::fmt;
use std::fs;
use std::io::{self, Read as _};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::Result;
use crate::method;
use crate::platform::{self, RuntimeEnv};

const MAX_CONFIG_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Parsed dependency entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Canonical dependency name and manifest key.
    pub name: String,
    /// Install method, such as `pkg` or `github:release`.
    pub method: String,
    /// Command name used for command lookup and public bin links.
    pub cmd: String,
    /// Whether `cmd` was supplied explicitly by config rather than defaulted
    /// from the dependency's short name.
    pub cmd_explicit: bool,
    /// Package-manager override list for `pkg` dependencies.
    pub aliases: String,
    /// Combined legacy or plural-key filter string.
    pub filter: String,
}

/// Canonicalizes a dependency name for the install method.
#[must_use]
pub fn canonical_name(name: &str, method: &str) -> String {
    if method::canonicalizes_github_name(method) {
        name.strip_suffix(".git")
            .filter(|_| name.contains('/'))
            .unwrap_or(name)
            .to_owned()
    } else {
        name.to_owned()
    }
}

/// Returns the short dependency name after the final `/`.
#[must_use]
pub fn short_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// Resolves a package-manager-qualified override list for a concrete runtime.
///
/// This serves both package aliases and command names such as `apt:batcat`.
/// A missing or non-matching package manager returns the default value
/// unchanged; the `NONE` sentinel is intentionally just another resolved value
/// because higher-level package logic owns the skip behavior.
///
/// Android overrides take precedence over the underlying package manager so a
/// Termux host can express package names that differ from Debian/Ubuntu even
/// though both environments use APT. When no `android:` entry is present, the
/// ordinary manager-specific fallback remains unchanged.
#[must_use]
pub fn resolve_override_for_runtime(
    default: &str,
    overrides: &str,
    pkg_mgr: Option<&str>,
    android: bool,
) -> String {
    resolve_override_match_for_runtime(overrides, pkg_mgr, android)
        .unwrap_or_else(|| default.to_owned())
}

fn resolve_override_match_for_runtime(
    overrides: &str,
    pkg_mgr: Option<&str>,
    android: bool,
) -> Option<String> {
    if android {
        if let Some(value) = matching_override(overrides, "android") {
            return Some(value.to_owned());
        }
    }

    let pkg_mgr = pkg_mgr.filter(|value| !value.is_empty())?;
    matching_override(overrides, pkg_mgr).map(str::to_owned)
}

fn matching_override<'a>(overrides: &'a str, qualifier: &str) -> Option<&'a str> {
    overrides
        .split(',')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (manager, value) = pair.split_once(':').unwrap_or((pair, ""));
            (manager == qualifier).then_some(value)
        })
}

/// Parses one pipe-delimited registry entry.
///
/// The shell loader stores whitespace-split config lines as `|`-delimited
/// strings before a later parse step expands defaults. Keeping this parser
/// separate lets Rust tests compare both the raw load shape and the expanded
/// operational entry.
#[must_use]
pub fn parse_entry(raw: &str, pkg_mgr: Option<&str>) -> Entry {
    parse_entry_for_runtime(raw, pkg_mgr, false)
}

/// Parses one registry entry with runtime-specific override resolution.
#[must_use]
pub fn parse_entry_for_runtime(raw: &str, pkg_mgr: Option<&str>, android: bool) -> Entry {
    let mut fields = raw.split('|');
    let raw_name = fields.next().unwrap_or_default();
    let method = fields.next().unwrap_or_default();
    let raw_cmd = fields.next();
    let mut cmd = dash_to_empty(raw_cmd.unwrap_or_default()).to_owned();
    let mut cmd_explicit = !cmd.is_empty();
    let aliases = dash_to_empty(fields.next().unwrap_or_default()).to_owned();
    let filter = dash_to_empty(fields.next().unwrap_or_default()).to_owned();

    let name = canonical_name(raw_name, method);
    if cmd.is_empty() {
        cmd = short_name(&name).to_owned();
    }
    if cmd.contains(':') {
        if let Some(resolved) = resolve_override_match_for_runtime(&cmd, pkg_mgr, android) {
            cmd = resolved;
            cmd_explicit = true;
        } else {
            cmd = short_name(&name).to_owned();
            cmd_explicit = false;
        }
    }
    // The `cmd` field is concatenated into `<bin_dir>/<cmd>` at install
    // (`bin_link::one`), cleanup (`cleanup::remove_builtin_with_evidence`),
    // and release staging (`release_activate::activate`) time. `Path::join`
    // discards its left operand whenever the right operand is absolute, so a
    // config line with `cmd=/etc/passwd` would let shdeps symlink-over /
    // remove that exact path — outside any managed root. Repository cleanup
    // derives its root from the validated dependency name, but commands still
    // need their own basename boundary. Reject the same hostile forms
    // `valid_dep_name` rejects (absolute, `..`/`.`, separators,
    // backslashes) and fall back to the dep's short name, which is
    // already validated upstream. The fallback is silent — the dep
    // still installs, it just won't honor a clearly-broken `cmd`.
    if !valid_cmd_basename(&cmd) {
        cmd = short_name(&name).to_owned();
        cmd_explicit = false;
    }

    Entry {
        name,
        method: method.to_owned(),
        cmd,
        cmd_explicit,
        aliases,
        filter,
    }
}

/// Returns whether a resolved `cmd` value is safe to use as a
/// `<bin_dir>/<cmd>` path suffix.
///
/// Apply this AFTER `mgr:name` resolution, on the single concrete
/// binary name we will later `Path::join` into `bin_dir`. The pre-
/// resolution form for `pkg` deps (`apt:batcat,brew:bat`) is
/// intentionally allowed to contain `:` and `,` and should not be
/// passed through this check directly — those characters become
/// meaningless in the resolved single-name form.
#[must_use]
pub fn valid_cmd_basename(cmd: &str) -> bool {
    if cmd.is_empty() || cmd == "." || cmd == ".." {
        return false;
    }
    !cmd.starts_with('/')
        && !cmd.contains('/')
        && !cmd.contains('\\')
        && !cmd.contains('|')
        && !cmd.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Parses a single config-file line into the raw loaded-entry representation.
///
/// Lines that are blank or begin with `#` after leading whitespace are ignored.
/// Inline comments are recognized as any whitespace-separated token starting
/// with `#`: `tool  pkg  # this is a comment` parses as the two fields
/// `tool|pkg`. A `#` inside an unquoted field (e.g., `tool#extra pkg`) is
/// preserved because that is a single token and there is no field whose
/// real value starts with `#` in any current dep method.
#[must_use]
pub fn parse_config_line(line: &str) -> Option<String> {
    let trimmed_start = line.trim_start();
    if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
        return None;
    }

    let mut fields = line
        .split_whitespace()
        // `take_while` stops at the first token that begins a comment so we
        // do not silently materialize `#` as the `cmd` field (or any other
        // field) when a user appends a trailing remark to a dep line.
        .take_while(|field| !field.starts_with('#'))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if fields.is_empty() {
        // The entire line was a comment after leading non-#: e.g.,
        // `   # spaced comment` is already handled above, but a defensive
        // empty check keeps later index accesses safe and avoids emitting an
        // empty `||` entry.
        return None;
    }
    if fields.len() >= 2 {
        fields[0] = canonical_name(&fields[0], &fields[1]);
    }

    Some(fields.join("|"))
}

/// Sorts raw loaded entries using the Bash reference's case-insensitive name key.
pub fn sort_entries(entries: &mut [String]) {
    entries.sort_by(|left, right| {
        entry_name(left)
            .to_lowercase()
            .cmp(&entry_name(right).to_lowercase())
            .then_with(|| entry_name(left).cmp(entry_name(right)))
            .then_with(|| left.cmp(right))
    });
}

/// Deduplicates entries by dependency name, keeping the LAST occurrence.
///
/// This matches the `manifest::get` semantics — which already returns the
/// last matching record for a given name — and prevents the updater from
/// processing the same dep twice (and consequently running install / post
/// hooks twice).
///
/// Two-pass: first walk records the index of each name's last
/// occurrence, then a second walk keeps only entries whose index
/// matches. The dedupe DECISION is stable with respect to load order
/// (the latest occurrence per name is the one that survives), and the
/// SURVIVING entries are returned in their original load-order
/// positions — `load_dir` then passes that result through
/// `sort_entries`, so the user-visible final order is sort order, NOT
/// load order. Callers that need load-order output
/// must call this helper directly and skip the sort.
///
/// Runs in O(n) time on top of one `HashMap` — suitable for the
/// few-hundred-deps scale we expect in practice. The `HashMap<String,
/// usize>` does allocate one owned `String` per unique name; a
/// `&str`-keyed map would avoid that but require borrow gymnastics
/// that are not worth the noise at this scale.
fn dedupe_last_wins(entries: Vec<String>) -> Vec<String> {
    use std::collections::HashMap;
    let mut last_seen: HashMap<String, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        last_seen.insert(entry_name(entry).to_owned(), index);
    }
    entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            (last_seen.get(entry_name(&entry)) == Some(&index)).then_some(entry)
        })
        .collect()
}

/// Loads all direct `*.conf` files from a config directory into sorted entries.
///
/// This mirrors the Bash loader's durable behavior: missing config dirs are an
/// empty dependency set, files are read in lexical path order, and the final
/// registry is sorted by dependency name. Keeping directory loading here means
/// `update`, `list`, `dep-file`, and bridge APIs cannot accidentally disagree
/// about `.git` canonicalization or comment handling.
///
/// This read-only loader (completion names, `shdeps_load` counts during shell
/// startup) treats a missing or unreadable config directory as no config, and
/// passes over a file it cannot read, so startup stays silent and fast.
/// Mutating callers use
/// `load_dir_for_runtime`, which fails closed on an unreadable directory.
pub fn load_dir(conf_dir: &Path) -> Result<Vec<String>> {
    Ok(load_dir_entries(conf_dir, None)?.or_empty().entries)
}

/// A config file that exists by name but could not be opened or read: a link
/// that leads nowhere, or a file this user may not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableFile {
    /// The file, as listed in the config directory.
    pub path: PathBuf,
    /// Why it could not be read.
    pub error: String,
}

impl fmt::Display for UnreadableFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "cannot read config file {}: {}",
            self.path.display(),
            self.error
        )
    }
}

/// Config loaded for a mutating command.
///
/// With `unreadable_files`, `entries` is only part of what is configured: a
/// name missing from it may still be declared, and one present in it may be
/// declared differently. Callers must not remove or replace an install on the
/// strength of such a config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    /// Entries of every file that could be read.
    pub entries: Vec<String>,
    /// Files that could not, in load order.
    pub unreadable_files: Vec<UnreadableFile>,
}

/// Loads config while selecting one active declaration from filtered duplicates.
///
/// Ordinary duplicate declarations retain the historical last-wins override
/// behavior. When every declaration for one name is filtered, however, the
/// last matching declaration wins. This lets one manifest identity move
/// safely between platform or package-manager providers, so the normal method
/// transition cleanup removes the previous provider's managed artifacts.
///
/// This is the loader for mutating commands (`update`): a missing directory
/// is an empty config (a fresh machine before dotfiles land), but a directory
/// that exists and cannot be read (EACCES, EIO, ENOTDIR) is an error, never an
/// empty config that would make state-changing work act on nothing. A single
/// file that cannot be read is reported in the result instead, so one missing
/// file does not keep every other tool from its updates.
pub fn load_dir_for_runtime(conf_dir: &Path, env: &RuntimeEnv) -> Result<Config> {
    Ok(load_dir_for_runtime_if_present(conf_dir, env)?.unwrap_or_default())
}

/// Like `load_dir_for_runtime`, but returns `None` when the config directory
/// does not exist instead of an empty config.
///
/// Destructive callers need to tell "nothing configured" from "no config at
/// all". Deciding from the same `read_dir` call avoids a stat-then-read race
/// where a directory swapped out in between reads as an empty config.
pub fn load_dir_for_runtime_if_present(
    conf_dir: &Path,
    env: &RuntimeEnv,
) -> Result<Option<Config>> {
    match load_dir_entries(conf_dir, Some(env))? {
        DirState::Missing => Ok(None),
        DirState::Unreadable(error) => Err(unreadable(conf_dir, error)),
        DirState::Present(config) => Ok(Some(config)),
    }
}

/// Config loaded for a read-only command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadOnlyConfig {
    /// Loaded entries; empty when the directory is missing or unreadable.
    pub entries: Vec<String>,
    /// Why an existing config directory could not be read, if it could not.
    pub unreadable: Option<String>,
    /// Files that could not be read; `entries` holds those of the others.
    pub unreadable_files: Vec<UnreadableFile>,
}

/// Loads config for read-only commands (`list`, `check`, `dep-path`).
///
/// These keep treating an unreadable config directory as no config: they
/// change nothing, and `dep-path` runs during editor startup where an error
/// would be louder than the problem. The reason is returned so interactive
/// commands can warn once; startup paths ignore it.
pub fn load_dir_for_runtime_read_only(conf_dir: &Path, env: &RuntimeEnv) -> Result<ReadOnlyConfig> {
    Ok(match load_dir_entries(conf_dir, Some(env))? {
        DirState::Missing => ReadOnlyConfig::default(),
        DirState::Unreadable(error) => ReadOnlyConfig {
            unreadable: Some(unreadable(conf_dir, error).to_string()),
            ..ReadOnlyConfig::default()
        },
        DirState::Present(config) => ReadOnlyConfig {
            entries: config.entries,
            unreadable: None,
            unreadable_files: config.unreadable_files,
        },
    })
}

/// Result of listing the config directory itself.
enum DirState<T> {
    Missing,
    Unreadable(io::Error),
    Present(T),
}

impl<T: Default> DirState<T> {
    fn or_empty(self) -> T {
        match self {
            Self::Present(value) => value,
            Self::Missing | Self::Unreadable(_) => T::default(),
        }
    }
}

fn unreadable(conf_dir: &Path, error: io::Error) -> crate::Error {
    io::Error::new(
        error.kind(),
        format!(
            "cannot read config directory {}: {error}",
            conf_dir.display()
        ),
    )
    .into()
}

fn load_dir_entries(conf_dir: &Path, env: Option<&RuntimeEnv>) -> Result<DirState<Config>> {
    crate::cancellation::check()?;
    let mut files = match conf_files_state(conf_dir)? {
        DirState::Present(files) => files,
        DirState::Missing => return Ok(DirState::Missing),
        DirState::Unreadable(error) => return Ok(DirState::Unreadable(error)),
    };
    files.sort();

    let mut entries = Vec::new();
    let mut unreadable_files = Vec::new();
    for file in files {
        match read_config_file(&file)? {
            Ok(content) => entries.extend(content.lines().filter_map(parse_config_line)),
            Err(error) => unreadable_files.push(UnreadableFile {
                path: file,
                error: error.to_string(),
            }),
        }
    }
    // Dedupe by dep name before sorting so a user who declares the same
    // dep in two `*.conf` files gets the last (lex-order) definition rather
    // than two adjacent entries that would both get processed by `update`.
    let mut entries = match env {
        Some(env) => select_filtered_duplicates(entries, env),
        None => dedupe_last_wins(entries),
    };
    // Drop entries whose dep name is not safe to use as a managed path
    // suffix BEFORE downstream callers (update, prune, status) start
    // joining the name into `install_dir` / `state_dir` / `hooks_dir`.
    // Failing closed at the loader boundary keeps every consumer from
    // having to repeat the same validation. A noisy stderr warning is
    // preferable to silent drop so misconfigurations surface during
    // the next interactive `shdeps update`.
    entries.retain(|entry| {
        let name = entry_name(entry);
        if valid_dep_name(name) {
            true
        } else {
            eprintln!("shdeps: skipping config entry with unsafe dep name: {name:?}");
            false
        }
    });
    sort_entries(&mut entries);
    Ok(DirState::Present(Config {
        entries,
        unreadable_files,
    }))
}

/// Reads one config file.
///
/// The inner error means the file could not be read at all, which says nothing
/// about what it declares. Content that no config file may have (another file
/// type, too large, not UTF-8) is a mistake to fix and fails the load.
fn read_config_file(path: &Path) -> Result<io::Result<String>> {
    crate::cancellation::check()?;
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => return Ok(Err(error)),
    };
    if !metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("config path is not a regular file: {}", path.display()),
        )
        .into());
    }
    if metadata.len() > MAX_CONFIG_FILE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "config file exceeds {MAX_CONFIG_FILE_BYTES} bytes: {}",
                path.display()
            ),
        )
        .into());
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) => return Ok(Err(error)),
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "config path changed to a non-regular file while opening: {}",
                path.display()
            ),
        )
        .into());
    }

    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    let mut chunk = [0_u8; 8192];
    loop {
        crate::cancellation::check()?;
        let count = match file.read(&mut chunk) {
            Ok(count) => count,
            // A signal: the check above decides whether to stop.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Ok(Err(error)),
        };
        if count == 0 {
            break;
        }
        if bytes.len().saturating_add(count) > MAX_CONFIG_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "config file exceeds {MAX_CONFIG_FILE_BYTES} bytes: {}",
                    path.display()
                ),
            )
            .into());
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    crate::cancellation::check()?;
    String::from_utf8(bytes).map(Ok).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "config file is not valid UTF-8: {}: {error}",
                path.display()
            ),
        )
        .into()
    })
}

fn select_filtered_duplicates(entries: Vec<String>, env: &RuntimeEnv) -> Vec<String> {
    use std::collections::HashMap;

    let mut groups: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    for (index, entry) in entries.into_iter().enumerate() {
        groups
            .entry(entry_name(&entry).to_owned())
            .or_default()
            .push((index, entry));
    }

    let mut selected = groups
        .into_values()
        .filter_map(|group| {
            if group.len() == 1 || group.iter().any(|(_, raw)| entry_filter(raw).is_empty()) {
                return group.into_iter().last();
            }
            group
                .iter()
                .rev()
                .find(|(_, raw)| {
                    platform::filter_match(entry_filter(raw), env) == platform::FilterMatch::Match
                })
                // With no match, keep a declaration whose exclusion is not
                // proven (e.g. `host:` or an undetected `mgr:`). Prune treats
                // a row as orphaned when the kept declaration provably
                // excludes this host, so dropping the unproven one here would
                // let a transient identity error orphan a live row.
                .or_else(|| {
                    group
                        .iter()
                        .rev()
                        .find(|(_, raw)| !platform::provably_excludes(entry_filter(raw), env))
                })
                .cloned()
                .or_else(|| group.into_iter().last())
        })
        .collect::<Vec<_>>();
    selected.sort_by_key(|(index, _)| *index);
    selected.into_iter().map(|(_, entry)| entry).collect()
}

fn entry_filter(entry: &str) -> &str {
    entry.split('|').nth(4).unwrap_or_default()
}

/// Returns whether a dependency name is safe to use as a managed path suffix.
///
/// The dependency name is concatenated into managed paths under
/// `install_dir`, `state_dir`, and `hooks_dir` via `Path::join`. Path
/// components that collapse to an ancestor at runtime would let a
/// hostile or malformed name target the entire managed tree:
///
/// - `..` components escape upward (already rejected).
/// - `.` components resolve to the *parent* under `Path::join`, so a
///   name like `.` makes `install_dir.join(".") == install_dir` and
///   the subsequent `remove_any(&install_dir.join(name))` in the
///   update/prune cleanup paths would wipe the entire install root.
///   `owner/.` collapses to the `owner/` namespace directory, which
///   would wipe sibling deps under the same owner. Reject both.
/// - Empty path components (from leading `/`, trailing `/`, or `//`)
///   produce the same collapse: `install_dir.join("owner/")` keeps
///   only the `owner` segment and the trailing-slash form fails the
///   "this is a real, distinct dep namespace" intent the name is
///   supposed to encode. Reject empty components explicitly.
/// - Backslash is reserved on Windows path APIs and is meaningless as
///   a separator on Unix, but accepting it here would let a name
///   smuggle a `\` into log lines or hook script paths. Reject it.
#[must_use]
pub fn valid_dep_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('/') {
        return false;
    }
    if name.chars().any(char::is_whitespace) || name.contains('|') || name.contains('\\') {
        return false;
    }
    let mut components = name.split('/');
    components.all(|part| !part.is_empty() && part != "." && part != "..")
}

fn dash_to_empty(value: &str) -> &str {
    if value == "-" { "" } else { value }
}

fn entry_name(entry: &str) -> &str {
    entry.split('|').next().unwrap_or(entry)
}

/// Returns direct `*.conf` files in a config directory.
///
/// Loading and cache validation both need the same file set. Keeping the glob
/// rule here prevents the package warm-path cache from accidentally proving a
/// different config surface than `load_dir_for_runtime()` actually reads.
///
/// Used by the `update` package warm-path cache, so an unreadable directory
/// is an error here, matching `load_dir_for_runtime`.
pub fn conf_files(conf_dir: &Path) -> Result<Vec<PathBuf>> {
    match conf_files_state(conf_dir)? {
        DirState::Missing => Ok(Vec::new()),
        DirState::Unreadable(error) => Err(unreadable(conf_dir, error)),
        DirState::Present(files) => Ok(files),
    }
}

fn conf_files_state(conf_dir: &Path) -> Result<DirState<Vec<PathBuf>>> {
    crate::cancellation::check()?;
    let entries = match fs::read_dir(conf_dir) {
        Ok(entries) => entries,
        // Absence is reported distinctly: callers decide whether it means
        // "nothing configured" (read-only, install) or must be refused
        // (`load_dir_for_runtime_if_present` for prune).
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(DirState::Missing),
        // Anything else (EACCES, EIO, ENOTDIR) means the config could not be
        // read, not that it is empty. Mutating callers turn this into an
        // error: reporting it as empty made `prune -y` treat every tracked
        // dep as orphaned. Read-only callers may still treat it as empty.
        Err(error) => return Ok(DirState::Unreadable(error)),
    };

    let mut files = Vec::new();
    for entry in entries {
        crate::cancellation::check()?;
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "conf")
        {
            files.push(path);
        }
    }
    Ok(DirState::Present(files))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{
        RuntimeEnv, canonical_name, load_dir, load_dir_for_runtime, parse_config_line, parse_entry,
        parse_entry_for_runtime, resolve_override_for_runtime, short_name, sort_entries,
        valid_cmd_basename, valid_dep_name,
    };

    #[test]
    fn canonicalizes_git_suffix_only_for_github_methods() {
        assert_eq!(
            canonical_name("cgraf78/ds.git", "github:repo"),
            "cgraf78/ds"
        );
        assert_eq!(
            canonical_name("owner/tool.git", "github:release"),
            "owner/tool"
        );
        assert_eq!(canonical_name("tool.git", "pkg"), "tool.git");
    }

    #[cfg(unix)]
    #[test]
    fn latched_cancellation_never_blocks_on_a_config_fifo() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CONFIG_FIFO_CANCEL_CHILD";
        const TEST_NAME: &str = "config::tests::latched_cancellation_never_blocks_on_a_config_fifo";
        if std::env::var_os(CHILD_ENV).is_none() {
            crate::test_support::run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        use std::os::unix::ffi::OsStrExt as _;

        let dir = crate::test_support::temp_dir("shdeps-config-fifo-cancel");
        let fifo = dir.join("blocked.conf");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the private fixture path is represented by a valid C string.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let _held_open = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        let signals = crate::cancellation::Signals::install().unwrap();
        // SAFETY: this process installed the production TERM handler above.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);

        let result = super::load_dir(&dir);

        assert!(result.is_err());
        assert_eq!(
            signals.finish_result(result.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );
    }

    #[cfg(unix)]
    #[test]
    fn config_fifo_is_rejected_before_any_blocking_read() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CONFIG_FIFO_REJECTION_CHILD";
        const TEST_NAME: &str = "config::tests::config_fifo_is_rejected_before_any_blocking_read";
        if std::env::var_os(CHILD_ENV).is_none() {
            // Besides isolating the fixture, the shared subprocess helper
            // supplies a bounded failure path if a future implementation
            // accidentally tries to read the held-open FIFO.
            crate::test_support::run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        use std::os::unix::ffi::OsStrExt as _;

        let dir = crate::test_support::temp_dir("shdeps-config-fifo-reject");
        let fifo = dir.join("blocked.conf");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the private fixture path is represented by a valid C string.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let _held_open = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();

        let error = super::load_dir(&dir).unwrap_err();

        assert!(
            error.to_string().contains("not a regular file"),
            "unexpected config FIFO error: {error}"
        );
    }

    #[test]
    fn short_name_uses_suffix_after_final_slash() {
        assert_eq!(short_name("neovim/neovim"), "neovim");
        assert_eq!(short_name("bat"), "bat");
        assert_eq!(
            short_name("zsh-users/zsh-autosuggestions"),
            "zsh-autosuggestions"
        );
    }

    #[test]
    fn resolve_override_returns_matching_manager_value() {
        assert_eq!(
            resolve_override_for_runtime("fd", "", Some("apt"), false),
            "fd"
        );
        assert_eq!(
            resolve_override_for_runtime("fd", "apt:fd-find,dnf:fd-find", Some("apt"), false),
            "fd-find"
        );
        assert_eq!(
            resolve_override_for_runtime("fd", "apt:fd-find,dnf:fd-find", Some("pacman"), false),
            "fd"
        );
        assert_eq!(
            resolve_override_for_runtime(
                "nerd-fonts",
                "apt:NONE,brew:font-hack-nerd-font",
                Some("apt"),
                false,
            ),
            "NONE"
        );
        assert_eq!(
            resolve_override_for_runtime(
                "nerd-fonts",
                "apt:NONE,brew:font-hack-nerd-font",
                Some("brew"),
                false,
            ),
            "font-hack-nerd-font"
        );
    }

    #[test]
    fn android_override_precedes_underlying_package_manager() {
        assert_eq!(
            resolve_override_for_runtime(
                "fd",
                "android:fd,apt:fd-find,dnf:fd-find",
                Some("apt"),
                true,
            ),
            "fd"
        );
        assert_eq!(
            resolve_override_for_runtime(
                "fd",
                "android:fd,apt:fd-find,dnf:fd-find",
                Some("apt"),
                false,
            ),
            "fd-find"
        );
    }

    #[test]
    fn parse_entry_expands_defaults_and_dash_fields() {
        let entry = parse_entry("pkg-a|pkg|-|-|-", Some("apt"));

        assert_eq!(entry.name, "pkg-a");
        assert_eq!(entry.method, "pkg");
        assert_eq!(entry.cmd, "pkg-a");
        assert!(!entry.cmd_explicit);
        assert_eq!(entry.aliases, "");
        assert_eq!(entry.filter, "");
    }

    #[test]
    fn parse_entry_tracks_explicit_command_field() {
        assert!(parse_entry("smallstep/cli|github|step|-|-", None).cmd_explicit);
        assert!(!parse_entry("owner/plugin|github:repo", None).cmd_explicit);
        assert!(!parse_entry("owner/plugin|github:repo|-|-|-", None).cmd_explicit);
        assert!(!parse_entry("owner/plugin|github:repo|apt:plugin-bin", Some("brew")).cmd_explicit);
        assert!(parse_entry("owner/plugin|github:repo|apt:plugin-bin", Some("apt")).cmd_explicit);
        assert!(parse_entry("owner/plugin|github:repo|apt:plugin", Some("apt")).cmd_explicit);
    }

    #[test]
    fn parse_entry_resolves_platform_qualified_command() {
        let apt = parse_entry("bat|pkg|apt:batcat", Some("apt"));
        let brew = parse_entry("bat|pkg|apt:batcat", Some("brew"));

        assert_eq!(apt.cmd, "batcat");
        assert_eq!(brew.cmd, "bat");
        assert!(apt.cmd_explicit);
        assert!(!brew.cmd_explicit);
    }

    #[test]
    fn parse_entry_resolves_android_qualified_command_first() {
        let entry = parse_entry_for_runtime(
            "fd|pkg|android:fd,apt:fdfind|android:fd,apt:fd-find|-",
            Some("apt"),
            true,
        );

        assert_eq!(entry.cmd, "fd");
        assert_eq!(entry.aliases, "android:fd,apt:fd-find");
    }

    #[test]
    fn parse_entry_preserves_github_release_command_and_filter() {
        let entry = parse_entry(
            "neovim/neovim|github:release|nvim|-|os:linux,os:macos",
            None,
        );

        assert_eq!(entry.name, "neovim/neovim");
        assert_eq!(entry.cmd, "nvim");
        assert_eq!(entry.filter, "os:linux,os:macos");
    }

    #[test]
    fn parse_entry_canonicalizes_github_git_suffix() {
        let repo = parse_entry("cgraf78/ds.git|github:repo", None);
        let auto = parse_entry("owner/auto.git|github|auto", None);
        let release = parse_entry("owner/tool.git|github:release|tool", None);

        assert_eq!(repo.name, "cgraf78/ds");
        assert_eq!(repo.cmd, "ds");
        assert_eq!(auto.name, "owner/auto");
        assert_eq!(auto.cmd, "auto");
        assert_eq!(release.name, "owner/tool");
        assert_eq!(release.cmd, "tool");
    }

    #[test]
    fn parse_config_line_ignores_comments_and_blanks() {
        assert_eq!(parse_config_line("# comment"), None);
        assert_eq!(parse_config_line("   # comment"), None);
        assert_eq!(parse_config_line("   "), None);
    }

    #[test]
    fn parse_config_line_strips_trailing_inline_hash_comments() {
        // The shell-style convention of a `#` token introducing a trailing
        // comment must produce the same parse as the comment-free form.
        // Otherwise the comment would be silently materialized as the `cmd`
        // field (or, worse, as the `method` field), producing a wrong entry
        // that no `valid_dep_name` style check would later catch.
        assert_eq!(
            parse_config_line("tool  pkg  # this is a comment").as_deref(),
            Some("tool|pkg")
        );
        assert_eq!(
            parse_config_line("tool  pkg  apt:tool-pkg  # alias hint").as_deref(),
            Some("tool|pkg|apt:tool-pkg")
        );
        // A comment whose `#` is immediately followed by content still wins:
        // it is a whitespace-separated `#`-prefixed token, no spaces required
        // between the `#` and the text.
        assert_eq!(
            parse_config_line("tool  pkg  #no-space-after-hash").as_deref(),
            Some("tool|pkg")
        );
    }

    #[test]
    fn parse_config_line_keeps_hash_inside_unquoted_token() {
        // A `#` that is part of a non-whitespace-separated token is not a
        // comment — there is no current method whose field value legitimately
        // starts with `#`, so the only safe interpretation of a mid-token
        // `#` is "do not split here". This guards against accidentally
        // truncating an alias value such as `apt:foo#bar` (hypothetical).
        assert_eq!(
            parse_config_line("tool#extra  pkg").as_deref(),
            Some("tool#extra|pkg")
        );
        assert_eq!(
            parse_config_line("tool  pkg  apt:foo#bar").as_deref(),
            Some("tool|pkg|apt:foo#bar")
        );
    }

    #[test]
    fn parse_config_line_splits_whitespace_into_raw_entry() {
        assert_eq!(
            parse_config_line("fd  pkg  apt:fdfind  apt:fd-find,dnf:fd-find  os:linux").as_deref(),
            Some("fd|pkg|apt:fdfind|apt:fd-find,dnf:fd-find|os:linux")
        );
    }

    #[test]
    fn parse_config_line_canonicalizes_github_names_before_storage() {
        assert_eq!(
            parse_config_line("cgraf78/ds.git github:repo").as_deref(),
            Some("cgraf78/ds|github:repo")
        );
        assert_eq!(
            parse_config_line("owner/auto.git github").as_deref(),
            Some("owner/auto|github")
        );
        assert_eq!(
            parse_config_line("tool.git pkg").as_deref(),
            Some("tool.git|pkg")
        );
    }

    #[test]
    fn load_dir_merges_and_sorts_entries_by_name() {
        let dir = temp_dir("merge-sort");
        write(&dir.join("00-a.conf"), "tool-a  pkg\ntool-b  pkg\n");
        write(&dir.join("01-b.conf"), "owner/tool-c  github:release\n");
        write(&dir.join("02-c.conf"), "tool-d  custom\n");

        let entries = load_dir(&dir).unwrap();

        assert_eq!(
            entries,
            vec![
                "owner/tool-c|github:release",
                "tool-a|pkg",
                "tool-b|pkg",
                "tool-d|custom"
            ]
        );
    }

    #[test]
    fn checked_in_dependency_example_uses_the_production_grammar() {
        let dir = temp_dir("checked-in-example");
        write(
            &dir.join("deps.conf"),
            include_str!("../examples/deps.conf"),
        );

        let entries = load_dir(&dir).unwrap();

        assert_eq!(entries.len(), 22, "every active example name should parse");
        assert!(entries.contains(&"fd|pkg|apt:fdfind|apt:fd-find,dnf:fd-find".to_owned()));
        assert!(entries.contains(&"neovim/neovim|github:release|nvim".to_owned()));
        assert!(entries.contains(&"cgraf78/ds|github".to_owned()));
        assert!(entries.contains(&"prettier|npm".to_owned()));
        assert!(entries.contains(&"nerd-fonts|custom".to_owned()));
        assert!(entries.contains(&"openai/codex|github:release|-|-|hosts=nas".to_owned()));
        assert!(entries.contains(&"ast-grep|cargo|-|-|mgr:!brew,mgr:!pacman".to_owned()));
    }

    #[test]
    fn load_dir_deduplicates_repeats_within_one_file() {
        // Duplicates inside one file also collapse — the last definition
        // wins, mirroring the cross-file behavior so a user can override a
        // shared template by re-declaring later in the same file.
        let dir = temp_dir("dedupe-single");
        write(
            &dir.join("deps.conf"),
            "tool-a  pkg\ntool-b  pkg\ntool-a  cargo\n",
        );

        let entries = load_dir(&dir).unwrap();

        assert_eq!(entries, vec!["tool-a|cargo", "tool-b|pkg"]);
    }

    #[test]
    fn load_dir_deduplicates_across_lexically_ordered_conf_files() {
        // Files are loaded in lex order, and the dedupe is last-wins, so a
        // later-named `*.conf` file is the authoritative source for any
        // dep name it redeclares. This lets a user drop in an overrides
        // file with a high prefix (e.g., `99-overrides.conf`) and have it
        // win without touching the upstream templates.
        let dir = temp_dir("dedupe-multi");
        write(&dir.join("00-core.conf"), "tool-a  pkg\ntool-b  pkg\n");
        write(&dir.join("99-overrides.conf"), "tool-a  cargo\n");

        let entries = load_dir(&dir).unwrap();

        assert_eq!(entries, vec!["tool-a|cargo", "tool-b|pkg"]);
    }

    #[test]
    fn runtime_loader_selects_active_filtered_provider_with_one_identity() {
        let dir = temp_dir("filtered-provider");
        write(
            &dir.join("deps.conf"),
            "ast-grep pkg ast-grep pacman:ast-grep mgr:pacman\nast-grep cargo - - mgr:!pacman\n",
        );

        let pacman = RuntimeEnv::new("linux", "host").with_package_manager("pacman");
        let apt = RuntimeEnv::new("linux", "host").with_package_manager("apt");

        assert_eq!(
            load_dir_for_runtime(&dir, &pacman).unwrap().entries,
            vec!["ast-grep|pkg|ast-grep|pacman:ast-grep|mgr:pacman"]
        );
        assert_eq!(
            load_dir_for_runtime(&dir, &apt).unwrap().entries,
            vec!["ast-grep|cargo|-|-|mgr:!pacman"]
        );
    }

    #[test]
    fn runtime_loader_prefers_unproven_exclusion_when_nothing_matches() {
        // Neither declaration matches, but only `os:macos` provably excludes
        // this Linux host. Keeping it would let prune orphan a row that the
        // host-scoped declaration may still own.
        let dir = temp_dir("unproven-exclusion");
        write(
            &dir.join("deps.conf"),
            "tool custom - - host:nas
tool pkg - - os:macos
",
        );
        let env = RuntimeEnv::new("linux", "desk").with_package_manager("apt");

        assert_eq!(
            load_dir_for_runtime(&dir, &env).unwrap().entries,
            vec!["tool|custom|-|-|host:nas"]
        );
    }

    #[test]
    fn runtime_loader_keeps_unfiltered_override_last_wins() {
        let dir = temp_dir("unfiltered-override");
        write(
            &dir.join("deps.conf"),
            "tool pkg - - mgr:pacman\ntool cargo\n",
        );
        let pacman = RuntimeEnv::new("linux", "host").with_package_manager("pacman");

        assert_eq!(
            load_dir_for_runtime(&dir, &pacman).unwrap().entries,
            vec!["tool|cargo"]
        );
    }

    #[test]
    fn load_dir_reads_direct_conf_files_and_sorts_loaded_entries() {
        let dir = temp_dir("load-dir");
        write(
            &dir.join("b.conf"),
            "tool-b  pkg\nowner/tool.git github:repo\n",
        );
        write(&dir.join("a.conf"), "# comment\ntool-a  cargo\n");
        write(&dir.join("ignored.txt"), "ignored pkg\n");

        let entries = load_dir(&dir).unwrap();

        assert_eq!(
            entries,
            vec!["owner/tool|github:repo", "tool-a|cargo", "tool-b|pkg"]
        );
    }

    #[test]
    fn load_dir_treats_missing_directory_as_empty_config() {
        let dir = temp_dir("missing-dir");

        assert!(load_dir(&dir.join("missing")).unwrap().is_empty());
    }

    #[test]
    fn mutating_loader_rejects_a_config_path_that_is_not_a_directory() {
        // ENOTDIR (and EACCES/EIO) used to read as an empty config, which
        // `prune -y` then treated as "remove every tracked dep".
        let dir = temp_dir("not-a-dir");
        let conf = dir.join("shdeps");
        write(&conf, "tool pkg\n");

        let error = load_dir_for_runtime(&conf, &linux())
            .unwrap_err()
            .to_string();

        assert!(error.contains("cannot read config directory"), "{error}");
        assert!(super::conf_files(&conf).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn mutating_loader_rejects_an_unreadable_config_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("unreadable-dir");
        write(&dir.join("deps.conf"), "tool pkg\n");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(&dir).is_ok();
        let result = load_dir_for_runtime(&dir, &linux());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            // Running as root: permissions cannot make the directory
            // unreadable, so there is nothing to assert.
            return;
        }

        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    #[cfg(unix)]
    fn loaders_report_a_file_they_cannot_read_and_keep_the_others() {
        let dir = temp_dir("dangling-file");
        write(&dir.join("20-kept.conf"), "tool pkg\n");
        for name in ["10-gone.conf", "30-gone.conf"] {
            std::os::unix::fs::symlink(dir.join("nowhere"), dir.join(name)).unwrap();
        }

        let config = load_dir_for_runtime(&dir, &linux()).unwrap();

        assert_eq!(config.entries, ["tool|pkg"]);
        let paths = config
            .unreadable_files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(paths, [dir.join("10-gone.conf"), dir.join("30-gone.conf")]);
        assert!(
            config.unreadable_files[0]
                .to_string()
                .starts_with("cannot read config file ")
        );
        assert_eq!(load_dir(&dir).unwrap(), ["tool|pkg"]);
        let read_only = super::load_dir_for_runtime_read_only(&dir, &linux()).unwrap();
        assert_eq!(read_only.entries, config.entries);
        assert_eq!(read_only.unreadable_files, config.unreadable_files);
        assert_eq!(read_only.unreadable, None);
    }

    #[test]
    fn a_config_file_with_unusable_content_fails_every_loader() {
        // It could be read, so its content is a mistake to fix. Skipping it
        // would let an update run on without what it was meant to declare.
        let dir = temp_dir("unusable-content");
        write(&dir.join("10-kept.conf"), "tool pkg\n");
        let broken = dir.join("20-broken.conf");
        fs::write(&broken, b"\xff\xfe\n").unwrap();
        assert!(load_dir_for_runtime(&dir, &linux()).is_err());
        assert!(load_dir(&dir).is_err());

        let too_large = fs::File::create(&broken).unwrap();
        too_large
            .set_len(super::MAX_CONFIG_FILE_BYTES as u64 + 1)
            .unwrap();
        assert!(load_dir_for_runtime(&dir, &linux()).is_err());

        fs::remove_file(&broken).unwrap();
        fs::create_dir(&broken).unwrap();
        assert!(load_dir_for_runtime(&dir, &linux()).is_err());
    }

    #[test]
    fn read_only_loaders_treat_an_unreadable_config_directory_as_no_config() {
        // Startup and read-only callers (completion, `shdeps_load`,
        // `dep-path`, `list`, `check`) keep the historical behavior.
        let dir = temp_dir("read-only-not-a-dir");
        let conf = dir.join("shdeps");
        write(&conf, "tool pkg\n");

        assert!(load_dir(&conf).unwrap().is_empty());
        let loaded = super::load_dir_for_runtime_read_only(&conf, &linux()).unwrap();
        assert!(loaded.entries.is_empty());
        assert!(
            loaded
                .unreadable
                .is_some_and(|reason| reason.contains("cannot read config directory"))
        );
        let missing = super::load_dir_for_runtime_read_only(&dir.join("missing"), &linux());
        assert_eq!(missing.unwrap(), super::ReadOnlyConfig::default());
    }

    fn linux() -> RuntimeEnv {
        RuntimeEnv::new("linux", "host").with_package_manager("apt")
    }

    #[test]
    fn sort_entries_uses_case_insensitive_name_key() {
        let mut entries = vec![
            "tool-b|pkg".to_owned(),
            "Owner/tool-a|pkg".to_owned(),
            "tool-c|pkg".to_owned(),
        ];

        sort_entries(&mut entries);

        assert_eq!(entries[0], "Owner/tool-a|pkg");
    }

    #[test]
    fn sort_entries_has_deterministic_case_tie_breaker() {
        let mut entries = vec![
            "tool|pkg|b".to_owned(),
            "Tool|pkg".to_owned(),
            "tool|pkg|a".to_owned(),
        ];

        sort_entries(&mut entries);

        assert_eq!(entries, vec!["Tool|pkg", "tool|pkg|a", "tool|pkg|b"]);
    }

    #[test]
    fn valid_dep_name_rejects_path_traversal_and_unsafe_names() {
        assert!(valid_dep_name("cgraf78/ds"));
        assert!(valid_dep_name("jq"));
        assert!(!valid_dep_name(""));
        assert!(!valid_dep_name("/tmp/tool"));
        assert!(!valid_dep_name(".."));
        assert!(!valid_dep_name("../tool"));
        assert!(!valid_dep_name("tool/.."));
        assert!(!valid_dep_name("tool/../other"));
        assert!(!valid_dep_name("bad name"));
        assert!(!valid_dep_name("bad|name"));
        // `.` and `owner/.` would collapse to the install root or a
        // namespace directory via `Path::join`. Reject both so the
        // update/prune cleanup paths can never use them to wipe the
        // entire managed tree. Same for empty path components from
        // leading/trailing/double slashes — those keep only the
        // non-empty segment and lose the namespace intent.
        assert!(!valid_dep_name("."));
        assert!(!valid_dep_name("owner/."));
        assert!(!valid_dep_name("./tool"));
        assert!(!valid_dep_name("owner//tool"));
        assert!(!valid_dep_name("owner/"));
        assert!(!valid_dep_name("owner\\tool"));
    }

    #[test]
    fn valid_cmd_basename_rejects_path_traversal_and_unsafe_names() {
        // Resolved single-name cmds: alphanumerics, dots, dashes,
        // underscores are all fine. The pre-resolution forms with
        // `:` and `,` are intentionally not passed through this check.
        assert!(valid_cmd_basename("jq"));
        assert!(valid_cmd_basename("nvim"));
        assert!(valid_cmd_basename("clang-format"));
        assert!(valid_cmd_basename("tool.json"));
        assert!(valid_cmd_basename("rg_2"));

        // Absolute or relative path forms would escape `<bin_dir>` via
        // `Path::join`'s "absolute right operand discards left" rule
        // or via `..` traversal once the assembled path is resolved.
        assert!(!valid_cmd_basename(""));
        assert!(!valid_cmd_basename("/etc/passwd"));
        assert!(!valid_cmd_basename("../escape"));
        assert!(!valid_cmd_basename("subdir/tool"));
        assert!(!valid_cmd_basename("."));
        assert!(!valid_cmd_basename(".."));
        assert!(!valid_cmd_basename("bin\\tool"));
        assert!(!valid_cmd_basename("bad|cmd"));
        assert!(!valid_cmd_basename("bad cmd"));
        assert!(!valid_cmd_basename("bad\ttab"));
        assert!(!valid_cmd_basename("bad\nnewline"));
    }

    #[test]
    fn parse_entry_falls_back_to_short_name_when_cmd_is_unsafe() {
        // A hostile or typo'd `cmd=/etc/passwd` would, without this
        // guard, propagate into `bin_link::one` and
        // `cleanup::remove_builtin_with_evidence` where
        // `<bin_dir>.join("/etc/passwd")` resolves to `/etc/passwd`
        // outright. `parse_entry` now falls back to the dep's short name
        // (already validated upstream) rather than carrying the unsafe
        // value forward.
        let entry = parse_entry("tool|github:release|/etc/passwd", None);
        assert_eq!(entry.cmd, "tool");
        assert!(!entry.cmd_explicit);

        let entry = parse_entry("owner/tool|github:repo|../escape", None);
        assert_eq!(entry.cmd, "tool");
        assert!(!entry.cmd_explicit);

        // Subdir-style cmds are also rejected.
        let entry = parse_entry("tool|cargo|bin/tool", None);
        assert_eq!(entry.cmd, "tool");
        assert!(!entry.cmd_explicit);
    }

    #[test]
    fn load_dir_rejects_unsafe_dep_names() {
        // Defense in depth: even if a hostile or buggy editor writes
        // a `.` / `owner/.` / `owner//bad` entry into a conf file,
        // `load_dir` must drop those before any consumer of the
        // returned entries (update, prune, status) starts joining
        // names into managed paths. Without this guard a single
        // bad entry could direct `remove_any` at the install root.
        let dir = temp_dir("unsafe-dep-names");
        write(
            &dir.join("a.conf"),
            ". pkg\n./tool pkg\nowner/. pkg\nowner//bad pkg\nowner/ pkg\nowner\\bad pkg\nok-tool pkg\n",
        );

        let entries = load_dir(&dir).unwrap();

        // The only entry that survives is the safe one.
        assert_eq!(entries, vec!["ok-tool|pkg"]);
    }

    fn temp_dir(name: &str) -> PathBuf {
        crate::test_support::temp_dir(&format!("shdeps-config-{name}"))
    }

    fn write(path: &Path, content: &str) {
        fs::write(path, content).unwrap();
    }
}
