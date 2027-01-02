//! CLI parsing and command dispatch for the Rust binary.
//!
//! This module owns user-facing command names, option parsing, exit codes, and
//! output text. Keeping formatting here prevents library modules from growing
//! incidental dependencies on terminal presentation.

use std::collections::BTreeMap;
use std::env;
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::Read;
use std::io::{IsTerminal, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd as _;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::Result;
use crate::api;
use crate::config::{self, Entry};
use crate::dep_links;
use crate::dep_path;
use crate::errors::Error;
use crate::github_method;
use crate::health;
use crate::hooks::{BashCustomProbe, Uninstall};
use crate::http::Client as _;
use crate::jobs;
use crate::manifest::{self, Manifest};
use crate::method;
use crate::process::{self, Process};
use crate::prune::{self, Options as PruneOptions};
use crate::release_folder;
use crate::runtime::{self, Overrides, ProcessEnv};
use crate::self_update::{self, Obstacle, Outcome, ReleaseArchiveOutcome, Target};
use crate::stamp;
use crate::status::{self, Context as StatusContext, DependencyStatus, SkipReason, State};
use crate::update::{self, Context as UpdateContext, Options as UpdateOptions};
use crate::version;
use serde_json::json;

/// Public command metadata shared by help-adjacent machine surfaces.
///
/// Completion scripts consume this through `shdeps __api completion-commands`
/// so they do not need to rediscover command vocabulary from display text.
pub struct PublicCommand {
    /// Stable command token accepted by the top-level CLI.
    pub name: &'static str,
    /// Short human-readable summary suitable for completion descriptions.
    pub description: &'static str,
}

/// User-facing command set advertised by completion and help-adjacent tooling.
pub const PUBLIC_COMMANDS: &[PublicCommand] = &[
    PublicCommand {
        name: "update",
        description: "Install/update all dependencies",
    },
    PublicCommand {
        name: "self-update",
        description: "Update shdeps itself",
    },
    PublicCommand {
        name: "list",
        description: "List all configured dependencies with status",
    },
    PublicCommand {
        name: "check",
        description: "Check if a specific dependency is installed",
    },
    PublicCommand {
        name: "dep-root",
        description: "Print a configured dependency root directory",
    },
    PublicCommand {
        name: "dep-path",
        description: "Print a path below a configured dependency root",
    },
    PublicCommand {
        name: "dep-file",
        description: "Print a readable regular file below a dependency root",
    },
    PublicCommand {
        name: "dep-links",
        description: "Print public command links owned by a dependency",
    },
    PublicCommand {
        name: "health",
        description: "Report problems with installed dependencies",
    },
    PublicCommand {
        name: "prune",
        description: "Remove orphaned deps no longer in config",
    },
    PublicCommand {
        name: "version",
        description: "Print shdeps version",
    },
    PublicCommand {
        name: "help",
        description: "Show this help message",
    },
];

/// Compatibility help text for the `shdeps` CLI.
///
/// Help output is user-facing API, so command support changes should update
/// this constant and its tests together.
pub const HELP: &str = "\
Usage: shdeps [options] <command> [args]

Commands:
  update                 Install/update all dependencies
  self-update            Update shdeps itself
  list                   List all configured dependencies with status
  check <name>           Check if a specific dependency is installed
  dep-root <name>        Print a configured dependency root directory
  dep-path <name> <rel>  Print a path below a configured dependency root
  dep-file <name> <rel>  Print a readable regular file below a dependency root
  dep-links <name>       Print public command links owned by a dependency
  health                 Report problems with installed dependencies
  prune                  Remove orphaned deps no longer in config
  version                Print shdeps version
  help                   Show this help message

Options:
  -c, --config <path>   Config directory or file (default: $SHDEPS_CONF_DIR
                        or ${XDG_CONFIG_HOME:-~/.config}/shdeps/); a path that
                        is not a directory selects its parent
  -f, --force           Bypass TTL cache (check for updates now)
  -R, --reinstall       Force reinstall all dependencies (implies --force)
  -q, --quiet           Suppress non-result output and interactive prompts
  -v, --verbose         Verbose output (log level 2)

Prune options:
  -y                    Skip confirmation prompt
  --dry-run             Show what would be removed without removing

Examples:
  shdeps update
  shdeps -c ~/.config/myapp/ update
  shdeps --force update
  shdeps list
  shdeps check jq
  shdeps prune --dry-run
  shdeps prune -y
  shdeps health

Health output (stable): one problem per line, exactly five tab-separated
fields: <severity> <package> <kind> <path> <detail>
  severity is fail or warn; package and path are - when not applicable.
  New kinds may be added; ignore unknown kinds. Healthy prints nothing.
  Local reads only: no network, hooks, writes, or locks.

Exit codes:
  0  Success (health: no problems)
  1  Error (health: problems reported)
  2  Usage error
  3  health: report incomplete (state unreadable, or output not written)
  128+N  Interrupted by signal N after owned subprocess cleanup
";

/// Runs the Rust CLI and returns the process exit code.
///
/// The function takes explicit output streams so parity tests can capture exact
/// stdout/stderr text without spawning a subprocess for every CLI case. The
/// standalone binary is intentionally a thin adapter around this function.
pub fn run<I, S, W, E>(args: I, stdout: &mut W, stderr: &mut E) -> Result<i32>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
    W: Write,
    E: Write,
{
    run_inner(args, stdout, stderr, false)
}

/// Runs the CLI with optional live terminal progress for interactive callers.
pub fn run_terminal<I, S, W, E>(
    args: I,
    stdout: &mut W,
    stderr: &mut E,
    live_progress: bool,
) -> Result<i32>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
    W: Write,
    E: Write,
{
    run_inner(args, stdout, stderr, live_progress)
}

fn run_inner<I, S, W, E>(
    args: I,
    stdout: &mut W,
    stderr: &mut E,
    live_progress: bool,
) -> Result<i32>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
    W: Write,
    E: Write,
{
    let args = args.into_iter().map(Into::into).collect::<Vec<_>>();
    let parsed = match parse_options(&args, stdout, stderr)? {
        ParseOutcome::Command(parsed) => parsed,
        ParseOutcome::Exit(code) => return Ok(code),
    };

    let command = args
        .get(parsed.command_index)
        .map(String::as_str)
        .unwrap_or("help");
    let rest = &args[(parsed.command_index + 1)..];

    match command {
        "version" => {
            writeln!(stdout, "{}", version::line())?;
            Ok(0)
        }
        "help" => {
            write!(stdout, "{HELP}")?;
            Ok(0)
        }
        "dep-root" => dep_root_cmd(rest, &parsed, stdout, stderr),
        "dep-path" => dep_path_cmd(rest, &parsed, stdout, stderr),
        "dep-file" => dep_file_cmd(rest, &parsed, stdout, stderr),
        "dep-links" => dep_links_cmd(rest, &parsed, stdout, stderr),
        "list" => list_cmd(rest, &parsed, stdout, stderr),
        "check" => check_cmd(rest, &parsed, stdout, stderr),
        "health" => health_cmd(rest, &parsed, stdout, stderr),
        "__api" => api::run(rest, &parsed.overrides, stdout, stderr),
        "prune" => prune_cmd(rest, &parsed, stdout, stderr),
        "self-update" => self_update_cmd(rest, &parsed, stdout, stderr),
        "update" => update_cmd(rest, &parsed, stdout, stderr, live_progress),
        other => {
            writeln!(stderr, "error: unknown command '{other}'")?;
            writeln!(stderr, "Run 'shdeps help' for usage.")?;
            Ok(2)
        }
    }
}

enum ParseOutcome {
    Command(ParsedOptions),
    Exit(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedOptions {
    command_index: usize,
    overrides: Overrides,
    quiet: bool,
    verbose: bool,
}

fn env_vars(options: &ParsedOptions) -> BTreeMap<String, String> {
    let mut vars = std::env::vars().collect::<BTreeMap<_, _>>();
    if options.quiet {
        // The update/status engines are shared by the CLI and sourceable shell
        // API. Normalize parsed quiet state back into the env contract so
        // lower-level policy has one signal whether quiet came from `--quiet`
        // or `SHDEPS_QUIET=1`.
        vars.insert("SHDEPS_QUIET".to_owned(), "1".to_owned());
    }
    vars
}

fn parse_options<W, E>(args: &[String], stdout: &mut W, stderr: &mut E) -> Result<ParseOutcome>
where
    W: Write,
    E: Write,
{
    let mut index = 0;
    let mut overrides = Overrides::default();
    // `SHDEPS_QUIET` is part of the sourceable API used by dotfiles and
    // hooks. Those callers often reach the Rust CLI through `shdeps_update`
    // rather than spelling `shdeps -q update`, so the environment must be
    // equivalent to the flag at the command boundary.
    let mut quiet = env::var("SHDEPS_QUIET").as_deref() == Ok("1");
    let mut verbose = env::var("SHDEPS_LOG_LEVEL").as_deref() == Ok("2");
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "-c" | "--config" => {
                let Some(path) = args.get(index + 1) else {
                    writeln!(stderr, "error: --config requires an argument")?;
                    return Ok(ParseOutcome::Exit(2));
                };
                overrides.config = Some(PathBuf::from(path));
                index += 2;
            }
            "-f" | "--force" => {
                overrides.force = true;
                index += 1;
            }
            "-R" | "--reinstall" => {
                overrides.force = true;
                overrides.reinstall = true;
                index += 1;
            }
            "-q" | "--quiet" | "-v" | "--verbose" => {
                match arg.as_str() {
                    "-q" | "--quiet" => quiet = true,
                    "-v" | "--verbose" => verbose = true,
                    _ => unreachable!(),
                }
                index += 1;
            }
            "-h" | "--help" | "help" => {
                write!(stdout, "{HELP}")?;
                return Ok(ParseOutcome::Exit(0));
            }
            value if value.starts_with('-') => {
                writeln!(stderr, "error: unknown option '{value}'")?;
                writeln!(stderr, "Run 'shdeps help' for usage.")?;
                return Ok(ParseOutcome::Exit(2));
            }
            _ => {
                return Ok(ParseOutcome::Command(ParsedOptions {
                    command_index: index,
                    overrides,
                    quiet,
                    verbose,
                }));
            }
        }
    }

    write!(stdout, "{HELP}")?;
    Ok(ParseOutcome::Exit(0))
}

fn dep_root_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let Some(target) = args.first() else {
        writeln!(stderr, "error: dep-root requires a dependency name")?;
        writeln!(stderr, "Usage: shdeps dep-root <name>")?;
        return Ok(2);
    };

    dep_root(target, options, stdout)
}

fn dep_path_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let (Some(target), Some(rel)) = (args.first(), args.get(1)) else {
        writeln!(
            stderr,
            "error: dep-path requires a dependency name and relative path"
        )?;
        writeln!(stderr, "Usage: shdeps dep-path <name> <relative-path>")?;
        return Ok(2);
    };

    dep_path(target, rel, options, stdout)
}

fn dep_file_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let (Some(target), Some(rel)) = (args.first(), args.get(1)) else {
        writeln!(
            stderr,
            "error: dep-file requires a dependency name and relative path"
        )?;
        writeln!(stderr, "Usage: shdeps dep-file <name> <relative-path>")?;
        return Ok(2);
    };

    dep_file(target, rel, options, stdout)
}

fn dep_links_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let Some(target) = args.first() else {
        writeln!(stderr, "error: dep-links requires a dependency name")?;
        writeln!(stderr, "Usage: shdeps dep-links <name>")?;
        return Ok(2);
    };

    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    let (_, env) = detected_runtime_env();
    dep_links_result(dep_links::links(target, &roots, &env), stdout)
}

fn list_cmd<W, E>(
    _args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    let pkg_mgr = process::detect_package_manager(&Process);
    let env = runtime_env_for_manager(&pkg_mgr);
    let raw_entries = read_only_config(&roots.conf_dir, &env, stderr)?;
    let entries = parse_entries(&raw_entries, &pkg_mgr, &env);
    if entries.is_empty() {
        writeln!(stdout, "No dependencies configured.")?;
        return Ok(0);
    }

    let env_vars = env_vars(options);
    let manifest = manifest::read(&manifest::path(&roots.state_dir))?;
    let entries =
        resolve_github_entries(&entries, &roots, Some(&manifest), &env, &env_vars, options)?;
    let package_versions = if entries.iter().any(|entry| entry.method == method::PKG) {
        process::package_versions(&Process, &pkg_mgr)
    } else {
        BTreeMap::new()
    };
    let custom = custom_probe(&pkg_mgr, options.quiet, env.platform());
    let context = StatusContext {
        roots: &roots,
        env: &env,
        manifest: &manifest,
        runner: &Process,
        custom: &custom,
        pkg_mgr: &pkg_mgr,
        package_versions: &package_versions,
    };
    let statuses = status::list_with_jobs(&entries, &context, jobs::max_jobs(&env_vars))?;

    write_list(&statuses, stdout)?;
    Ok(0)
}

fn check_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let Some(target) = args.first() else {
        writeln!(stderr, "error: check requires a dependency name")?;
        writeln!(stderr, "Usage: shdeps check <name>")?;
        return Ok(2);
    };

    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    let pkg_mgr = process::detect_package_manager(&Process);
    let env = runtime_env_for_manager(&pkg_mgr);
    let raw_entries = read_only_config(&roots.conf_dir, &env, stderr)?;
    let Some(raw_entry) = raw_entries.iter().find(|raw| {
        let entry = config::parse_entry(raw, None);
        entry.name == *target
    }) else {
        writeln!(stderr, "error: unknown dependency '{target}'")?;
        return Ok(1);
    };

    let entry = config::parse_entry_for_runtime(
        raw_entry,
        if pkg_mgr.is_empty() {
            None
        } else {
            Some(&pkg_mgr)
        },
        env.is_android(),
    );
    let env_vars = env_vars(options);
    let manifest = manifest::read(&manifest::path(&roots.state_dir))?;
    let entry = resolve_github_entry(&entry, &roots, Some(&manifest), &env, &env_vars, options)?;
    // A one-dependency check should use one targeted package query. The
    // manager-wide snapshot is only worthwhile when `list` amortizes it across
    // the full inventory, but the targeted result still preserves version
    // detail when a dependency has no command or its version output is opaque.
    let mut package_versions = BTreeMap::new();
    if entry.method == method::PKG {
        let resolved = config::resolve_override_for_runtime(
            &entry.name,
            &entry.aliases,
            if pkg_mgr.is_empty() {
                None
            } else {
                Some(&pkg_mgr)
            },
            env.is_android(),
        );
        if resolved != "NONE" {
            if let Some(version) = process::package_version(&Process, &resolved, &pkg_mgr) {
                package_versions.insert(resolved, version);
            }
        }
    }
    let custom = custom_probe(&pkg_mgr, options.quiet, env.platform());
    let context = StatusContext {
        roots: &roots,
        env: &env,
        manifest: &manifest,
        runner: &Process,
        custom: &custom,
        pkg_mgr: &pkg_mgr,
        package_versions: &package_versions,
    };
    let dependency = status::classify(&entry, &context)?;

    write_check(&dependency, stdout)?;
    Ok(check_exit_code(&dependency.state))
}

fn health_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    match args.first().map(String::as_str) {
        None => {}
        Some("-h" | "--help") => {
            write!(stdout, "{HELP}")?;
            return Ok(0);
        }
        Some(extra) => {
            // Global options belong before the command (`shdeps -c DIR health`).
            writeln!(stderr, "error: health takes no arguments (got '{extra}')")?;
            writeln!(stderr, "Usage: shdeps [options] health")?;
            return Ok(2);
        }
    }

    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    let (pkg_mgr, env) = detected_runtime_env();
    let report = health::check(&roots, &env, &pkg_mgr);
    // A report that could not be written is incomplete, the same contract as
    // unreadable state; exit 1 would let a caller read "no fail rows" as an
    // apparently healthy host.
    if let Err(error) = health::write_tsv(&report, stdout).and_then(|()| Ok(stdout.flush()?)) {
        let _ = writeln!(stderr, "error: cannot write health report: {error}");
        return Ok(health::EXIT_UNREADABLE);
    }
    Ok(report.exit_code())
}

/// Runs `update` and names every config file it had to leave out.
fn update_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
    live_progress: bool,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let mut unreadable_files = Vec::new();
    let code = update_readable(
        args,
        options,
        &mut unreadable_files,
        stdout,
        stderr,
        live_progress,
    );
    // After everything the update itself says: a parent (dot) takes the reason
    // of a failed run from the final stderr line. Only the error that ended a
    // run follows, printed by `main`.
    for file in &unreadable_files {
        writeln!(
            stderr,
            "warning: {file}; skipped, and nothing it may declare is removed or replaced"
        )?;
    }
    Ok(code?.max(i32::from(!unreadable_files.is_empty())))
}

/// Updates what the readable config files declare. `unreadable_files` gets the
/// others, also when the update then fails.
fn update_readable<W, E>(
    args: &[String],
    options: &ParsedOptions,
    unreadable_files: &mut Vec<config::UnreadableFile>,
    stdout: &mut W,
    stderr: &mut E,
    live_progress: bool,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let update_started = Instant::now();

    if let Some(arg) = args.first() {
        writeln!(stderr, "error: unknown update argument '{arg}'")?;
        return Ok(2);
    }
    // Before anything changes: a folder that cannot be used must not end in a
    // half updated system.
    let source = release_folder::Source::from_env()?;
    // The outer update has said it when a hook runs this one. SHDEPS_NESTED is
    // something else: a caller that draws the frame and still shows stderr.
    if std::env::var_os("SHDEPS_HOOK_PHASE").is_none() {
        write_release_source(&source, stderr)?;
    }
    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    ensure_bin_dir_on_path(&roots.bin_dir);

    let mut update_options = UpdateOptions {
        reinstall: runtime::reinstall(&ProcessEnv, &options.overrides),
        force: runtime::force(&ProcessEnv, &options.overrides),
        verbose: options.verbose,
        remote_ttl: remote_ttl(),
        ..UpdateOptions::default()
    };
    let self_checked = self_update_before_update(&roots, update_options, options, &source, stderr)?;
    crate::cancellation::check()?;

    let pkg_mgr = process::detect_package_manager(&Process);
    let env = runtime_env_for_manager(&pkg_mgr);
    let config = config::load_dir_for_runtime(&roots.conf_dir, &env)?;
    *unreadable_files = config.unreadable_files;
    let partial_config = !unreadable_files.is_empty();
    update_options.partial_config = partial_config;
    let entries = parse_entries(&config.entries, &pkg_mgr, &env);
    let manifest_path = manifest::path(&roots.state_dir);
    let env_vars = env_vars(options);
    // Recovery owns method-selection evidence. Hold the update state lock from
    // recovery through resolution and installation so a crash-finalized repo
    // cannot be misclassified from a stale manifest snapshot.
    let (update_lock, manifest) =
        update::prepare_for_resolution(&roots, &manifest_path, &env_vars)?;
    let mut update_lock = Some(update_lock);
    if entries.is_empty() {
        // No posts run, so nothing is deferred now; forget earlier notices so
        // a deferral that recurs once deps are configured again is announced.
        crate::deferral_notice::record(
            &roots.state_dir,
            crate::deferral_notice::Kind::Posts,
            &[],
            announce_mode(),
        );
        if !options.quiet && !partial_config {
            writeln!(stdout, "No dependencies configured.")?;
        }
        return Ok(i32::from(!self_checked));
    }

    let hooks = custom_probe(&pkg_mgr, options.quiet, env.platform());
    // The update leaves these alone, so what they need must not stop it.
    let without_held = |entries: &[Entry]| {
        entries
            .iter()
            .filter(|entry| {
                !(partial_config && update::may_be_overridden(entry, &manifest, &roots, &env))
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    if let Some(message) = update_prerequisite_error(
        &without_held(&entries),
        &env,
        &Process,
        &source,
        UpdatePrerequisitePhase::Initial,
    ) {
        writeln!(stderr, "{message}")?;
        return Ok(1);
    }
    let progress_jsonl = std::env::var_os("SHDEPS_PROGRESS").is_some_and(|value| value == "jsonl");
    let nested = std::env::var_os("SHDEPS_NESTED").is_some_and(|value| value == "1");
    let terminal_progress = live_progress && !options.quiet && !progress_jsonl;
    if terminal_progress && !nested {
        write_heading(stdout, "Tools")?;
    }

    // One breaker for the whole update run: method resolution, release
    // prefetch, and per-dep installs share it so a single rate-limited
    // response stops all further doomed API calls (github_gate.rs).
    let gate = crate::github_gate::GatedClient::new(&source);
    let (entries, summary, active_count) = if terminal_progress {
        let mut progress = TtyProgress::new_colored(stdout, terminal_progress_plan(&entries, &env));
        progress.start()?;
        let github_inputs = ResolveGithubInputs {
            roots: &roots,
            manifest: Some(&manifest),
            env: &env,
            env_vars: &env_vars,
            options: github_options_from_update(update_options),
            client: &gate,
        };
        let entries =
            resolve_github_entries_with_progress_sink(&entries, &github_inputs, &mut progress)?;
        if let Some(message) = update_prerequisite_error(
            &without_held(&entries),
            &env,
            &Process,
            &source,
            UpdatePrerequisitePhase::ConcreteOnly,
        ) {
            progress.clear_unfinished()?;
            write_update_trip_warning(&gate, options.quiet, stderr)?;
            writeln!(stderr, "{message}")?;
            return Ok(1);
        }
        let context = UpdateContext {
            manifest_path: &manifest_path,
            roots: &roots,
            env: &env,
            hooks: &hooks,
            runner: &Process,
            pkg_mgr: &pkg_mgr,
            env_vars: &env_vars,
            client: &gate,
        };
        let active_count = entries
            .iter()
            .filter(|entry| update::active(entry, &env))
            .count();
        let summary = update::run_with_progress_locked(
            &entries,
            &manifest,
            &context,
            update_options,
            &mut progress,
            update_lock.take().expect("update lock is consumed once"),
        )?;
        crate::cancellation::check()?;
        let footer = if nested {
            None
        } else {
            Some(format!(
                "Done in {}",
                elapsed_label_ms(update_started.elapsed().as_millis())
            ))
        };
        progress.finish(&summary, &entries, footer.as_deref())?;
        drop(progress);
        // A live terminal view always shows the warning; only the record is
        // kept current here.
        record_deferred_posts(&roots.state_dir, &summary, announce_mode());
        write_update_terminal_summary(
            &summary,
            &entries,
            options.quiet,
            options.verbose,
            stdout,
            stderr,
        )?;
        write_update_trip_warning(&gate, options.quiet, stderr)?;
        (entries, summary, active_count)
    } else {
        let github_inputs = ResolveGithubInputs {
            roots: &roots,
            manifest: Some(&manifest),
            env: &env,
            env_vars: &env_vars,
            options: github_options_from_update(update_options),
            client: &gate,
        };
        let entries = if progress_jsonl {
            resolve_github_entries_with_progress(&entries, &github_inputs, stdout)?
        } else {
            resolve_github_entries_with_options(
                &entries,
                &roots,
                Some(&manifest),
                &env,
                &env_vars,
                github_options_from_update(update_options),
                &gate,
            )?
        };
        if let Some(message) = update_prerequisite_error(
            &without_held(&entries),
            &env,
            &Process,
            &source,
            UpdatePrerequisitePhase::ConcreteOnly,
        ) {
            write_update_trip_warning(&gate, options.quiet, stderr)?;
            writeln!(stderr, "{message}")?;
            return Ok(1);
        }
        let context = UpdateContext {
            manifest_path: &manifest_path,
            roots: &roots,
            env: &env,
            hooks: &hooks,
            runner: &Process,
            pkg_mgr: &pkg_mgr,
            env_vars: &env_vars,
            client: &gate,
        };
        let active_count = entries
            .iter()
            .filter(|entry| update::active(entry, &env))
            .count();
        if !options.quiet && !progress_jsonl {
            if !nested {
                write_heading(stdout, "Tools")?;
            }
            write_row(stdout, "running", "checking configured dependencies")?;
        }

        let summary = if progress_jsonl {
            let mut progress = JsonlProgress::with_prompt_tty(stdout);
            let summary = update::run_with_progress_locked(
                &entries,
                &manifest,
                &context,
                update_options,
                &mut progress,
                update_lock.take().expect("update lock is consumed once"),
            )?;
            crate::cancellation::check()?;
            // Always emit the event: the consumer decides whether anyone sees
            // it, so this run only retires entries and never marks new ones
            // as announced.
            record_deferred_posts(
                &roots.state_dir,
                &summary,
                crate::deferral_notice::Mode::ShrinkOnly,
            );
            summary
        } else {
            let mut summary = update::run_locked(
                &entries,
                &manifest,
                &context,
                update_options,
                update_lock.take().expect("update lock is consumed once"),
            )?;
            crate::cancellation::check()?;
            summary.deferred_posts_already_announced =
                !record_deferred_posts(&roots.state_dir, &summary, announce_mode());
            write_update_summary(
                &summary,
                &entries,
                active_count,
                options.quiet,
                options.verbose,
                stdout,
                stderr,
            )?;
            write_update_trip_warning(&gate, options.quiet, stderr)?;
            summary
        };
        (entries, summary, active_count)
    };

    crate::cancellation::check()?;
    let manifest = manifest::read(&manifest_path)?;
    // An unread file may declare what looks orphaned; prune refuses then, too.
    let orphans = if partial_config {
        Vec::new()
    } else {
        manifest.orphans(&entries, &env)
    };
    if !orphans.is_empty() && !options.quiet {
        if progress_jsonl {
            let mut progress = JsonlProgress::new(stdout);
            write_prune_orphans_jsonl(&orphans, &mut progress)?;
        } else {
            write_prune_orphans(&orphans, true, stderr)?;
        }
    }
    if progress_jsonl {
        let mut progress = JsonlProgress::new(stdout);
        if let Some(text) = gate.trip_warning() {
            progress.event(json!({
                "event": "warning",
                "status": "warning",
                "detail": text,
            }))?;
        }
        write_update_summary_jsonl(&summary, &entries, active_count, &mut progress)?;
    }
    if !options.verbose {
        write_not_in_folder(&summary, stderr)?;
    }

    Ok(i32::from(summary.has_errors() || !self_checked))
}

/// Says that releases come from a folder. Always, because everything that is
/// then missing or old would look like GitHub's answer.
fn write_release_source<E>(source: &release_folder::Source, stderr: &mut E) -> Result<()>
where
    E: Write,
{
    if let Some(folder) = source.folder() {
        writeln!(
            stderr,
            "shdeps: using release folder {}; no release is requested from GitHub",
            folder.display()
        )?;
    }
    Ok(())
}

/// Names what the release folder does not hold in one line. Verbose output has
/// a line for each of them.
fn write_not_in_folder<E>(summary: &update::Summary, stderr: &mut E) -> Result<()>
where
    E: Write,
{
    let names = summary
        .items
        .iter()
        .filter(|item| item.reason == update::ItemReason::NotInReleaseFolder)
        .map(|item| item.name.as_str())
        .collect::<Vec<_>>();
    if !names.is_empty() {
        writeln!(
            stderr,
            "shdeps: {} kept, not in the release folder: {}",
            names.len(),
            names.join(", ")
        )?;
    }
    Ok(())
}

fn write_update_trip_warning<E>(
    gate: &crate::github_gate::GatedClient<'_>,
    quiet: bool,
    stderr: &mut E,
) -> Result<()>
where
    E: Write,
{
    if !quiet {
        if let Some(text) = gate.trip_warning() {
            write_row(stderr, "warning", text)?;
        }
    }
    Ok(())
}

/// Updates shdeps itself. False when its release in the folder is damaged; a
/// failed check of GitHub never stops the dependencies.
fn self_update_before_update<E>(
    roots: &runtime::Roots,
    update_options: UpdateOptions,
    options: &ParsedOptions,
    source: &release_folder::Source,
    stderr: &mut E,
) -> Result<bool>
where
    E: Write,
{
    crate::cancellation::check()?;
    let dir = match shdeps_install_dir() {
        Ok(dir) => dir,
        Err(error) => {
            crate::cancellation::check()?;
            if options.verbose {
                writeln!(
                    stderr,
                    "shdeps: update self-check could not resolve install dir ({error}); continuing"
                )?;
            }
            return Ok(true);
        }
    };
    let target = match self_update::target(&dir) {
        Ok(target) => target,
        Err(error) => {
            crate::cancellation::check()?;
            if options.verbose {
                writeln!(
                    stderr,
                    "shdeps: update self-check could not inspect install ({error}); continuing"
                )?;
            }
            return Ok(true);
        }
    };
    crate::cancellation::check()?;

    let has_explicit_install_dir = env::var_os("SHDEPS_DIR").is_some();
    if matches!(target, Target::SourceCheckout) && !has_explicit_install_dir {
        return Ok(true);
    }
    if matches!(target, Target::Unsupported { .. }) && !has_explicit_install_dir {
        // Test binaries and ad-hoc developer invocations can resolve to a
        // nearby build directory that is not a real install. Without an
        // explicit wrapper-provided SHDEPS_DIR, there is no actionable
        // self-update target, so verbose `update` output should stay focused on
        // dependency work.
        return Ok(true);
    }

    let stamp_path = stamp::remote_path(&roots.state_dir, "shdeps", "self-update");
    let freshness = stamp::Freshness {
        now: update_options.now,
        ttl: self_update_ttl(),
        force: update_options.force,
        reinstall: update_options.reinstall,
    };
    // A check of GitHub says nothing about the folder and the other way round.
    let local = source.is_local() && matches!(target, Target::ReleaseArchive(_));
    let record = self_update::Record::new(&roots.state_dir, "shdeps");
    let fresh = !local && stamp::remote_fresh(&stamp_path, freshness);
    // The approval of the release that waits is worth a check of its own.
    let approved =
        fresh && matches!(target, Target::ReleaseArchive(_)) && record.take_approved(&Process);
    if fresh && !approved {
        if options.verbose {
            writeln!(stderr, "shdeps: update self-check skipped; stamp is fresh")?;
        }
        return Ok(true);
    }

    match target {
        Target::SourceCheckout => match self_update::source_checkout(&dir, &Process) {
            Ok(summary) => {
                crate::cancellation::check()?;
                if summary.checked() {
                    touch_self_update_stamp(&stamp_path, update_options.now, options, stderr)?;
                }
                crate::cancellation::check()?;
                write_update_source_self_update_result(&summary, options.verbose, stderr)?;
            }
            Err(error) => {
                crate::cancellation::check()?;
                if options.verbose {
                    writeln!(
                        stderr,
                        "shdeps: update self-check failed ({error}); continuing"
                    )?;
                }
            }
        },
        Target::ReleaseArchive(metadata) => {
            // Stamp release attempts before network I/O. If GitHub is
            // unavailable or rate-limited, `shdeps update` should keep
            // managing dependencies without making every subsequent run
            // immediately retry the same failing endpoint.
            if !local {
                touch_self_update_stamp(&stamp_path, update_options.now, options, stderr)?;
            }
            let result = self_update::release_archive(
                &dir,
                &record,
                (!local).then_some(update_options.now),
                &metadata,
                &ProcessEnv,
                &Process,
                source,
            );
            crate::cancellation::check()?;
            match result {
                Ok(summary) => {
                    write_update_release_self_update_result(&summary, options.verbose, stderr)?;
                }
                Err(error) if local => {
                    writeln!(stderr, "error: shdeps itself was not updated: {error}")?;
                    return Ok(false);
                }
                Err(error) => {
                    // The user approved a release and expects it now.
                    if options.verbose || approved {
                        writeln!(
                            stderr,
                            "shdeps: update self-check failed ({error}); continuing"
                        )?;
                    }
                }
            }
        }
        Target::Unsupported { .. } => {
            crate::cancellation::check()?;
            if options.verbose {
                writeln!(
                    stderr,
                    "shdeps: update self-check skipped; unsupported install"
                )?;
            }
        }
    }

    Ok(true)
}

fn touch_self_update_stamp<E>(
    stamp_path: &Path,
    now: u64,
    options: &ParsedOptions,
    stderr: &mut E,
) -> Result<()>
where
    E: Write,
{
    crate::cancellation::check()?;
    if let Err(error) = stamp::remote_touch_cancellable(stamp_path, now) {
        crate::cancellation::check()?;
        if options.verbose {
            writeln!(
                stderr,
                "shdeps: update self-check could not write stamp ({error})"
            )?;
        }
    }
    Ok(())
}

fn update_prerequisite_error(
    entries: &[Entry],
    env: &crate::platform::RuntimeEnv,
    runner: &impl process::Runner,
    client: &dyn crate::http::Client,
    phase: UpdatePrerequisitePhase,
) -> Option<String> {
    let missing = update_prerequisites(entries, env, phase)
        .into_iter()
        .filter(|prereq| prereq.command != method::DOWNLOAD_TOOL || !client.is_local())
        .filter(|prereq| {
            !runner.exists(prereq.command)
                && !((phase == UpdatePrerequisitePhase::ConcreteOnly
                    || !needed_before_packages(entries, env, *prereq))
                    && package_bootstraps_prerequisite(entries, env, *prereq))
        })
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return None;
    }

    let details = missing
        .iter()
        .map(|prereq| format!("{} ({})", prereq.command, prereq.reason))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "error: shdeps update is missing required tools for configured deps: {details}"
    ))
}

fn needed_before_packages(
    entries: &[Entry],
    env: &crate::platform::RuntimeEnv,
    prereq: UpdatePrerequisite,
) -> bool {
    prereq.command == method::DOWNLOAD_TOOL
        && entries
            .iter()
            .any(|entry| entry.method == method::GITHUB && update::active(entry, env))
}

fn package_bootstraps_prerequisite(
    entries: &[Entry],
    env: &crate::platform::RuntimeEnv,
    prereq: UpdatePrerequisite,
) -> bool {
    entries.iter().any(|entry| {
        entry.method == method::PKG
            && update::active(entry, env)
            && entry.cmd == prereq.command
            && config::resolve_override_for_runtime(
                &entry.name,
                &entry.aliases,
                Some(env.package_manager()),
                env.is_android(),
            ) != "NONE"
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdatePrerequisitePhase {
    /// Checks tools needed before bare `github` methods have concrete owners.
    Initial,
    /// Checks only concrete install methods after bare `github` resolution.
    ConcreteOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct UpdatePrerequisite {
    command: &'static str,
    reason: &'static str,
}

fn update_prerequisites(
    entries: &[Entry],
    env: &crate::platform::RuntimeEnv,
    phase: UpdatePrerequisitePhase,
) -> Vec<UpdatePrerequisite> {
    let mut required = BTreeMap::<&'static str, UpdatePrerequisite>::new();
    for entry in entries {
        if !update::active(entry, env) {
            continue;
        }
        if let Some(prereq) =
            method::prerequisite(&entry.method, phase == UpdatePrerequisitePhase::Initial)
        {
            required
                .entry(prereq.command)
                .or_insert(UpdatePrerequisite {
                    command: prereq.command,
                    reason: prereq.reason,
                });
        }
    }
    required.into_values().collect()
}

struct JsonlProgress<'a, W>
where
    W: Write,
{
    out: &'a mut W,
    prompt_out: Option<&'a mut dyn Write>,
    prompt_tty: bool,
    prompt_ack: Option<PromptAck>,
}

struct PromptAck {
    path: PathBuf,
    timeout: Duration,
}

const PROMPT_ACK_ENV: &str = "SHDEPS_PROGRESS_PROMPT_ACK";
const PROMPT_ACK_TOKEN: &[u8] = b"ready\n";
const PROMPT_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const PROMPT_ACK_POLL_INTERVAL: Duration = Duration::from_millis(10);

impl<W> JsonlProgress<'_, W>
where
    W: Write,
{
    fn new(out: &mut W) -> JsonlProgress<'_, W> {
        JsonlProgress {
            out,
            prompt_out: None,
            prompt_tty: false,
            prompt_ack: None,
        }
    }

    fn with_prompt_tty(out: &mut W) -> JsonlProgress<'_, W> {
        JsonlProgress {
            out,
            prompt_out: None,
            prompt_tty: true,
            prompt_ack: env::var_os(PROMPT_ACK_ENV)
                .filter(|path| !path.is_empty())
                .map(|path| PromptAck {
                    path: PathBuf::from(path),
                    timeout: PROMPT_ACK_TIMEOUT,
                }),
        }
    }

    #[cfg(test)]
    fn with_prompt_out<'a>(out: &'a mut W, prompt_out: &'a mut dyn Write) -> JsonlProgress<'a, W> {
        JsonlProgress {
            out,
            prompt_out: Some(prompt_out),
            prompt_tty: false,
            prompt_ack: None,
        }
    }

    #[cfg(test)]
    fn with_prompt_out_and_ack<'a>(
        out: &'a mut W,
        prompt_out: &'a mut dyn Write,
        path: PathBuf,
    ) -> JsonlProgress<'a, W> {
        JsonlProgress {
            out,
            prompt_out: Some(prompt_out),
            prompt_tty: false,
            prompt_ack: Some(PromptAck {
                path,
                timeout: PROMPT_ACK_TIMEOUT,
            }),
        }
    }

    fn event(&mut self, value: serde_json::Value) -> Result<()> {
        crate::cancellation::check()?;
        serde_json::to_writer(&mut self.out, &value)?;
        writeln!(self.out)?;
        self.out.flush()?;
        Ok(())
    }

    fn fresh_prompt_line(&mut self, detail: &str) -> Result<()> {
        if let Some(out) = self.prompt_out.as_deref_mut() {
            write_prompt_status(out, detail, false)?;
            out.flush()?;
        } else if self.prompt_tty {
            if let Ok(mut tty) = OpenOptions::new().write(true).open("/dev/tty") {
                write_prompt_status(&mut tty, detail, color_enabled())?;
                tty.flush()?;
            }
        }
        Ok(())
    }

    fn open_prompt_ack(&self) -> Result<Option<std::fs::File>> {
        let Some(ack) = &self.prompt_ack else {
            return Ok(None);
        };
        open_prompt_ack(ack).map(Some)
    }

    fn wait_for_prompt_ack(&self, input: Option<std::fs::File>) -> Result<()> {
        let Some(ack) = &self.prompt_ack else {
            debug_assert!(input.is_none());
            return Ok(());
        };
        wait_for_prompt_ack(
            ack,
            input.expect("configured prompt acknowledgement must be open"),
        )
    }
}

impl<W> update::Progress for JsonlProgress<'_, W>
where
    W: Write,
{
    fn phase(&mut self, phase: update::Phase<'_>) -> Result<()> {
        self.event(json!({
            "event": "phase",
            "group": phase.group,
            "phase": phase.key,
            "label": phase.label,
            "status": phase.status,
            "detail": phase.detail,
            "done": phase.done,
            "total": phase.total,
        }))
    }

    fn item(&mut self, group: &'static str, item: &update::Item) -> Result<()> {
        self.event(json!({
            "event": "item",
            "group": group,
            "status": item_status(item),
            "name": item.name.as_str(),
            "detail": item.detail.as_str(),
        }))
    }

    fn waiting(&mut self, phase: update::Phase<'_>, name: &str) -> Result<()> {
        self.event(json!({
            "event": "waiting",
            "group": phase.group,
            "phase": phase.key,
            "label": phase.label,
            "name": name,
            "done": phase.done,
            "total": phase.total,
        }))
    }

    fn pause_for_prompt(&mut self, detail: &str) -> Result<()> {
        crate::cancellation::check()?;
        let spawn_guard = self
            .prompt_ack
            .as_ref()
            .map(|ack| {
                crate::cancellation::exclusive_spawn_guard(
                    Instant::now() + ack.timeout.max(Duration::from_secs(1)),
                )
            })
            .transpose()?;
        // Hold the read end before advertising the prompt. A supervising
        // writer can then use O_WRONLY|O_NONBLOCK: ENXIO means there is no
        // longer a live acknowledgement receiver. Excluding concurrent owned
        // forks for the lease lifetime prevents a pre-exec child from
        // inheriting that reader before O_CLOEXEC takes effect.
        let prompt_ack = self.open_prompt_ack()?;
        self.event(json!({
            "event": "prompt",
            "status": "running",
            "detail": detail,
        }))?;
        self.wait_for_prompt_ack(prompt_ack)?;
        crate::cancellation::check()?;
        let result = self.fresh_prompt_line(detail);
        drop(spawn_guard);
        result
    }
}

#[cfg(unix)]
fn open_prompt_ack(ack: &PromptAck) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let input = options.open(&ack.path).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "cannot open progress prompt acknowledgement {}: {error}",
                ack.path.display()
            ),
        )
    })?;
    if !input.metadata()?.file_type().is_fifo() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "progress prompt acknowledgement is not a FIFO: {}",
                ack.path.display()
            ),
        )
        .into());
    }
    Ok(input)
}

#[cfg(unix)]
fn wait_for_prompt_ack(ack: &PromptAck, mut input: std::fs::File) -> Result<()> {
    let deadline = Instant::now() + ack.timeout;
    let mut received = Vec::with_capacity(PROMPT_ACK_TOKEN.len());
    loop {
        crate::cancellation::check()?;
        let mut bytes = [0_u8; 16];
        match input.read(&mut bytes) {
            Ok(0) => {}
            Ok(count) => {
                received.extend_from_slice(&bytes[..count]);
                if received.len() > PROMPT_ACK_TOKEN.len()
                    || !PROMPT_ACK_TOKEN.starts_with(&received)
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid progress prompt acknowledgement (expected ready)",
                    )
                    .into());
                }
                // The renderer holds the acknowledgement FIFO open for the
                // whole run (one token per prompt), so EOF never arrives
                // mid-run. Accept the complete token without waiting for it.
                if received == PROMPT_ACK_TOKEN {
                    return Ok(());
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error.into()),
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "timed out waiting for progress prompt acknowledgement from {}",
                    ack.path.display()
                ),
            )
            .into());
        }
        std::thread::sleep(PROMPT_ACK_POLL_INTERVAL.min(deadline - now));
    }
}

#[cfg(not(unix))]
fn open_prompt_ack(ack: &PromptAck) -> Result<std::fs::File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!(
            "progress prompt acknowledgement is unsupported on this platform: {}",
            ack.path.display()
        ),
    )
    .into())
}

#[cfg(not(unix))]
fn wait_for_prompt_ack(_ack: &PromptAck, _input: std::fs::File) -> Result<()> {
    unreachable!("unsupported prompt acknowledgement cannot produce an open reader")
}

struct TtyProgress<'a, W>
where
    W: Write,
{
    out: &'a mut W,
    rows: Vec<TtyProgressRow>,
    active: bool,
    finished: bool,
    rendered_rows: usize,
    color: bool,
}

struct TtyProgressRow {
    stage: &'static str,
    label: String,
    started: Option<Instant>,
    elapsed_ms: Option<u128>,
    done: usize,
    total: usize,
    touched: bool,
    components: BTreeMap<&'static str, (usize, usize)>,
}

impl<W> TtyProgress<'_, W>
where
    W: Write,
{
    #[cfg(test)]
    fn new(out: &mut W, stages: Vec<TtyProgressStage>) -> TtyProgress<'_, W> {
        TtyProgress::new_with_color(out, stages, false)
    }

    fn new_colored(out: &mut W, stages: Vec<TtyProgressStage>) -> TtyProgress<'_, W> {
        TtyProgress::new_with_color(out, stages, color_enabled())
    }

    fn new_with_color(
        out: &mut W,
        stages: Vec<TtyProgressStage>,
        color: bool,
    ) -> TtyProgress<'_, W> {
        TtyProgress {
            out,
            rows: stages
                .into_iter()
                .map(|stage| TtyProgressRow {
                    stage: stage.stage,
                    label: progress_label(update::label_for_display_group(stage.stage)),
                    started: None,
                    elapsed_ms: None,
                    done: 0,
                    total: stage.total,
                    touched: false,
                    components: BTreeMap::new(),
                })
                .collect(),
            active: false,
            finished: false,
            rendered_rows: 0,
            color,
        }
    }

    fn start(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let rows = self.live_rows();
        self.rewrite_rows(&rows, false, None)
    }

    fn finish(
        &mut self,
        summary: &update::Summary,
        entries: &[Entry],
        footer: Option<&str>,
    ) -> Result<()> {
        if self.rows.is_empty() {
            self.finished = true;
            self.active = false;
            self.rendered_rows = 0;
            return Ok(());
        }

        let final_rows = self.final_rows(summary, entries);
        self.rewrite_rows(&final_rows, true, footer)?;
        self.finished = true;
        self.active = false;
        self.rendered_rows = 0;
        Ok(())
    }

    fn final_rows(&self, summary: &update::Summary, entries: &[Entry]) -> Vec<RenderedTtyRow> {
        let mut summaries = BTreeMap::new();
        for group in update::dashboard_group_order().iter().copied() {
            let items = summary
                .items
                .iter()
                .filter(|item| dashboard_group_for_name(entries, &item.name) == group)
                .collect::<Vec<_>>();
            if items.is_empty() {
                continue;
            }
            let counts = update_counts_for_items(&items);
            let elapsed_ms = dashboard_elapsed_ms(summary, group);
            summaries.insert(
                group,
                RenderedTtyRow {
                    status: update_status(counts).to_owned(),
                    detail: format!(
                        "{}: {}",
                        update::label_for_display_group(group),
                        update_count_summary(counts)
                    ),
                    elapsed: elapsed_label_ms(elapsed_ms),
                },
            );
        }

        let mut rows = Vec::new();
        for row in self.ordered_rows() {
            if let Some(mut summary) = summaries.remove(row.stage) {
                if row.touched {
                    summary.elapsed = elapsed_label_ms(row.elapsed_ms.unwrap_or_else(|| {
                        row.started
                            .map_or(0, |started| started.elapsed().as_millis())
                    }));
                }
                rows.push(summary);
            } else if row.touched {
                rows.push(RenderedTtyRow {
                    status: "ok".to_owned(),
                    detail: progress_done_detail(row.stage, &row.label, row.total),
                    elapsed: elapsed_label_ms(row.elapsed_ms.unwrap_or_else(|| {
                        row.started
                            .map_or(0, |started| started.elapsed().as_millis())
                    })),
                });
            }
        }
        rows
    }

    fn rewrite_rows(
        &mut self,
        rows: &[RenderedTtyRow],
        finish_line: bool,
        footer: Option<&str>,
    ) -> Result<()> {
        let previous_rows = self.rendered_rows;
        if self.active {
            write!(self.out, "\r\x1b[K")?;
            if previous_rows > 1 {
                write!(self.out, "\x1b[{}A", previous_rows - 1)?;
            }
        }

        let rendered_rows = rows.len() + usize::from(footer.is_some());
        let line_count = rendered_rows.max(previous_rows);
        for index in 0..line_count {
            write!(self.out, "\r\x1b[K")?;
            if let Some(row) = rows.get(index) {
                write!(
                    self.out,
                    "{}",
                    tty_row_with_color(&row.status, &row.detail, &row.elapsed, self.color)
                )?;
            } else if index == rows.len() {
                if let Some(footer) = footer {
                    write!(self.out, "{footer}")?;
                }
            }
            if index + 1 < line_count {
                writeln!(self.out)?;
            }
        }

        if finish_line {
            let cleared_rows = line_count.saturating_sub(rendered_rows);
            if rows.is_empty() {
                writeln!(self.out)?;
            } else {
                if cleared_rows > 0 {
                    write!(self.out, "\x1b[{}A", cleared_rows)?;
                }
                writeln!(self.out)?;
            }
        } else if line_count > rendered_rows && !rows.is_empty() {
            write!(self.out, "\x1b[{}A", line_count - rendered_rows)?;
        }
        self.out.flush()?;
        self.active = !finish_line;
        self.rendered_rows = if finish_line { 0 } else { rendered_rows };
        Ok(())
    }

    fn progress_row(&mut self, label: &str, phase: &str, done: usize, total: usize) -> Result<()> {
        let spec = update::phase_spec(phase);
        let stage = spec.dashboard_stage;
        let component = spec.component;
        let label = progress_label(label);
        let index = match self.rows.iter().position(|row| row.stage == stage) {
            Some(index) => index,
            None => {
                self.rows.push(TtyProgressRow {
                    stage,
                    label,
                    started: None,
                    elapsed_ms: None,
                    done,
                    total,
                    touched: false,
                    components: BTreeMap::new(),
                });
                self.rows.len() - 1
            }
        };

        {
            let row = &mut self.rows[index];
            let started = *row.started.get_or_insert_with(Instant::now);
            row.components.insert(component, (done, total));
            row.total = row.total.max(total);
            row.done = progress_done(row);
            row.touched = true;
            row.elapsed_ms = Some(started.elapsed().as_millis());
        }

        let rows = self.live_rows();
        self.rewrite_rows(&rows, false, None)
    }

    fn clear_unfinished(&mut self) -> Result<()> {
        if !self.active || self.finished || self.rows.is_empty() {
            return Ok(());
        }
        write!(self.out, "\r\x1b[K")?;
        if self.rendered_rows > 1 {
            write!(self.out, "\x1b[{}A", self.rendered_rows - 1)?;
        }
        for index in 0..self.rendered_rows {
            write!(self.out, "\r\x1b[K")?;
            if index + 1 < self.rendered_rows {
                writeln!(self.out)?;
            }
        }
        self.out.flush()?;
        self.active = false;
        self.rendered_rows = 0;
        Ok(())
    }

    fn ordered_rows(&self) -> Vec<&TtyProgressRow> {
        let mut rows = self.rows.iter().collect::<Vec<_>>();
        rows.sort_by_key(|row| update::dashboard_stage_index(row.stage));
        rows
    }

    fn live_rows(&self) -> Vec<RenderedTtyRow> {
        self.ordered_rows()
            .into_iter()
            .map(|row| {
                let complete = row.touched && progress_complete(row);
                let status = if complete {
                    "ok".to_owned()
                } else if row.touched {
                    spinner_frame(row.done).to_owned()
                } else {
                    "pending".to_owned()
                };
                let elapsed_ms = row.elapsed_ms.unwrap_or_else(|| {
                    row.started
                        .map_or(0, |started| started.elapsed().as_millis())
                });
                RenderedTtyRow {
                    status,
                    detail: format!("{} {}", row.label, progress_bar(row.done, row.total, 8)),
                    elapsed: elapsed_label_ms(elapsed_ms),
                }
            })
            .collect()
    }
}

struct TtyProgressStage {
    stage: &'static str,
    total: usize,
}

struct RenderedTtyRow {
    status: String,
    detail: String,
    elapsed: String,
}

impl<W> Drop for TtyProgress<'_, W>
where
    W: Write,
{
    fn drop(&mut self) {
        let _ = self.clear_unfinished();
    }
}

impl<W> update::Progress for TtyProgress<'_, W>
where
    W: Write,
{
    fn phase(&mut self, phase: update::Phase<'_>) -> Result<()> {
        crate::cancellation::check()?;
        if phase.total == 0 || phase.status != "running" {
            return Ok(());
        }
        self.progress_row(phase.label, phase.key, phase.done, phase.total)
    }

    fn item(&mut self, _group: &'static str, _item: &update::Item) -> Result<()> {
        Ok(())
    }

    fn pause_for_prompt(&mut self, detail: &str) -> Result<()> {
        crate::cancellation::check()?;
        self.clear_unfinished()?;
        write_prompt_status(self.out, detail, self.color)?;
        self.out.flush()?;
        Ok(())
    }
}

fn prune_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    let mut prune_options = PruneOptions {
        quiet: options.quiet,
        ..PruneOptions::default()
    };
    for arg in args {
        match arg.as_str() {
            "-y" => prune_options.yes = true,
            "--dry-run" => prune_options.dry_run = true,
            other => {
                writeln!(stderr, "error: unknown prune option '{other}'")?;
                return Ok(2);
            }
        }
    }

    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    let (pkg_mgr, env) = detected_runtime_env();
    let env_vars = env_vars(options);
    let manifest_path = manifest::path(&roots.state_dir);
    let manifest = manifest::read(&manifest_path)?;
    // Prune loads config once for the lock-free preview and again under the
    // state lock; both loads apply the same presence rule and resolution.
    let load_config = |manifest: &Manifest| -> Result<Vec<Entry>> {
        let Some(config) = config::load_dir_for_runtime_if_present(&roots.conf_dir, &env)? else {
            // Other commands read a missing config directory as "nothing
            // configured". For prune that orphans every tracked dep, and
            // `-y` (cron, dot) skips the all-orphans guard, so an unmounted
            // home, a dangling symlink, or half-applied dotfiles would wipe
            // every install. Refuse unless there is nothing to remove (a
            // fresh or config-less host must not fail every run). An
            // existing empty directory stays the explicit empty config.
            if manifest.effective_entries().is_empty() {
                return Ok(Vec::new());
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "config directory does not exist: {}; refusing to prune \
                     (create it, even empty, to confirm the config)",
                    roots.conf_dir.display()
                ),
            )
            .into());
        };
        // The same goes for a single file: which tracked deps it declares is
        // recorded nowhere, so none of them can be called orphaned.
        if let Some(file) = config.unreadable_files.first() {
            if !manifest.effective_entries().is_empty() {
                return Err(std::io::Error::other(format!(
                    "{file}; refusing to prune (restore the file, or remove it to confirm \
                     that what it declared should go)"
                ))
                .into());
            }
        }
        let entries = parse_entries(&config.entries, &pkg_mgr, &env);
        resolve_github_entries(&entries, &roots, Some(manifest), &env, &env_vars, options)
    };
    let hooks = custom_probe(&pkg_mgr, options.quiet, env.platform());
    let detected = prune::run_with_config_loader(
        &load_config,
        &manifest,
        &manifest_path,
        &roots,
        &hooks,
        &env,
        PruneOptions {
            dry_run: true,
            ..prune_options
        },
        None,
    )?;
    crate::cancellation::check()?;

    if detected.guarded_all_orphans {
        writeln!(
            stderr,
            "warning: no deps in config but {} in manifest — all would be orphaned",
            detected.orphans.len()
        )?;
        writeln!(stderr, "  If intentional, re-run with -y")?;
        return Ok(1);
    }
    if detected.orphans.is_empty() {
        // Nothing is deferred any more (for example the dep was re-added to
        // config), so a later recurrence must be announced again. A dry run
        // leaves state alone.
        if !prune_options.dry_run {
            crate::deferral_notice::record(
                &roots.state_dir,
                crate::deferral_notice::Kind::Uninstalls,
                &[],
                announce_mode(),
            );
        }
        if !prune_options.quiet {
            writeln!(stdout, "No orphaned deps found.")?;
        }
        return Ok(0);
    }
    if prune_options.quiet && !prune_options.yes {
        return Ok(0);
    }

    write_prune_orphans(&detected.orphans, false, stdout)?;
    if prune_options.dry_run {
        // Unattended runs announce a deferral once; show it here every time
        // so the state stays discoverable.
        let deferred = crate::deferral_notice::recorded(
            &roots.state_dir,
            crate::deferral_notice::Kind::Uninstalls,
        );
        for orphan in detected
            .orphans
            .iter()
            .filter(|orphan| deferred.contains(&orphan.name))
        {
            write_row(
                stdout,
                "detail",
                &format!(
                    "{}: last unattended prune deferred its uninstall -- {}",
                    orphan.name,
                    update::SUDO_NO_TERMINAL
                ),
            )?;
        }
        writeln!(stdout, "Dry run — nothing removed.")?;
        return Ok(0);
    }

    crate::cancellation::check()?;
    if !prune_options.yes && !confirm_prune(stdout)? {
        writeln!(stdout, "Aborted.")?;
        return Ok(0);
    }
    crate::cancellation::check()?;

    let manifest = manifest::read(&manifest_path)?;
    let summary = prune::run_with_config_loader(
        &load_config,
        &manifest,
        &manifest_path,
        &roots,
        &hooks,
        &env,
        PruneOptions {
            yes: true,
            dry_run: false,
            quiet: false,
        },
        Some(&detected.orphans),
    )?;
    crate::cancellation::check()?;
    write_prune_results(&summary.removed, stdout, stderr)?;
    let deferred = summary
        .removed
        .iter()
        .filter(|item| item.hook_deferred())
        .map(|item| (item.entry.name.as_str(), ""))
        .collect::<Vec<_>>();
    // Without a terminal (cron) repeat the warning only when the deferred set
    // gains an entry; `prune --dry-run` keeps showing it on demand.
    let announce = crate::deferral_notice::record(
        &roots.state_dir,
        crate::deferral_notice::Kind::Uninstalls,
        &deferred,
        announce_mode(),
    );
    if let Some(warning) = summary.deferred_warning().filter(|_| announce) {
        writeln!(stderr, "  warning: {warning}")?;
    }
    Ok(if summary.has_errors() { 1 } else { 0 })
}

fn self_update_cmd<W, E>(
    args: &[String],
    options: &ParsedOptions,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32>
where
    W: Write,
    E: Write,
{
    if let Some(arg) = args.first() {
        writeln!(stderr, "error: unknown self-update argument '{arg}'")?;
        return Ok(2);
    }

    let source = release_folder::Source::from_env()?;
    write_release_source(&source, stderr)?;
    let dir = shdeps_install_dir()?;
    match self_update::target(&dir)? {
        Target::SourceCheckout => {
            let summary = self_update::source_checkout(&dir, &Process)?;
            crate::cancellation::check()?;
            write_source_self_update(&summary, stderr)?;
            Ok(summary.exit_code())
        }
        Target::ReleaseArchive(metadata) => {
            let roots = runtime::roots(&ProcessEnv, &options.overrides);
            match self_update::release_archive(
                &dir,
                &self_update::Record::new(&roots.state_dir, "shdeps"),
                None,
                &metadata,
                &ProcessEnv,
                &Process,
                &source,
            ) {
                Ok(summary) => {
                    crate::cancellation::check()?;
                    write_release_self_update(&summary, options.quiet, stdout, stderr)?;
                    Ok(summary.exit_code())
                }
                Err(error) => {
                    writeln!(stderr, "shdeps: self-update failed ({error})")?;
                    Ok(1)
                }
            }
        }
        Target::Unsupported { reason } => {
            writeln!(stderr, "{reason}")?;
            Ok(1)
        }
    }
}

fn dep_root<W>(target: &str, options: &ParsedOptions, stdout: &mut W) -> Result<i32>
where
    W: Write,
{
    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    let (_, env) = detected_runtime_env();
    run_path_lookup(
        dep_path::root(target, &roots.dep_path_roots(), &env),
        stdout,
    )
}

fn dep_path<W>(target: &str, rel: &str, options: &ParsedOptions, stdout: &mut W) -> Result<i32>
where
    W: Write,
{
    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    let (_, env) = detected_runtime_env();
    run_path_lookup(
        dep_path::path(target, rel, &roots.dep_path_roots(), &env),
        stdout,
    )
}

fn dep_file<W>(target: &str, rel: &str, options: &ParsedOptions, stdout: &mut W) -> Result<i32>
where
    W: Write,
{
    let roots = runtime::roots(&ProcessEnv, &options.overrides);
    let (_, env) = detected_runtime_env();
    run_path_lookup(
        dep_path::file(target, rel, &roots.dep_path_roots(), &env),
        stdout,
    )
}

/// Loads config for an interactive read-only command (`list`, `check`).
///
/// An unreadable config directory stays "no config" here, as it always was,
/// because these commands change nothing; one warning line makes the cause
/// visible. Startup paths (`dep-path`, `shdeps_load`, completion) use the
/// silent loaders instead.
fn read_only_config<E>(
    conf_dir: &Path,
    env: &crate::platform::RuntimeEnv,
    stderr: &mut E,
) -> Result<Vec<String>>
where
    E: Write,
{
    let loaded = config::load_dir_for_runtime_read_only(conf_dir, env)?;
    if let Some(reason) = loaded.unreadable {
        writeln!(stderr, "warning: {reason}; treating as no config")?;
    }
    for file in &loaded.unreadable_files {
        writeln!(stderr, "warning: {file}; skipped")?;
    }
    Ok(loaded.entries)
}

/// Builds one runtime identity from an already-detected package manager.
fn runtime_env_for_manager(pkg_mgr: &str) -> crate::platform::RuntimeEnv {
    runtime::runtime_env(&ProcessEnv).with_package_manager(pkg_mgr)
}

/// Detects the package manager once and returns it with the matching runtime identity.
fn detected_runtime_env() -> (String, crate::platform::RuntimeEnv) {
    let pkg_mgr = process::detect_package_manager(&Process);
    let env = runtime_env_for_manager(&pkg_mgr);
    (pkg_mgr, env)
}

fn parse_entries(
    raw_entries: &[String],
    pkg_mgr: &str,
    env: &crate::platform::RuntimeEnv,
) -> Vec<Entry> {
    let pkg_mgr = if pkg_mgr.is_empty() {
        None
    } else {
        Some(pkg_mgr)
    };
    raw_entries
        .iter()
        .map(|entry| config::parse_entry_for_runtime(entry, pkg_mgr, env.is_android()))
        .collect()
}

fn resolve_github_entries(
    entries: &[Entry],
    roots: &runtime::Roots,
    manifest: Option<&Manifest>,
    env: &crate::platform::RuntimeEnv,
    env_vars: &BTreeMap<String, String>,
    options: &ParsedOptions,
) -> Result<Vec<Entry>> {
    resolve_github_entries_with_options(
        entries,
        roots,
        manifest,
        env,
        env_vars,
        github_options(options),
        &release_folder::Source::from_env()?,
    )
}

fn resolve_github_entry(
    entry: &Entry,
    roots: &runtime::Roots,
    manifest: Option<&Manifest>,
    env: &crate::platform::RuntimeEnv,
    env_vars: &BTreeMap<String, String>,
    options: &ParsedOptions,
) -> Result<Entry> {
    let source = release_folder::Source::from_env()?;
    let context = github_method::Context {
        roots,
        manifest,
        env,
        env_vars,
        runner: &Process,
        client: &source,
    };
    github_method::resolve_entry(entry, &context, github_options(options))
}

struct ResolveGithubInputs<'a> {
    roots: &'a runtime::Roots,
    manifest: Option<&'a Manifest>,
    env: &'a crate::platform::RuntimeEnv,
    env_vars: &'a BTreeMap<String, String>,
    options: github_method::Options,
    client: &'a dyn crate::http::Client,
}

fn resolve_github_entries_with_options(
    entries: &[Entry],
    roots: &runtime::Roots,
    manifest: Option<&Manifest>,
    env: &crate::platform::RuntimeEnv,
    env_vars: &BTreeMap<String, String>,
    options: github_method::Options,
    client: &dyn crate::http::Client,
) -> Result<Vec<Entry>> {
    let inputs = ResolveGithubInputs {
        roots,
        manifest,
        env,
        env_vars,
        options,
        client,
    };
    resolve_github_entries_with_inputs(entries, &inputs)
}

fn resolve_github_entries_with_inputs(
    entries: &[Entry],
    inputs: &ResolveGithubInputs<'_>,
) -> Result<Vec<Entry>> {
    let context = github_method::Context {
        roots: inputs.roots,
        manifest: inputs.manifest,
        env: inputs.env,
        env_vars: inputs.env_vars,
        runner: &Process,
        client: inputs.client,
    };
    github_method::resolve_entries_with_progress(
        entries,
        &context,
        inputs.options,
        jobs::github_max(inputs.env_vars),
        |_done, _total| Ok(()),
    )
}

fn resolve_github_entries_with_progress_sink(
    entries: &[Entry],
    inputs: &ResolveGithubInputs<'_>,
    progress: &mut dyn update::Progress,
) -> Result<Vec<Entry>> {
    let context = github_method::Context {
        roots: inputs.roots,
        manifest: inputs.manifest,
        env: inputs.env,
        env_vars: inputs.env_vars,
        runner: &Process,
        client: inputs.client,
    };
    github_method::resolve_entries_with_progress(
        entries,
        &context,
        inputs.options,
        jobs::github_max(inputs.env_vars),
        |done, total| {
            progress.phase(update::running_phase(
                update::PHASE_GITHUB_METHODS,
                done,
                total,
            ))
        },
    )
}

fn resolve_github_entries_with_progress<W>(
    entries: &[Entry],
    inputs: &ResolveGithubInputs<'_>,
    stdout: &mut W,
) -> Result<Vec<Entry>>
where
    W: Write,
{
    let context = github_method::Context {
        roots: inputs.roots,
        manifest: inputs.manifest,
        env: inputs.env,
        env_vars: inputs.env_vars,
        runner: &Process,
        client: inputs.client,
    };
    let mut progress = JsonlProgress::new(stdout);
    github_method::resolve_entries_with_progress(
        entries,
        &context,
        inputs.options,
        jobs::github_max(inputs.env_vars),
        |done, total| {
            update::Progress::phase(
                &mut progress,
                update::running_phase(update::PHASE_GITHUB_METHODS, done, total),
            )
        },
    )
}

fn github_options(options: &ParsedOptions) -> github_method::Options {
    github_method::Options {
        force: runtime::force(&ProcessEnv, &options.overrides),
        reinstall: runtime::reinstall(&ProcessEnv, &options.overrides),
        remote_ttl: remote_ttl(),
        ..github_method::Options::default()
    }
}

fn github_options_from_update(options: UpdateOptions) -> github_method::Options {
    github_method::Options {
        force: options.force,
        reinstall: options.reinstall,
        now: options.now,
        remote_ttl: options.remote_ttl,
    }
}

fn write_list<W>(statuses: &[DependencyStatus], stdout: &mut W) -> Result<()>
where
    W: Write,
{
    let name_width = statuses
        .iter()
        .map(|status| status.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    let method_width = statuses
        .iter()
        .map(|status| status.method.len())
        .max()
        .unwrap_or(6)
        .max(6);

    writeln!(
        stdout,
        "{:<name_width$} {:<method_width$} {:<12} DETAILS",
        "NAME", "METHOD", "STATUS"
    )?;
    writeln!(
        stdout,
        "{:<name_width$} {:<method_width$} {:<12} -------",
        "----", "------", "------"
    )?;

    for status in statuses {
        let (state, detail) = list_fields(&status.state);
        writeln!(
            stdout,
            "{:<name_width$} {:<method_width$} {:<12} {}",
            status.name, status.method, state, detail
        )?;
    }
    Ok(())
}

fn list_fields(state: &State) -> (&'static str, String) {
    match state {
        State::Installed { detail } => ("installed", detail.clone().unwrap_or_default()),
        State::Missing => ("missing", String::new()),
        State::Skipped(SkipReason::Platform) => ("skipped", "(platform)".to_owned()),
        State::Skipped(SkipReason::Host) => ("skipped", "(host)".to_owned()),
        State::Skipped(SkipReason::ManagerFilter) => ("skipped", "(manager filter)".to_owned()),
        State::Skipped(SkipReason::UserFilter) => ("skipped", "(user filter)".to_owned()),
        State::Skipped(SkipReason::InvalidFilter) => ("skipped", "(invalid filter)".to_owned()),
        State::Skipped(SkipReason::PackageManager) => ("skipped", "(pkg manager)".to_owned()),
    }
}

fn write_check<W>(status: &DependencyStatus, stdout: &mut W) -> Result<()>
where
    W: Write,
{
    match &status.state {
        State::Installed { detail } => {
            if let Some(detail) = detail {
                writeln!(stdout, "{}: installed ({detail})", status.name)?;
            } else {
                writeln!(stdout, "{}: installed", status.name)?;
            }
        }
        State::Missing => {
            writeln!(stdout, "{}: not installed", status.name)?;
        }
        State::Skipped(SkipReason::Platform) => {
            writeln!(stdout, "{}: skipped (platform mismatch)", status.name)?;
        }
        State::Skipped(SkipReason::Host) => {
            writeln!(stdout, "{}: skipped (host mismatch)", status.name)?;
        }
        State::Skipped(SkipReason::ManagerFilter) => {
            writeln!(stdout, "{}: skipped (manager filter)", status.name)?;
        }
        State::Skipped(SkipReason::UserFilter) => {
            writeln!(stdout, "{}: skipped (user filter)", status.name)?;
        }
        State::Skipped(SkipReason::InvalidFilter) => {
            writeln!(stdout, "{}: skipped (invalid filter)", status.name)?;
        }
        State::Skipped(SkipReason::PackageManager) => {
            writeln!(stdout, "{}: skipped (pkg manager)", status.name)?;
        }
    }
    Ok(())
}

fn cleanup_leftover_message(summary: &update::Summary, name: &str) -> String {
    let base = format!("{name}: old-method cleanup left artifacts behind");
    summary
        .leftover_details
        .get(name)
        .map_or(base.clone(), |detail| format!("{base}: {detail}"))
}

fn post_failed_message(summary: &update::Summary, name: &str) -> String {
    let base = format!("{name}: post hook failed");
    summary
        .failed_details
        .get(name)
        .map_or(base.clone(), |detail| format!("{base} -- {detail}"))
}

fn write_update_summary<W, E>(
    summary: &update::Summary,
    entries: &[Entry],
    active_count: usize,
    quiet: bool,
    verbose: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<()>
where
    W: Write,
    E: Write,
{
    if verbose && !quiet {
        return write_verbose_update_summary(summary, entries, active_count, stdout, stderr);
    }

    let mut item_failures = std::collections::BTreeSet::new();
    for item in &summary.items {
        if item.failed {
            item_failures.insert(item.name.as_str());
            write_row(stderr, "failed", &format!("{}: {}", item.name, item.detail))?;
        }
    }
    write_item_warnings(summary, stderr)?;

    for name in &summary.failed {
        if !item_failures.contains(name.as_str()) {
            write_row(stderr, "failed", &post_failed_message(summary, name))?;
        }
    }

    for name in &summary.leftovers {
        write_row(stderr, "warning", &cleanup_leftover_message(summary, name))?;
    }
    write_deferred_posts_warning(summary, stderr)?;

    if !quiet {
        write_normal_group_summaries(summary, entries, stdout)?;
        let counts = update_counts(summary, active_count);
        if counts.failed == 0 {
            write_row(
                stdout,
                update_status(counts),
                &update_ok_summary(
                    counts.changed,
                    counts.warnings,
                    counts.current,
                    counts.skipped,
                ),
            )?;
        } else {
            write_row(stderr, "failed", &format!("{} failed", counts.failed))?;
        }
    }

    Ok(())
}

fn write_update_terminal_summary<W, E>(
    summary: &update::Summary,
    entries: &[Entry],
    quiet: bool,
    verbose: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<()>
where
    W: Write,
    E: Write,
{
    if verbose && !quiet {
        return write_verbose_update_terminal_summary(summary, entries, stdout, stderr);
    }

    let mut item_failures = std::collections::BTreeSet::new();
    for item in &summary.items {
        if item.failed {
            item_failures.insert(item.name.as_str());
            write_row(stderr, "failed", &format!("{}: {}", item.name, item.detail))?;
        }
    }
    write_item_warnings(summary, stderr)?;

    for name in &summary.failed {
        if !item_failures.contains(name.as_str()) {
            write_row(stderr, "failed", &post_failed_message(summary, name))?;
        }
    }

    for name in &summary.leftovers {
        write_row(stderr, "warning", &cleanup_leftover_message(summary, name))?;
    }
    write_deferred_posts_warning(summary, stderr)?;

    Ok(())
}

fn write_verbose_update_terminal_summary<W, E>(
    summary: &update::Summary,
    entries: &[Entry],
    stdout: &mut W,
    stderr: &mut E,
) -> Result<()>
where
    W: Write,
    E: Write,
{
    let mut item_failures = std::collections::BTreeSet::new();
    for group in update::dashboard_group_order().iter().copied() {
        let items = summary
            .items
            .iter()
            .filter(|item| dashboard_group_for_name(entries, &item.name) == group)
            .collect::<Vec<_>>();
        if items.is_empty() {
            continue;
        }
        write_group(stdout, update::label_for_display_group(group))?;
        for item in items {
            if item.failed {
                item_failures.insert(item.name.as_str());
                write_nested_row(stderr, "failed", &format!("{}: {}", item.name, item.detail))?;
            } else {
                write_nested_row(
                    stdout,
                    item_status(item),
                    &format!("{}: {}", item.name, item.detail),
                )?;
            }
        }
    }

    for name in &summary.failed {
        if !item_failures.contains(name.as_str()) {
            write_row(stderr, "failed", &post_failed_message(summary, name))?;
        }
    }

    for name in &summary.leftovers {
        write_row(stderr, "warning", &cleanup_leftover_message(summary, name))?;
    }
    write_deferred_posts_warning(summary, stderr)?;

    Ok(())
}

/// Records this run's deferred posts and reports whether a text renderer
/// should announce them (see `deferral_notice`).
fn record_deferred_posts(
    state_dir: &Path,
    summary: &update::Summary,
    mode: crate::deferral_notice::Mode,
) -> bool {
    let entries = summary
        .deferred_posts
        .iter()
        .map(|name| {
            let detail = summary
                .deferred_details
                .get(name)
                .map_or("", String::as_str);
            (name.as_str(), detail)
        })
        .collect::<Vec<_>>();
    crate::deferral_notice::record(
        state_dir,
        crate::deferral_notice::Kind::Posts,
        &entries,
        mode,
    )
}

/// Record mode for a run that prints the deferral warning itself.
fn announce_mode() -> crate::deferral_notice::Mode {
    crate::deferral_notice::Mode::Announce {
        terminal: process::controlling_terminal(),
    }
}

/// Writes the one-line warning for post hooks deferred until sudo can prompt.
fn write_deferred_posts_warning<E>(summary: &update::Summary, stderr: &mut E) -> Result<()>
where
    E: Write,
{
    if summary.deferred_posts_already_announced {
        return Ok(());
    }
    if let Some(warning) = summary.deferred_posts_warning() {
        write_row(stderr, "warning", &warning)?;
    }
    Ok(())
}

fn write_item_warnings<E>(summary: &update::Summary, stderr: &mut E) -> Result<()>
where
    E: Write,
{
    for item in &summary.items {
        if item.status == update::ItemStatus::Warning {
            write_row(
                stderr,
                "warning",
                &format!("{}: {}", item.name, item.detail),
            )?;
        }
    }
    Ok(())
}

fn terminal_progress_plan(
    entries: &[Entry],
    env: &crate::platform::RuntimeEnv,
) -> Vec<TtyProgressStage> {
    let mut totals = BTreeMap::<&'static str, usize>::new();
    for entry in entries.iter().filter(|entry| update::active(entry, env)) {
        if entry.method == method::GITHUB {
            *totals.entry(update::DASH_METHOD_RESOLUTION).or_insert(0) += 1;
            *totals.entry(update::DASH_GITHUB).or_insert(0) += 1;
            continue;
        }

        if method::is_github_config(&entry.method) {
            *totals.entry(update::DASH_GITHUB).or_insert(0) += 1;
            continue;
        }

        let stage = update::display_group_for_update_group(update::group_for_method(&entry.method));
        *totals.entry(stage).or_insert(0) += 1;
    }

    update::dashboard_stage_order()
        .iter()
        .filter_map(|stage| {
            totals
                .get(stage)
                .copied()
                .filter(|total| *total > 0)
                .map(|total| TtyProgressStage { stage, total })
        })
        .collect()
}

fn write_normal_group_summaries<W>(
    summary: &update::Summary,
    entries: &[Entry],
    stdout: &mut W,
) -> Result<()>
where
    W: Write,
{
    for group in update::dashboard_group_order().iter().copied() {
        let items = summary
            .items
            .iter()
            .filter(|item| dashboard_group_for_name(entries, &item.name) == group)
            .collect::<Vec<_>>();
        if items.is_empty() {
            continue;
        }
        let counts = update_counts_for_items(&items);
        let status = update_status(counts);
        write_row(
            stdout,
            status,
            &format!(
                "{}: {}",
                update::label_for_display_group(group),
                update_count_summary(counts)
            ),
        )?;
        for item in items {
            if item.status == update::ItemStatus::Changed {
                write_nested_row(
                    stdout,
                    "changed",
                    &format!("{}: {}", item.name, item.detail),
                )?;
            }
        }
    }
    Ok(())
}

fn write_verbose_update_summary<W, E>(
    summary: &update::Summary,
    entries: &[Entry],
    active_count: usize,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<()>
where
    W: Write,
    E: Write,
{
    let mut item_failures = std::collections::BTreeSet::new();
    for group in update::dashboard_group_order().iter().copied() {
        let items = summary
            .items
            .iter()
            .filter(|item| dashboard_group_for_name(entries, &item.name) == group)
            .collect::<Vec<_>>();
        if items.is_empty() {
            continue;
        }
        write_group(stdout, update::label_for_display_group(group))?;
        for item in items {
            if item.failed {
                item_failures.insert(item.name.as_str());
                write_nested_row(stderr, "failed", &format!("{}: {}", item.name, item.detail))?;
            } else {
                write_nested_row(
                    stdout,
                    item_status(item),
                    &format!("{}: {}", item.name, item.detail),
                )?;
            }
        }
    }

    for name in &summary.failed {
        if !item_failures.contains(name.as_str()) {
            write_row(stderr, "failed", &post_failed_message(summary, name))?;
        }
    }

    for name in &summary.leftovers {
        write_row(stderr, "warning", &cleanup_leftover_message(summary, name))?;
    }
    write_deferred_posts_warning(summary, stderr)?;

    let counts = update_counts(summary, active_count);
    if counts.failed == 0 {
        write_row(
            stdout,
            update_status(counts),
            &update_ok_summary(
                counts.changed,
                counts.warnings,
                counts.current,
                counts.skipped,
            ),
        )?;
    } else {
        write_row(stderr, "failed", &format!("{} failed", counts.failed))?;
    }
    Ok(())
}

fn group_for_name(entries: &[Entry], name: &str) -> &'static str {
    entries
        .iter()
        .find(|entry| entry.name == name)
        .map(|entry| update::group_for_method(&entry.method))
        .unwrap_or(update::GROUP_OTHER)
}

fn dashboard_group_for_name(entries: &[Entry], name: &str) -> &'static str {
    update::display_group_for_update_group(group_for_name(entries, name))
}

fn dashboard_elapsed_ms(summary: &update::Summary, group: &str) -> u128 {
    summary
        .groups
        .iter()
        .filter(|summary| update::display_group_for_update_group(summary.group) == group)
        .map(|summary| summary.elapsed_ms)
        .max()
        .unwrap_or(0)
}

fn write_update_summary_jsonl<W>(
    summary: &update::Summary,
    entries: &[Entry],
    active_count: usize,
    progress: &mut JsonlProgress<'_, W>,
) -> Result<()>
where
    W: Write,
{
    for item in &summary.items {
        if item.status == update::ItemStatus::Warning {
            progress.event(json!({
                "event": "warning",
                "status": "warning",
                "detail": format!("{}: {}", item.name, item.detail),
            }))?;
        }
    }
    // A parent renderer (dot) shows this as a note and the summary status
    // below as a warning, so a deferred post never looks like a failure.
    if let Some(warning) = summary.deferred_posts_warning() {
        progress.event(json!({
            "event": "warning",
            "status": "warning",
            "detail": warning,
        }))?;
    }
    write_group_summaries_jsonl(summary, entries, progress)?;
    let counts = update_counts(summary, active_count);
    let status = update_status(counts);
    progress.event(json!({
        "event": "summary",
        "status": status,
        "changed": counts.changed,
        "warnings": counts.warnings,
        "current": counts.current,
        "skipped": counts.skipped,
        "failed": counts.failed,
    }))
}

fn write_group_summaries_jsonl<W>(
    summary: &update::Summary,
    entries: &[Entry],
    progress: &mut JsonlProgress<'_, W>,
) -> Result<()>
where
    W: Write,
{
    let elapsed = summary
        .groups
        .iter()
        .map(|group| (group.group, group.elapsed_ms))
        .collect::<BTreeMap<_, _>>();
    for group in update::update_group_order().iter().copied() {
        let items = summary
            .items
            .iter()
            .filter(|item| group_for_name(entries, &item.name) == group)
            .collect::<Vec<_>>();
        if items.is_empty() {
            continue;
        }
        let counts = update_counts_for_items(&items);
        progress.event(json!({
            "event": "group_summary",
            "group": group,
            "label": update::label_for_display_group(update::display_group_for_update_group(group)),
            "status": update_status(counts),
            "changed": counts.changed,
            "warnings": counts.warnings,
            "current": counts.current,
            "skipped": counts.skipped,
            "failed": counts.failed,
            "elapsed_ms": elapsed.get(group).copied().unwrap_or(0),
        }))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UpdateCounts {
    changed: usize,
    warnings: usize,
    current: usize,
    skipped: usize,
    failed: usize,
}

fn update_counts(summary: &update::Summary, active_count: usize) -> UpdateCounts {
    let changed = summary
        .items
        .iter()
        .filter(|item| item.status == update::ItemStatus::Changed)
        .count();
    // Deferred posts count as warnings so the overall status is "warning",
    // not "ok", while they stay pending; they are never failures.
    let warnings = summary
        .items
        .iter()
        .filter(|item| item.status == update::ItemStatus::Warning)
        .count()
        + summary.deferred_posts.len();
    let skipped = summary
        .items
        .iter()
        .filter(|item| item.status == update::ItemStatus::Skipped)
        .count();
    let failed = summary
        .failed
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let current = (active_count + summary.unconfigured_items)
        .saturating_sub(changed + warnings + skipped + failed);
    UpdateCounts {
        changed,
        warnings,
        current,
        skipped,
        failed,
    }
}

fn update_counts_for_items(items: &[&update::Item]) -> UpdateCounts {
    let changed = items
        .iter()
        .filter(|item| item.status == update::ItemStatus::Changed)
        .count();
    let warnings = items
        .iter()
        .filter(|item| item.status == update::ItemStatus::Warning)
        .count();
    let skipped = items
        .iter()
        .filter(|item| item.status == update::ItemStatus::Skipped)
        .count();
    let failed = items
        .iter()
        .filter(|item| item.status == update::ItemStatus::Failed)
        .count();
    let current = items
        .len()
        .saturating_sub(changed + warnings + skipped + failed);
    UpdateCounts {
        changed,
        warnings,
        current,
        skipped,
        failed,
    }
}

fn update_count_summary(counts: UpdateCounts) -> String {
    if counts.failed > 0 {
        let mut parts = vec![format!("{} failed", counts.failed)];
        if counts.warnings > 0 {
            parts.push(format!("{} warning", counts.warnings));
        }
        if counts.changed > 0 {
            parts.push(format!("{} changed", counts.changed));
        }
        if counts.current > 0 {
            parts.push(format!("{} current", counts.current));
        }
        if counts.skipped > 0 {
            parts.push(format!("{} skipped", counts.skipped));
        }
        parts.join(", ")
    } else {
        update_ok_summary(
            counts.changed,
            counts.warnings,
            counts.current,
            counts.skipped,
        )
    }
}

fn item_status(item: &update::Item) -> &'static str {
    match item.status {
        update::ItemStatus::Changed => "changed",
        update::ItemStatus::Warning => "warning",
        update::ItemStatus::Skipped => "skipped",
        update::ItemStatus::Failed => "failed",
        update::ItemStatus::Current | update::ItemStatus::Pending => "ok",
    }
}

fn update_status(counts: UpdateCounts) -> &'static str {
    if counts.failed > 0 {
        "failed"
    } else if counts.warnings > 0 {
        "warning"
    } else if counts.changed > 0 {
        "changed"
    } else {
        "ok"
    }
}

fn update_ok_summary(changed: usize, warnings: usize, current: usize, skipped: usize) -> String {
    let mut parts = Vec::new();
    if warnings > 0 {
        parts.push(format!("{warnings} warning"));
    }
    if changed > 0 {
        parts.push(format!("{changed} changed"));
    }
    if current > 0 || parts.is_empty() {
        parts.push(format!("{current} current"));
    }
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    parts.join(", ")
}

fn write_prune_orphans<W>(
    orphans: &[manifest::ManifestEntry],
    include_hint: bool,
    stdout: &mut W,
) -> Result<()>
where
    W: Write,
{
    write_heading(stdout, "Warnings")?;
    let noun = if orphans.len() == 1 { "dep" } else { "deps" };
    write_row(
        stdout,
        "warning",
        &format!("{} orphaned {noun} no longer in config", orphans.len()),
    )?;
    for orphan in orphans {
        write_row(
            stdout,
            "detail",
            &format!("{} ({})", orphan.name, orphan.method),
        )?;
    }
    if include_hint {
        write_row(
            stdout,
            "hint",
            "run `shdeps prune` to remove orphaned artifacts",
        )?;
    }
    Ok(())
}

fn write_prune_orphans_jsonl<W>(
    orphans: &[manifest::ManifestEntry],
    progress: &mut JsonlProgress<'_, W>,
) -> Result<()>
where
    W: Write,
{
    let noun = if orphans.len() == 1 { "dep" } else { "deps" };
    progress.event(json!({
        "event": "warning",
        "status": "warning",
        "detail": format!("{} orphaned {noun} no longer in config", orphans.len()),
    }))?;
    for orphan in orphans {
        progress.event(json!({
            "event": "detail",
            "status": "detail",
            "detail": format!("{} ({})", orphan.name, orphan.method),
        }))?;
    }
    progress.event(json!({
        "event": "hint",
        "status": "hint",
        "detail": "run `shdeps prune` to remove orphaned artifacts",
    }))?;
    Ok(())
}

fn write_heading<W>(stdout: &mut W, label: &str) -> Result<()>
where
    W: Write,
{
    writeln!(stdout, "{}{label}{}", color("heading"), color("reset"))?;
    Ok(())
}

fn write_group<W>(stdout: &mut W, label: &str) -> Result<()>
where
    W: Write,
{
    writeln!(stdout, "  {}{label}{}", color("detail"), color("reset"))?;
    Ok(())
}

fn write_row<W>(stdout: &mut W, status: &str, detail: &str) -> Result<()>
where
    W: Write,
{
    writeln!(
        stdout,
        "  {}{status:<8}{} {detail}",
        color(status),
        color("reset")
    )?;
    Ok(())
}

fn write_prompt_status<W>(out: &mut W, detail: &str, color_enabled: bool) -> Result<()>
where
    W: Write + ?Sized,
{
    writeln!(
        out,
        "  {}{:<8}{} {detail}",
        color_when("running", color_enabled),
        "running",
        color_when("reset", color_enabled)
    )?;
    Ok(())
}

fn write_nested_row<W>(stdout: &mut W, status: &str, detail: &str) -> Result<()>
where
    W: Write,
{
    writeln!(
        stdout,
        "    {}{status:<8}{} {detail}",
        color(status),
        color("reset")
    )?;
    Ok(())
}

fn progress_label(label: &str) -> String {
    format!("{label:<18}")
}

fn progress_done(row: &TtyProgressRow) -> usize {
    let done = if row.stage == update::DASH_GITHUB {
        let release_done = [
            update::PHASE_GITHUB_RELEASE_METADATA,
            update::PHASE_GITHUB_RELEASE_VERSIONS,
            update::PHASE_GITHUB_RELEASE_INSTALLS,
        ]
        .into_iter()
        .filter_map(|component| row.components.get(component).map(|(done, _)| *done))
        .max()
        .unwrap_or(0);
        let repo_done = row
            .components
            .get(update::PHASE_GITHUB_REPOS)
            .map(|(done, _)| *done)
            .unwrap_or(0);
        release_done + repo_done
    } else {
        row.components
            .values()
            .map(|(component_done, _)| *component_done)
            .sum()
    };

    done.min(row.total)
}

fn progress_complete(row: &TtyProgressRow) -> bool {
    if row.total == 0 || row.done < row.total {
        return false;
    }
    if row.stage != update::DASH_GITHUB {
        return true;
    }

    let release_expected = [
        update::PHASE_GITHUB_RELEASE_METADATA,
        update::PHASE_GITHUB_RELEASE_VERSIONS,
        update::PHASE_GITHUB_RELEASE_INSTALLS,
    ]
    .into_iter()
    .filter_map(|component| row.components.get(component).map(|(_, total)| *total))
    .max()
    .unwrap_or(0);
    let release_done = row
        .components
        .get(update::PHASE_GITHUB_RELEASE_INSTALLS)
        .map(|(done, _)| *done)
        .unwrap_or(0);

    release_expected == 0 || release_done >= release_expected
}

fn progress_done_detail(stage: &str, label: &str, total: usize) -> String {
    let label = label.trim();
    let action = match stage {
        update::DASH_METHOD_RESOLUTION => "resolved",
        _ => "checked",
    };
    format!("{label}: {total} {action}")
}

fn progress_bar(done: usize, total: usize, width: usize) -> String {
    if total == 0 {
        return String::new();
    }
    let filled = ((done.saturating_mul(width)) / total).min(width);
    let empty = width.saturating_sub(filled);
    let digits = total.to_string().len().max(done.to_string().len());
    format!(
        "[{}{}] {:>digits$}/{total}",
        "━".repeat(filled),
        "·".repeat(empty),
        done
    )
}

fn spinner_frame(done: usize) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[done % FRAMES.len()]
}

#[cfg(test)]
fn tty_row(status: &str, detail: &str, elapsed: &str) -> String {
    tty_row_with_color(status, detail, elapsed, false)
}

fn tty_row_with_color(status: &str, detail: &str, elapsed: &str, enabled: bool) -> String {
    let color_status = match status {
        "pending" => "detail",
        "⠋" | "⠙" | "⠹" | "⠸" | "⠼" | "⠴" | "⠦" | "⠧" | "⠇" | "⠏" => "running",
        _ => status,
    };
    format!(
        "  {}{status:<8}{} {detail:<54} {elapsed:>6}",
        color_when(color_status, enabled),
        color_when("reset", enabled)
    )
}

fn elapsed_label_ms(ms: u128) -> String {
    format!("{}s", ms / 1000)
}

fn color(status: &str) -> &'static str {
    color_when(status, color_enabled())
}

fn color_when(status: &str, enabled: bool) -> &'static str {
    if !enabled {
        return "";
    }
    match status {
        "heading" => "\x1b[1;36m",
        "ok" => "\x1b[32m",
        "changed" => "\x1b[34m",
        "running" => "\x1b[36m",
        "skipped" => "\x1b[2m",
        "warning" => "\x1b[33m",
        "failed" => "\x1b[31m",
        "detail" | "hint" => "\x1b[2m",
        "reset" => "\x1b[0m",
        _ => "",
    }
}

fn color_enabled() -> bool {
    std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none()
}

fn write_prune_results<W, E>(items: &[prune::Item], stdout: &mut W, stderr: &mut E) -> Result<()>
where
    W: Write,
    E: Write,
{
    for item in items {
        match item.hook {
            Uninstall::MissingHook if item.entry.method == method::CUSTOM => writeln!(
                stderr,
                "  warning: {} hook file missing — manual cleanup may be needed",
                item.entry.name
            )?,
            Uninstall::MissingFunction if item.entry.method == method::CUSTOM => writeln!(
                stderr,
                "  warning: {} has no uninstall() hook — manual cleanup may be needed",
                item.entry.name
            )?,
            Uninstall::SourceFailed => writeln!(
                stderr,
                "  warning: failed to source hook for {} — kept for the next prune",
                item.entry.name
            )?,
            Uninstall::Failed => {
                writeln!(
                    stderr,
                    "  warning: {} uninstall hook failed — kept for the next prune",
                    item.entry.name
                )?;
            }
            // Reported once for every deferred item after this loop.
            Uninstall::MissingHook
            | Uninstall::MissingFunction
            | Uninstall::Removed
            | Uninstall::SudoUnavailable => {}
            Uninstall::SudoRequired => {
                unreachable!("sudo requests are resolved before prune rendering")
            }
        }

        if let Some(cleanup) = &item.cleanup {
            if cleanup.preserved_package {
                writeln!(
                    stderr,
                    "  {}: pkg dep — remove manually via system package manager",
                    item.entry.name
                )?;
            } else if item.cleanup_error.is_none() {
                writeln!(stdout, "  {} removed", item.entry.name)?;
            }
        }
        if let Some(error) = &item.cleanup_error {
            writeln!(
                stderr,
                "  warning: {} cleanup failed: {error}",
                item.entry.name
            )?;
        }
    }
    Ok(())
}

fn write_source_self_update<E>(summary: &self_update::Summary, stderr: &mut E) -> Result<()>
where
    E: Write,
{
    if summary.outcome == Outcome::PullFailed {
        writeln!(
            stderr,
            "shdeps: self-update failed (git pull --ff-only failed)"
        )?;
    }
    if summary.outcome == Outcome::PullStopped {
        writeln!(stderr, "shdeps: {}", self_update_stopped())?;
    }
    Ok(())
}

fn write_release_self_update<W, E>(
    summary: &self_update::ReleaseArchiveSummary,
    quiet: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<()>
where
    W: Write,
    E: Write,
{
    match &summary.outcome {
        ReleaseArchiveOutcome::Updated { tag } => {
            if !quiet {
                writeln!(stdout, "shdeps: updated to {tag}")?;
            }
        }
        ReleaseArchiveOutcome::Repaired { tag, missing } => {
            if !quiet {
                writeln!(stdout, "shdeps: repaired {tag} (restored {missing})")?;
            }
        }
        ReleaseArchiveOutcome::NoUpdate { current, .. } => {
            if !quiet {
                writeln!(stdout, "shdeps: no update available ({current})")?;
            }
        }
        ReleaseArchiveOutcome::Kept { tag, obstacle } => {
            writeln!(stderr, "shdeps: {}", self_update_kept(tag, obstacle))?;
        }
        ReleaseArchiveOutcome::NotInFolder => {
            if !quiet {
                writeln!(stdout, "shdeps: kept, not in the release folder")?;
            }
        }
        ReleaseArchiveOutcome::NoSelectableRelease => {
            writeln!(stderr, "shdeps: no stable release available")?;
        }
        ReleaseArchiveOutcome::UnsupportedPlatform => {
            writeln!(
                stderr,
                "shdeps: no supported release artifact for this platform"
            )?;
        }
        ReleaseArchiveOutcome::NoSupportedArtifact {
            tag,
            platform_label,
        } => {
            writeln!(
                stderr,
                "shdeps: release {tag} has no artifact for {platform_label}"
            )?;
        }
    }
    Ok(())
}

fn self_update_kept(tag: &str, obstacle: &Obstacle) -> String {
    // `update` checks shdeps itself only once per TTL, so name the command
    // that always tries.
    crate::launch_probe::detail(
        "the installed shdeps",
        &format!("shdeps {tag}"),
        obstacle,
        "run `shdeps self-update`",
    )
}

fn self_update_stopped() -> String {
    format!(
        "self-update stopped: {}",
        crate::update_repo::nothing_arrived()
    )
}

fn write_update_source_self_update_result<E>(
    summary: &self_update::Summary,
    verbose: bool,
    stderr: &mut E,
) -> Result<()>
where
    E: Write,
{
    // The user waited for it, so say why.
    if summary.outcome == Outcome::PullStopped {
        writeln!(stderr, "warning: {}", self_update_stopped())?;
        return Ok(());
    }
    if !verbose {
        return Ok(());
    }

    match summary.outcome {
        Outcome::PullStopped => {}
        Outcome::Unsupported => {
            writeln!(
                stderr,
                "shdeps: update self-check skipped; unsupported install"
            )?;
        }
        Outcome::DirtySkipped => {
            writeln!(stderr, "shdeps: update self-check skipped dirty checkout")?;
        }
        Outcome::Pulled => {
            writeln!(stderr, "shdeps: update self-check pulled source checkout")?;
        }
        Outcome::BuildFailed => {
            writeln!(
                stderr,
                "shdeps: update self-check pulled source checkout but build failed; continuing"
            )?;
        }
        Outcome::PullFailed => {
            writeln!(
                stderr,
                "shdeps: update self-check could not pull source checkout; continuing"
            )?;
        }
    }
    Ok(())
}

fn write_update_release_self_update_result<E>(
    summary: &self_update::ReleaseArchiveSummary,
    verbose: bool,
    stderr: &mut E,
) -> Result<()>
where
    E: Write,
{
    // Only the user can resolve this one, so it is not verbose-only.
    if !verbose && !matches!(summary.outcome, ReleaseArchiveOutcome::Kept { .. }) {
        return Ok(());
    }

    match &summary.outcome {
        ReleaseArchiveOutcome::Kept { tag, obstacle } => {
            writeln!(stderr, "warning: {}", self_update_kept(tag, obstacle))?;
        }
        ReleaseArchiveOutcome::Updated { tag } => {
            writeln!(stderr, "shdeps: update self-check installed {tag}")?;
        }
        ReleaseArchiveOutcome::Repaired { tag, missing } => {
            writeln!(
                stderr,
                "shdeps: update self-check repaired {tag} (restored {missing})"
            )?;
        }
        ReleaseArchiveOutcome::NoUpdate { current, .. } => {
            writeln!(
                stderr,
                "shdeps: update self-check found no newer release ({current})"
            )?;
        }
        ReleaseArchiveOutcome::NotInFolder => {
            writeln!(stderr, "shdeps: kept, not in the release folder")?;
        }
        ReleaseArchiveOutcome::NoSelectableRelease => {
            writeln!(
                stderr,
                "shdeps: update self-check found no stable release; continuing"
            )?;
        }
        ReleaseArchiveOutcome::UnsupportedPlatform => {
            writeln!(
                stderr,
                "shdeps: update self-check has no supported artifact for this platform; continuing"
            )?;
        }
        ReleaseArchiveOutcome::NoSupportedArtifact {
            tag,
            platform_label,
        } => {
            writeln!(
                stderr,
                "shdeps: update self-check found no {platform_label} artifact in {tag}; continuing"
            )?;
        }
    }
    Ok(())
}

fn confirm_prune<W>(stdout: &mut W) -> Result<bool>
where
    W: Write,
{
    crate::cancellation::check()?;
    write!(stdout, "Remove? [y/N] ")?;
    stdout.flush()?;
    let mut reply = String::new();
    read_stdin_line_cancellable(&mut reply)?;
    Ok(reply.trim().eq_ignore_ascii_case("y"))
}

#[cfg(unix)]
fn read_stdin_line_cancellable(reply: &mut String) -> std::io::Result<usize> {
    let stdin = std::io::stdin();
    let mut bytes = Vec::new();
    let mut descriptor = libc::pollfd {
        fd: stdin.as_raw_fd(),
        events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    loop {
        crate::cancellation::check()?;
        // SAFETY: descriptor points to one initialized pollfd for the duration
        // of the call. A short wake interval makes the wait cancellation-aware
        // even on platforms whose signal delivery restarts poll.
        let ready = unsafe { libc::poll(&mut descriptor, 1, 50) };
        if ready > 0 {
            crate::cancellation::check()?;
            let mut byte = 0_u8;
            // SAFETY: stdin remains open for this call and `byte` provides one
            // writable byte. Reading one byte after poll cannot wait for the
            // rest of a partial pipe line, while canonical TTY input remains
            // line-buffered by the terminal driver.
            let count =
                unsafe { libc::read(stdin.as_raw_fd(), std::ptr::from_mut(&mut byte).cast(), 1) };
            if count > 0 {
                bytes.push(byte);
                if byte != b'\n' {
                    continue;
                }
            } else if count < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            crate::cancellation::check()?;
            let text = String::from_utf8(bytes).map_err(|error| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, error.utf8_error())
            })?;
            let count = text.len();
            reply.push_str(&text);
            return Ok(count);
        }
        if ready == 0 {
            continue;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(not(unix))]
fn read_stdin_line_cancellable(reply: &mut String) -> std::io::Result<usize> {
    std::io::stdin().read_line(reply)
}

fn check_exit_code(state: &State) -> i32 {
    match state {
        State::Missing => 1,
        State::Installed { .. } | State::Skipped(_) => 0,
    }
}

fn ensure_bin_dir_on_path(bin_dir: &Path) {
    let current = env::var_os("PATH").unwrap_or_else(default_path);
    let mut paths = vec![bin_dir.to_path_buf()];
    paths.extend(env::split_paths(&current).filter(|path| path != bin_dir));

    if let Ok(joined) = env::join_paths(paths) {
        // Bash prepends SHDEPS_BIN_DIR before update so newly installed tools
        // are immediately visible to later install methods and hooks in the
        // same run. The Rust CLI mutates only this process environment, right
        // before spawning those subprocess-backed phases, to preserve that
        // behavior without making every runner call rebuild PATH by hand.
        //
        // Rust 2024 marks environment mutation unsafe because concurrent reads
        // in other threads can race with the process-wide environment update.
        // `shdeps` reaches this path from the single-threaded CLI command
        // dispatcher before it starts hook/package subprocesses, so there are
        // no Rust threads in this process observing PATH while it changes.
        unsafe {
            env::set_var("PATH", joined);
        }
    }
}

fn default_path() -> std::ffi::OsString {
    // Real interactive shells virtually always provide PATH, but the test
    // harness intentionally starts commands with a scrubbed environment. Bash's
    // hook runner still has to find `bash`, `git`, package managers, and
    // language tools after shdeps prepends SHDEPS_BIN_DIR, so use the standard
    // Unix command locations as the compatibility fallback instead of turning
    // an absent PATH into "only SHDEPS_BIN_DIR".
    std::ffi::OsString::from("/usr/local/bin:/usr/bin:/bin")
}

pub(crate) fn remote_ttl() -> u64 {
    env::var("SHDEPS_REMOTE_TTL")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3600)
}

fn self_update_ttl() -> u64 {
    env::var("SHDEPS_SELF_UPDATE_TTL")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3600)
}

fn custom_probe(pkg_mgr: &str, quiet: bool, platform: &str) -> BashCustomProbe {
    shdeps_lib_path()
        .map(BashCustomProbe::new)
        .unwrap_or_else(BashCustomProbe::rust_prelude)
        .with_package_manager(pkg_mgr)
        .with_quiet(quiet)
        .with_platform(platform)
}

fn shdeps_lib_path() -> Option<PathBuf> {
    // `SHDEPS_LIB` is installer-facing: dotfiles and bootstrap paths use it to
    // pin a concrete sourceable library.
    if let Some(path) = env::var_os("SHDEPS_LIB").map(PathBuf::from) {
        if path.is_file() {
            return Some(path);
        }
    }

    // The normal Rust path uses the generated hook prelude, not a nearby
    // checkout's `shdeps.sh`. That distinction matters for migration testing:
    // cargo integration-test binaries live under the repo and would otherwise
    // accidentally keep exercising the sourceable wrapper simply because it is
    // discoverable from the executable path.
    None
}

fn shdeps_install_dir() -> Result<PathBuf> {
    if let Some(path) = env::var_os("SHDEPS_DIR").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path));
    }

    let exe = env::current_exe()?;
    Ok(install_dir_from_exe(&exe))
}

fn install_dir_from_exe(exe: &Path) -> PathBuf {
    let exe = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let dir = exe.parent().unwrap_or_else(|| Path::new("."));
    if let Some(source_dir) = source_checkout_dir_from_target(dir) {
        return source_dir;
    }

    // Release installs put the Rust binary directly in SHDEPS_DIR, while older
    // source checkouts historically kept a CLI wrapper under bin/. Supporting
    // both shapes lets the same CLI entry point update converted installs and
    // developer checkouts without relying on a wrapper-specific env var.
    if dir.file_name().and_then(|name| name.to_str()) == Some("bin") {
        dir.parent().unwrap_or(dir).to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

fn source_checkout_dir_from_target(dir: &Path) -> Option<PathBuf> {
    let profile = dir.file_name().and_then(|name| name.to_str())?;
    if profile != "debug" && profile != "release" {
        return None;
    }

    let target = dir.parent()?;
    if target.file_name().and_then(|name| name.to_str()) != Some("target") {
        return None;
    }

    let checkout = target.parent()?;
    // `std::env::current_exe()` resolves the `shdeps -> target/release/shdeps`
    // symlink on many Unix hosts. Without this checkout-shape correction,
    // running a source-built binary directly would try to self-update the
    // `target/release` directory instead of the repository that owns it.
    (checkout.join(".git").is_dir() && checkout.join("Cargo.toml").is_file())
        .then(|| checkout.to_path_buf())
}

fn run_path_lookup<W>(result: Result<PathBuf>, stdout: &mut W) -> Result<i32>
where
    W: Write,
{
    match result {
        Ok(path) => {
            writeln!(stdout, "{}", path.display())?;
            Ok(0)
        }
        Err(Error::Resolve(error)) => Ok(error.exit_code()),
        Err(error) => Err(error),
    }
}

fn dep_links_result<W>(
    result: Result<Vec<dep_links::DependencyLink>>,
    stdout: &mut W,
) -> Result<i32>
where
    W: Write,
{
    match result {
        Ok(links) => {
            dep_links::write_tsv(&links, stdout)?;
            Ok(0)
        }
        Err(Error::Resolve(error)) => Ok(error.exit_code()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::ffi::CString;
    use std::fs;
    #[cfg(unix)]
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt as _, symlink};
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    use super::{
        UpdatePrerequisite, install_dir_from_exe, package_bootstraps_prerequisite, run,
        source_checkout_dir_from_target,
    };
    use crate::config::Entry;
    use crate::update::{GroupSummary, Item, ItemReason, Summary};
    use crate::version;

    #[test]
    fn a_failure_outside_the_configuration_does_not_hide_a_current_dependency() {
        let summary = crate::update::Summary {
            failed: vec!["gone".to_owned()],
            unconfigured_items: 1,
            ..Default::default()
        };
        let counts = super::update_counts(&summary, 1);
        assert_eq!((counts.failed, counts.current), (1, 1));
    }

    #[test]
    fn a_self_update_that_stood_still_is_always_named() {
        let summary = super::self_update::Summary {
            dir: std::path::PathBuf::from("/install/shdeps"),
            outcome: super::Outcome::PullStopped,
            relink_extras: true,
        };
        let mut stderr = Vec::new();
        super::write_update_source_self_update_result(&summary, false, &mut stderr).unwrap();
        super::write_source_self_update(&summary, &mut stderr).unwrap();
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            "warning: self-update stopped: nothing arrived for 5 minutes\n\
             shdeps: self-update stopped: nothing arrived for 5 minutes\n"
        );
    }

    #[test]
    fn quiet_update_still_reports_a_self_update_that_does_not_start() {
        let refused = super::Obstacle::Refused {
            sha256: "abc123".to_owned(),
            approval: super::self_update::Approval::Unnoticed,
        };
        let cannot_start = super::Obstacle::CannotStart {
            reason: "no loader".to_owned(),
        };
        for (obstacle, parts) in [
            (refused, ["abc123", "`shdeps self-update`"]),
            (cannot_start, ["keeping the installed shdeps", "no loader"]),
        ] {
            let summary = super::self_update::ReleaseArchiveSummary {
                dir: std::path::PathBuf::from("/install/shdeps"),
                outcome: super::ReleaseArchiveOutcome::Kept {
                    tag: "20260524-120000-deadbeef".to_owned(),
                    obstacle,
                },
            };
            let mut stderr = Vec::new();

            super::write_update_release_self_update_result(&summary, false, &mut stderr).unwrap();

            let shown = String::from_utf8(stderr).unwrap();
            for part in parts.into_iter().chain(["20260524-120000-deadbeef"]) {
                assert!(shown.contains(part), "{part}: {shown}");
            }
        }
    }

    #[test]
    fn package_entry_can_bootstrap_a_method_prerequisite() {
        let env = crate::platform::RuntimeEnv::new("linux", "host").with_package_manager("apt");
        let cargo = Entry {
            name: "cargo".into(),
            method: crate::method::PKG.into(),
            cmd: "cargo".into(),
            cmd_explicit: true,
            aliases: "android:rust,apt:cargo".into(),
            filter: "mgr:!brew,mgr:!pacman".into(),
        };
        let prereq = UpdatePrerequisite {
            command: "cargo",
            reason: "cargo installs",
        };

        assert!(package_bootstraps_prerequisite(&[cargo], &env, prereq));
    }

    #[test]
    fn unavailable_package_cannot_bootstrap_a_method_prerequisite() {
        let env = crate::platform::RuntimeEnv::new("linux", "host").with_package_manager("apk");
        let cargo = Entry {
            name: "cargo".into(),
            method: crate::method::PKG.into(),
            cmd: "cargo".into(),
            cmd_explicit: true,
            aliases: "apk:NONE".into(),
            filter: String::new(),
        };
        let prereq = UpdatePrerequisite {
            command: "cargo",
            reason: "cargo installs",
        };

        assert!(!package_bootstraps_prerequisite(&[cargo], &env, prereq));
    }

    #[test]
    fn inactive_package_cannot_bootstrap_a_method_prerequisite() {
        let env = crate::platform::RuntimeEnv::new("linux", "host").with_package_manager("apt");
        let cargo = Entry {
            name: "cargo".into(),
            method: crate::method::PKG.into(),
            cmd: "cargo".into(),
            cmd_explicit: true,
            aliases: "apt:cargo".into(),
            filter: "mgr:pacman".into(),
        };
        let prereq = UpdatePrerequisite {
            command: "cargo",
            reason: "cargo installs",
        };

        assert!(!package_bootstraps_prerequisite(&[cargo], &env, prereq));
    }

    #[test]
    fn version_prints_embedded_public_version() {
        let (code, stdout, stderr) = run_capture(["version"]);

        assert_eq!(code, 0);
        assert_eq!(stdout, format!("{}\n", version::line()));
        assert!(stderr.is_empty());
    }

    #[test]
    fn help_prints_usage() {
        let (code, stdout, stderr) = run_capture(["help"]);

        assert_eq!(code, 0);
        assert!(stdout.starts_with("Usage: shdeps"));
        assert!(stderr.is_empty());
    }

    #[test]
    fn unknown_option_matches_reference_exit_code() {
        let (code, stdout, stderr) = run_capture(["--version"]);

        assert_eq!(code, 2);
        assert!(stdout.is_empty());
        assert_eq!(
            stderr,
            "error: unknown option '--version'\nRun 'shdeps help' for usage.\n"
        );
    }

    #[test]
    fn path_command_usage_errors_match_reference() {
        let (code, stdout, stderr) = run_capture(["dep-path", "cgraf78/sley"]);

        assert_eq!(code, 2);
        assert!(stdout.is_empty());
        assert_eq!(
            stderr,
            "error: dep-path requires a dependency name and relative path\nUsage: shdeps dep-path <name> <relative-path>\n"
        );
    }

    #[test]
    fn api_version_is_machine_clean_abi_line() {
        let (code, stdout, stderr) = run_capture(["__api", "version"]);

        assert_eq!(code, 0);
        assert_eq!(stdout, "abi:1\n");
        assert!(stderr.is_empty());
    }

    #[test]
    fn api_force_uses_cli_override_as_predicate_status() {
        let (code, stdout, stderr) = run_capture(["--force", "__api", "force"]);

        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
    }

    #[test]
    fn api_load_count_uses_config_parser_without_install_work() {
        let dir = temp_dir("load-count");
        fs::write(
            dir.join("deps.conf"),
            "# comment\nowner/tool.git github:repo\njq pkg\n",
        )
        .unwrap();

        let (code, stdout, stderr) = run_capture_vec(vec![
            "-c".to_owned(),
            dir.to_string_lossy().into_owned(),
            "__api".to_owned(),
            "load-count".to_owned(),
        ]);

        assert_eq!(code, 0);
        assert_eq!(stdout, "2\n");
        assert!(stderr.is_empty());
    }

    #[test]
    fn api_github_release_install_validates_required_arguments() {
        let (code, stdout, stderr) = run_capture(["__api", "github-release-install", "tool"]);

        assert_eq!(code, 2);
        assert!(stdout.is_empty());
        assert_eq!(
            stderr,
            "error: __api github-release-install requires a name and command\n"
        );
    }

    #[test]
    fn target_dir_executables_resolve_to_source_checkout_root() {
        let checkout = temp_dir("target-dir-source-root");
        fs::create_dir_all(checkout.join(".git")).unwrap();
        fs::write(
            checkout.join("Cargo.toml"),
            "[package]\nname = \"shdeps\"\n",
        )
        .unwrap();
        let release_dir = checkout.join("target/release");
        fs::create_dir_all(&release_dir).unwrap();

        assert_eq!(
            source_checkout_dir_from_target(&release_dir),
            Some(checkout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn outer_bin_symlinks_resolve_to_source_checkout_root() {
        let checkout = temp_dir("bin-symlink-source-root");
        fs::create_dir_all(checkout.join(".git")).unwrap();
        fs::write(
            checkout.join("Cargo.toml"),
            "[package]\nname = \"shdeps\"\n",
        )
        .unwrap();
        fs::create_dir_all(checkout.join("target/release")).unwrap();
        fs::write(checkout.join("target/release/shdeps"), "").unwrap();
        symlink("target/release/shdeps", checkout.join("shdeps")).unwrap();

        let bin = temp_dir("bin-symlink-bin");
        symlink(checkout.join("shdeps"), bin.join("shdeps")).unwrap();

        assert_eq!(
            install_dir_from_exe(&bin.join("shdeps")),
            checkout.canonicalize().unwrap()
        );
    }

    #[test]
    fn terminal_progress_bar_preserves_width_and_counts() {
        assert_eq!(super::progress_bar(0, 10, 8), "[········]  0/10");
        assert_eq!(super::progress_bar(5, 10, 8), "[━━━━····]  5/10");
        assert_eq!(super::progress_bar(10, 10, 8), "[━━━━━━━━] 10/10");
    }

    #[test]
    fn terminal_progress_labels_match_update_phases() {
        assert_eq!(
            super::progress_label("Resolve sources"),
            "Resolve sources   "
        );
        assert_eq!(super::progress_label("GitHub"), "GitHub            ");
        assert_eq!(
            crate::update::phase_spec(crate::update::PHASE_GITHUB_RELEASE_METADATA).dashboard_stage,
            crate::update::DASH_GITHUB
        );
        assert_eq!(
            crate::update::phase_spec(crate::update::PHASE_GITHUB_REPOS).dashboard_stage,
            crate::update::DASH_GITHUB
        );
    }

    #[test]
    fn terminal_progress_rows_include_elapsed_column() {
        assert_eq!(
            super::tty_row("running", "Custom            [━━━━····] 1/2", "12s"),
            "  running  Custom            [━━━━····] 1/2                          12s"
        );
    }

    #[test]
    fn terminal_summary_omits_aggregate_status_line() {
        let summary = Summary {
            items: vec![Item::current("jq", ItemReason::Installed, "current")],
            ..Summary::default()
        };
        let entries = vec![Entry {
            name: "jq".to_owned(),
            method: "pkg".to_owned(),
            cmd: "jq".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        }];
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        super::write_update_terminal_summary(
            &summary,
            &entries,
            false,
            false,
            &mut stdout,
            &mut stderr,
        )
        .unwrap();

        assert!(String::from_utf8(stdout).unwrap().is_empty());
        assert!(String::from_utf8(stderr).unwrap().is_empty());
    }

    #[test]
    fn every_text_summary_reports_deferred_posts_as_one_warning() {
        // The live TTY view and the verbose views render through separate
        // writers; each must show the deferral once and never as a failure.
        let summary = Summary {
            items: vec![Item::current("jq", ItemReason::Installed, "current")],
            deferred_posts: vec!["first".to_owned(), "second".to_owned()],
            ..Summary::default()
        };
        let entries = vec![Entry {
            name: "jq".to_owned(),
            method: "pkg".to_owned(),
            cmd: "jq".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        }];
        for verbose in [false, true] {
            for terminal in [false, true] {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                if terminal {
                    super::write_update_terminal_summary(
                        &summary,
                        &entries,
                        false,
                        verbose,
                        &mut stdout,
                        &mut stderr,
                    )
                    .unwrap();
                } else {
                    super::write_update_summary(
                        &summary,
                        &entries,
                        1,
                        false,
                        verbose,
                        &mut stdout,
                        &mut stderr,
                    )
                    .unwrap();
                }
                let stderr = String::from_utf8(stderr).unwrap();
                let stdout = String::from_utf8(stdout).unwrap();
                let context = format!("verbose={verbose} terminal={terminal}");
                assert_eq!(
                    stderr.matches("first, second: post hook deferred").count(),
                    1,
                    "{context}: {stderr}"
                );
                assert!(!stderr.contains("failed"), "{context}: {stderr}");
                assert!(!stdout.contains("failed"), "{context}: {stdout}");
            }
        }
    }

    #[test]
    fn cleanup_leftover_message_surfaces_recovery_detail() {
        let mut summary = Summary::default();
        summary.leftovers.push("tool".to_owned());
        summary.leftover_details.insert(
            "tool".to_owned(),
            "preserved replacement at /tmp/.tool.shdeps-unlink.1".to_owned(),
        );

        assert_eq!(
            super::cleanup_leftover_message(&summary, "tool"),
            "tool: old-method cleanup left artifacts behind: preserved replacement at /tmp/.tool.shdeps-unlink.1"
        );
    }

    #[test]
    fn post_failed_message_surfaces_hook_detail() {
        let mut summary = Summary::default();
        summary.failed.push("tool".to_owned());
        summary
            .failed_details
            .insert("tool".to_owned(), "link farm refresh failed".to_owned());

        assert_eq!(
            super::post_failed_message(&summary, "tool"),
            "tool: post hook failed -- link farm refresh failed"
        );
        assert_eq!(
            super::post_failed_message(&Summary::default(), "tool"),
            "tool: post hook failed"
        );
    }

    #[test]
    fn terminal_summary_reports_repository_pull_warnings() {
        let summary = Summary {
            items: vec![Item::warning(
                "cgraf78/ds",
                ItemReason::RepoPullFailed,
                "pull failed (Not possible to fast-forward, aborting; local clone)",
                false,
            )],
            ..Summary::default()
        };
        let entries = vec![Entry {
            name: "cgraf78/ds".to_owned(),
            method: "github:repo".to_owned(),
            cmd: "ds".to_owned(),
            cmd_explicit: true,
            aliases: String::new(),
            filter: String::new(),
        }];
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        super::write_update_terminal_summary(
            &summary,
            &entries,
            false,
            false,
            &mut stdout,
            &mut stderr,
        )
        .unwrap();

        assert!(String::from_utf8(stdout).unwrap().is_empty());
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            "  warning  cgraf78/ds: pull failed (Not possible to fast-forward, aborting; local clone)\n"
        );
    }

    #[test]
    fn jsonl_summary_emits_actionable_repository_pull_warning() {
        let summary = Summary {
            items: vec![Item::warning(
                "cgraf78/ds",
                ItemReason::RepoPullFailed,
                "pull failed (Not possible to fast-forward, aborting; local clone)",
                false,
            )],
            ..Summary::default()
        };
        let entries = vec![Entry {
            name: "cgraf78/ds".to_owned(),
            method: "github:repo".to_owned(),
            cmd: "ds".to_owned(),
            cmd_explicit: true,
            aliases: String::new(),
            filter: String::new(),
        }];
        let mut output = Vec::new();

        {
            let mut progress = super::JsonlProgress::new(&mut output);
            super::write_update_summary_jsonl(&summary, &entries, 1, &mut progress).unwrap();
        }

        let events = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert!(events.iter().any(|event| {
            event["event"] == "warning"
                && event["status"] == "warning"
                && event["detail"] == "cgraf78/ds: pull failed (Not possible to fast-forward, aborting; local clone)"
        }));
        let summary_event = events
            .iter()
            .find(|event| event["event"] == "summary")
            .unwrap();
        assert_eq!(summary_event["status"], "warning");
        assert_eq!(summary_event["warnings"], 1);
        assert_eq!(summary_event["current"], 0);
        assert_eq!(summary_event["failed"], 0);
    }

    #[test]
    fn jsonl_progress_emits_prompt_pause_event() {
        let mut stdout = Vec::new();
        let mut prompt_out = Vec::new();

        {
            let mut progress = super::JsonlProgress::with_prompt_out(&mut stdout, &mut prompt_out);
            crate::update::Progress::pause_for_prompt(
                &mut progress,
                "waiting for sudo authentication",
            )
            .unwrap();
        }

        let stdout = String::from_utf8(stdout).unwrap();
        let event = serde_json::from_str::<serde_json::Value>(stdout.trim())
            .expect("prompt pause should be valid JSONL");
        assert_eq!(event["event"], "prompt");
        assert_eq!(event["status"], "running");
        assert_eq!(event["detail"], "waiting for sudo authentication");
        assert_eq!(
            String::from_utf8(prompt_out).unwrap(),
            "  running  waiting for sudo authentication\n"
        );
    }

    #[test]
    fn jsonl_progress_names_what_an_update_waits_for() {
        let mut stdout = Vec::new();
        crate::update::Progress::waiting(
            &mut super::JsonlProgress::new(&mut stdout),
            crate::update::running_phase(crate::update::PHASE_GITHUB_REPOS, 3, 6),
            "tool",
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&stdout).unwrap(),
            serde_json::json!({
                "event": "waiting",
                "group": "github-repos",
                "phase": "github-repos",
                "label": "GitHub",
                "name": "tool",
                "done": 3,
                "total": 6,
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn jsonl_progress_waits_for_renderer_ack_before_showing_prompt() {
        const CHILD_ENV: &str = "SHDEPS_TEST_PROMPT_FIFO_HANDSHAKE_CHILD";
        const TEST_NAME: &str =
            "cli::tests::jsonl_progress_waits_for_renderer_ack_before_showing_prompt";
        if std::env::var_os(CHILD_ENV).is_none() {
            crate::test_support::run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        struct BlockingFlushWriter {
            bytes: Vec<u8>,
            flushed: Option<mpsc::SyncSender<()>>,
            resume: mpsc::Receiver<()>,
        }

        impl std::io::Write for BlockingFlushWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                if let Some(flushed) = self.flushed.take() {
                    flushed.send(()).unwrap();
                    self.resume
                        .recv_timeout(Duration::from_secs(2))
                        .expect("test must release the prompt-event flush");
                }
                Ok(())
            }
        }

        fn open_nonblocking_writer(path: &std::path::Path) -> std::io::Result<fs::File> {
            let mut options = fs::OpenOptions::new();
            options
                .write(true)
                .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW);
            options.open(path)
        }

        let dir = temp_dir("prompt-ack");
        let ack_path = dir.join("prompt-ack.fifo");
        let ack_path_c = CString::new(ack_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(ack_path_c.as_ptr(), 0o600) }, 0);
        let before = open_nonblocking_writer(&ack_path).unwrap_err();
        assert_eq!(before.raw_os_error(), Some(libc::ENXIO));

        let (flushed_tx, flushed_rx) = mpsc::sync_channel(0);
        let (resume_tx, resume_rx) = mpsc::sync_channel(0);
        let (finished_tx, finished_rx) = mpsc::channel();
        let (spawn_acquired_tx, spawn_acquired_rx) = mpsc::sync_channel(0);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut events = BlockingFlushWriter {
                    bytes: Vec::new(),
                    flushed: Some(flushed_tx),
                    resume: resume_rx,
                };
                let mut prompt = Vec::new();
                let mut progress = super::JsonlProgress::with_prompt_out_and_ack(
                    &mut events,
                    &mut prompt,
                    ack_path.clone(),
                );
                progress.prompt_ack.as_mut().unwrap().timeout = Duration::from_millis(100);
                let result = crate::update::Progress::pause_for_prompt(
                    &mut progress,
                    "waiting for sudo authentication",
                );
                drop(progress);
                finished_tx.send((result, events.bytes, prompt)).unwrap();
            });

            flushed_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("prompt event must reach its flush boundary");
            scope.spawn(|| {
                let _guard = crate::cancellation::test_spawn_guard().unwrap();
                spawn_acquired_tx.send(()).unwrap();
            });
            assert!(
                spawn_acquired_rx
                    .recv_timeout(Duration::from_millis(25))
                    .is_err(),
                "a concurrent fork must not inherit the open prompt reader"
            );
            let mut ack = open_nonblocking_writer(&ack_path);
            if let Ok(writer) = &mut ack {
                std::io::Write::write_all(writer, b"ready\n").unwrap();
            }
            assert!(
                ack.is_ok(),
                "the flushed prompt event must advertise an already-open reader: {ack:?}"
            );
            drop(ack);
            resume_tx.send(()).unwrap();

            let (result, events, prompt) = finished_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("prompt preparation must finish after acknowledgement");
            result.unwrap();
            assert!(
                String::from_utf8(events)
                    .unwrap()
                    .contains("\"event\":\"prompt\"")
            );
            assert_eq!(
                String::from_utf8(prompt).unwrap(),
                "  running  waiting for sudo authentication\n"
            );
            spawn_acquired_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("spawn exclusion must release after prompt acknowledgement");
        });

        let after = open_nonblocking_writer(&ack_path).unwrap_err();
        assert_eq!(after.raw_os_error(), Some(libc::ENXIO));
    }

    #[cfg(unix)]
    #[test]
    fn jsonl_progress_accepts_ack_while_renderer_holds_fifo_open() {
        const CHILD_ENV: &str = "SHDEPS_TEST_PROMPT_FIFO_HELD_OPEN_CHILD";
        const TEST_NAME: &str =
            "cli::tests::jsonl_progress_accepts_ack_while_renderer_holds_fifo_open";
        if std::env::var_os(CHILD_ENV).is_none() {
            crate::test_support::run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        // The dot renderer holds the acknowledgement FIFO open read/write
        // for the whole run and writes one ready token per prompt, so EOF
        // never arrives mid-run. The complete token alone must complete
        // the acknowledgement; waiting for EOF times every sudo prompt out.
        fn open_nonblocking_writer(path: &std::path::Path) -> std::io::Result<fs::File> {
            let mut options = fs::OpenOptions::new();
            options
                .write(true)
                .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW);
            options.open(path)
        }

        let dir = temp_dir("prompt-ack-held-open");
        let ack_path = dir.join("prompt-ack.fifo");
        let ack_path_c = CString::new(ack_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(ack_path_c.as_ptr(), 0o600) }, 0);

        let (finished_tx, finished_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut events = Vec::new();
                let mut prompt = Vec::new();
                let mut progress = super::JsonlProgress::with_prompt_out_and_ack(
                    &mut events,
                    &mut prompt,
                    ack_path.clone(),
                );
                progress.prompt_ack.as_mut().unwrap().timeout = Duration::from_millis(500);
                let result = crate::update::Progress::pause_for_prompt(
                    &mut progress,
                    "waiting for sudo authentication",
                );
                drop(progress);
                finished_tx.send(result).unwrap();
            });

            // Wait for the prompt reader to open (it opens before emitting
            // the prompt event), polling like a renderer that only learns
            // about the prompt from the event stream.
            let deadline = Instant::now() + Duration::from_secs(2);
            let held = loop {
                match open_nonblocking_writer(&ack_path) {
                    Ok(writer) => break writer,
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                        assert!(
                            Instant::now() < deadline,
                            "prompt reader never opened the acknowledgement FIFO"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("unexpected ack FIFO open error: {error}"),
                }
            };
            std::io::Write::write_all(&mut &held, b"ready\n").unwrap();
            finished_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("prompt acknowledgement must complete while the writer is held open")
                .unwrap();
            // EOF stays impossible until here: the writer outlives the ack,
            // matching a renderer that never closes mid-run.
            drop(held);
        });
    }

    #[cfg(unix)]
    #[test]
    fn jsonl_progress_fails_before_prompt_when_renderer_does_not_ack() {
        const CHILD_ENV: &str = "SHDEPS_TEST_PROMPT_FIFO_TIMEOUT_CHILD";
        const TEST_NAME: &str =
            "cli::tests::jsonl_progress_fails_before_prompt_when_renderer_does_not_ack";
        if std::env::var_os(CHILD_ENV).is_none() {
            crate::test_support::run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let dir = temp_dir("prompt-ack-timeout");
        let ack_path = dir.join("prompt-ack.fifo");
        let ack_path_c = CString::new(ack_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(ack_path_c.as_ptr(), 0o600) }, 0);
        let mut stdout = Vec::new();
        let mut prompt_out = Vec::new();
        let mut progress =
            super::JsonlProgress::with_prompt_out_and_ack(&mut stdout, &mut prompt_out, ack_path);
        progress.prompt_ack.as_mut().unwrap().timeout = Duration::from_millis(50);

        let started = Instant::now();
        let error = crate::update::Progress::pause_for_prompt(
            &mut progress,
            "waiting for sudo authentication",
        )
        .unwrap_err();

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "missing renderer acknowledgement must fail promptly"
        );
        assert!(
            error
                .to_string()
                .contains("timed out waiting for progress prompt acknowledgement"),
            "unexpected error: {error}"
        );
        let ack_path = progress.prompt_ack.as_ref().unwrap().path.clone();
        drop(progress);
        assert!(
            String::from_utf8(stdout)
                .unwrap()
                .contains("\"event\":\"prompt\"")
        );
        assert_eq!(prompt_out, b"");
        let mut writer = fs::OpenOptions::new();
        writer
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW);
        assert_eq!(
            writer.open(&ack_path).unwrap_err().raw_os_error(),
            Some(libc::ENXIO),
            "an error must close the acknowledgement reader lease"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prompt_ack_rejects_non_fifo_and_malformed_tokens() {
        const CHILD_ENV: &str = "SHDEPS_TEST_PROMPT_FIFO_VALIDATION_CHILD";
        const TEST_NAME: &str = "cli::tests::prompt_ack_rejects_non_fifo_and_malformed_tokens";
        if std::env::var_os(CHILD_ENV).is_none() {
            crate::test_support::run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        fn fifo(name: &str) -> (super::PromptAck, std::path::PathBuf) {
            let dir = temp_dir(name);
            let path = dir.join("prompt-ack.fifo");
            let path_c = CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(path_c.as_ptr(), 0o600) }, 0);
            (
                super::PromptAck {
                    path: path.clone(),
                    timeout: Duration::ZERO,
                },
                path,
            )
        }

        let dir = temp_dir("prompt-ack-regular");
        let regular = dir.join("not-a-fifo");
        fs::write(&regular, "ready\n").unwrap();
        let error = super::open_prompt_ack(&super::PromptAck {
            path: regular,
            timeout: Duration::ZERO,
        })
        .unwrap_err();
        assert!(error.to_string().contains("is not a FIFO"));

        for (name, bytes, expected) in [
            (
                "prompt-ack-invalid",
                b"wrong\n".as_slice(),
                "invalid progress prompt acknowledgement",
            ),
            (
                "prompt-ack-extra",
                b"ready\nextra".as_slice(),
                "invalid progress prompt acknowledgement",
            ),
            ("prompt-ack-partial", b"rea".as_slice(), "timed out waiting"),
        ] {
            let (ack, path) = fifo(name);
            let input = super::open_prompt_ack(&ack).unwrap();
            let mut writer = fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(path)
                .unwrap();
            writer.write_all(bytes).unwrap();
            drop(writer);

            let error = super::wait_for_prompt_ack(&ack, input).unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "unexpected {name} error: {error}"
            );
        }

        let (ack, path) = fifo("prompt-ack-split-extra");
        let input = super::open_prompt_ack(&ack).unwrap();
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&path)
            .unwrap();
        writer.write_all(b"ready\n").unwrap();
        writer.write_all(b"extra").unwrap();
        drop(writer);
        let error = super::wait_for_prompt_ack(&ack, input).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("invalid progress prompt acknowledgement")
        );

        // The renderer holds the acknowledgement FIFO open for the whole
        // run, so EOF never arrives mid-run: the complete token alone must
        // complete the acknowledgement.
        let (ack, path) = fifo("prompt-ack-writer-held-open");
        let input = super::open_prompt_ack(&ack).unwrap();
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&path)
            .unwrap();
        writer.write_all(b"ready\n").unwrap();
        super::wait_for_prompt_ack(&ack, input).unwrap();
        drop(writer);
        let after = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&path)
            .unwrap_err();
        assert_eq!(after.raw_os_error(), Some(libc::ENXIO));
    }

    #[cfg(unix)]
    #[test]
    fn prompt_event_flush_error_closes_the_fifo_reader() {
        const CHILD_ENV: &str = "SHDEPS_TEST_PROMPT_FIFO_FLUSH_CHILD";
        const TEST_NAME: &str = "cli::tests::prompt_event_flush_error_closes_the_fifo_reader";
        if std::env::var_os(CHILD_ENV).is_none() {
            crate::test_support::run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        struct FailingFlush;

        impl std::io::Write for FailingFlush {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("injected prompt flush failure"))
            }
        }

        let dir = temp_dir("prompt-ack-flush-error");
        let ack_path = dir.join("prompt-ack.fifo");
        let ack_path_c = CString::new(ack_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(ack_path_c.as_ptr(), 0o600) }, 0);
        let mut events = FailingFlush;
        let mut prompt = Vec::new();
        let mut progress = super::JsonlProgress::with_prompt_out_and_ack(
            &mut events,
            &mut prompt,
            ack_path.clone(),
        );

        let error = crate::update::Progress::pause_for_prompt(
            &mut progress,
            "waiting for sudo authentication",
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected prompt flush failure"));
        drop(progress);

        let mut options = fs::OpenOptions::new();
        options
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW);
        let after = options.open(&ack_path).unwrap_err();
        assert_eq!(after.raw_os_error(), Some(libc::ENXIO));
    }

    #[cfg(unix)]
    #[test]
    fn latched_cancellation_does_not_emit_prune_prompt() {
        const CHILD_ENV: &str = "SHDEPS_TEST_CANCEL_BEFORE_PRUNE_PROMPT";
        const TEST_NAME: &str = "cli::tests::latched_cancellation_does_not_emit_prune_prompt";
        if std::env::var_os(CHILD_ENV).is_none() {
            crate::test_support::run_signal_boundary_subprocess(TEST_NAME, CHILD_ENV);
            return;
        }

        let signals = crate::cancellation::Signals::install().unwrap();
        // SAFETY: this isolated subprocess installed the Shdeps signal owner.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        let mut output = Vec::new();

        let result = super::confirm_prune(&mut output);

        assert!(result.is_err());
        assert!(
            output.is_empty(),
            "no prompt may follow latched cancellation"
        );
        assert_eq!(
            signals.finish_result(result.map(|_| 0)).unwrap(),
            128 + libc::SIGTERM
        );
    }

    #[test]
    fn jsonl_warning_event_shape_matches_consumer_contract() {
        // JSONL consumers read `status` and `detail` from `warning` events.
        let value = serde_json::json!({
            "event": "warning",
            "status": "warning",
            "detail": "text",
        });
        assert_eq!(value["event"], "warning");
        assert_eq!(value["status"], "warning");
        assert!(value["detail"].is_string());
    }

    #[test]
    fn terminal_progress_clears_for_visible_prompt_and_resumes_below_it() {
        let mut stdout = Vec::new();

        {
            let mut progress = super::TtyProgress::new(
                &mut stdout,
                vec![super::TtyProgressStage {
                    stage: crate::update::GROUP_PACKAGES,
                    total: 1,
                }],
            );
            progress.start().unwrap();
            progress
                .progress_row("Packages", crate::update::PHASE_PACKAGES, 0, 1)
                .unwrap();
            assert!(progress.active);

            crate::update::Progress::pause_for_prompt(
                &mut progress,
                "waiting for sudo authentication",
            )
            .unwrap();

            assert!(!progress.active);
            assert_eq!(progress.rendered_rows, 0);
            progress
                .progress_row("Packages", crate::update::PHASE_PACKAGES, 1, 1)
                .unwrap();
            assert!(progress.active);
        }

        let stdout = String::from_utf8(stdout).unwrap();
        let prompt = "  running  waiting for sudo authentication\n";
        assert!(
            stdout.contains(prompt),
            "prompt pause should render a visible status line: {stdout:?}"
        );
        let resumed = stdout.split_once(prompt).unwrap().1;
        assert!(
            resumed.contains("Packages"),
            "progress should resume below the prompt status: {stdout:?}"
        );
        assert!(
            stdout.matches("\r\x1b[K").count() >= 4,
            "prompt pause should clear the rendered dashboard before waiting: {stdout:?}"
        );
    }

    #[test]
    fn terminal_progress_finish_clears_dropped_rows() {
        let entries = vec![Entry {
            name: "widget".to_owned(),
            method: "custom".to_owned(),
            cmd: "widget".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        }];
        let summary = Summary {
            items: vec![Item::current("widget", ItemReason::Installed, "current")],
            groups: vec![GroupSummary {
                group: "custom",
                elapsed_ms: 0,
            }],
            ..Summary::default()
        };
        let mut stdout = Vec::new();

        {
            let mut progress = super::TtyProgress::new(
                &mut stdout,
                vec![
                    super::TtyProgressStage {
                        stage: "github",
                        total: 1,
                    },
                    super::TtyProgressStage {
                        stage: "custom",
                        total: 1,
                    },
                ],
            );
            progress.start().unwrap();
            progress.finish(&summary, &entries, None).unwrap();
        }

        let stdout = String::from_utf8(stdout).unwrap();
        assert!(stdout.contains("GitHub"));
        assert!(stdout.contains("Custom: 1 current"));
        assert!(stdout.ends_with("\n\r\x1b[K\x1b[1A\n"));
    }

    #[test]
    fn terminal_progress_footer_follows_finished_rows() {
        let entries = vec![Entry {
            name: "widget".to_owned(),
            method: "custom".to_owned(),
            cmd: "widget".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        }];
        let summary = Summary {
            items: vec![Item::current("widget", ItemReason::Installed, "current")],
            groups: vec![GroupSummary {
                group: "custom",
                elapsed_ms: 0,
            }],
            ..Summary::default()
        };
        let mut stdout = Vec::new();

        {
            let mut progress = super::TtyProgress::new(
                &mut stdout,
                vec![super::TtyProgressStage {
                    stage: "custom",
                    total: 1,
                }],
            );
            progress.start().unwrap();
            progress
                .finish(&summary, &entries, Some("Done in 2s"))
                .unwrap();
        }

        let stdout = String::from_utf8(stdout).unwrap();
        assert!(stdout.contains("  ok       Custom: 1 current"));
        assert!(stdout.contains("0s\n\r\x1b[KDone in 2s\n"));
        assert!(stdout.ends_with("Done in 2s\n"));
    }

    #[test]
    fn terminal_github_progress_does_not_regress_between_hidden_subphases() {
        let mut stdout = Vec::new();

        {
            let mut progress = super::TtyProgress::new(
                &mut stdout,
                vec![super::TtyProgressStage {
                    stage: "github",
                    total: 28,
                }],
            );
            progress.start().unwrap();
            progress
                .progress_row(
                    "GitHub",
                    crate::update::PHASE_GITHUB_RELEASE_METADATA,
                    15,
                    15,
                )
                .unwrap();
            let metadata_done = progress.rows[0].done;
            progress
                .progress_row(
                    "GitHub",
                    crate::update::PHASE_GITHUB_RELEASE_INSTALLS,
                    0,
                    15,
                )
                .unwrap();

            assert_eq!(metadata_done, 15);
            assert_eq!(
                progress.rows[0].done, metadata_done,
                "collapsed GitHub progress should not move backward when release installs start"
            );
            assert_eq!(progress.live_rows()[0].status, "⠴");

            progress
                .progress_row("GitHub", crate::update::PHASE_GITHUB_REPOS, 13, 13)
                .unwrap();
            assert_eq!(progress.rows[0].done, 28);
            assert_eq!(
                progress.live_rows()[0].status,
                "⠇",
                "the row should keep spinning until release install checks finish"
            );

            progress
                .progress_row(
                    "GitHub",
                    crate::update::PHASE_GITHUB_RELEASE_INSTALLS,
                    15,
                    15,
                )
                .unwrap();
            assert_eq!(progress.rows[0].done, 28);
            assert_eq!(progress.live_rows()[0].status, "ok");
        }
    }

    #[test]
    fn terminal_progress_plan_uses_one_github_release_row() {
        let entries = vec![Entry {
            name: "owner/repo".to_owned(),
            method: "github:release".to_owned(),
            cmd: "repo".to_owned(),
            cmd_explicit: false,
            aliases: String::new(),
            filter: String::new(),
        }];
        let env = crate::platform::RuntimeEnv::new("linux", "host");

        let stages = super::terminal_progress_plan(&entries, &env)
            .into_iter()
            .map(|stage| stage.stage)
            .collect::<Vec<_>>();

        assert_eq!(stages, vec!["github"]);
    }

    fn run_capture<const N: usize>(args: [&str; N]) -> (i32, String, String) {
        run_capture_vec(args.into_iter().map(str::to_owned).collect())
    }

    fn run_capture_vec(args: Vec<String>) -> (i32, String, String) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run(args, &mut stdout, &mut stderr).expect("CLI run should not fail");

        (
            code,
            String::from_utf8(stdout).expect("stdout should be UTF-8"),
            String::from_utf8(stderr).expect("stderr should be UTF-8"),
        )
    }

    fn temp_dir(name: &str) -> PathBuf {
        crate::test_support::temp_dir(&format!("shdeps-cli-{name}"))
    }
}
