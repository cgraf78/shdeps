//! Keeps the commands of a managed checkout available while Git updates it.
//!
//! `git merge` deletes every changed file and writes the new one in place. A
//! command that somebody starts in that moment fails with "No such file or
//! directory" (127) or "Text file busy" (126), which some callers, such as a
//! reconnecting `autossh`, take as final.
//!
//! So the public links lead to a copy of the old version, inside the Git
//! directory, for as long as the merge runs. The checkout itself is Git's alone:
//! nothing here changes what the merge sees or does. That rules out hard links,
//! which would be cheaper: they change the ctime of a file, after which Git
//! compares its content again and can find it modified.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::extras::replace_symlink;
use crate::link_state::{self, Kind};
use crate::process::{Runner, executable_path};
use crate::update_repo::git_head_direct;

/// The old version, below the checkout. It stays until the next update, for
/// commands that started from it and still run.
const PREVIOUS: &str = ".git/shdeps-previous";

/// A checkout with more in it is updated without this: the copy would take
/// longer, and more space, than it is worth.
const MAX_ENTRIES: usize = 2000;
const MAX_BYTES: u64 = 32 << 20;

/// What the copy must leave free. A merge that fails halfway on a full disk
/// leaves a checkout that no later update repairs.
const SPARE_BYTES: u64 = 256 << 20;

const COPY_TIMEOUT: Duration = Duration::from_secs(30);

/// The public links that lead to the old version. Dropping it leads them back.
#[must_use]
pub(crate) struct KeptCommands {
    links: Vec<Link>,
}

struct Link {
    public: PathBuf,
    /// The command in the checkout.
    live: PathBuf,
    /// The same one in the old version.
    kept: PathBuf,
}

impl Drop for KeptCommands {
    fn drop(&mut self) {
        for link in &self.links {
            lead_back(link);
        }
    }
}

/// Leads the commands of `install_dir` to its present version, if a fetch brought
/// something new. `None` when nothing is new or this is not possible; the update
/// then takes place without it.
pub(crate) fn keep(
    runner: &impl Runner,
    state_dir: &Path,
    name: &str,
    install_dir: &Path,
) -> Option<KeptCommands> {
    if !has_news(install_dir)? {
        return None;
    }
    let previous = install_dir.join(PREVIOUS);
    let tracked = link_state::read(&link_state::path(state_dir, name, Kind::Bin)).ok()?;
    let links = tracked
        .into_iter()
        .filter_map(|public| {
            let target = fs::read_link(&public).ok()?;
            // An update that was killed left its links at the old version.
            let command = target
                .strip_prefix(&previous)
                .or_else(|_| target.strip_prefix(install_dir))
                .ok()?;
            Some(Link {
                live: install_dir.join(command),
                kept: previous.join(command),
                public,
            })
        })
        .collect::<Vec<_>>();
    // Such a command would be lost with the old version: the update that was
    // killed had already deleted it in the checkout. Its link stays where it is
    // until the commands are published again.
    let only_kept = |link: &Link| leads_to_kept(link) && !executable_path(&link.live);
    if links.is_empty() || links.iter().any(only_kept) {
        return None;
    }
    if !has_room(install_dir, size_to_copy(install_dir)? + SPARE_BYTES)? {
        return None;
    }
    // From here on, every way out leads the links back. Some can still be at the
    // old version, and must not be when that is removed.
    let kept = KeptCommands { links };
    kept.links.iter().for_each(lead_back);
    remove(&previous)?;
    if copy(runner, install_dir, &previous).is_none() {
        let _ = remove(&previous);
        return None;
    }
    for link in &kept.links {
        if executable_path(&link.kept) {
            let _ = replace_symlink(&link.kept, &link.public);
        }
    }
    Some(kept)
}

/// Whether the last fetch brought another commit than the present one.
fn has_news(install_dir: &Path) -> Option<bool> {
    let head = git_head_direct(install_dir)?;
    let fetched = fs::read_to_string(install_dir.join(".git/FETCH_HEAD")).ok()?;
    // Other branches and tags say `not-for-merge` between the two tabs.
    let merged = format!("{head}\t\t");
    Some(!fetched.lines().any(|line| line.starts_with(&merged)))
}

fn leads_to_kept(link: &Link) -> bool {
    fs::read_link(&link.public).is_ok_and(|target| target == link.kept)
}

/// Leaves a link alone that somebody else has changed.
fn lead_back(link: &Link) {
    if leads_to_kept(link) {
        let _ = replace_symlink(&link.live, &link.public);
    }
}

fn remove(previous: &Path) -> Option<()> {
    match fs::remove_dir_all(previous) {
        Ok(()) => Some(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(()),
        Err(_) => None,
    }
}

/// The bytes in the files of a checkout. `None` when it is too large or holds
/// anything but files and folders that can be deleted again.
///
/// A link is such a thing. A command that is one looks for its files where the
/// link leads, and there can be a file outside. As a link it cannot be copied
/// either: Shdeps adopts no checkout with links in its Git directory.
fn size_to_copy(checkout: &Path) -> Option<u64> {
    let mut entries = 0;
    let mut bytes = 0;
    let mut folders = vec![checkout.to_path_buf()];
    while let Some(folder) = folders.pop() {
        // A copy of such a folder could not be deleted.
        if fs::symlink_metadata(&folder).ok()?.mode() & 0o700 != 0o700 {
            return None;
        }
        for path in contents(checkout, &folder)? {
            let entry = fs::symlink_metadata(&path).ok()?;
            entries += 1;
            if entry.is_dir() {
                folders.push(path);
            } else if entry.is_file() {
                bytes += entry.len();
            } else {
                return None;
            }
            if entries > MAX_ENTRIES || bytes > MAX_BYTES {
                return None;
            }
        }
    }
    Some(bytes)
}

/// What a folder of the checkout holds, without the Git directory.
fn contents(checkout: &Path, folder: &Path) -> Option<Vec<PathBuf>> {
    let git_dir = checkout.join(".git");
    let paths = fs::read_dir(folder)
        .ok()?
        .map(|entry| entry.map(|entry| entry.path()));
    let mut paths = paths.collect::<std::io::Result<Vec<_>>>().ok()?;
    paths.retain(|path| *path != git_dir);
    Some(paths)
}

fn has_room(dir: &Path, bytes: u64) -> Option<bool> {
    let dir = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut found = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `dir` ends with a NUL byte, and `found` is only read after success.
    let found = unsafe {
        if libc::statvfs(dir.as_ptr(), found.as_mut_ptr()) != 0 {
            return None;
        }
        found.assume_init()
    };
    // The width of these fields differs between systems.
    #[allow(clippy::unnecessary_cast)]
    let free = (found.f_bavail as u64).saturating_mul(found.f_frsize as u64);
    Some(free >= bytes)
}

/// Copies the checkout with a program of its own. The kernel refuses to start a
/// file that is open for writing, and any process that another thread starts in
/// the meantime would hold the files open that this one writes.
fn copy(runner: &impl Runner, from: &Path, to: &Path) -> Option<()> {
    fs::DirBuilder::new().mode(0o700).create(to).ok()?;
    let paths = contents(from, from)?;
    let mut args = vec!["-Rp", "--"];
    for path in &paths {
        args.push(path.to_str()?);
    }
    args.push(to.to_str()?);
    let output = runner.run("cp", &args, Some(COPY_TIMEOUT)).ok()?;
    if !output.success {
        return None;
    }
    // Last, because this is what the checkout lets others do.
    fs::set_permissions(to, fs::metadata(from).ok()?.permissions()).ok()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    use std::path::{Path, PathBuf};

    use super::{KeptCommands, MAX_BYTES, MAX_ENTRIES, PREVIOUS, has_room, keep};
    use crate::link_state::{self, Kind};

    const OLD: &str = "1111111111111111111111111111111111111111";
    const NEW: &str = "2222222222222222222222222222222222222222";

    /// A checkout with one command, which reads a second file, and its link.
    struct Checkout {
        state: PathBuf,
        dir: PathBuf,
        public: PathBuf,
    }

    impl Checkout {
        fn new(name: &str) -> Self {
            let root = crate::test_support::temp_dir(&format!("shdeps-kept-commands-{name}"));
            let checkout = Self {
                state: root.join("state"),
                dir: root.join("share/tool"),
                public: root.join("bin/tool"),
            };
            for dir in [".git", "bin", "lib"] {
                fs::create_dir_all(checkout.dir.join(dir)).unwrap();
            }
            fs::create_dir_all(checkout.public.parent().unwrap()).unwrap();
            checkout.write_version("one");
            fs::write(checkout.dir.join(".git/HEAD"), OLD).unwrap();
            checkout.fetch(NEW);
            symlink(checkout.dir.join("bin/tool"), &checkout.public).unwrap();
            checkout.track(&[&checkout.public]);
            checkout
        }

        fn track(&self, links: &[&PathBuf]) {
            let links = links.iter().copied().cloned().collect::<Vec<_>>();
            fs::create_dir_all(&self.state).unwrap();
            link_state::write(&link_state::path(&self.state, "tool", Kind::Bin), &links).unwrap();
        }

        /// Replaces files in the way Git does.
        fn write_version(&self, version: &str) {
            let script = format!(
                "#!/bin/sh\ndir=$(dirname \"$(readlink \"$0\")\")\necho {version} $(cat \"$dir/../lib/part\")\n"
            );
            for (file, content) in [("bin/tool", script), ("lib/part", version.to_owned())] {
                let _ = fs::remove_file(self.dir.join(file));
                fs::write(self.dir.join(file), content).unwrap();
            }
            let mode = fs::Permissions::from_mode(0o755);
            fs::set_permissions(self.dir.join("bin/tool"), mode).unwrap();
        }

        fn fetch(&self, commit: &str) {
            let line = format!("{commit}\t\tbranch 'main' of https://example.invalid/tool\n");
            fs::write(self.dir.join(".git/FETCH_HEAD"), line).unwrap();
        }

        fn keep(&self) -> Option<KeptCommands> {
            keep(&crate::process::Process, &self.state, "tool", &self.dir)
        }

        fn run(&self) -> String {
            let output =
                crate::test_support::run_subprocess(std::process::Command::new(&self.public))
                    .unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        fn leads_to_checkout(&self) -> bool {
            fs::read_link(&self.public).unwrap() == self.dir.join("bin/tool")
        }

        fn previous(&self) -> PathBuf {
            self.dir.join(PREVIOUS)
        }
    }

    #[test]
    fn the_old_command_runs_while_its_files_are_replaced() {
        let checkout = Checkout::new("runs");

        let kept = checkout.keep().unwrap();
        fs::remove_file(checkout.dir.join("bin/tool")).unwrap();
        fs::remove_file(checkout.dir.join("lib/part")).unwrap();
        assert_eq!(checkout.run(), "one one");
        checkout.write_version("two");
        assert_eq!(checkout.run(), "one one");
        drop(kept);

        assert!(checkout.leads_to_checkout());
        assert_eq!(checkout.run(), "two two");
    }

    #[test]
    fn the_files_of_the_checkout_stay_as_they_are() {
        let checkout = Checkout::new("untouched");
        let file = checkout.dir.join("bin/tool");
        let state = |path: &Path| {
            let file = fs::metadata(path).unwrap();
            // Git takes a file for modified when one of these is new.
            let changed = (file.ctime(), file.ctime_nsec());
            (
                file.ino(),
                file.nlink(),
                file.mode(),
                file.mtime_nsec(),
                changed,
            )
        };
        let before = state(&file);

        drop(checkout.keep().unwrap());

        assert_eq!(state(&file), before);
        assert!(checkout.previous().join("bin/tool").exists());
    }

    #[test]
    fn nothing_happens_without_news() {
        let checkout = Checkout::new("no-news");
        checkout.fetch(OLD);

        assert!(checkout.keep().is_none());

        assert!(checkout.leads_to_checkout());
        assert!(!checkout.previous().exists());
    }

    #[test]
    fn a_tag_at_the_present_commit_does_not_hide_the_news() {
        let checkout = Checkout::new("tag");
        let other = format!("{OLD}\tnot-for-merge\ttag 'v1' of https://example.invalid/tool\n");
        let fetched = checkout.dir.join(".git/FETCH_HEAD");
        let news = fs::read_to_string(&fetched).unwrap();
        fs::write(&fetched, news + &other).unwrap();

        assert!(checkout.keep().is_some());
    }

    #[test]
    fn a_killed_update_leaves_a_command_that_runs_and_the_next_one_repairs_it() {
        let checkout = Checkout::new("killed");
        std::mem::forget(checkout.keep().unwrap());
        checkout.write_version("two");
        assert_eq!(checkout.run(), "one one");

        let kept = checkout.keep().unwrap();
        // The old version is now the one that was in the checkout.
        assert_eq!(checkout.run(), "two two");
        drop(kept);

        assert!(checkout.leads_to_checkout());
        assert_eq!(checkout.run(), "two two");
    }

    #[test]
    fn a_command_that_only_the_old_version_has_is_not_deleted() {
        let checkout = Checkout::new("only-copy");
        std::mem::forget(checkout.keep().unwrap());
        fs::remove_file(checkout.dir.join("bin/tool")).unwrap();

        assert!(checkout.keep().is_none());

        assert_eq!(checkout.run(), "one one");
    }

    #[test]
    fn links_and_files_of_others_stay() {
        let checkout = Checkout::new("others");
        let bin = checkout.public.parent().unwrap();
        let (file, link) = (bin.join("file"), bin.join("link"));
        let second = bin.join("second");
        fs::copy(
            checkout.dir.join("bin/tool"),
            checkout.dir.join("bin/second"),
        )
        .unwrap();
        symlink(checkout.dir.join("bin/second"), &second).unwrap();
        fs::write(&file, "mine").unwrap();
        symlink("/elsewhere/bin/link", &link).unwrap();
        checkout.track(&[
            &checkout.public,
            &second,
            &file,
            &link,
            &bin.join("missing"),
        ]);

        let kept = checkout.keep().unwrap();
        // Somebody puts their own command there while the update runs.
        fs::remove_file(&checkout.public).unwrap();
        fs::write(&checkout.public, "mine, too").unwrap();
        fs::remove_file(&second).unwrap();
        symlink("/elsewhere/bin/second", &second).unwrap();
        drop(kept);

        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            Path::new("/elsewhere/bin/link")
        );
        assert_eq!(fs::read_to_string(&checkout.public).unwrap(), "mine, too");
        assert_eq!(
            fs::read_link(&second).unwrap(),
            Path::new("/elsewhere/bin/second")
        );
        assert!(!bin.join("missing").exists());
    }

    #[test]
    fn the_old_version_is_complete_and_can_be_adopted() {
        let checkout = Checkout::new("complete");
        for file in ["lib/deep/er/file", "-n", ".hidden", "with space"] {
            let file = checkout.dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "x").unwrap();
        }

        drop(checkout.keep().unwrap());

        for file in ["lib/deep/er/file", "-n", ".hidden", "with space"] {
            let kept = fs::read_to_string(checkout.previous().join(file)).unwrap();
            assert_eq!(kept, "x", "{file}");
        }
        assert!(!checkout.previous().join(".git").exists());
        // Without its state Shdeps has to adopt the checkout again.
        crate::repo_verify::validate_candidate_metadata_tree(&checkout.dir).unwrap();
    }

    #[test]
    fn a_disk_that_is_too_full_is_noticed() {
        let dir = crate::test_support::temp_dir("shdeps-kept-commands-room");

        assert_eq!(has_room(&dir, 1), Some(true));
        assert_eq!(has_room(&dir, u64::MAX), Some(false));
        assert_eq!(has_room(&dir.join("missing"), 1), None);
    }

    #[test]
    fn a_folder_keeps_its_permissions() {
        let checkout = Checkout::new("modes");
        for (dir, mode) in [("private", 0o700), ("shared", 0o750)] {
            fs::create_dir(checkout.dir.join(dir)).unwrap();
            fs::set_permissions(checkout.dir.join(dir), fs::Permissions::from_mode(mode)).unwrap();
        }

        drop(checkout.keep().unwrap());

        for dir in ["private", "shared", "bin", ""] {
            let mode = |root: &Path| fs::metadata(root.join(dir)).unwrap().mode();
            assert_eq!(mode(&checkout.previous()), mode(&checkout.dir), "{dir}");
        }
    }

    /// Checks that a checkout with this in it is updated as before.
    fn assert_updated_without_it(name: &str, change: impl Fn(&Path)) {
        let checkout = Checkout::new(name);
        change(&checkout.dir);

        assert!(checkout.keep().is_none());

        assert!(checkout.leads_to_checkout());
        assert!(!checkout.previous().exists());
    }

    #[test]
    fn a_checkout_with_many_files_is_updated_without_it() {
        assert_updated_without_it("many", |dir| {
            for index in 0..MAX_ENTRIES {
                fs::write(dir.join(format!("lib/{index}")), "").unwrap();
            }
        });
    }

    #[test]
    fn a_large_checkout_is_updated_without_it() {
        assert_updated_without_it("large", |dir| {
            let file = fs::File::create(dir.join("lib/large")).unwrap();
            file.set_len(MAX_BYTES).unwrap();
        });
    }

    #[test]
    fn a_checkout_with_a_read_only_folder_is_updated_without_it() {
        let checkout = Checkout::new("read-only");
        let folder = checkout.dir.join("read-only");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("file"), "x").unwrap();
        let set_mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode));
        set_mode(0o555).unwrap();

        let kept = checkout.keep();
        set_mode(0o755).unwrap();

        assert!(kept.is_none());
        assert!(!checkout.previous().exists());
    }

    #[test]
    fn a_checkout_with_a_link_is_updated_without_it() {
        for (name, target) in [("file", "lib/part"), ("folder", "lib"), ("nothing", "gone")] {
            assert_updated_without_it(&format!("link-to-{name}"), |dir| {
                symlink(target, dir.join("alias")).unwrap();
            });
        }
    }

    #[test]
    fn a_checkout_that_cannot_be_copied_is_updated_without_it() {
        struct NoCopy;
        impl crate::process::Runner for NoCopy {
            fn exists(&self, _: &str) -> bool {
                true
            }
            fn run(
                &self,
                _: &str,
                args: &[&str],
                _: Option<std::time::Duration>,
            ) -> std::io::Result<crate::process::Output> {
                // It fails after it has begun.
                fs::write(Path::new(args.last().unwrap()).join("part"), "x")?;
                Err(std::io::Error::other("full"))
            }
        }
        let checkout = Checkout::new("no-copy");

        assert!(keep(&NoCopy, &checkout.state, "tool", &checkout.dir).is_none());

        assert!(checkout.leads_to_checkout());
        assert!(!checkout.previous().exists());
    }

    #[test]
    fn a_checkout_without_commands_is_updated_without_it() {
        let checkout = Checkout::new("no-commands");
        checkout.track(&[]);

        assert!(checkout.keep().is_none());

        assert!(!checkout.previous().exists());
    }
}
