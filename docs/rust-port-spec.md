# shdeps Compatibility Specification

This document defines the public behavior contract for `shdeps`. The Rust
implementation now owns that behavior; references to Bash behavior describe
compatibility constraints or migration history, not an active alternate
implementation.

This is a compatibility specification, not an implementation plan. The
implementation roadmap lives in [rust-port-plan.md](rust-port-plan.md).

## Status

Status: draft.

The spec should be treated as binding for new Rust code once a section has
tests. If this document and the implementation disagree, update the spec or the
tests intentionally.

## Implementation Workflow Contract

This spec defines behavior, not a release branch policy, but the Rust port is
large enough that implementation workflow is part of compatibility risk
control. The port MUST be implemented through granular, progressive local
commits that each preserve a coherent repository state and carry their relevant
tests.

Local commit expectations:

- Commit each logical slice independently: skeleton, parser/domain types,
  state/manifest, package cache, one install method at a time, hook runner,
  Bash wrapper, installer migration, and release packaging.
- Keep behavior changes close to their tests. A commit that changes public CLI,
  Bash API, state format, hook behavior, installer behavior, or performance
  contract MUST include or update the matching test coverage in the same local
  commit.
- Prefer local amend/fixup/rebase for unpushed corrections so the final history
  remains readable.
- Do not push Rust port implementation commits to the remote GitHub repository
  unless the user explicitly requests a push. Local commits are allowed and
  expected; remote publication is a separate decision.

## Terminology

- **Dependency**: one configured tool or asset line in a `*.conf` file.
- **Dependency name**: the first field in a config entry. It is also the primary
  manifest key and hook path key.
- **Method**: install method field such as `pkg`, `github:repo`, or `custom`.
- **Command**: executable name used to check whether a dependency is installed.
- **Install root**: directory owned or selected by shdeps for a dependency.
- **State dir**: `$SHDEPS_STATE_DIR`.
- **Config dir**: `$SHDEPS_CONF_DIR`.
- **Hooks dir**: `$SHDEPS_HOOKS_DIR`.
- **Cheap command**: command that must avoid expensive setup. This includes
  `help`, `version`, `dep-root`, `dep-path`, and `dep-file`.
- **Manifest-backed dep**: a dep whose installed executable path is resolved from
  the manifest, including `github:release`, `cargo`, `go`, `uv`, and `npm`.

Normative words:

- **MUST** means required for compatibility.
- **SHOULD** means required unless there is a documented reason not to.
- **MAY** means permitted behavior.

## Compatibility Levels

shdeps has four API levels:

1. **Stable user API**: CLI commands, config format, environment variables,
   state files, hook ABI, Bash `shdeps_*` functions, and release artifacts.
2. **Stable Rust API**: public Rust crate types and functions documented by
   rustdoc. These names are not prefixed with `shdeps_`.
3. **Compatibility bridge API**: hidden CLI commands under `shdeps __api`.
   These are stable enough for `shdeps.sh` and hook preludes, but are not user
   CLI.
4. **Private implementation**: internal Rust modules, private Bash helper names,
   private globals, worker coordination files, and test-only hooks. These are
   not compatibility contract unless promoted explicitly.

The Rust port MUST preserve Stable user API. It SHOULD keep Compatibility
bridge API minimal and documented near its callers.

## CLI Contract

### Global Syntax

```text
shdeps [options] <command> [args]
```

Global options:

- `-c, --config <path>`: config directory or config file. If a file is provided,
  its parent directory is used.
- `-f, --force`: set force mode and bypass TTL caches.
- `-R, --reinstall`: set force and reinstall mode.
- `-q, --quiet`: suppress non-result output and interactive prompts.
- `-v, --verbose`: set verbose log level.
- `-h, --help`: print help and exit successfully.

Option precedence:

1. Explicit CLI flags override inherited environment where applicable.
2. If `-c/--config` is absent and `SHDEPS_CONF_DIR` is unset, the CLI defaults
   to `${XDG_CONFIG_HOME:-$HOME/.config}/shdeps`.
3. Source/library mode defaults differ; see [Bash API](#bash-api).

Current Bash decides whether `-c/--config <path>` is a directory by checking
whether the path exists as a directory at parse time. A nonexistent path is
therefore treated like a config file path and its parent directory is used. The
Rust port SHOULD preserve this for compatibility, even though it is slightly
surprising.

Unknown global options MUST print an error to stderr and exit with code `2`.
Unknown commands MUST print an error to stderr and exit with code `2`.

### Exit Codes

General exit codes:

- `0`: success.
- `1`: runtime error, not installed, failed install, unknown dependency, or
  intentionally aborted guarded operation.
- `2`: usage error.
- `128+N`: HUP, INT, QUIT, or TERM signal `N`, returned only after
  synchronously owned subprocesses have been stopped, drained, and reaped.
  Incomplete cleanup is a runtime error (`1`) with diagnostics, not a signal
  acknowledgement.

Commands MAY return narrower meanings documented below, but MUST preserve these
classes.

### `help`

`shdeps help` and `shdeps --help` MUST print usage text to stdout and exit `0`.

`help` is a cheap command. It MUST NOT load config, detect package managers,
source hooks, or touch the network.

### `version`

`shdeps version` MUST print:

```text
shdeps YYYYMMDD-HHMMSS-<8hex>
```

It MUST NOT print `unknown`. The timestamp portion is the generated build or
release identity timestamp in UTC, and the final eight hex characters MUST
match the build commit prefix. If a concrete commit cannot be resolved at build
or runtime, build or startup MUST fail clearly before producing a misleading
version.

`version` is a cheap command. It MUST NOT load config, detect package managers,
source hooks, or touch the network.

### `update`

`shdeps update` installs or upgrades configured dependencies.

Behavior:

- MUST require `git` and return `1` when `git` is unavailable.
- MUST ensure `$SHDEPS_BIN_DIR` is present in `PATH` during the update process.
- MUST load all active config entries.
- MUST detect the package manager.
- On Android with the `apt` package manager, MUST run metadata refresh and
  package installation directly because Termux owns its package prefix as the
  app user. MUST NOT route those APT mutations through `sudo`.
- MUST prepare method transitions before installing new method artifacts.
- MUST process package-manager deps before non-package deps.
- MUST keep mutation phases sequential unless a future spec revision defines a
  stronger dependency model for install/hook ordering.
- MAY run read-only probes with bounded concurrency from `SHDEPS_JOBS`.
  `SHDEPS_JOBS=1` MUST remain a deterministic sequential escape hatch.
- MUST run `post(name)` hooks for changed deps after install phases.
- MUST return `1` if any required dep install fails, while still attempting
  later independent deps.
- Package-manager deps that are unavailable in the active package repositories
  currently warn and skip without making the whole update fail. This skip
  behavior is part of compatibility unless a future spec revision deliberately
  tightens package policy.
- MUST detect and report orphans after successful install phases.
- When a config file cannot be read (a link that leads nowhere, EACCES, EIO),
  MUST update what the other files declare, name the file on stderr after all
  other output, also in quiet mode, and return `1`. The entries are then only
  part of the config, so the run MUST NOT report orphans, change the method,
  command, or package of an installed dep, or drop a pending `post()`. A dep it
  leaves alone for that reason, or because of an interrupted method change or a
  conflict over a command, is reported as skipped, and what its declared method
  needs is not a prerequisite. A dep that is not installed yet MAY be installed
  as the other files declare it, even if the unread file would exclude or
  change it. Unusable content (not a regular file, too large, not UTF-8) MUST
  still stop the update before any dep changes.
- MUST NOT prune orphaned deps during `update`.

Output:

- Normal output is human-oriented.
- Important error/warning lines MUST go to stderr or a warning path that remains
  visible in quiet/captured modes.
- Verbose output SHOULD explain cache, filter, hook, install-root, and GitHub
  asset decisions.

### `self-update`

`shdeps self-update` updates the shdeps installation.

`shdeps update` also owns automatic self-update. Before dependency updates, it
SHOULD perform a quiet, best-effort self-update check for every supported
install target. This check MUST be TTL-gated by
`SHDEPS_SELF_UPDATE_TTL` (default: 3600 seconds), MUST stamp attempts rather
than only successful updates, and MUST treat failures as non-fatal so a
transient GitHub outage cannot block dependency updates. `--force`,
`SHDEPS_FORCE=1`, and reinstall mode MUST bypass the self-update TTL. So does,
once, the user's approval of a shdeps release that the system refused before (see
[Stamp And Link State](#stamp-and-link-state)). Explicit
`shdeps self-update` remains the immediate primitive and is not TTL-gated.

Current source-checkout behavior:

- If the install dir contains `.git`, it MUST skip dirty trees.
- If the tree is clean, it MUST use `git pull --ff-only`.
- If the pull fails, it MUST warn and leave the current install usable.
- It MUST re-link shdeps extras after the update attempt.

Rust/release behavior:

- If install metadata says the install came from a release archive,
  `self-update` MUST download the matching platform archive, verify checksum,
  smoke-test or validate staged files, and atomically replace archive-owned
  files.
- If install metadata is missing or unknown and no `.git` checkout exists,
  `self-update` MUST fail clearly and suggest rerunning `install.sh`.
- Failed `self-update` MUST leave the previous binary and wrapper usable.

Release-selection rules for `self-update` (release-archive mode):

- MUST skip prereleases by default (releases marked `prerelease: true` in
  the GitHub API). An explicit opt-in flag (TBD; not initially exposed) MAY
  be added later for testing pre-release artifacts.
- MUST skip drafts (releases marked `draft: true`).
- MUST refuse downgrade: if the latest selectable release's tag sorts
  earlier than the currently-installed tag recorded in metadata,
  `self-update` exits cleanly with a "no update available" message rather
  than re-installing the older version.
- MUST treat checksum failure, smoke-test failure, or extraction failure on
  the candidate archive as a bad-artifact condition: keep the previous
  install in place, log the failure with the rejected tag, and exit
  non-zero. The bad tag SHOULD be remembered (e.g., a small skip-list in
  state) so a subsequent automatic `self-update` does not loop on the same
  broken artifact.
- MUST handle the no-supported-artifact case (current platform has no
  matching asset label) with a clear error; do not fall back to a nearby
  platform.

### `list`

`shdeps list` lists configured dependencies with status.

Behavior:

- MUST load config, detect package manager, and read manifest.
- If no deps are configured, MUST print `No dependencies configured.` and exit
  `0`.
- MUST print columns for `NAME`, `METHOD`, `STATUS`, and `DETAILS`.
- MUST report platform-filtered deps as `skipped (platform)`.
- MUST report host-filtered deps as `skipped (host)`.
- MUST report package-manager `NONE` deps as `skipped (pkg manager)`.
- MUST report installed deps as `installed`.
- MUST report missing deps as `missing`.

Status detection:

- `pkg`: command or package-manager query.
- `github:repo`: install dir under `$SHDEPS_INSTALL_DIR/<name>`.
- `github:release`, `cargo`, `go`, `uv`, `npm`: executable path from manifest.
- `custom`: hook `exists(name)` returns success.

### `check <name>`

`shdeps check <name>` checks one configured dependency.

Exit codes:

- `0`: dependency is installed or skipped by filter/package-manager `NONE`.
- `1`: dependency is configured but not installed, or dependency is unknown.
- `2`: missing required `<name>` argument.

Output examples:

```text
name: installed
name: installed (1.2.3)
name: skipped (platform mismatch)
name: skipped (host mismatch)
name: skipped (pkg manager)
name: not installed
```

Unknown dependency errors MUST go to stderr.

Performance rule:

- `check` MUST load config and classify the target dependency before doing any
  expensive install-method setup.
- Manifest-backed methods (`github:release`, `cargo`, `go`, `uv`, and `npm`)
  SHOULD check manifest/path state directly and MUST NOT detect the package
  manager, scan package databases, source hooks, query GitHub, or touch the
  network.
- `pkg` deps MAY detect the package manager because manager aliases and `NONE`
  are part of their status contract.
- `custom` deps MAY source only the target hook because `exists(name)` is the
  custom status contract; unrelated hooks must not be sourced.

### `dep-root <name>`

`shdeps dep-root <name>` prints the root directory for a configured dependency
when shdeps can identify one.

Exit codes:

- `0`: root found and printed.
- `1`: configured dependency has no shdeps-owned root, is inactive by filter,
  is missing, or is unknown.
- `2`: missing or invalid name.

Root rules:

- `github:repo`: prefer `$SHDEPS_GIT_DEV_DIR/<short-name>` when it exists, then
  `$SHDEPS_INSTALL_DIR/<owner>/<repo>`.
- `github:release`, `cargo`, `go`, `uv`, `npm`: use
  `$SHDEPS_INSTALL_DIR/<name>` when it exists.
- `pkg` and `custom`: no built-in root.

`dep-root` is a cheap command. It MUST NOT detect package managers, run hooks,
query GitHub, or touch the network.

### `dep-path <name> <rel>`

`shdeps dep-path <name> <rel>` prints `<root>/<rel>` for a configured dependency.
The final path need not exist.

Exit codes:

- `0`: path printed.
- `1`: no root or inactive/missing/unknown dependency.
- `2`: missing arguments, invalid name, or invalid relative path.

`rel` MUST be non-empty, relative, and MUST NOT contain parent traversal.

Relative path validation is lexical. Current behavior prevents explicit
absolute paths and `..` traversal in the requested `rel`, but it does not
promise to sandbox symlink traversal inside a dependency root. Callers should
only request assets from dependencies they trust.

`dep-path` is a cheap command with the same performance restrictions as
`dep-root`.

### `dep-file <name> <rel>`

`shdeps dep-file <name> <rel>` prints a dependency asset path only when the path
is a readable regular file.

Exit codes:

- `0`: readable regular file found and printed.
- `1`: no root, inactive/missing/unknown dependency, missing file, unreadable
  file, or path is not a regular file.
- `2`: missing arguments, invalid name, or invalid relative path.

`dep-file` is a cheap command with the same performance restrictions as
`dep-root`.

### `prune`

`shdeps prune` removes orphaned dependencies: manifest entries that no config
entry active on this host owns (see Orphans And Prune).

Options:

- `-y`: skip confirmation prompt.
- `--dry-run`: list what would be removed but do not remove anything.

Exit codes:

- `0`: success, no orphans, dry run success, user aborted prompt, or quiet mode
  skipped prompt/action.
- `1`: guarded all-orphans condition, cleanup runtime error, a failed
  (or unsourceable) `uninstall()` hook, a missing or unreadable config
  directory, or a config file that cannot be read. An `uninstall()` deferred
  because it needs sudo and no terminal is available keeps its row but is not a
  failure.
- `2`: unknown prune option.

Safety:

- If config has zero deps and manifest has entries, prune MUST require `-y`
  before treating every manifest entry as orphaned.
- A config directory that exists but cannot be read (EACCES, EIO, ENOTDIR)
  MUST be an error for mutating commands (`prune`, `update`), never an empty
  config. Read-only and startup callers (`list`, `check`, `dep-path`,
  `shdeps_load`, completion) keep treating it as no config; `list` and
  `check` print one warning line, the startup paths stay silent.
- Prune MUST refuse (exit 1), even with `-y`, when the config directory does
  not exist and the manifest tracks deps: absence (unmounted home, dangling
  symlink, half-applied dotfiles) is not evidence that every dep should go.
  Presence is decided by the same `read_dir` that loads config. With nothing
  tracked, a missing directory is a clean no-op (exit 0). An existing empty
  directory is the explicit way to declare an empty config. Other commands
  keep treating a missing directory as an empty config.
- Prune MUST refuse (exit 1), even with `-y` or `--dry-run`, when a config file
  cannot be read and the manifest tracks deps. Which file declares a dep is
  recorded nowhere, so any row could belong to that file. Read-only and startup
  callers use the files they can read; `list` and `check` print one warning
  line for each other file, and `health` reports it as `unreadable-state`.
- `--dry-run` MUST NOT remove files or change manifest.
- Quiet mode without `-y` MUST skip prompt and action.
- `pkg` deps MUST NOT uninstall system packages.

### `migrate` (removed from user-facing CLI)

The historical `shdeps migrate [--dry-run]` command is removed from the
user-facing CLI in the Rust port. Current parsing canonicalizes GitHub names
at load/parse time, so the historical migration is moot for new fleet
machines. See Δ15.

If any latent state-rewrite need emerges, expose it under
`shdeps __api migrate` rather than re-adding to the public surface. The
command MUST remain harmless and idempotent if kept under `__api`.

`shdeps help` MUST NOT mention `migrate`. `shdeps migrate` invoked directly
on the user-facing CLI is an unknown command: it returns the generic usage
error (exit code 2). The interim removal notice for shell-era callers was
retired once the fleet had moved to the Rust CLI.

## Environment Contract

Runtime environment variables:

| Variable | Default | Contract |
| --- | --- | --- |
| `SHDEPS_CONF_DIR` | CLI: `${XDG_CONFIG_HOME:-$HOME/.config}/shdeps`; sourced: `./shdeps` | Config directory. The CLI `-c/--config` flag accepts a file and exports its parent directory, but the environment variable itself is interpreted as a directory by the Bash library. |
| `SHDEPS_HOOKS_DIR` | `<conf_dir>/hooks.d` | Hook root |
| `SHDEPS_STATE_DIR` | `${XDG_STATE_HOME:-$HOME/.local/state}/shdeps` | State root |
| `SHDEPS_FORCE` | `0` | Bypass remote and package caches |
| `SHDEPS_REINSTALL` | `0` | Force reinstall behavior |
| `SHDEPS_QUIET` | `0` | Suppress non-result logs and prompts |
| `SHDEPS_REMOTE_TTL` | `3600` | Remote cache TTL seconds |
| `SHDEPS_SELF_UPDATE_TTL` | `3600` | Self-update attempt TTL seconds for `shdeps update` |
| `SHDEPS_GIT_DEV_DIR` | `$HOME/git` | Local dev clone root |
| `SHDEPS_INSTALL_DIR` | `$HOME/.local/share` | Dependency install root |
| `SHDEPS_BIN_DIR` | `$HOME/.local/bin` | Public command symlink dir |
| `SHDEPS_LOG_LEVEL` | `1` | `0` quiet, `1` normal, `2` verbose |
| `SHDEPS_JOBS` | auto CPU parallelism | Max concurrent read-only probe jobs; explicit values win |
| `SHDEPS_STATE_LOCK_TIMEOUT_SECS` | `1800` | Max seconds a mutating command waits for another live `update`/`prune` holder before failing with lock metadata |
| `SHDEPS_AUTO_EPEL` | `0` unless caller sets | dnf CRB/EPEL automation gate |
| `GH_TOKEN` | unset | Preferred GitHub auth token for runtime GitHub API and asset calls |
| `GITHUB_TOKEN` | unset | GitHub auth token fallback for runtime GitHub API and asset calls |
| `SHDEPS_RELEASE_DIR` | unset | Absolute path of a local folder that replaces GitHub for all releases; see [Release folder](#release-folder) |
| `SHDEPS_REQUIRE_RELEASE_CHECKSUM` | unset | With value `1`, newly installed GitHub release assets MUST have a published checksum |
| `SHDEPS_GITHUB_TOKEN_FILE` | unset | File whose first line is the GitHub auth token when neither variable is set |

Dynamic repo override:

- `SHDEPS_<NAME>_REPO` MAY override a `github:repo` clone URL.
- Current Bash derives `<NAME>` from the dependency short name, uppercases it,
  and replaces `-` with `_`. For example, `cgraf78/my-tool` reads
  `SHDEPS_MY_TOOL_REPO`.
- Current Bash does not derive the override from `owner/repo`, and repo short
  names containing characters that are invalid in shell variable names are an
  edge case. The Rust port MUST preserve the working cases above and SHOULD
  handle invalid computed variable names by ignoring the override rather than
  failing during expansion.

Installer/bootstrap environment variables:

| Variable | Default | Contract |
| --- | --- | --- |
| `SHDEPS_DIR` | `$HOME/.local/share/shdeps` | shdeps install dir |
| `SHDEPS_REPO` | `https://github.com/cgraf78/shdeps.git` | source repo URL; explicit overrides may use SSH or forks |
| `SHDEPS_BIN` | `$HOME/.local/bin/shdeps` | CLI symlink path |
| `SHDEPS_LIB` | unset | direct `shdeps.sh` path for bootstrap |
| `SHDEPS_GIT_DEV_DIR` | `$HOME/git` | dev clone discovery |
| `GH_TOKEN` | unset | release-asset auth candidate for the Rust-era installer |
| `GITHUB_TOKEN` | unset | release-asset auth fallback for the Rust-era installer |

Internal `_SHDEPS_*` variables are private. Tests SHOULD avoid depending on
private globals once public Rust/API parity exists.

Shell runtime requirement (two tiers):

- **Tier 1 — `install.sh` and its sourceable bootstrap MUST work on Bash
  `3.2`.** This is required because `install.sh` runs BEFORE anything is
  installed, and stock macOS ships Bash 3.2. An installer that depends on
  Bash 4.3 cannot bootstrap a fresh macOS machine. `install.sh` therefore
  MUST NOT use associative arrays, `${var,,}` lowercasing, `mapfile`/
  `readarray`, `${BASH_REMATCH[*]}` with global modifiers, or other Bash
  4.0+ features. CI MUST include a Bash 3.2 smoke test for `install.sh`
  (Docker fixture or `/bin/bash --posix` style).
- **Tier 2 — `shdeps.sh` wrapper, hook files, and Rust hook preludes MUST
  support Bash `4.3` or newer.** On source, the wrapper MUST detect
  `BASH_VERSINFO[0]*100+BASH_VERSINFO[1] < 403`, print a clear remediation
  message (`shdeps requires Bash 4.3+. macOS ships Bash 3.2; install with
  brew install bash and re-source.`), and return non-zero without
  registering any function. Silent failures deep inside `declare -A` are
  not acceptable user experience.
- The Rust binary itself does not require Bash for non-hook CLI commands, but
  the distributed compatibility wrapper and sourceable bootstrap do. Release
  archives therefore MUST keep a Bash-compatible wrapper until the Bash API is
  intentionally retired.
- CI MUST include a wrapper/prelude smoke test under the minimum supported
  Bash version, because macOS and fleet bootstrap paths are where old Bash
  assumptions usually surface.

## Config File Grammar

Config files are loaded from `$SHDEPS_CONF_DIR`.

Rules:

- If the config dir is missing, config load succeeds with zero deps and emits a
  warning in update/prune contexts.
- Only files matching `*.conf` directly under the config dir are loaded.
- Config files are sorted with bytewise/C-locale order.
- Lines beginning with optional whitespace then `#` are comments.
- Blank lines are ignored.
- Non-comment lines are split by shell-like whitespace today. The Rust port MUST
  preserve observable whitespace-separated field behavior.
- At least `name` and `method` are required for a valid, actionable entry.
  Current Bash can retain malformed lines with fewer fields as inert entries
  that do not match any install method. Rust compatibility tests should cover
  the valid grammar; stricter diagnostics for malformed entries must not break
  valid existing configs.
- Loaded entries are sorted by dependency name case-insensitively using current
  Bash behavior as the reference.

Fields:

```text
name method [cmd] [aliases] [filter]
```

Field meanings:

- `name`: dependency identity, manifest key, hook path.
- `method`: install method.
- `cmd`: command name, optional. `-` means default. Manager-qualified values
  and the higher-priority `android:` qualifier select runtime-specific command
  names.
- `aliases`: package alias overrides, optional. `-` means none. An `android:`
  override takes priority over the underlying package manager on Android.
- `filter`: `os:` and `host:` filter tokens, optional. `-` means none.

Valid install methods are:

- `pkg`
- `github:repo`
- `github:release`
- `cargo`
- `go`
- `uv`
- `npm`
- `custom`

Unknown methods are not part of the stable config contract. Current Bash often
skips unknown methods incidentally because no install branch matches. The Rust
port SHOULD diagnose unknown methods clearly, but must not change behavior for
valid existing configs.

Default command:

- If `cmd` is absent or `-`, command defaults to the dependency short name.
- Short name is the suffix after the final `/`.

GitHub canonicalization:

- For `github:repo` and `github:release`, names shaped as `owner/repo.git`
  MUST canonicalize to `owner/repo`.
- Non-GitHub methods MUST NOT strip `.git`.

Invalid dependency names for path APIs:

- empty
- absolute paths
- `..` or paths containing parent traversal
- names containing whitespace
- names containing `|`

## Platform And Host Matching

Platform names:

- Darwin normalizes to `macos`.
- WSL normalizes to `wsl`.
- Other `uname -s` values lowercase, with Linux normally `linux`.
- Android/Bionic runtimes retain their normalized kernel platform and also
  expose `android` as a platform identity. Therefore Android matches both
  `os:linux` and `os:android`, while `os:!android` excludes only Android.

Platform specs:

- Empty spec matches.
- Include-only list matches only listed platform.
- Exclude-only list matches unless current platform is excluded.
- Mixed include/exclude list checks excludes first, then includes.

Host specs:

- Empty spec matches.
- Host matching is case-insensitive.
- Include/exclude/mixed behavior mirrors platform matching.

Filter field:

- Comma-separated tokens.
- `os:<spec>` contributes to platform spec.
- `host:<spec>` contributes to host spec.
- Unknown token prefixes are ignored by current behavior and SHOULD remain
  ignored unless a future spec revision defines an error.
- Return/status classes:
  - match
  - platform mismatch
  - host mismatch

## State Directory Layout

All state lives under `$SHDEPS_STATE_DIR` unless otherwise specified.

State paths for dependency names containing `/` MUST preserve nested path
behavior. For example, `cgraf78/ds` uses files under
`$SHDEPS_STATE_DIR/cgraf78/`.

State writes SHOULD be transactional:

- write to a temp file in the same directory
- flush as appropriate for important metadata
- rename atomically
- never intentionally leave partially written state as valid

The Rust implementation MUST use a per-state-dir advisory lock before becoming
the default implementation. The Bash reference does not have a broad lock, but
the Rust port is taking ownership of concurrent install/update/prune safety, and
state corruption is a worse compatibility failure than a small amount of lock
coordination.

Locking rules:

- Hold the lock around state read-modify-write windows for manifest, cache,
  stamp, `.links`, `.binlinks`, install metadata, prune, and method-transition
  cleanup.
- Do not hold the broad state lock across slow network downloads, package
  manager installs, language tool installs, or arbitrary hook execution.
- Re-read and revalidate the affected state after reacquiring the lock and
  before committing a mutation that depended on earlier observations.
- Hook subprocesses MUST NOT inherit a locked parent critical section. Side
  effects from hooks are applied after Rust validates coordination records and
  enters its own short state mutation window.
- Lock acquisition failures MUST surface as structured state errors with action
  and path context. They must not silently fall back to unlocked mutation.

## Manifest Format

Path:

```text
$SHDEPS_STATE_DIR/manifest
```

Line format:

```text
name|method|cmd|install_path
```

Rules:

- Encoding is UTF-8-compatible plain text.
- One entry per line.
- Empty lines are ignored.
- `name` is the manifest key.
- Later duplicate names currently override earlier names in memory, but upsert
  MUST normalize duplicates back to one row.
- `install_path` MAY be empty.
- Legacy relative install paths are interpreted relative to `$HOME` during some
  cleanup paths and MUST remain supported until a migration removes them.

Compatibility:

- Rust MUST read Bash-written manifests.
- During transition, Bash MUST read Rust-written manifests.
- No migration should be required for existing fleet state.

## Package Check Cache Format

Path:

```text
$SHDEPS_STATE_DIR/pkg-check-cache-v3
```

Purpose: avoid expensive package-manager checks on warm no-op updates.

The cache MUST NOT be a blind timestamp. It must prove that the previous clean
package pass is still valid.

Validity inputs:

- cache version
- active package-manager identity
- current platform
- current host
- config dir fingerprint
- config file content fingerprints
- manifest fingerprint
- package database fingerprints
- command path fingerprints
- package hook content fingerprints
- force/reinstall/log-level gates
- dynamic env override fingerprint: hash of all currently-set
  `SHDEPS_<NAME>_REPO` variables and `SHDEPS_AUTO_EPEL`. Changing a
  per-dep repo override or the EPEL gate MUST invalidate the cache so the
  affected deps re-evaluate.

If any required proof field is missing or stale, the cache MUST miss.

Validation cost rules:

- The cache validator MUST stat tracked paths first and only content-hash on
  mtime+size mismatch. Hashing every fingerprint on every warm `update` would
  make the cache its own cost and put the 500 ms warm-update budget at risk.
- On stat match: cache valid; skip hashing.
- On stat mismatch: content-hash the path; if hash matches, refresh the cached
  mtime/size and continue (avoids cache miss on touch-only changes such as
  `git pull` rewriting unchanged files).
- On hash mismatch: cache invalid; record which input invalidated for verbose
  diagnostics.

## Unavailable Package Record

Path:

```text
$SHDEPS_STATE_DIR/pkg-unavailable
```

Purpose: carry `update`'s "not available from this manager" skips to
`shdeps health`, which must not query package managers and must not report a
skipped package's command as missing.

- Every full package scan rewrites it with one `name<TAB>package` line per
  package skipped as unavailable, after a header naming the record version,
  package manager, platform, Android flag, and host; it is removed when the
  set is empty.
- A quiet run without sudo skips before checking availability, so it carries
  forward the previous entry for the same name and package.
- A package-cache hit leaves it untouched (the last full scan was clean).
- Readers ignore a record whose header does not match exactly.

## Stamp And Link State

Remote TTL stamps:

```text
$SHDEPS_STATE_DIR/<name>.*.stamp
```

Releases that did not start (tag, SHA-256 of the refused executable, epoch
seconds; removed once the newest release is installed). A fourth line holds
the reason for a release that cannot start on this system at all, and then the
second line is `-`. Not a TTL stamp despite its name:

```text
$SHDEPS_STATE_DIR/<name>.refused.stamp
```

The refused executable itself, only where Santa answers questions about it:

```text
$SHDEPS_STATE_DIR/<name>.refused-program.stamp
```

- It MUST have mode 0600 and MUST NOT be started or installed. It is there to ask
  about, after its SHA-256 was compared with the record.
- Runs without a terminal MUST ask about it instead of downloading the same tag
  again. Once it is allowed, the release is downloaded, verified, tried, and
  installed like any other.
- Without this file, or without a clear answer, runs without a terminal do not try
  the same tag again for six hours.

Revision stamps:

```text
$SHDEPS_STATE_DIR/<name>.rev
```

Managed-clone pull-failure records (`since=`, `last=`, `failures=`, `reason=`,
`detail=` lines; removed after the next successful refresh and by prune):

```text
$SHDEPS_STATE_DIR/<name>.repo.pull-failure
```

Extras links:

```text
$SHDEPS_STATE_DIR/<name>.links
```

Bin links:

```text
$SHDEPS_STATE_DIR/<name>.binlinks
```

Rules:

- `.links` and `.binlinks` track symlinks created by shdeps.
- Relinking MUST remove stale tracked symlinks before writing new link state.
- Prune and method-transition cleanup MUST remove tracked links for owned deps.
- Missing link-state files are treated as empty state.

## Dependency Identity And Install Roots

Short name:

- The short name is the path suffix after the final `/`.
- Examples: `cgraf78/ds` -> `ds`, `ripgrep` -> `ripgrep`.

Install roots:

| Method | Root |
| --- | --- |
| `pkg` | none |
| `github:repo` | `$SHDEPS_INSTALL_DIR/<owner>/<repo>` or symlink to `$SHDEPS_GIT_DEV_DIR/<repo>` |
| `github:release` | `$SHDEPS_INSTALL_DIR/<owner>/<repo>` for extracted assets; manifest install path may be public binary |
| `cargo` | `$SHDEPS_INSTALL_DIR/<crate>` |
| `go` | `$SHDEPS_INSTALL_DIR/<module>` |
| `uv` | `$SHDEPS_INSTALL_DIR/<package>` |
| `npm` | `$SHDEPS_INSTALL_DIR/<package>` |
| `custom` | none by default |

`github:repo` root discovery MUST prefer local dev clones in
`$SHDEPS_GIT_DEV_DIR/<short-name>` for path APIs.

## Install Method Contracts

### `pkg`

Package manager detection order:

1. macOS with `brew`: `brew`
2. `apt-get`: `apt`
3. `dnf`: `dnf`
4. `pacman`: `pacman`
5. `zypper`: `zypper`
6. `apk`: `apk`
7. none

Behavior:

- Aliases are comma-separated `mgr:name` pairs.
- On Android, a matching `android:name` alias wins before the active package
  manager. This distinguishes Termux from Debian/Ubuntu while both use APT.
- Otherwise, the matching alias for the active manager wins.
- Alias value `NONE` skips the dependency for that manager.
- Installed package existence is checked by command lookup first, then package
  manager query when needed.
- Package installs are batched where possible.
- Batch failure falls back to individual installs.
- Package deps write manifest rows with empty install path.
- Prune MUST NOT uninstall package-manager packages.

### `github:repo`

Behavior:

- Dependency name is GitHub `owner/repo`.
- `.git` suffix spelling is canonicalized.
- Local dev clone `$SHDEPS_GIT_DEV_DIR/<repo>` is preferred and symlinked.
- Clean local dev clones with an upstream are updated with a fast-forward-only
  pull. A failed pull MUST preserve the user-owned clone, remain non-fatal, and
  produce a structured warning with an actionable cause in human and JSONL
  output; it MUST NOT be reported as current.
- Existing managed clones are refreshed with `git fetch` then
  `git merge --ff-only @{upstream}`. A failure MUST stay non-fatal, MUST name
  its cause from Git (fetch failure with Git's first error line, a deleted
  upstream branch, divergence, dirty tree, or another fast-forward error),
  and MUST persist
  `<name>.repo.pull-failure` until the next successful refresh. A failed fetch
  MAY retry the other transport of the configured GitHub URL; origin MUST only
  move to a URL whose fetch just succeeded and MUST otherwise be restored.
  Explicit SSH or non-GitHub overrides MUST NOT be rewritten.
- While that merge runs, the public command links of the clone SHOULD lead to a
  complete copy of the old version, so that a command that starts is neither
  missing nor busy. The links MUST lead to the clone again afterwards, also when
  the merge fails, and at the latest after the next update when this one was
  killed. Links and files of others MUST stay, and the merge itself MUST NOT be
  affected. The copy MUST pass the metadata checks of adoption, and MUST NOT be
  made when it could fill the disk.
- An unrecorded existing managed root MUST be inspected and independently
  verified before transition preparation, candidate Git execution, permission
  changes, link publication, stamps, or manifest writes. Verification MUST use
  a private environment-cleared Git quarantine, fetch only the configured
  GitHub repository's remote default branch, and require the candidate attached
  branch, HEAD, copied index, complete worktree, file types, executable modes,
  and blob bytes to match that fetched revision. Git MUST NOT receive candidate
  config, refs, object storage, hooks, index path, or worktree paths while
  establishing this proof.
- Adoption MUST reject and preserve foreign, malformed, dirty, divergent,
  unsupported, or concurrently replaced roots. A fresh remote stamp MUST NOT
  bypass adoption verification.
- An unrecorded repo containing executable files directly under `bin/` MUST
  have an explicit configured command; that command MUST be a tracked
  executable regular file. Asset-only repos remain adoptable without one.
- A selected development path MUST itself be the checkout root. For a
  canonical GitHub configuration, both the raw and Git-effective origin MUST
  canonicalize to that repository. For another explicit
  `SHDEPS_<NAME>_REPO` override, both origins MUST exactly match the configured
  value. An explicitly configured command MUST be a tracked `100755` regular
  blob at `HEAD` and a live regular executable. Dirty edits to already tracked
  index/worktree content remain supported and MUST NOT be represented as an
  exact-revision proof. GitHub URL identity MUST match the versioned
  Actions-owned `tests/fixtures/github-repo-identity-v1.tsv` vectors.
- Fresh clones use shallow clone behavior.
- Private repo clone failures over HTTPS should fall back to normal GitHub SSH
  clone where possible.
- Adoption's SSH fallback MUST ignore user and system SSH configuration, MUST
  require an existing trusted GitHub key in `~/.ssh/known_hosts`, MUST NOT
  accept a new host key, and MAY pass through only a validated agent socket
  outside the candidate checkout.
- Every executable directly under the repo `bin/` dir is linked into
  `$SHDEPS_BIN_DIR`.
- Existing regular files in `$SHDEPS_BIN_DIR` MUST be preserved.
- Replacing an owned managed checkout, including transitions in both
  directions between a managed directory and a development symlink, MUST use a
  same-parent recoverable transaction under the shared checkout lock. Recovery
  MUST roll back an absent stable path, finish the exact desired publication,
  or preserve a new real checkout generation published by the checkout
  installer while retiring only Shdeps-owned backup state. Publication into an
  absent/unowned root and transaction rollback MUST use atomic no-replace
  semantics and MUST preserve and reject any late destination.
- Shdeps MUST fail closed when the checkout installer's sibling
  `.install.transaction` remains after lock acquisition. The installer is the
  sole parser and recovery owner for that format.
- Bin links are tracked. Reconciliation MUST inventory desired commands and
  publish exact intended link/target recovery authority before live mutation,
  publish desired links before retiring stale links, atomically persist a
  superset recovery ledger, and then atomically persist final ownership.
  Cleanup MUST recognize every exact desired link that became live before an
  interruption; the next update publishes any remaining desired commands and
  converges the ledger without deleting a previously live desired command
  first.
- A regular command path MUST remain unmodified even when stale `.binlinks`
  state names it, and MUST be removed from final Shdeps ownership. This rule
  applies to the path type observed during the state-locked Shdeps operation;
  unrelated processes concurrently replacing the same public path are outside
  the cooperative serialization contract.
- Extras are discovered and linked.

### `github:release`

Behavior:

- Dependency name is GitHub `owner/repo`.
- `.git` suffix spelling is canonicalized.
- Latest release JSON is fetched from GitHub API unless cached/prefetched.
- When that fetch fails for a usable installed command (rate limit, outage)
  and `--reinstall` is not set, the command MUST be kept, the failure MUST stay
  non-fatal and MUST NOT refresh the release stamp, and the item MUST produce a
  structured warning in human and JSONL output; it MUST NOT be reported as
  current.
- Runtime GitHub credential precedence is `GH_TOKEN`, then `GITHUB_TOKEN`, then
  the first line of the file named by `SHDEPS_GITHUB_TOKEN_FILE`, then
  `gh auth token`. An unusable file MUST fall through, not fail the run.
- `GH_TOKEN` support is a compatibility-safe expansion over the Bash reference.
  It lets CI and fleet bootstrap provide an explicit token without depending on
  the host's `gh` login state, while preserving public unauthenticated release
  behavior when no token is available.
- Current Bash sends the auth token to GitHub release API JSON requests, but
  direct asset downloads and fallback `HEAD` probes do not currently attach
  that token. Authenticated asset download support is a compatibility-safe
  improvement for private repos and rate-limit handling, but tests must keep
  public unauthenticated asset behavior intact.
- Asset matching is multi-pass and MUST preserve current preference behavior:
  standalone binary, then tar archives, then zip archives.
- Matching considers OS, architecture, libc on Linux, command name, and common
  naming conventions.
- Metadata assets such as checksums/signatures are skipped as install assets.
- With `SHDEPS_REQUIRE_RELEASE_CHECKSUM=1`, after selecting a release asset,
  fail before downloading or publishing it if the selected asset has no
  recognized published checksum candidate. Existing checksum verification
  MUST succeed before publication. This applies to the custom-hook API and
  release folders as well as ordinary installs. An installation already
  found current does not require another download.
- Archives supported by current behavior include tar gzip/xz/bzip2/zstd, tgz,
  tzst, zip, compressed singles, and raw binaries.
- Current Bash delegates archive extraction to `tar`/`unzip` and does not
  explicitly reject unsafe archive paths before extraction. The Rust port MUST
  add safe extraction as an intentional security hardening, while preserving
  behavior for normal safe archives.
- Archive assets replace only their own public-command symlink and preserve
  any other launcher: a regular file, or a symlink Shdeps did not publish
  (such as a dotfiles overlay link created before the first install). A
  symlink is the archive's own only when its immediate target, lexically
  normalized against the link's directory, lies inside one of the
  dependency's roots (its logical path, its canonical or physical spelling,
  the release behind a parked root link, or the standalone installer's
  control directory for this dependency, where an interrupted fallback
  switch's pin lives) or inside the managed root of any row the manifest
  still records (a renamed dependency or a command moved from another
  method), spelled logically or through the physical install base as Shdeps
  writes and prune recognizes those links, never through a root link's
  target such as a repo's development clone. The final resolution is
  deliberately ignored, so a client chain that ends in the root is preserved
  while a dangling link into a removed root is replaced; this is the same
  immediate-target test prune and method-transition cleanup use to delete
  links. The decision is derived from the filesystem and manifest and adds no
  manifest, ledger, or journal field. A link into a root nothing records
  (for example under a previous `SHDEPS_INSTALL_DIR`) is indistinguishable
  from a client's and is preserved. A preserved symlink launcher is
  never recorded in the bin-link ledger, never re-pointed by the fallback
  switch, and never used as version evidence once a release is recorded:
  freshness probes the command inside a marked root (or the standalone
  installer's adoptable root), found by the install's own binary search
  without following links, and treats a missing payload as not installed.
  A recorded release whose root (and parked root link) is gone behind such a
  launcher is reinstalled rather than refused, since the launcher cannot be
  replaced, unless the link's immediate or resolved target lies in a marked
  archive root or a directory named like this root elsewhere (a relocated install base),
  which is this dependency's old command and keeps the refusal. One whose root
  (and parked root link) is gone behind Shdeps' own link into that root, as a
  run killed between the renames of the switch leaves it, is reinstalled too:
  nothing else brings the command back. That link must really dangle, and the
  owner directory must not itself be a dangling link; `health`
  applies the same predicate so the two cannot drift. Clients can require this contract with
  the `release-archive-symlink-launcher-preservation-v1` capability; older
  Shdeps lacking it replaces such links on install. Raw and compressed
  single-binary assets retain the Bash behavior
  of replacing the requested public `bin_path`. Automatic transitions between
  archive and single-binary layouts MUST fail closed: the layouts own different
  paths, and safe conversion would require a durable multi-path transaction.
  Compatibility tests MUST keep both sides explicit.
- A root published by the cgraf78/actions standalone release installer
  (`<owner>/<repo>` linking exactly to `.<repo>-standalone/current`, with the
  installer's owner marker, a `current` link to one `releases/<name>` entry,
  matching `.<repo>-install.json` metadata, current-user ownership of its
  directories and files, and no installer lock) is an archive layout owned by
  a known installer, not an unknown one. Updates MUST adopt it through the
  normal staged switch even when the installed release is current, and MUST
  NOT classify a root that is already a marked Shdeps archive. Replacing a
  symlinked root MUST NOT expose a missing root where the filesystem can
  exchange two paths atomically, and MUST NOT attempt the exchange on Android,
  where older seccomp policies kill the process. Otherwise a public command
  symlink resolving through the root (or an absent one) MUST first point at
  the binary it currently runs, and the root link MUST be parked under a
  fixed, Shdeps-reserved name so the next archive install recognizes and
  finishes the interrupted switch and retires the parked link. An installer
  lock beside the installer's root MUST block the update with a specific
  detail. A client launcher in front of that root, a regular file or a
  symlink whose immediate target lies outside the dependency's roots, does
  not block adoption and is preserved by it. Raw assets over that layout are
  a fail-closed format change
  (previously the raw install replaced the public link). The installer's
  private directory is left in place.
- Archive roots reserve `.shdeps-release-layout` for ownership metadata. An
  upstream archive containing that path MUST be rejected rather than having
  payload data overwritten or later mistaken for shdeps-owned state.
- Extras are discovered and linked from extracted installs.

### Release folder

With `SHDEPS_RELEASE_DIR` set and not empty, every release request of `update`,
`self-update`, `list`, `check`, `prune`, and the hook helper MUST be answered from
that folder:

```text
SHA256SUMS                          "<64 hex digits>  <relative path>" lines
<owner>/<repo>/releases.json        reply of the releases API
<owner>/<repo>/<tag>/<asset name>   assets
```

`<owner>/<repo>` is the configured name, whatever name the addresses in
`releases.json` have.

- The command MUST stop with exit status 1 before any change when the path is
  relative, is not a real directory, or `SHA256SUMS` is missing, empty, or
  malformed, and when another user owns or can write to either of them.
- Every file MUST be checked against its line in `SHA256SUMS` in the same bytes
  that are used. Links and files without a line are refused. Such a file fails
  its own dependency only.
- There MUST NOT be a fallback, neither to GitHub nor to the folder. No token is
  looked up, and `curl` is not a prerequisite.
- Freshness stamps, cached release lists, cached methods, and records of
  releases that did not start MUST NOT be written, and only the cached method is
  read, as a hint for a dependency that the folder does not have. An installed
  release removes the stamps and the cached list, so that an older answer of
  GitHub cannot undo it.
- A dependency without an entry keeps its command and its method. Without an
  installed command it fails.
- A release whose leading version numbers are lower than those of the installed
  command, whatever method installed it, is kept back with a warning.
  `--reinstall` overrides that.
- `update` fails when the folder holds a damaged release of shdeps itself.
- `update` and `self-update` MUST name the folder on stderr, in quiet mode too.
  An update that a hook runs does not repeat it.

All other rules of `github:release` and of `self-update` apply unchanged.

### `cargo`

Behavior:

- Runs `cargo install --locked --root "$SHDEPS_INSTALL_DIR/<name>" <name>`.
- `--reinstall` passes force behavior to cargo.
- Public binary path is `$SHDEPS_INSTALL_DIR/<name>/bin/<cmd>` symlinked into
  `$SHDEPS_BIN_DIR/<cmd>`.
- Missing `cargo` warns and skips affected deps without aborting unrelated deps.

### `go`

Behavior:

- Runs `GOBIN="$SHDEPS_INSTALL_DIR/<name>/bin" go install <name>@latest`.
- `cmd` defaults to basename of module path.
- Missing `go` warns and skips affected deps without aborting unrelated deps.

### `uv`

Behavior:

- Runs `uv tool install <name>` with:
  - `UV_TOOL_DIR=$SHDEPS_INSTALL_DIR/<name>/tools`
  - `UV_TOOL_BIN_DIR=$SHDEPS_INSTALL_DIR/<name>/bin`
- `--reinstall` passes force behavior to `uv`.
- Missing `uv` warns and skips affected deps without aborting unrelated deps.

### `npm`

Behavior:

- Runs `npm install -g --prefix "$SHDEPS_INSTALL_DIR/<name>" <name>`.
- `--reinstall` passes force behavior where current helper supports it.
- Missing `npm` warns and skips affected deps without aborting unrelated deps.

### `custom`

Behavior:

- No built-in install root.
- Hook file is required for useful behavior.
- Missing hook file skips silently during update.
- Missing `exists()` warns and skips.
- If `exists(name)` succeeds and reinstall is not active, install is skipped and
  manifest is updated.
- If `exists(name)` fails or reinstall is active, `install(name)` runs when
  defined.
- If `install(name)` is absent after `exists(name)` reports missing, current
  Bash skips without writing a manifest entry and returns success for that dep.
- Successful `install(name)` marks dep changed and writes manifest.
- Failed `install(name)` warns and causes update to return failure after other
  independent deps are attempted.

## Ownership Policy

shdeps MUST centralize ownership decisions. This table is normative:

| Artifact | Owned by shdeps? | Removal rule |
| --- | --- | --- |
| manifest row | yes | remove on prune/method transition |
| TTL/rev stamps | yes | remove on prune/method transition |
| symlink recorded in `.binlinks` | yes | remove on relink/prune/transition |
| symlink recorded in `.links` | yes | remove on relink/prune/transition |
| regular file in `$SHDEPS_BIN_DIR` not created as symlink | no for link helpers and archive release installs; raw/compressed-single `github:release` is an exception | preserve for symlink-based installs; a raw/compressed-single release may replace the requested `bin_path` |
| `github:repo` install symlink to local dev clone | symlink yes, target no | remove symlink only |
| local dev clone under `$SHDEPS_GIT_DEV_DIR` | no | never remove |
| install dir under `$SHDEPS_INSTALL_DIR/<name>` | yes for non-local managed methods | remove on prune/transition |
| package-manager package | no | never uninstall |
| hook-created artifact | unknown | hook `uninstall()` owns cleanup |
| shdeps release-installed binary/wrapper/extras | yes | self-update/uninstall may replace/remove |

When ownership is ambiguous, shdeps SHOULD preserve files and warn rather than
delete. The raw/compressed-single `github:release` public binary write path is
the main known exception, and any behavior change there needs an explicit
compatibility test because a caller may rely on reinstall replacing a stale
binary at `$SHDEPS_BIN_DIR/<cmd>`.

## Method Transitions

If a configured dependency's method differs from its manifest method:

- It is not an orphan, unless every same-name entry provably excludes this
  host (see Orphans And Prune).
- shdeps MUST record a durable method-transition journal before installing
  new method artifacts: the old manifest row, the configured target (method,
  cmd, aliases, filter, custom hook fingerprint), and the phase. The journal
  lives in `$SHDEPS_STATE_DIR/.method-transitions-v1/<sha256(name)>.json`
  next to a prepared manifest holding the staged ownership evidence at
  `<sha256(name)>.manifest` in the same directory.
- Filesystem identities recorded in any recovery journal (this one, the
  public-command and repository-root transition records, and the prune hook
  records) MUST still match after a reboot that renumbers the device
  (`st_dev`) under an unchanged object: a recorded object matches when its
  inode matches and either its device matches or its birth time is known
  and no later than the journal's modification time. Without a birth time
  (Android, filesystems that store none) the device MUST match exactly.
  Journal formats stay unchanged so older releases can still read them.
- Before a journal is created or an installer runs, `update` MUST refuse to
  move a dependency off a managed `github:repo` checkout, or to replace that
  checkout with a development link, while HEAD, a local branch, or the stash
  holds commits that no remote-tracking ref contains. Only that dependency
  fails. Commits that HEAD's reflog shows arriving by clone or by Shdeps' own
  fast-forward are upstream's, as are those at the shallow boundary, so a
  rewritten upstream of a shallow clone does not count. Before it refuses,
  update fetches once with a time limit, because commits may have been
  published from another clone. Commits inside a submodule and on the detached
  HEAD of a linked worktree are not looked for.
- Stageable methods (repo clones, release downloads) MUST stage the new
  artifact in a private location and verify it is present and runnable
  before the manifest swap.
- Package (`pkg`) and custom installers are NOT stageable: they mutate live
  system state (package-manager databases, arbitrary hook output) that
  cannot be staged before side effects. Their journals instead record the
  exact operation started so a later run resumes or verifies it rather than
  repeating blind side effects. A `pkg` journal MUST bind the exact
  normalized installer identity (package manager, Android/runtime selector,
  resolved package). Retry under a different identity MUST fail closed
  before any package query, as MUST a legacy journal without that binding.
- Once the new method is installed and verified, shdeps MUST atomically swap
  the manifest row (and bin symlink for link-based methods) to the new
  method and advance the journal phase: `Prepared` -> `Installing` ->
  `Installed` -> `ManifestCommitted`.
- After the swap, shdeps MUST clean old non-`pkg` managed artifacts (old
  install root, old `.links`/`.binlinks` entries, old TTL/rev stamps).
  Custom transitions exact-clean only snapshot paths that still match the
  saved pre-install state; changed or ambiguous paths are preserved and the
  journal is retained for a later retry.
- If cleanup fails after a successful swap, the system MUST remain usable:
  the new method works, and the leftover artifacts are reported as
  orphaned-leftover via the verbose log. A subsequent `shdeps update` or
  `shdeps prune` MUST re-attempt cleanup. Cleanup failure MUST NOT roll back
  the swap.
- Recovery on a later run MUST classify each journaled transition against
  the live manifest: `Prepared` with the old row still live is abandoned
  and its journal retired (nothing was installed yet); `Installing`
  re-validates configuration and installer identity before resuming. An
  `Installing` journal whose configured target no longer matches MUST fail
  closed with a named remedy: restore the matching config entry and retry,
  or verify installed state, remove the stale `<sha256(name)>.json` (and
  `.manifest`) record from `.method-transitions-v1/`, and retry. In `update`
  such a refusal (a changed target, a changed installer identity, or an
  interrupted clone) MUST fail only the dependency that owns the journal:
  its entry leaves the run, its old row and journal stay, and unrelated
  dependencies are updated. `prune` still refuses as a whole. The one
  exception targets the bare-`github` resolution flip: a `github:release` ->
  `github:repo` journal whose config line now resolves (or was edited) back
  to the old `github:release` row, with the method the only difference, MUST
  be retired without running any installer or cleanup, but only when the old
  proven archive root's captured generation, the public command link into
  it, the absence of any repository transaction at that root, and an
  unstaged (or already removed) prepared manifest together prove nothing was
  replaced. An interrupted `<root>.tmp.<pid>` clone beside the root is never
  removed; recovery fails closed naming it. Every other method pair keeps
  failing closed;
  `Installed` re-verifies the prepared ownership evidence before swapping;
  `ManifestCommitted` (or a live manifest already showing the journaled new
  row) re-attempts old cleanup. A live manifest matching neither the old
  nor the journaled new row MUST fail closed.
- `pkg` transition MUST clear tracking but MUST NOT uninstall system packages.
- Hook `uninstall(name)` MAY run as part of post-swap cleanup when present.
  It runs in the same isolated-subprocess regime as other hook phases.

This order avoids the "remove-then-install" failure mode where a failed new
install leaves the dependency entirely absent. Add a fixture test that simulates
cleanup failure mid-transition (e.g., chmod the old install root read-only after
swap) and asserts: (1) `shdeps check <name>` reports installed against the new
method, (2) `shdeps update` re-attempts cleanup on next run, (3) no manifest
corruption.

A release install that changed nothing (metadata unavailable, no asset, a
damaged asset, a release that does not start, a full disk while staging) MUST
leave the old method's manifest row, files, and command alone, and MUST close the
journal that this run opened. An installed command of another method is not the
release, even when it reports the same version, if that method has an install
root of its own. While a journal for a change to
`github:release` is open and no release metadata can be had, a bare `github`
entry MUST resolve to `github:release`, because nothing else can finish the
change.

## Orphans And Prune

A manifest entry is orphaned when no config entry with its dependency name
can be active on this runtime: the name is absent from the current config set,
or every same-name entry's filter provably rejects this host. Update and
status skip filtered entries, so prune is the only path that retires such
rows.

- Ownership is by name, not method. A same-name entry that may be active
  under another method is a method transition owned by update, not an orphan.
- Only stable identities prove exclusion, because cron runs `prune -y`
  unattended: an `os:` mismatch always does, an `mgr:` mismatch only once a
  package manager was detected (an empty value, e.g. a cron PATH without brew,
  proves nothing), and a `host:` mismatch never does (hostnames can be empty
  or drift, e.g. macOS DHCP names). Remove host-scoped leftovers by removing
  the config entry.
- While a method-transition journal is pending, rows orphaned only by filters
  are kept so the journal keeps its old row.
- `pkg` orphans still only drop shdeps tracking and never uninstall packages.

Prune MUST list orphans before removal unless quiet behavior skips action.
Prune MUST re-read config (with the same presence rule and `github`
resolution) after it acquires the state lock and before recovery or removal,
so the mutating phase never acts on a config snapshot taken before a long
lock wait. The re-read takes no additional lock. The mutating phase MUST NOT
remove anything outside the orphan list the preview showed (and the prompt or
`-y` accepted); if the locked orphan set grew, prune removes no orphans and
exits 1 so the next run re-previews.
Prune MUST remove manifest rows after cleanup attempts, except when an
existing `uninstall()` hook fails or cannot be sourced: prune then keeps the
row and skips built-in cleanup so a later prune retries the hook, and exits 1
(or, for a hook deferred because it needs sudo without a terminal, exits 0
with one warning).
To release such a row, fix the hook, run `shdeps prune` interactively when the
hook needs sudo, or delete the hook file (its cleanup is then skipped).

Before running an orphan's hook, prune durably records the pre-hook cleanup
evidence under `$SHDEPS_STATE_DIR/.prune-hooks-v1/` and marks the record once
the hook succeeds. A later prune of the same row (after a failed hook, crash,
or signal) reuses that evidence and does not rerun a completed hook, so files
the hook installed are never adopted as orphan-owned. The record is retired
with the manifest row; a record whose exact row is gone or was rewritten is
discarded.

## Hook ABI

Hook path:

```text
$SHDEPS_HOOKS_DIR/<name>.sh
```

For dependency names containing `/`, hook paths are nested. Examples:

```text
hooks.d/cgraf78/ds.sh
hooks.d/github.com/junegunn/fzf.sh
```

Hook functions:

| Function | Required? | Meaning |
| --- | --- | --- |
| `exists(name)` | required for `custom` | returns success when custom dep is present |
| `version(name)` | optional | prints version string |
| `install(name)` | required for installable `custom` deps | performs custom install |
| `post(name)` | optional | runs after changed dep installs |
| `uninstall(name)` | optional | reverses hook-created artifacts during prune/transition |

Execution environment:

- Hooks receive the dependency name as `$1`.
- Hooks inherit the invoking environment, including `SHDEPS_CONF_DIR`,
  `SHDEPS_HOOKS_DIR`, `SHDEPS_STATE_DIR`, `SHDEPS_INSTALL_DIR`,
  `SHDEPS_BIN_DIR`, force/reinstall flags, and `PATH`.
- Current Bash sources hooks in the current shell and current working
  directory. Rust hook subprocesses SHOULD preserve the caller's working
  directory and environment for compatibility.
- Hooks may rely on filesystem/process side effects and public `shdeps_*`
  helper calls. They SHOULD NOT rely on accidental shell variable leakage
  between separate hook invocations; Rust subprocess isolation will not preserve
  that as shared mutable process state.

Isolation:

- Hook functions MUST NOT leak between dependencies.
- The implementation MUST unset or isolate `exists`, `version`, `install`,
  `post`, and `uninstall` between hook executions.
- Hook source failures MUST preserve current command-specific behavior:
  `update`, `post`, `prune`, and method-transition cleanup warn and continue;
  `list` and `check` currently suppress hook source errors and treat the custom
  dep as missing unless `exists(name)` is successfully loaded and returns
  success.
- `post(name)` failures MUST NOT abort update: remaining dependencies and post
  hooks still run and the dependency is reported as failed. The failed post's
  pending obligation MUST be retained so the next update retries it (at most
  once per run); see the hook coordination rules below.

Bash compatibility:

- Hook code MUST have access to the public Bash `shdeps_*` helpers.
- In Rust, hooks run in Bash subprocesses with a compatibility prelude.
- Hook coordination records read by Rust MUST be treated as untrusted input.

## Bash API

`shdeps.sh` is sourceable and MUST define a public API section. Every
top-level function named `shdeps_*` in that section is public Bash API.
Wrapper-private names and globals are implementation details unless explicitly
promoted in a future spec revision.

The stable Bash API is:

| Function | Stdout | Return contract |
| --- | --- | --- |
| `shdeps_version` | `shdeps YYYYMMDD-HHMMSS-<8hex>` | `0` when version resolved, non-zero if no concrete commit is available |
| `shdeps_update [args...]` | human logs | `0` on successful update, `1` on runtime/install failure |
| `shdeps_self_update [dir]` | human logs/warnings | non-zero when the target is not self-updatable; current Bash returns success for dirty-tree skips and non-destructive pull failures |
| `shdeps_load` | configured dependency count | `0`; callers should prefer the count/output contract |
| `shdeps_prune [-y] [--dry-run]` | human logs | same behavior as `shdeps prune` |
| `shdeps_platform_match <spec>` | none | predicate: `0` match, `1` mismatch |
| `shdeps_host_match <spec>` | none | predicate: `0` match, `1` mismatch |
| `shdeps_filter_match <spec>` | none | predicate: `0` match, `1` platform mismatch, `2` host mismatch |
| `shdeps_platform` | normalized platform string | `0` |
| `shdeps_force` | none | predicate: `0` when force mode active, `1` otherwise |
| `shdeps_reinstall` | none | predicate: `0` when reinstall mode active, `1` otherwise |
| `shdeps_pkg_mgr` | current detected package manager or empty string | `0`; MUST read the already-detected manager. MUST NOT trigger detection. Detection is owned by `update`/`list`/`check` paths; on-demand detection from this helper would fork the package-manager probe chain for every hook call, break perf budgets, and risk inconsistent answers if env mutates mid-update. Returns empty string if detection has not happened yet in the current process or its parent `__api` runtime context. |
| `shdeps_pkg_install <package>` | human logs | `0` only when the package install succeeds |
| `shdeps_pkg_install_for_mgr <mgr:package>...` | human logs | `0` when a spec for the active manager installs successfully |
| `shdeps_require_sudo` | sudo prompt/output as needed | `0` if root or sudo was obtained |
| `shdeps_install_dir` | install root path | `0` |
| `shdeps_git_dev_dir` | local dev clone root path | `0` |
| `shdeps_bin_dir` | public bin dir path | `0` |
| `shdeps_dep_root <name>` | dependency root path | same behavior as `shdeps dep-root` |
| `shdeps_dep_path <name> <rel>` | dependency-relative path | same behavior as `shdeps dep-path` |
| `shdeps_dep_file <name> <rel>` | readable regular file path | same behavior as `shdeps dep-file` |
| `shdeps_dep_source <name> <rel>` | sourced file output, if any | sources into the current Bash process; returns the sourced file status |
| `shdeps_link_extras <name> <dir>` | normally none | `0`; discovers and tracks extras symlinks |
| `shdeps_unlink_extras <name>` | normally none | `0`; removes tracked extras symlinks |
| `shdeps_github_release_install <name> <cmd> [owner/repo] [bin_path]` | human logs | `0` only when release install succeeds or is already current |
| `shdeps_curl <curl-args...>` | curl stdout/stderr | curl exit status, with bounded connect/stall handling and transient retries |
| `shdeps_log <message...>` | log line when enabled | `0` |
| `shdeps_warn <message...>` | warning line to stderr when logging is enabled | `0` |
| `shdeps_log_warn <message...>` | warning line to stderr when logging is enabled | `0` |
| `shdeps_log_ok <message...>` | success log line | `0` |
| `shdeps_log_dim <message...>` | low-importance log line when enabled | `0` |
| `shdeps_log_header <message...>` | header log line when enabled | `0` |
| `shdeps_mark_changed <name>` | none | `0`; records that `post(name)` should run in the current update context |

Mutating hook subprocesses MUST remain detached from the controlling terminal
with stdin closed. If `shdeps_require_sudo` cannot authenticate with `sudo -n`
inside `install`, `post`, or `uninstall`, it MUST signal the attached parent.
The parent pauses live progress, performs the interactive sudo authentication,
and retries that hook exactly once. `SHDEPS_QUIET=1` MUST suppress both the
prompt and retry. Without a controlling terminal, `update` MUST NOT run sudo
for a hook's request (it cannot read a password there and would only log
another failed authentication after the hook's own `sudo -n` probe) and MUST
NOT retry the hook: a `post` obligation is deferred (it stays pending, is
reported as one warning per run, counts as a warning rather than a failure,
and does not affect the exit status) and a custom `install` fails. In quiet
mode `shdeps_require_sudo` MUST still return 1 without ending the hook, so
fallback paths keep working, but it records a "sudo unavailable" note on the
same request channel; when such a `post` then exits nonzero on its own (not by
timeout or signal) in an `update` without a controlling terminal, it MUST be
deferred the same way, keeping any hook-authored failure detail in the warning
because the note cannot prove sudo caused the failure (with a terminal it
remains a failure). `prune` applies the same rules to `uninstall`: without a
controlling terminal it MUST NOT run sudo for a hook's request, and an
`uninstall` that requested sudo or failed after the quiet note keeps its row
and prune journal for a later prune, is reported as one warning per run, and
does not make prune exit nonzero. Without a terminal, the text warning for
deferred posts (`update`) or uninstalls (`prune`) MUST be printed only when
the deferred set gains an entry since the last run (an entry is the name plus
the hook's failure detail, so a changed detail counts as new), tracked in
`$SHDEPS_STATE_DIR/.deferred-posts` and `.deferred-uninstalls` (cleared when
nothing is deferred, so a recurrence is announced again); terminal runs always
print it, JSONL `warning` events are always emitted but never mark an entry as
announced, and `prune --dry-run` lists recorded deferred uninstalls every
time. Calls outside this hook handshake retain the direct helper's
normal prompt behavior. Since retry restarts the hook function, hook authors
MUST call `shdeps_require_sudo` before any side effect. If the first install
attempt changes `exists()` before requesting sudo, the retry MUST fail closed
rather than accepting partial state or invoking `install()` twice.
When a parent terminal renderer consumes `SHDEPS_PROGRESS=jsonl`, it may set
`SHDEPS_PROGRESS_PROMPT_ACK` to a private FIFO it creates. Shdeps MUST open and
validate the nonblocking read end before flushing each `prompt` event. The
consumer MUST then suspend or clear its renderer, open the FIFO
write-only/nonblocking, and write the exact token `ready\n`; the token alone
completes the acknowledgement, so the writer MAY stay open across prompts and
closing is optional. `ENXIO` means no live acknowledgement reader remains. Shdeps waits at most five seconds
before writing a visible prompt status to `/dev/tty` and invoking sudo. An
unset variable preserves standalone JSONL behavior without an acknowledgement
wait. Consumers MUST probe `prompt-fifo-reader-before-event-v1` before relying
on this ordering because older wrapper-ABI-1 binaries may emit the event before
opening their reader.

With `SHDEPS_PROGRESS=jsonl`, an update that installs dependencies in parallel
and has finished none of them for ten seconds MUST emit one `waiting` event
before the next one finishes. Other stages emit none. In the event,
`name` is the dependency that has been running for the longest time, and
`group`, `phase`, `label`, `done`, and `total` describe its group as in a
`phase` event. Consumers MUST ignore events they do not know.

Source mode default config dir:

- When sourced directly as a library, config defaults to `./shdeps` unless env
  overrides it.
- The CLI wrapper defaults to XDG config dir.

API compatibility requirements:

- Predicate helpers MUST preserve shell return status semantics.
- Path helper stdout MUST remain clean enough for command substitution.
- `shdeps_dep_source` MUST source into the current shell. It cannot be replaced
  by a subprocess-only implementation.
- Hook authors may call this API. Rust hook preludes MUST provide equivalent
  `shdeps_*` functions for hooks that run in Bash subprocesses.
- Public Bash functions may delegate to the Rust binary or bridge API, but their
  stdout, stderr, return status, and source-time side effects must match the
  Bash reference for supported behavior.

### Bash API Bridge Mapping

The Rust port MUST keep one authoritative mapping from each public Bash helper
to its Rust/library implementation and command bridge. This table prevents the
compatibility wrapper from becoming a second implementation with drift-prone
logic.

| Bash API | Rust API or module owner | CLI or bridge surface |
| --- | --- | --- |
| `shdeps_version` | `version()` | `shdeps version` |
| `shdeps_update` | `update()` | `shdeps update` |
| `shdeps_self_update` | `self_update()` | `shdeps self-update` |
| `shdeps_load` | `load()` | `shdeps __api load-count` |
| `shdeps_prune` | `prune()` | `shdeps prune` |
| `shdeps_platform_match` | `platform_match()` | `shdeps __api platform-match <spec>` |
| `shdeps_host_match` | `host_match()` | `shdeps __api host-match <spec>` |
| `shdeps_filter_match` | `filter_match()` | `shdeps __api filter-match <spec>` |
| `shdeps_platform` | `platform()` | `shdeps __api platform` |
| `shdeps_force` | `RuntimeEnv::force` | `shdeps __api force` |
| `shdeps_reinstall` | `RuntimeEnv::reinstall` | `shdeps __api reinstall` |
| `shdeps_pkg_mgr` | cached `RuntimeEnv::pkg_mgr` (read-only) | `shdeps __api pkg-mgr` (reads cached value; does NOT trigger detection) |
| `shdeps_pkg_install` | `pkg_install()` | `shdeps __api pkg-install <package>` |
| `shdeps_pkg_install_for_mgr` | `pkg_install_for_mgr()` | `shdeps __api pkg-install-for-mgr <mgr:package>...` |
| `shdeps_require_sudo` | `pkg::require_sudo()` | `shdeps __api require-sudo` |
| `shdeps_install_dir` | `RuntimeEnv::install_dir` | `shdeps __api install-dir` |
| `shdeps_git_dev_dir` | `RuntimeEnv::git_dev_dir` | `shdeps __api git-dev-dir` |
| `shdeps_bin_dir` | `RuntimeEnv::bin_dir` | `shdeps __api bin-dir` |
| `shdeps_dep_root` | `dep_root()` | `shdeps dep-root` and `shdeps __api dep-root <name>` |
| `shdeps_dep_path` | `dep_path()` | `shdeps dep-path` and `shdeps __api dep-path <name> <rel>` |
| `shdeps_dep_file` | `dep_file()` | `shdeps dep-file` and `shdeps __api dep-file <name> <rel>` |
| `shdeps_dep_source` | wrapper-owned current-shell sourcing | local Bash wrapper only |
| `shdeps_link_extras` | `link_extras()` | `shdeps __api link-extras <name> <dir>` |
| `shdeps_unlink_extras` | `unlink_extras()` | `shdeps __api unlink-extras <name>` |
| `shdeps_github_release_install` | `github_release_install()` | `shdeps __api github-release-install <name> <cmd> [owner/repo] [bin_path]` |
| `shdeps_curl` | bounded curl transport policy | local Bash/prelude helper |
| `shdeps_log` | `logging` | local Bash/prelude diagnostic helper or `shdeps __api log` |
| `shdeps_warn` | `logging` | local Bash/prelude diagnostic helper or `shdeps __api warn` |
| `shdeps_log_warn` | `logging` | local Bash/prelude diagnostic helper or `shdeps __api warn` |
| `shdeps_log_ok` | `logging` | local Bash/prelude diagnostic helper or `shdeps __api log-ok` |
| `shdeps_log_dim` | `logging` | local Bash/prelude diagnostic helper or `shdeps __api log-dim` |
| `shdeps_log_header` | `logging` | local Bash/prelude diagnostic helper or `shdeps __api log-header` |
| `shdeps_mark_changed` | `hooks` coordination state | hook prelude coordination record |

Bridge mapping rules:

- A Bash helper that returns a predicate status MUST delegate to a bridge
  command that exits with the predicate status directly. The wrapper must not
  parse stdout to recover boolean meaning.
- `shdeps_dep_source` is intentionally wrapper-owned because it must source the
  resolved file into the current shell. Rust may resolve the file path, but the
  final `.` operation must happen in the caller's Bash process.
- Logging helpers MAY stay local in the wrapper/prelude when they only format
  output from already-available env state. If Rust-owned log policy becomes more
  complex, add explicit bridge commands instead of duplicating formatting rules.
- `shdeps_mark_changed` in hooks MUST write a validated hook coordination
  record. It cannot be a normal subprocess command that tries to mutate parent
  Rust memory.
- Any bridge command added for this table is compatibility surface for the
  wrapper and hook prelude, even if it remains hidden from user help.

## Native Rust API

The native Rust API is the stable API for Rust callers of the `shdeps` crate.
It mirrors the same operations as the CLI and Bash API, but uses Rust domain
types and structured errors rather than shell strings and process statuses.

Native Rust API names SHOULD be idiomatic and unprefixed:

```rust
pub fn version() -> Result<Version>;

pub fn load(config: &Config) -> Result<Vec<Dependency>>;
pub fn update(config: &Config, opts: UpdateOptions) -> Result<UpdateSummary>;
pub fn self_update(config: &Config, dir: Option<&Path>) -> Result<SelfUpdateSummary>;
pub fn list(config: &Config) -> Result<Vec<DependencyStatus>>;
pub fn check(config: &Config, name: &DependencyName) -> Result<CheckStatus>;
pub fn prune(config: &Config, opts: PruneOptions) -> Result<PruneSummary>;

pub fn platform(env: &RuntimeEnv) -> Platform;
pub fn platform_match(spec: &PlatformSpec, platform: &Platform) -> bool;
pub fn host_match(spec: &HostSpec, host: &HostName) -> bool;
pub fn filter_match(filter: &Filter, env: &RuntimeEnv) -> FilterResult;

pub fn dep_root(config: &Config, name: &DependencyName) -> Result<PathBuf>;
pub fn dep_path(
    config: &Config,
    name: &DependencyName,
    rel: &RelativeAssetPath,
) -> Result<PathBuf>;
pub fn dep_file(
    config: &Config,
    name: &DependencyName,
    rel: &RelativeAssetPath,
) -> Result<PathBuf>;

pub fn pkg_install(config: &Config, package: &PackageName) -> Result<()>;
pub fn pkg_install_for_mgr(config: &Config, specs: &[PackageSpec]) -> Result<()>;
pub fn link_extras(config: &Config, name: &DependencyName, dir: &Path) -> Result<LinkSummary>;
pub fn unlink_extras(config: &Config, name: &DependencyName) -> Result<UnlinkSummary>;
pub fn github_release_install(
    config: &Config,
    name: &DependencyName,
    cmd: &CommandName,
    repo: Option<&GitHubRepo>,
    bin_path: Option<&Path>,
) -> Result<InstallSummary>;
```

The crate/module path provides namespacing. Do not use `shdeps_` prefixes in
native Rust APIs unless a name would otherwise be unclear.

Rust public APIs MUST use rustdoc and structured domain types where practical.
At minimum, public types should cover:

- `Config`, `RuntimeEnv`, `UpdateOptions`, `PruneOptions`
- `Dependency`, `DependencyName`, `InstallMethod`, `CommandName`
- `Platform`, `PlatformSpec`, `HostName`, `HostSpec`, `Filter`, `FilterResult`
- `PackageManager`, `PackageName`, `PackageSpec`
- `GitHubRepo`, `RelativeAssetPath`, `ManifestEntry`
- summary/status types for update, self-update, list/check, install, linking,
  and prune
- a structured error type that preserves enough context to format current CLI
  and Bash-wrapper errors

The Rust API MUST NOT expose private Bash globals, worker coordination files, or
implementation-specific cache structs as stable types.

## Hidden Bridge API

Hidden commands under `shdeps __api` exist to support `shdeps.sh` and hook
preludes.

They are not user-facing CLI, but they are compatibility bridge surface.

The bridge command registry MUST be defined before the Bash wrapper cutover.
The initial registry SHOULD include only commands needed by public Bash API
functions and hook preludes:

- `version` — prints the wrapper-binary ABI version (currently `abi:1`). The
  wrapper invokes this once on source to negotiate compatibility (see
  Δ6). MUST be cheap; MUST NOT load config, detect package managers,
  source hooks, or touch the network. MUST be backwards-compatible: a
  wrapper from an older shdeps version MUST get a parseable response from
  any future binary.
- `capability <name>` — returns a machine-clean predicate status for one
  orchestrator-facing behavioral contract without tying callers to a release
  tag. `release-required-checksum-v1` guarantees that setting
  `SHDEPS_REQUIRE_RELEASE_CHECKSUM=1` requires a published checksum on new
  GitHub release asset installs. `owned-subprocess-cancellation-v1` guarantees
  that a parent signal is not acknowledged until Shdeps has sent TERM, applied
  bounded KILL escalation,
  drained output, and reaped each synchronously owned subprocess. Inherited
  terminal-using children retain the caller's session but run in an owned
  process group, temporarily receiving the controlling terminal foreground
  when available. Their retained process lineage is addressed without
  signaling the caller's group. An internal inherited boundary marker keeps
  ordinary descendants attributable after group/session changes and leader
  exit, while a private inherited descriptor proves the common no-descendant
  exit without a system-wide process scan. A process that deliberately strips
  the marker, closes the ownership descriptor, and daemonizes out of every
  owned topology is outside this synchronous subprocess contract.
  An open ownership descriptor vetoes an otherwise-empty cleanup proof, so a
  marker lookup failure cannot produce a false signal acknowledgement.
  Detached subprocesses receive the same attributed-lineage cleanup; adopted
  descendants are reaped directly where the kernel supports subreapers. Linux
  and Android can recover a direct adopted descendant that erased its marker
  and closed the ownership descriptor only when one active boundary owns the
  otherwise ambiguous adoptee. macOS reparents such a process away, so only
  marker-preserving or retained-group escapes can be attributed safely there.
  Linux and Android runtime-probe pidfd open, signal, and wait support before
  using exact escaped-process authority. With that authority, each initial or
  newly discovered member receives the catchable signal once. The portable
  fallback sends the catchable signal once to the retained group; a member
  created afterward is guaranteed only the bounded group KILL. Other Unix
  platforms retain safe process-group authority but never raw-signal an
  unpinned escaped PID. For descendants still evidenced by a retained group,
  an open ownership descriptor, a matching marker, or an already-observed
  pinned identity, a missing primitive, ambiguous ownership, or incomplete
  delivery/reap/drain produces diagnostics and status `1`, never a false
  `128+signal` acknowledgement. A descendant that removes every attribution
  channel and escapes all owned topology before its first observation is
  deliberately outside this contract and cannot be detected portably.
  Supervising callers negotiate this contract through the capability response,
  retain the exact Shdeps PID, and forward cancellation to it. The standalone
  CLI provides the same semantics without an opt-in mode.
  `prompt-fifo-reader-before-event-v1` independently guarantees that a
  configured prompt-ack FIFO has been opened and validated for nonblocking
  reads before the corresponding JSONL `prompt` event is flushed. This remains
  additive to wrapper ABI 1 so consumers can negotiate the ordering without
  rejecting older binaries for unrelated bridge calls. It is advertised only
  on Unix platforms, where the FIFO handshake is implemented.
  `release-archive-launcher-preservation-v1` guarantees that an archive
  release preserves a regular launcher at its public command, and
  `release-archive-symlink-launcher-preservation-v1` extends that to a
  symlink the archive did not publish (see `github:release` above).
- `adopt-release-archive-launcher <name> <cmd>` — explicitly resolves a
  pre-marker archive whose Shdeps-created public symlink was replaced by a
  regular consumer-owned launcher. It requires a matching `github:release`
  manifest plus either the exact legacy bin-link ledger entry or a live tracked
  secondary link, and is serialized by the normal Shdeps state lock. Historical
  link evidence is trusted only through this explicit migration command.
- `env-snapshot` — prints all wrapper-cacheable RuntimeEnv values
  (`install_dir`, `bin_dir`, `git_dev_dir`, `platform`, `pkg_mgr`,
  `force`, `reinstall`, `abi`) in a single subprocess call to amortize
  fork cost. Output is machine-clean `key=value` lines, one per line.
  The wrapper caches the result in shell vars and exports them so child
  shells skip the fetch. See Δ12. MUST NOT trigger package-manager
  detection (returns empty `pkg_mgr=` if not already detected, matching
  the `__api pkg-mgr` contract; see Δ13).
- `platform-match <spec>`
- `host-match <spec>`
- `filter-match <spec>`
- `platform`
- `force`
- `reinstall`
- `load-count`
- `pkg-mgr`
- `pkg-install <package>`
- `pkg-install-for-mgr <mgr:package>...`
- `require-sudo`
- `install-dir`
- `git-dev-dir`
- `bin-dir`
- `dep-root <name>`
- `dep-path <name> <rel>`
- `dep-file <name> <rel>`
- `link-extras <name> <dir>`
- `unlink-extras <name>`
- `github-release-install <name> <cmd> [owner/repo] [bin_path]`

Any bridge command that emits data for shell command substitution MUST keep
stdout machine-clean and send diagnostics to stderr.

Rules:

- Hidden commands MUST be documented near their Bash/prelude callers.
- Hidden commands SHOULD avoid output not required by their caller.
- Hidden commands SHOULD be tested through the wrapper behavior they support.
- Hidden commands MAY change only when the wrapper/prelude changes in the same
  release.

## Hook Coordination Protocol

Rust hook subprocesses cannot mutate the parent Rust process's in-memory
state directly, but they CAN mutate on-disk state through the same `__api`
bridge commands the wrapper uses. There is intentionally no versioned IPC
schema between hook and parent.

Design (deliberately simple):

- Hook-callable helpers that need Rust behavior are one-line shims invoking
  `command shdeps __api <name> "$@"`. Anything that mutates state
  (`shdeps_link_extras`, `shdeps_unlink_extras`,
  `shdeps_github_release_install`, `shdeps_pkg_install`,
  `shdeps_pkg_install_for_mgr`) runs as a fresh `__api` subprocess that
  acquires the state lock for its own short read-modify-write window and
  releases before returning. The parent re-reads state after the hook
  subprocess exits; no record-apply step is needed.
- `shdeps_mark_changed <name>` is the only helper whose effect must surface
  back into the parent's in-process update transaction. It writes a sentinel
  at `$SHDEPS_STATE_DIR/.changed-markers/<txn_id>/<name>` and a durable
  pending-post marker. The parent promotes any sentinel before deleting its
  transaction directory, including during cancellation; the next update also
  promotes abandoned transaction directories after an uncatchable exit.
  For a dependency with a configured entry whose filter matches this host,
  the pending marker is acknowledged only after the matching post hook ran,
  declined (exit 2), or was absent. A post that fails or cannot be sourced
  keeps its marker so the next update retries it; each update attempts a
  pending post at most once. When the package install of a `pkg` dependency
  fails, or needs sudo that a quiet run cannot get, its marker is kept without
  running `post(name)`, unless a custom `exists` or `install` hook marks it
  changed later in the same update. Any other dependency follows prune's
  ownership rule: with no manifest row (never installed here, or prune already
  removed it) the marker is acknowledged without running `post(name)`, which
  would recreate what `uninstall` removed; with a row and an entry that still
  owns it (its filter does not provably exclude this host, e.g. an unproven
  `host:` mismatch) the marker is kept without running `post(name)` or
  reporting failure; with a row but no owning entry (removed from config or
  provably excluded, not yet pruned) the marker is acknowledged without
  running `post(name)`: prune owns that install's cleanup, and a post could
  recreate what prune removes or run on an excluded platform. Prune itself
  removes a dependency's pending marker immediately before it removes that
  manifest row, so a marker never outlives its row there; the no-row rule
  above still covers markers left by older versions.
  `<txn_id>` is a unique identifier the parent generates per
  `shdeps update` and exports through `SHDEPS_UPDATE_TXN_ID`.
- Only the top-level state-lock holder recovers abandoned transaction
  directories and pending obligations. An update that re-enters under another
  Shdeps command's state lock (for example from a hook) MUST NOT promote or
  delete other `.changed-markers/<txn_id>` directories, and MUST NOT run or
  acknowledge obligations that were already pending when it started, even for
  a dependency it changes again; they belong to the outer command (or, after a
  crash, to the next top-level update). The nested run posts only the
  obligations it created.
- Logging helpers (`shdeps_log`, `shdeps_warn`, `shdeps_log_*`) write
  directly to stdout/stderr from the subprocess; the parent does not
  reformat. The wrapper one-liner discipline (see Code Quality requirements)
  keeps these consistent with parent output.

Hook update-transaction context propagation:

The parent MUST export the following environment variables to every hook
subprocess so the prelude and `__api` calls share context:

- `SHDEPS_UPDATE_TXN_ID`: opaque per-update identifier, used for the
  changed-markers directory.
- `SHDEPS_CURRENT_DEP`: the dependency name being processed (`$1` for the
  hook function is the same value; the env var lets `__api` calls pick it
  up without re-passing).
- `SHDEPS_HOOK_PHASE`: one of `exists`, `version`, `install`, `post`,
  `uninstall`. Used by `__api` for diagnostic context only; does not gate
  behavior.
- `SHDEPS_HOOK_ATTENDED`: `1` when the update has a terminal, else `0`. Hooks
  run in their own session and cannot tell themselves.
- `SHDEPS_HOOK_REINSTALL` (`install` only): `1` when the user asked for a
  reinstallation, else `0`. A release that the hook installs then replaces a
  command even if it does not start.

State-lock invariant (critical):

The parent holds the state lock across an update. Before forking a hook it
exports a reentry token bound to its exact PID; a direct hook child may then
invoke short `__api` mutations without reacquiring the parent's lock.
Independent commands and forged or stale tokens still take the real lock.
A regression test MUST cover this: a custom hook whose `install()` calls
`shdeps_link_extras` during `shdeps update` completes without deadlock. Real
lock acquisition remains bounded and cancellation-aware.

Why no versioned protocol:

A versioned JSON record protocol was considered and rejected in eng review.
The simpler delegation model removes the entire untrusted-input attack
surface (no record parser to harden, no schema-version negotiation, no
ad-hoc validation). It costs ~one extra fork per mutating helper call, which
is acceptable on hot paths because hooks already run in a subprocess.

## C ABI

No stable C ABI or `libshdeps.a` static archive is required for the initial Rust
port. The required reusable API is the Rust crate API.

A stable C ABI is not required until a real non-Rust consumer exists. If added,
it MUST define:

- prefixed exported symbols such as `shdeps_update`
- C header file
- ownership/freeing rules for returned memory
- error/status representation
- string encoding assumptions
- versioning policy

## Installer Contract

`install.sh` remains the stable install/bootstrap entry point.

### Invocation Mode Detection

`install.sh` MUST detect its invocation context and behave accordingly. This
is required because `install.sh` ships in three contexts: inside the release
archive, inside a git checkout, and piped from curl. Without detection, the
archive-extracted `install.sh` would helpfully re-download the same archive
from GitHub. See Δ-adjacent installer test fixtures.

Detection order:

1. **Bundled-archive mode.** If `$0`'s directory contains both a `shdeps`
   binary and a `.shdeps-install.json` file, treat the surrounding directory
   as a freshly-extracted release archive. Install from the local files; do
   NOT download.
2. **Source-checkout mode.** If `$0`'s directory contains `.git`,
   `install.sh`, and `shdeps.sh`, treat it as a developer source checkout.
   Preserve current git-pull / dirty-tree-skip behavior; do NOT download a
   release archive.
3. **Curl-pipe mode.** Otherwise (typical `curl … | bash` path), download
   the latest release archive for the host platform, verify checksum,
   stage, swap, write metadata.

Each mode MUST have a dedicated fixture test in CI.

### Release failure policy

Fresh default bootstrap MUST NOT clone and build a managed source checkout when
release-archive download fails. `shdeps` is distributed primarily as release
assets; silently falling back to source hides release-path bugs, introduces a
surprising Cargo requirement, and leaves `.git` / `.envrc` state on machines
that only asked for a CLI binary.

Source builds are allowed only when the caller explicitly selects source mode:
running `install.sh` from a real source checkout, pointing `SHDEPS_LIB` at one,
or keeping a local development checkout under `SHDEPS_GIT_DEV_DIR`.

### Source-Checkout Behavior

Source-checkout install mode MUST:

- require `git`
- clone `$SHDEPS_REPO` into `$SHDEPS_DIR` when missing
- pull an existing clean git checkout with `git pull --ff-only --quiet`
- skip dirty git checkouts without failing
- fail when `$SHDEPS_DIR` exists but is not a git repo
- source `shdeps.sh` from the installed checkout
- symlink `$SHDEPS_BIN` to the checkout's CLI wrapper
- link shdeps man page and completions when the library helper is available
- print PATH hint when the bin dir is not on `PATH`

Transparent legacy migration is required. Existing consumers, including
dotfiles flows that already source `install.sh --bootstrap`, must migrate from
the Bash-era implementation to the Rust implementation without changing their
config, hook files, environment variables, or bootstrap call site.

Migration requirements:

- Preserve `SHDEPS_DIR`, `SHDEPS_BIN`, `SHDEPS_LIB`, `SHDEPS_CONF_DIR`,
  `SHDEPS_HOOKS_DIR`, `SHDEPS_STATE_DIR`, `SHDEPS_INSTALL_DIR`,
  `SHDEPS_BIN_DIR`, and `SHDEPS_GIT_DEV_DIR` semantics.
- Preserve the sourceable `shdeps.sh` public Bash API. After migration, sourcing
  `shdeps.sh` must still define every public `shdeps_*` function.
- Preserve the existing `$SHDEPS_BIN` command path. Existing shells and scripts
  should keep invoking `shdeps` from the same path.
- Preserve the current `$SHDEPS_BIN` symlink contract: migration may update the
  symlink target or replace the target it already points at, but callers must
  not need to change `PATH` or command names.
- Preserve existing manifests, stamps, link state, config files, and hooks with
  no manual migration command.
- Skip automatic conversion for dirty git checkouts and leave the existing
  install usable, because a dirty checkout is treated as active
  development.
- Treat explicit source/development overrides conservatively. When bootstrap is
  using `SHDEPS_LIB` or `$SHDEPS_GIT_DEV_DIR/shdeps`, automatic release
  conversion SHOULD NOT rewrite that checkout unless the user explicitly asks
  for it. Those paths are developer-controlled source checkouts, not fleet
  installs.
- Stage the Rust binary/wrapper and metadata before switching the public
  symlink or wrapper behavior.
- Leave the previous install usable if binary download, checksum verification,
  extraction, smoke test, metadata write, or symlink replacement fails.
- Make the migration idempotent: rerunning `install.sh`, sourcing
  `install.sh --bootstrap`, or running `shdeps self-update` after a partial
  attempt must either complete migration or continue using the prior working
  install.
- Do not strand a currently running shell. A shell that already sourced an
  older implementation may keep those functions until the next bootstrap or
  shell session, but the on-disk install must remain internally consistent and
  the next bootstrap must see either the old working install or the fully
  staged Rust implementation.

The migration cannot rely on an old Bash installer re-executing newly pulled
installer code after `git pull`. The project therefore MUST ship either:

- a bridge release where the installed implementation remains functional but the
  installer/self-update path learns how to stage and activate the Rust binary,
  followed by the Rust-default release after fleet machines have had a chance to
  pick up the bridge; or
- a self-contained compatibility shim that remains functional when an old
  checkout pulls Rust-era files and the Rust binary is not installed yet.

Any chosen migration path MUST be covered by tests that start from a Bash-era
install and end with the Rust binary active through the same `SHDEPS_BIN` and
sourceable `shdeps.sh` entry points.

Converted installs MUST write install metadata describing the new install
method and enough previous-install context to debug or roll back conversion
failures. The metadata SHOULD identify that the install was converted from a
Bash-era git checkout when applicable.

Rust-era release install mode MUST:

- detect OS and architecture
- choose a supported artifact label
- download a matching release archive when possible
- verify SHA-256 when available
- stage files before replacing current install
- install `shdeps`, `shdeps.sh`, docs, man page, and completions
- symlink `$SHDEPS_BIN` to the installed binary
- write install metadata
- preserve the previous install if any step fails
- print PATH hint when the bin dir is not on `PATH`

Release install and self-update rollback MUST be implemented as a first-class
transactional workflow:

- discover current install ownership from metadata and filesystem state
- download and verify into a staging directory outside the live install
- smoke-test or validate staged files before changing live files
- replace live files with rename/swap operations where practical
- keep enough previous-install metadata to restore the old binary/wrapper if a
  later step fails
- clean staging directories after success or failure

Rollback logic should live in one installer/self-update module rather than being
open-coded across download, extraction, symlink, and metadata paths.

Sourceable bootstrap mode MUST:

- avoid leaking `set -e` or other strict-mode options into the caller
- find existing shdeps via `SHDEPS_LIB`, dev clone, installed dir, or fresh
  install
- source `shdeps.sh` so Bash API functions become available
- set up CLI/extras links
- avoid release freshness checks during normal bootstrap so callers can render
  their own UI before network work begins
- allow `SHDEPS_FORCE=1` to refresh release installs during bootstrap
- return success/failure to caller instead of exiting the caller shell

Uninstall mode MUST:

- unlink shdeps-owned extras before removing install dir
- remove `$SHDEPS_BIN` when it is the shdeps symlink
- remove `$SHDEPS_DIR`
- be idempotent

## Install Metadata

Release/source installs SHOULD write:

```text
$SHDEPS_DIR/.shdeps-install.json
```

Schema draft:

```json
{
  "schema": 1,
  "method": "release",
  "artifact_platform": "linux-x86_64-musl",
  "version": "20260523-184512-abc12345",
  "tag": "20260523-184512-abc12345",
  "commit": "abc1234",
  "repo": "cgraf78/shdeps",
  "converted_from": {
    "method": "git",
    "path": "/home/chris/.local/share/shdeps",
    "commit": "def5678"
  },
  "installed_at": "2026-05-23T00:00:00Z"
}
```

Allowed `method` values:

- `git`
- `release`
- `source-build`
- `manual`

Unknown schema or method MUST make release-style `self-update` fail clearly
without replacing files.

## Release Artifact Contract

Supported artifact labels:

- `linux-x86_64-musl`
- `linux-aarch64-musl`
- `android-aarch64`
- `android-x86_64`
- `macos-x86_64`
- `macos-aarch64`

WSL uses Linux musl artifacts.
Android aarch64 and x86_64 environments, including Termux, use the matching
Android/Bionic artifact instead of a Linux musl artifact.

Archive naming:

```text
shdeps-${TAG}-${ASSET_PLATFORM}.tar.gz
shdeps-${TAG}-${ASSET_PLATFORM}.tar.gz.sha256
```

Checksum files SHOULD use the standard `sha256sum`/`shasum -a 256` text format
used by the hive-memory release workflow:

```text
<hex-sha256>  shdeps-${TAG}-${ASSET_PLATFORM}.tar.gz
```

Installers and `self-update` MUST verify the archive bytes against the checksum
before replacing an existing release install. If the current platform has no
supported artifact label, the release installer MUST fail clearly or fall back
to a documented source/git install path; it must not guess a nearby platform.

Archives MUST contain:

- `shdeps` executable
- `shdeps.sh`
- `install.sh`
- `README.md`
- `LICENSE`
- `man/man1/shdeps.1`
- shell completions

Linux release artifacts SHOULD use musl targets to avoid glibc compatibility
failures on older machines.
Android release artifacts MUST use `aarch64-linux-android` and the Android NDK.

## Diagnostics And Logging

Log levels:

- `0`: quiet
- `1`: normal
- `2`: verbose

Quiet mode:

- suppresses non-result logs
- suppresses interactive prune prompts unless `-y` is supplied
- MUST still allow important warnings/errors to be visible where current
  behavior does

Verbose diagnostics SHOULD explain:

- config files loaded
- platform/host filter decisions
- selected install roots
- package cache hit/miss and invalidation reason
- selected hook path
- GitHub credential source, redacted
- GitHub asset selected and why
- network request count
- subprocess count by command family
- phase timings

Secrets MUST NOT be printed.

## Performance Contract

shdeps should feel light and snappy.

Cheap commands:

- `help`
- `version`
- `dep-root`
- `dep-path`
- `dep-file`

Cheap commands MUST avoid:

- package-manager detection
- package database scans
- hook sourcing
- GitHub API calls
- network access
- install method initialization

Initial budgets:

| Path | Local warm target | CI target |
| --- | ---: | ---: |
| `shdeps dep-file <installed> <asset>` | <= 50 ms | <= 200 ms |
| `shdeps dep-root <installed>` | <= 50 ms | <= 200 ms |
| `shdeps check <installed>` for manifest-backed deps | <= 100 ms | <= 300 ms |
| no-op `shdeps update` with package cache hit | <= 500 ms | <= 2 s |
| no-op update with only manifest-backed non-pkg deps | <= 250 ms | <= 1 s |

The Rust port MAY recalibrate budgets with measured data, but any material
regression in warm-path performance needs an explicit documented reason.

Performance tests SHOULD be added before broad install-method rewrites land.
They should measure enough phase detail to explain regressions rather than only
failing on a single wall-clock number:

- process startup and CLI parsing
- config load
- manifest/state read
- package-cache validation
- GitHub release prefetch or skipped network work
- hook runner startup where relevant

Warm cheap-command tests MUST run with network-denying fixtures or mocks so a
regression that accidentally touches the network fails deterministically.

## Security And Trust Boundaries

Trust boundaries:

- Config files are trusted local policy, but parse defensively.
- Hook files are trusted user code, but run in isolated Bash subprocesses in
  Rust.
- Hook coordination records are untrusted input to Rust.
- GitHub API JSON is untrusted input.
- Downloaded archives are untrusted until safely extracted.
- Package-manager commands are privileged boundaries when sudo is involved.

Rules:

- Never print secrets.
- Prefer explicit GitHub auth headers and avoid accidental ambient credential
  behavior unless intentionally supported.
- Reject unsafe archive paths during extraction. Enumerated MUST-reject
  vectors (each guarded by a discrete fixture test; see Δ1):
  - Δ1a: tar entry whose path contains `..` parent-traversal components.
  - Δ1b: tar entry whose path is absolute (starts with `/`).
  - Δ1c: tar entry that is a symlink whose target resolves outside the
    extraction root.
  - Δ1d: tar entry that is a hardlink whose target resolves outside the
    extraction root.
  - Δ1e: zip entry whose path uses `\\` as separator on Linux (CVE-class
    Windows-path normalization bug).
- Verify release checksums when available.
- Preserve previous install on failed update.

## Error Message Contract

User-facing errors SHOULD include:

- action attempted
- dependency name when relevant
- path or command when relevant
- lower-level failure context
- next step when one exists

Errors that are known scripting surface SHOULD have golden tests.

Rust errors MUST be structured before formatting. The public Rust API should
return a typed error that carries:

- error kind
- action
- optional dependency name
- optional path, command, URL, or package manager
- lower-level source error when available
- intended shell exit class (`0`, `1`, or `2`) when surfaced through CLI/Bash

The CLI and Bash wrapper MAY format those errors differently from Rust callers,
but they MUST preserve the current exit-code classes and compatibility-sensitive
message content covered by golden tests.

At minimum, the Rust error taxonomy SHOULD distinguish:

- usage/config parse errors
- missing dependency or missing dependency asset
- unsupported platform/artifact
- package-manager unavailable or package install failure
- external tool unavailable or install failure
- Git/GitHub network or auth failure
- archive download/checksum/extraction failure
- unsafe archive contents
- state read/write/lock failure
- hook source/execution/protocol failure
- self-update/install rollback failure

## Deterministic Ordering

The following MUST be deterministic:

- config file load order
- loaded dependency order
- `list` output order
- hook execution order
- manifest upsert behavior for a single dependency

The following are not fully deterministic in the Bash reference and MUST NOT be
treated as scripting contracts without new tests and an explicit migration note:

- orphan/prune listing order, because Bash reads manifest rows into an
  associative array before listing them
- normal-mode output order from parallel Phase B jobs, because lines are emitted
  as workers finish
- manifest full-file row order after mixed remove/upsert operations, beyond the
  guarantee that each dependency has at most one current row after upsert

Rust may stabilize these outputs where doing so does not break callers, but
final state must remain equivalent to current Bash behavior.

## Backward Compatibility Rules

- Existing config files must continue to parse.
- Existing hooks must continue to run.
- Existing manifests and state files must continue to work.
- Existing dotfiles bootstrap flow must continue to work.
- Existing recent repos using `shdeps dep-file` must continue to work.
- Breaking changes require a spec revision, migration path, and tests.

## Test Coverage Strategy

shdeps uses three complementary test layers:

1. **Rust-native tests**: Rust unit and integration tests for parser logic,
   platform matching, ownership policy, state formats, GitHub asset matching,
   archive safety, installer metadata, error types, and performance-sensitive
   pure logic. These tests should live close to the Rust code and should not
   require shelling out when a direct library call is clearer.
2. **Shell compatibility tests**: focused suites for the sourceable wrapper,
   installer/bootstrap behavior, and shell-owned release scripts.
3. **Compatibility smoke tests**: end-to-end tests against real packaging and
   downstream usage surfaces: `install.sh --bootstrap`, release archives,
   dotfiles integration, and recent repositories that call `shdeps dep-file`.

Golden tests MUST cover compatibility-sensitive CLI and Bash-wrapper output:

- `shdeps version`
- `shdeps help`
- `shdeps check` installed, skipped, missing, and unknown cases
- `shdeps dep-root`, `dep-path`, and `dep-file` success and failure cases
- unknown option/command usage errors
- common install-method warnings that downstream scripts may notice
- `shdeps.sh` public API helper stdout for path and predicate wrappers

The old Bash tests have been split into focused Rust and shell tests. New
coverage should assert public behavior, Rust-owned pure logic, or hidden bridge
contracts directly.

Do not mechanically port every shell assertion into Rust. Prefer Rust-native
tests for Rust-owned pure logic and keep the shell suite for compatibility
surfaces where shell behavior itself is part of the contract.

The implementation is not complete until Rust unit/integration tests cover core
behavior at the library level, Bash compatibility wrapper tests prove existing
`source shdeps.sh` callers and hooks still work, and release/install smoke tests
pass on every supported platform artifact.

### Current Test-only Environment Knobs

The following variables are test fixtures, not user-facing API. They are
documented here so the Rust port can preserve useful test seams without
accidentally freezing private Bash internals as product behavior.

| Variable | Current use | Rust-port classification |
| --- | --- | --- |
| `SHDEPS_TEST_HOST` | Package-cache tests force host fingerprint changes. | Re-spec as a `RuntimeEnv` test override. |
| `SHDEPS_TEST_PLATFORM` | Package-cache tests force platform fingerprint changes. | Re-spec as a `RuntimeEnv` test override. |
| `SHDEPS_TEST_GIT_LOG` | Mock `git` records clone/pull/fallback arguments. | Keep as shell fixture state; not read by Rust production code. |
| `SHDEPS_TEST_REMOTE_FILE` | Mock `git` stores simulated remote URL state. | Keep as shell fixture state; not read by Rust production code. |
| `SHDEPS_TEST_PUSH_REMOTE_FILE` | Mock `git` stores simulated push URL state. | Keep as shell fixture state; not read by Rust production code. |
| `SHDEPS_TEST_RELEASE_TARBALL` | Mock `curl` serves a local release tarball. | Replace over time with Rust integration fixtures or keep as shell fixture. |
| `SHDEPS_TEST_CUSTOM_ARTIFACT` | Custom method-transition hook removes a fixture artifact. | Keep as hook fixture input; not public API. |
| `SHDEPS_TEST_CUSTOM_MARKER` | Custom method-transition hook records fixture cleanup. | Keep as hook fixture output; not public API. |

No variable in this table may become stable user API without being moved to the
environment contract above and covered by user-facing compatibility tests.

## Spec-To-Test Mapping

| Spec area | Required coverage |
| --- | --- |
| CLI contract | golden CLI tests and parity tests |
| Config grammar | Rust unit tests and Bash parity tests |
| Platform/host filters | Rust unit tests and existing shell tests |
| Manifest schema | Rust unit tests, transition tests, Bash parity |
| Package cache | cache hit/miss integration tests |
| GitHub credentials | `GH_TOKEN`, `GITHUB_TOKEN`, `gh auth token`, and unauthenticated fallback tests |
| Install methods | mocked toolchain integration tests |
| Ownership policy | prune and method-transition tests |
| Hook ABI | Bash compatibility and Rust hook-runner tests |
| Bash API | source `shdeps.sh` tests |
| Bash runtime floor | wrapper/bootstrap/hook-prelude smoke tests under Bash `4.3` |
| Rust API | rustdoc and unit/integration tests |
| Installer | archive smoke tests and bootstrap tests |
| Self-update | git checkout and release install tests |
| Legacy migration | Bash-era checkout to Rust install conversion tests |
| Release artifacts | matrix smoke tests |
| Diagnostics | verbose output tests |
| Performance | warm-path budget tests |
| Security | archive traversal and secret-redaction tests |

## Compatibility Deltas

These are intentional behavior changes the Rust port introduces relative to
the Bash reference. Each delta is compatibility-safe in the sense that valid
existing configs, hooks, and state continue to work, but each one IS a change
and deserves its own regression test guarding the prior behavior where
relevant. This ledger is the source of truth for the test plan's
delta-regression tests.

| ID | Delta | Why compatibility-safe | Regression test |
| --- | --- | --- | --- |
| Δ1 | Archive extraction rejects unsafe paths (`..`, absolute, symlink/hardlink traversal, backslash on Linux) | Normal safe archives still extract; only malformed ones are rejected | Five discrete fixture tests, one per attack vector |
| Δ2 | Runtime GitHub credential precedence `GH_TOKEN` → `GITHUB_TOKEN` → `SHDEPS_GITHUB_TOKEN_FILE` → `gh auth token` | Public unauthenticated path still works when no token is available | Public-asset download succeeds with no token; public-asset download succeeds with `GH_TOKEN` set (same asset selected) |
| Δ3 | Authenticated asset download for `github:release` | Optional, only triggers when token present | Same as Δ2 |
| Δ4 | Per-state-dir advisory lock for state mutations | Bash had no lock; Rust adds for safety | Concurrent `shdeps update` runs preserve manifest/.links/.binlinks integrity |
| Δ5 | Wrapper refuses Bash <4.3 with remediation message | Clearer than cryptic `declare -A` failures | Source wrapper under Bash 3.2: clean refusal, non-zero exit, no functions registered |
| Δ6 | ABI version negotiation between wrapper and binary | Wrapper that pre-dates a renamed `__api` command refuses cleanly | Source wrapper from older shdeps; place newer binary on `PATH` with renamed bridge; wrapper refuses, does not silently return wrong predicate exit codes |
| Δ7 | `install.sh` requires Bash 3.2 only; wrapper requires Bash 4.3+ | Installer can bootstrap a fresh macOS; wrapper can use modern Bash | Install.sh runs under Bash 3.2 fixture |
| Δ8 | Method transition: stage→swap→cleanup ordering | Failed cleanup leaves new method usable; failed install leaves old method intact | Cleanup-failure fixture: chmod old install root read-only after swap; assert new method works and manifest intact |
| Δ9 | Package check cache invalidates on `SHDEPS_<NAME>_REPO` and `SHDEPS_AUTO_EPEL` change | Bash cache did not track these; new cache is stricter | Change repo override env, assert cache miss on next run |
| Δ10 | Package check cache validation uses stat-mtime fast path | Hash work only on mtime mismatch | Warm `shdeps update` measured under 500 ms with 50-dep config |
| Δ11 | Cheap commands (`dep-file`, `dep-root`, `dep-path`) use partial/lazy config load | Full load is not required to resolve a single dep | `dep-file` with 100-dep config under 50 ms local |
| Δ12 | Wrapper caches ABI check and common RuntimeEnv values in shell vars | Reduces fork overhead on dotfiles bootstrap from ~250 ms to ~30 ms | Sourced wrapper followed by 5 helper calls measured under 50 ms |
| Δ13 | `shdeps_pkg_mgr` MUST NOT trigger detection (cached-read only) | Matches current Bash semantics; the naive Rust impl would change it | Test sourcing wrapper and calling `shdeps_pkg_mgr` BEFORE `shdeps_update` returns empty, not a freshly-detected value |
| Δ14 | Cross-state-dir sharing of install/bin/extras dirs unsupported | Single-user single-state-dir is the documented case | Warning logged if `SHDEPS_INSTALL_DIR` is overridden without matching `SHDEPS_STATE_DIR` |
| Δ15 | `migrate` removed from user-facing CLI | Canonicalization happens at parse-time; user command is moot | `shdeps help` does not mention `migrate`; `shdeps migrate` is an unknown command (usage error) |

Any future intentional behavior change MUST add a row here before landing.

## Open Spec Questions

These are intentionally unresolved in this draft:

- Whether a C ABI or `staticlib` artifact is needed for a future non-Rust
  consumer.
