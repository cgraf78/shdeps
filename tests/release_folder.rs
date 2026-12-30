//! `SHDEPS_RELEASE_DIR` as a user meets it: the real program, a folder of
//! releases, and a `curl` that turns every request into a failed test.

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use shdeps::checksum::sha256_hex;

const REPO: &str = "owner/tool";

struct Host {
    dir: PathBuf,
}

impl Drop for Host {
    fn drop(&mut self) {
        assert!(
            std::thread::panicking() || !self.dir.join("requests").exists(),
            "a run with a release folder asked the network"
        );
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// What one run of shdeps said.
struct Run {
    code: Option<i32>,
    shown: String,
}

impl Host {
    fn new(name: &str, conf: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "shdeps-release-folder-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("folder")).unwrap();
        let host = Self {
            dir: fs::canonicalize(&dir).unwrap(),
        };
        mode(&host.dir.join("folder"), 0o700);
        host.write("conf/tools.conf", conf);
        host.program("fakebin/curl", "#!/bin/sh\ncat >>\"$REQUESTS\"\nexit 7\n");
        host.program("fakebin/gh", "#!/bin/sh\necho gh >>\"$REQUESTS\"\nexit 1\n");
        host
    }

    fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let path = self.dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.dir.join(path)).unwrap_or_default()
    }

    fn program(&self, path: &str, content: &str) {
        self.write(&format!("{path}.new"), content);
        // A copy made by a child process: another test that forks right now
        // would otherwise hold the file open for writing.
        let (new, path) = (self.dir.join(format!("{path}.new")), self.dir.join(path));
        assert!(
            Command::new("cp")
                .arg(&new)
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        fs::remove_file(new).unwrap();
        mode(&path, 0o755);
    }

    /// Puts a file into the folder, with its line in `SHA256SUMS`.
    fn ship(&self, path: &str, bytes: &[u8]) {
        self.write(&format!("folder/{path}"), bytes);
        let mut sums = self
            .read("folder/SHA256SUMS")
            .lines()
            .filter(|line| !line.ends_with(&format!("  {path}")))
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        sums.push_str(&format!("{}  {path}\n", sha256_hex(bytes)));
        self.write("folder/SHA256SUMS", sums);
        mode(&self.dir.join("folder/SHA256SUMS"), 0o600);
    }

    /// Ships a release archive whose program is the given script.
    fn release(&self, repo: &str, tag: &str, script: &str) {
        let cmd = repo.rsplit('/').next().unwrap();
        self.program(&format!("pack/{cmd}/bin/{cmd}"), script);
        let archive = self.dir.join("pack/archive");
        let packed = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(self.dir.join("pack"))
            .arg(cmd)
            .status()
            .unwrap();
        assert!(packed.success());
        let archive = fs::read(archive).unwrap();
        self.ship(&format!("{repo}/{tag}/{}", asset(cmd)), &archive);
        self.metadata(repo, tag, &[&asset(cmd)]);
    }

    fn metadata(&self, repo: &str, tag: &str, assets: &[&str]) {
        self.ship(
            &format!("{repo}/releases.json"),
            json(repo, tag, assets).as_bytes(),
        );
    }

    fn command(&self, args: &[&str]) -> Command {
        use std::os::unix::process::CommandExt as _;

        let mut command = Command::new(env!("CARGO_BIN_EXE_shdeps"));
        command
            .env_clear()
            .env("HOME", self.dir.join("home"))
            .env("SHDEPS_CONF_DIR", self.dir.join("conf"))
            .env("SHDEPS_STATE_DIR", self.dir.join("state"))
            .env("SHDEPS_GIT_DEV_DIR", self.dir.join("git"))
            .env("SHDEPS_INSTALL_DIR", self.dir.join("share"))
            .env("SHDEPS_BIN_DIR", self.dir.join("bin"))
            .env("SHDEPS_TEST_PLATFORM", "linux")
            .env("SHDEPS_TEST_HOST", "test-host")
            .env("SHDEPS_TOOL_REPO", self.dir.join("upstream"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
            // A token must not make a difference.
            .env("GH_TOKEN", "made-up")
            .env("REQUESTS", self.dir.join("requests"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.dir.join("fakebin").display()),
            )
            .args(args);
        // Without the terminal of whoever runs this test, nobody is there.
        // SAFETY: setsid is async-signal-safe and takes no pointers.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        command
    }

    fn run(&self, command: &mut Command) -> Run {
        let output = command.output().unwrap();
        Run {
            code: output.status.code(),
            shown: format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }

    fn with_folder(&self, args: &[&str]) -> Run {
        self.run(
            self.command(args)
                .env("SHDEPS_RELEASE_DIR", self.dir.join("folder")),
        )
    }

    /// Runs without the folder and takes the failed requests off the record.
    fn without_folder(&self, args: &[&str]) -> (Run, String) {
        let run = self.run(&mut self.command(args));
        let requests = self.read("requests");
        let _ = fs::remove_file(self.dir.join("requests"));
        (run, requests)
    }

    /// Runs against a GitHub that has what the folder has.
    fn with_github(&self, args: &[&str]) -> Run {
        self.on_github(REPO, &mut self.command(args))
    }

    /// Likewise, for one repository and a prepared command.
    fn on_github(&self, repo: &str, command: &mut Command) -> Run {
        self.program(
            "github/curl",
            r#"#!/bin/sh
url=$(sed -n 's/^url = "\(.*\)"$/\1/p')
case $url in
  */releases/latest) echo "https://github.com/$REPO/releases/tag/$TAG" ;;
  https://api.github.com/*) cat "$FOLDER/$REPO/releases.json" ;;
  *) cat "$FOLDER/$REPO/${url#*/releases/download/}" ;;
esac
"#,
        );
        let releases = self.read(&format!("folder/{repo}/releases.json"));
        let tag = releases.split('"').nth(3).unwrap();
        self.run(
            command
                .env("REPO", repo)
                .env("TAG", tag)
                .env("FOLDER", self.dir.join("folder"))
                .env(
                    "PATH",
                    format!(
                        "{}:{}:/usr/bin:/bin",
                        self.dir.join("github").display(),
                        self.dir.join("fakebin").display()
                    ),
                ),
        )
    }

    /// Lets Santa's tool say what the file `decision` holds.
    fn santa(&self, decision: &str) {
        let decide = "#!/bin/sh\ncat \"$(dirname \"$0\")/../decision\"\n";
        self.program("fakebin/santactl", decide);
        self.write("decision", decision);
    }

    /// Records that `tag` was refused, as a run before did.
    fn refuse(&self, name: &str, tag: &str) {
        let sum = sha256_hex(b"program");
        self.write(
            &format!("state/{name}.refused.stamp"),
            format!("{tag}\n{sum}\n1\n"),
        );
        self.write(&format!("state/{name}.refused-program.stamp"), "program");
    }

    /// Which files of such a record are there.
    fn refused(&self, name: &str) -> Vec<bool> {
        ["refused", "refused-program"]
            .map(|kind| self.dir.join(format!("state/{name}.{kind}.stamp")).exists())
            .to_vec()
    }

    fn installed(&self, cmd: &str) -> String {
        let output = Command::new(self.dir.join("bin").join(cmd)).output();
        output.map_or_else(
            |error| error.kind().to_string(),
            |output| String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )
    }

    fn row(&self) -> String {
        let manifest = self.read("state/manifest");
        let row = manifest.lines().find(|line| line.starts_with(REPO));
        row.and_then(|row| row.split('|').nth(1))
            .unwrap_or("none")
            .to_owned()
    }

    /// Everything below `state` that remembers an answer of GitHub.
    fn remembered(&self) -> Vec<String> {
        let mut found = Vec::new();
        let mut dirs = vec![self.dir.join("state")];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = entry.file_name().into_string().unwrap();
                if entry.path().is_dir() {
                    dirs.push(entry.path());
                } else if [".stamp", ".github.releases.json", ".github.method"]
                    .iter()
                    .any(|kind| name.ends_with(kind))
                {
                    found.push(name);
                }
            }
        }
        found
    }

    /// Installs `owner/tool` 1.0 as a source checkout, without the folder.
    fn checkout(&self) {
        self.program("upstream/bin/tool", "#!/bin/sh\necho tool 1.0.0\n");
        for args in [
            &["init", "--quiet", "--template=", "-b", "main"][..],
            &["add", "bin/tool"],
            &["commit", "--quiet", "-m", "tool"],
        ] {
            let done = Command::new("git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
                .args(["-c", "core.hooksPath=/dev/null", "-C"])
                .arg(self.dir.join("upstream"))
                .args(args)
                .status()
                .unwrap();
            assert!(done.success(), "git {args:?}");
        }
        self.write("conf/tools.conf", "owner/tool github:repo tool\n");
        let (run, _) = self.without_folder(&["update"]);
        assert_eq!(
            (run.code, self.row().as_str()),
            (Some(0), "github:repo"),
            "{}",
            run.shown
        );
        assert_eq!(self.installed("tool"), "tool 1.0.0");
    }

    fn assert_untouched_checkout(&self) {
        assert_eq!(self.row(), "github:repo");
        assert_eq!(self.installed("tool"), "tool 1.0.0");
        assert!(self.dir.join("share/owner/tool/.git").exists());
        assert!(
            !self
                .dir
                .join("share/owner/tool/.shdeps-release-layout")
                .exists()
        );
        assert_eq!(self.open_changes(), 0, "an open change record");
    }

    /// Counts the records of changes of method that are not finished.
    fn open_changes(&self) -> usize {
        fs::read_dir(self.dir.join("state/.method-transitions-v1")).map_or(0, |entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|kind| kind == "json"))
                .count()
        })
    }
}

fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn asset(cmd: &str) -> String {
    format!("{cmd}-linux-{}.tar.gz", std::env::consts::ARCH)
}

fn json(repo: &str, tag: &str, assets: &[&str]) -> String {
    let assets = assets
        .iter()
        .map(|name| {
            format!(
                r#"{{"name":"{name}","url":"https://api.github.com/repos/{repo}/releases/assets/1","browser_download_url":"https://github.com/{repo}/releases/download/{tag}/{name}"}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"[{{"tag_name":"{tag}","draft":false,"prerelease":false,"assets":[{assets}]}}]"#)
}

fn script(version: &str) -> String {
    format!("#!/bin/sh\necho tool {version}\n")
}

#[track_caller]
fn assert_run(run: &Run, code: i32, parts: &[&str]) {
    assert_eq!(run.code, Some(code), "{}", run.shown);
    for part in parts {
        assert!(run.shown.contains(part), "no {part:?} in: {}", run.shown);
    }
}

#[test]
fn installs_updates_and_then_has_nothing_to_do() {
    let host = Host::new("lifecycle", "owner/tool github tool\n");
    let used = format!(
        "shdeps: using release folder {}; no release is requested from GitHub",
        host.dir.join("folder").display()
    );
    for (tag, version) in [("v1.0.0", "1.0.0"), ("v1.1.0", "1.1.0")] {
        host.release(REPO, tag, &script(version));
        let run = host.with_folder(&["--verbose", "update"]);
        assert_run(&run, 0, &[&used, &format!("{tag} (release folder)")]);
        assert_eq!(host.installed("tool"), format!("tool {version}"));
        assert_eq!(host.row(), "github:release");
        assert_eq!(host.remembered(), Vec::<String>::new());
    }

    let link = || {
        fs::symlink_metadata(host.dir.join("bin/tool"))
            .unwrap()
            .ino()
    };
    let before = link();
    let run = host.with_folder(&["update"]);
    assert_run(&run, 0, &[&used]);
    assert!(!run.shown.contains("(release folder)"), "{}", run.shown);
    assert_eq!(link(), before);

    // Even a caller that asked for silence learns where releases come from.
    let quiet = host.run(
        host.command(&["update"])
            .env("SHDEPS_RELEASE_DIR", host.dir.join("folder"))
            .env("SHDEPS_QUIET", "1"),
    );
    assert_eq!(quiet.shown, format!("{used}\n"));
    // So does one that draws its own frame from the events.
    let framed = host.run(
        host.command(&["update"])
            .env("SHDEPS_RELEASE_DIR", host.dir.join("folder"))
            .env("SHDEPS_QUIET", "1")
            .env("SHDEPS_NESTED", "1")
            .env("SHDEPS_PROGRESS", "jsonl"),
    );
    assert_run(&framed, 0, &[&used]);
}

#[test]
fn needs_no_curl() {
    let host = Host::new("no-curl", "owner/tool github tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    fs::remove_file(host.dir.join("fakebin/curl")).unwrap();
    for tool in ["sh", "tar", "uname"] {
        let found = ["/usr/bin", "/bin"]
            .iter()
            .map(|dir| Path::new(dir).join(tool))
            .find(|path| path.exists())
            .unwrap();
        symlink(found, host.dir.join("fakebin").join(tool)).unwrap();
    }
    let run = host.run(
        host.command(&["update"])
            .env("PATH", host.dir.join("fakebin"))
            .env("SHDEPS_RELEASE_DIR", host.dir.join("folder")),
    );
    assert_run(&run, 0, &[]);
    assert_eq!(host.installed("tool"), "tool 1.0.0");
}

#[test]
fn an_unset_or_empty_variable_means_github() {
    let host = Host::new("unset", "owner/tool github:release tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    for empty in [false, true] {
        let mut command = host.command(&["update"]);
        if empty {
            command.env("SHDEPS_RELEASE_DIR", "");
        }
        let run = host.run(&mut command);
        assert_eq!(run.code, Some(1), "{}", run.shown);
        assert!(!run.shown.contains("release folder"), "{}", run.shown);
        assert!(host.read("requests").contains("api.github.com"));
        fs::remove_file(host.dir.join("requests")).unwrap();
    }
}

#[test]
fn an_unusable_folder_stops_every_command_before_it_changes_anything() {
    let host = Host::new("unusable", "owner/tool github tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    let folder = host.dir.join("folder");
    let refuse = |value: &Path, reason: &str| {
        for command in [
            &["update"][..],
            &["self-update"],
            &["list"],
            &["check", REPO],
        ] {
            let run = host.run(host.command(command).env("SHDEPS_RELEASE_DIR", value));
            assert_run(&run, 1, &["cannot use release folder", reason]);
        }
        assert!(!host.dir.join("bin/tool").exists());
        assert!(!host.dir.join("state/manifest").exists());
    };
    refuse(Path::new("folder"), "not absolute");
    refuse(&host.dir.join("missing"), "No such file");
    mode(&folder, 0o770);
    refuse(&folder, "others can write");
    mode(&folder, 0o700);
    host.write("folder/SHA256SUMS", "not a checksum\n");
    refuse(&folder, "SHA256SUMS: line 1 is malformed");
    fs::remove_file(folder.join("SHA256SUMS")).unwrap();
    refuse(&folder, "SHA256SUMS");
}

#[test]
fn keeps_what_the_folder_does_not_have_and_fails_what_is_missing_everywhere() {
    let host = Host::new(
        "absent",
        "owner/tool github:release tool\nowner/other github:release other\n",
    );
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    host.release("owner/other", "v1.0.0", "#!/bin/sh\necho other 1.0.0\n");
    assert_run(&host.with_folder(&["update"]), 0, &[]);

    // The next folder has only one of them.
    fs::remove_dir_all(host.dir.join("folder/owner/other")).unwrap();
    let sums = host.read("folder/SHA256SUMS");
    let sums = sums.lines().filter(|line| !line.contains("owner/other"));
    host.write("folder/SHA256SUMS", sums.collect::<Vec<_>>().join("\n"));
    host.release(REPO, "v2.0.0", &script("2.0.0"));
    let kept = "shdeps: 1 kept, not in the release folder: owner/other";
    assert_run(&host.with_folder(&["update"]), 0, &[kept]);
    assert_eq!(host.installed("tool"), "tool 2.0.0");
    for args in [
        &["--verbose", "update"][..],
        &["--reinstall", "--verbose", "update"],
    ] {
        let run = host.with_folder(args);
        assert_run(&run, 0, &["1.0.0 (not in the release folder)"]);
        assert_eq!(host.installed("other"), "other 1.0.0");
    }

    fs::remove_file(host.dir.join("bin/other")).unwrap();
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        1,
        &["owner/other: not installed and not in the release folder"],
    );
}

#[test]
fn a_damaged_file_fails_only_its_own_dependency() {
    let host = Host::new(
        "damaged",
        "owner/tool github:release tool\nowner/other github:release other\n",
    );
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&host.with_folder(&["update"]), 1, &[]);
    host.release("owner/other", "v1.0.0", "#!/bin/sh\necho other 1.0.0\n");
    host.release(REPO, "v2.0.0", &script("2.0.0"));
    let archive = format!("folder/owner/tool/v2.0.0/{}", asset("tool"));
    host.write(&archive, "damaged");
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        1,
        &["owner/tool: release folder:", "does not match SHA256SUMS"],
    );
    assert_eq!(host.installed("tool"), "tool 1.0.0");
    assert_eq!(host.installed("other"), "other 1.0.0");

    host.write("folder/owner/tool/releases.json", "[]");
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        1,
        &["owner/tool/releases.json: does not match SHA256SUMS"],
    );
    assert_eq!(host.installed("tool"), "tool 1.0.0");
}

#[test]
fn the_checksum_of_the_release_itself_still_counts() {
    let host = Host::new("own-checksum", "owner/tool github:release tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    let (name, sum) = (asset("tool"), format!("{}.sha256", asset("tool")));
    host.metadata(REPO, "v1.0.0", &[&name, &sum]);
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        1,
        &[&format!(
            "owner/tool/v1.0.0/{sum} is not in the release folder"
        )],
    );

    let place = format!("owner/tool/v1.0.0/{sum}");
    host.ship(&place, format!("{}  {name}\n", "0".repeat(64)).as_bytes());
    assert_run(&host.with_folder(&["update"]), 1, &["checksum mismatch"]);
    assert_eq!(host.row(), "none");

    let archive = fs::read(host.dir.join(format!("folder/owner/tool/v1.0.0/{name}"))).unwrap();
    host.ship(
        &place,
        format!("{}  {name}\n", sha256_hex(&archive)).as_bytes(),
    );
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 1.0.0");
}

#[test]
fn requiring_a_checksum_rejects_new_unverified_assets_but_keeps_the_current_install() {
    let host = Host::new("required-checksum", "owner/tool github:release tool\n");
    let strict = || {
        host.run(
            host.command(&["update"])
                .env("SHDEPS_RELEASE_DIR", host.dir.join("folder"))
                .env("SHDEPS_REQUIRE_RELEASE_CHECKSUM", "1"),
        )
    };
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&strict(), 1, &["no published checksum"]);
    assert_eq!(host.row(), "none");
    assert!(!host.dir.join("bin/tool").exists());

    // An explicit 0 retains the old best-effort behavior.
    let default = host.run(
        host.command(&["update"])
            .env("SHDEPS_RELEASE_DIR", host.dir.join("folder"))
            .env("SHDEPS_REQUIRE_RELEASE_CHECKSUM", "0"),
    );
    assert_run(&default, 0, &[]);
    let installed = host.dir.join("bin/tool");
    let old_inode = fs::metadata(&installed).unwrap().ino();
    assert_run(&strict(), 0, &[]);
    assert_eq!(fs::metadata(&installed).unwrap().ino(), old_inode);

    host.release(REPO, "v2.0.0", &script("2.0.0"));
    assert_run(&strict(), 1, &["no published checksum"]);
    assert_eq!(host.installed("tool"), "tool 1.0.0");
    assert_eq!(fs::metadata(&installed).unwrap().ino(), old_inode);

    let name = asset("tool");
    let sum = format!("{name}.sha256");
    let place = format!("{REPO}/v2.0.0/{sum}");
    host.metadata(REPO, "v2.0.0", &[&name, &sum]);
    host.ship(&place, format!("{}  {name}\n", "0".repeat(64)).as_bytes());
    assert_run(&strict(), 1, &["checksum mismatch"]);
    assert_eq!(fs::metadata(&installed).unwrap().ino(), old_inode);

    let archive = fs::read(host.dir.join(format!("folder/{REPO}/v2.0.0/{name}"))).unwrap();
    host.ship(
        &place,
        format!("{}  {name}\n", sha256_hex(&archive)).as_bytes(),
    );
    assert_run(&strict(), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 2.0.0");
}

#[test]
fn an_older_folder_does_not_take_a_version_back() {
    let host = Host::new("older", "owner/tool github:release tool\n");
    host.release(REPO, "v0.48.0", &script("0.48.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    host.release(REPO, "v0.47.0", &script("0.47.0"));
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        0,
        &["keeping 0.48.0; the release folder has the older v0.47.0"],
    );
    assert_eq!(host.installed("tool"), "tool 0.48.0");
    // Whoever asks for a reinstallation gets it.
    assert_run(&host.with_folder(&["--reinstall", "update"]), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 0.47.0");
}

#[test]
fn an_older_folder_does_not_replace_a_newer_checkout() {
    let host = Host::new("older-checkout", "");
    host.checkout();
    host.write("conf/tools.conf", "owner/tool github tool\n");
    host.release(REPO, "v0.9.0", &script("0.9.0"));
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        0,
        &["keeping 1.0.0; the release folder has the older v0.9.0"],
    );
    host.assert_untouched_checkout();
}

#[test]
fn a_package_outside_of_the_bin_directory_counts_as_installed() {
    let host = Host::new("package", "owner/tool github:release tool\n");
    host.program("fakebin/tool", &script("1.5.0"));
    host.write("state/manifest", "owner/tool|pkg|tool|\n");
    let kept = |run: &Run, code, parts: &[&str]| {
        assert_run(run, code, parts);
        assert_eq!((host.row().as_str(), host.open_changes()), ("pkg", 0));
        assert!(!host.dir.join("bin/tool").exists());
    };
    host.ship("owner/other/releases.json", b"[]");
    let absent = "1 kept, not in the release folder: owner/tool";
    kept(&host.with_folder(&["update"]), 0, &[absent]);
    host.release(REPO, "v1.4.0", &script("1.4.0"));
    kept(&host.with_folder(&["update"]), 0, &["keeping 1.5.0"]);
    // What cannot start would hide the package that works.
    host.release(REPO, "v2.0.0", "#!/nonexistent/interpreter\n");
    kept(&host.with_folder(&["update"]), 1, &["v2.0.0 cannot start"]);

    host.release(REPO, "v2.0.0", &script("2.0.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(
        (host.row().as_str(), host.installed("tool").as_str()),
        ("github:release", "tool 2.0.0")
    );
}

#[test]
fn a_release_that_cannot_start_keeps_the_old_one() {
    let host = Host::new("no-start", "owner/tool github:release tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    host.release(REPO, "v2.0.0", "#!/nonexistent/interpreter\n");
    // A new attempt every time: the folder can have been repaired.
    for _ in 0..2 {
        let run = host.with_folder(&["update"]);
        assert_run(&run, 0, &["keeping 1.0.0; v2.0.0 cannot start"]);
        assert_eq!(host.installed("tool"), "tool 1.0.0");
        assert_eq!(host.remembered(), Vec::<String>::new());
    }
}

/// Santa decides on some Macs which programs may start. Its own tool answers
/// without the dialog that a refused start opens.
#[test]
fn only_an_update_that_somebody_watches_starts_what_santa_refuses() {
    let host = Host::new("santa", "owner/tool github:release tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    host.program(
        "fakebin/santactl",
        "#!/bin/sh\necho \"$1 $2 $3\" >>\"$ASKED\"\necho 'Blocked (Unknown)'\n",
    );
    let (asked, started) = (host.dir.join("asked"), host.dir.join("started"));
    // It would start here, which shows who believes the answer.
    host.release(
        REPO,
        "v2.0.0",
        &format!("#!/bin/sh\n: >'{}'\necho tool 2.0.0\n", started.display()),
    );
    let update = |attended: &str| {
        let mut command = host.command(&["update"]);
        command
            .env("SHDEPS_RELEASE_DIR", host.dir.join("folder"))
            .env("SHDEPS_HOOK_ATTENDED", attended)
            .env("ASKED", &asked);
        host.run(&mut command)
    };

    if cfg!(target_os = "macos") {
        let run = update("0");
        assert_run(
            &run,
            0,
            &["keeping 1.0.0; this system refused to start v2.0.0"],
        );
        assert!(!started.exists(), "started without anybody there");
        assert_eq!(host.read("asked"), "fileinfo --key Expected Decision\n");
        assert_eq!(host.installed("tool"), "tool 1.0.0");
        fs::remove_file(&asked).unwrap();
    }
    // Only a Mac has Santa: elsewhere a program of that name means nothing.
    let watched = if cfg!(target_os = "macos") { "1" } else { "0" };
    assert_run(&update(watched), 0, &[]);
    assert!(started.exists());
    assert!(!asked.exists(), "asked although the start tells");
    assert_eq!(host.installed("tool"), "tool 2.0.0");
}

#[test]
fn a_release_that_santa_refused_is_installed_by_the_first_update_after_its_approval() {
    let host = Host::new("santa-waits", "owner/tool github:release tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&host.with_github(&["update"]), 0, &[]);
    host.santa("Blocked (Unknown)\n");
    host.release(REPO, "v2.0.0", &script("2.0.0"));
    let kept = host.dir.join("state/owner/tool.refused-program.stamp");

    // Only a Mac has Santa.
    if cfg!(target_os = "macos") {
        for _ in 0..2 {
            let run = host.with_github(&["--force", "update"]);
            assert_run(
                &run,
                0,
                &["keeping 1.0.0; v2.0.0 waits for your approval in Santa"],
            );
            assert_eq!(host.installed("tool"), "tool 1.0.0");
            assert_eq!(fs::read_to_string(&kept).unwrap(), script("2.0.0"));
        }
        assert_eq!(host.refused(REPO), [true, true]);
        host.santa("Allowed by rule\n");
    }
    assert_run(&host.with_github(&["--force", "update"]), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 2.0.0");
    assert_eq!(host.refused(REPO), [false, false]);
}

/// Whoever watches may stop the update while the dialog is open. That says
/// nothing about the release.
#[test]
fn a_signal_during_a_question_to_santa_is_no_refusal() {
    let host = Host::new("santa-signal", "owner/tool github:release tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&host.with_github(&["update"]), 0, &[]);
    let allowed = host.dir.join("allowed");
    let body = format!(
        "#!/bin/sh\n[ -e '{}' ] || kill -KILL $$\necho tool 2.0.0\n",
        allowed.display()
    );
    host.release(REPO, "v2.0.0", &body);
    host.program(
        "fakebin/santactl",
        "#!/bin/sh\nkill -TERM $PPID\nexec sleep 30\n",
    );
    let mut watched = host.command(&["--force", "update"]);
    let run = host.on_github(REPO, watched.env("SHDEPS_HOOK_ATTENDED", "1"));
    // Only a Mac has Santa. Without it, the refused start is all there is to know.
    if cfg!(target_os = "macos") {
        assert_eq!(run.code, Some(143), "{}", run.shown);
        assert_eq!(host.refused(REPO), [false, false]);
    } else {
        assert_run(&run, 0, &["refused to start v2.0.0"]);
        assert_eq!(host.refused(REPO), [true, false]);
        fs::remove_file(host.dir.join("state/owner/tool.refused.stamp")).unwrap();
    }
    assert_eq!(host.installed("tool"), "tool 1.0.0");

    host.santa("Allowed by rule\n");
    fs::write(&allowed, "").unwrap();
    assert_run(&host.with_github(&["--force", "update"]), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 2.0.0");
}

#[test]
fn a_record_of_a_refusal_goes_when_github_has_nothing_newer_but_not_because_of_a_folder() {
    let host = Host::new("santa-record", "owner/tool github:release tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&host.with_github(&["update"]), 0, &[]);
    host.refuse(REPO, "v2.0.0");
    // The folder knows nothing of what waits.
    assert_run(&host.with_folder(&["--force", "update"]), 0, &[]);
    assert_eq!(host.refused(REPO), [true, true]);
    assert_run(&host.with_github(&["--force", "update"]), 0, &[]);
    assert_eq!(host.refused(REPO), [false, false]);
}

#[test]
fn what_is_remembered_of_github_neither_helps_nor_survives_an_installation() {
    let host = Host::new("stamps", "owner/tool github tool\n");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = host.dir.join("state");
    for kind in ["release", "github"] {
        let stamp = shdeps::stamp::remote_path(&state, REPO, kind);
        fs::create_dir_all(stamp.parent().unwrap()).unwrap();
        fs::write(stamp, format!("{now}\n")).unwrap();
    }
    // GitHub's answer from before, with the version that is installed.
    let releases =
        shdeps::github::parse_releases(&json(REPO, "v1.0.0", &[&asset("tool")])).unwrap();
    host.write(
        "state/owner/tool.github.releases.json",
        serde_json::to_string(&releases).unwrap(),
    );

    let before = host.remembered().len();
    assert_eq!(before, 3);
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(host.remembered().len(), before, "nothing was installed");

    host.release(REPO, "v2.0.0", &script("2.0.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 2.0.0");
    assert_eq!(host.remembered(), Vec::<String>::new());
    // So the next run without the folder asks GitHub and takes nothing back.
    let (_, requests) = host.without_folder(&["update"]);
    assert!(requests.contains("github.com"), "{requests}");
    assert_eq!(host.installed("tool"), "tool 2.0.0");
}

#[test]
fn a_checkout_becomes_a_release_or_stays_as_it_is() {
    let host = Host::new("checkout", "");
    host.checkout();
    host.write("conf/tools.conf", "owner/tool github tool\n");

    // Without an entry it stays with its method, also in what `list` says.
    host.ship("owner/other/releases.json", b"[]");
    let run = host.with_folder(&["list"]);
    assert_run(&run, 0, &["github:repo"]);
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    host.assert_untouched_checkout();
    // Nor does the configuration change what is installed.
    host.write("conf/tools.conf", "owner/tool github:release tool\n");
    let kept = "1 kept, not in the release folder: owner/tool";
    assert_run(&host.with_folder(&["update"]), 0, &[kept]);
    host.assert_untouched_checkout();
    host.write("conf/tools.conf", "owner/tool github tool\n");

    // A damaged release says so, and the next run is not confused by it. The
    // method cannot be told from damaged metadata, which is no reason to be
    // silent.
    host.ship("owner/tool/releases.json", b"{damaged");
    let run = host.with_folder(&["update"]);
    assert_run(&run, 1, &["release folder: owner/tool/releases.json:"]);
    host.assert_untouched_checkout();
    host.release(REPO, "v2.0.0", &script("2.0.0"));
    let archive = format!("folder/owner/tool/v2.0.0/{}", asset("tool"));
    host.write(&archive, "damaged");
    assert_run(
        &host.with_folder(&["update"]),
        1,
        &["does not match SHA256SUMS"],
    );
    host.assert_untouched_checkout();
    let (run, _) = host.without_folder(&["--force", "update"]);
    assert_run(&run, 0, &[]);
    host.assert_untouched_checkout();

    host.release(REPO, "v2.0.0", &script("2.0.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(
        (host.row().as_str(), host.installed("tool").as_str()),
        ("github:release", "tool 2.0.0")
    );
    assert!(!host.dir.join("share/owner/tool/.git").exists());
}

#[test]
fn a_checkout_of_the_same_version_is_still_replaced() {
    // From GitHub, the redirect to the latest release and an earlier check
    // could both call it current.
    for (online, stamp) in [(false, false), (true, false), (true, true)] {
        let host = Host::new(&format!("same-version-{online}-{stamp}"), "");
        host.checkout();
        host.write("conf/tools.conf", "owner/tool github:release tool\n");
        host.release(REPO, "v1.0.0", &script("1.0.0"));
        if stamp {
            let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
            let stamp = shdeps::stamp::remote_path(&host.dir.join("state"), REPO, "release");
            fs::write(stamp, format!("{now}\n")).unwrap();
        }
        let run = if online {
            host.with_github(&["update"])
        } else {
            host.with_folder(&["update"])
        };
        assert_run(&run, 0, &[]);
        assert_eq!(host.row(), "github:release", "{online} {stamp}");
        assert!(
            !host.dir.join("share/owner/tool/.git").exists(),
            "{online} {stamp}"
        );
        assert!(
            host.dir
                .join("share/owner/tool/.shdeps-release-layout")
                .exists()
        );
    }
}

#[test]
fn an_unreachable_github_does_not_change_the_method_of_a_checkout() {
    let host = Host::new("unreachable", "");
    host.checkout();
    host.write("conf/tools.conf", "owner/tool github:release tool\n");
    // The second run found a release in the manifest and wrote into the
    // checkout.
    for _ in 0..2 {
        let (run, _) = host.without_folder(&["update"]);
        assert_run(&run, 0, &["owner/tool: 1.0.0 (update check failed)"]);
        host.assert_untouched_checkout();
    }
}

#[test]
fn a_release_without_an_asset_for_this_system_leaves_the_same_version_alone() {
    let host = Host::new("no-asset", "");
    host.checkout();
    host.write("conf/tools.conf", "owner/tool github:release tool\n");
    host.metadata(REPO, "v1.0.0", &["tool-plan9.zip"]);
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        0,
        &["keeping 1.0.0; v1.0.0 has no compatible release asset"],
    );
    host.assert_untouched_checkout();
}

#[test]
fn a_new_dependency_that_is_not_in_the_folder_is_not_cloned_instead() {
    let host = Host::new("no-clone", "owner/tool github tool\n");
    host.ship("owner/other/releases.json", b"[]");
    host.program(
        "fakebin/git",
        "#!/bin/sh\necho git >>\"$REQUESTS\"\nexit 1\n",
    );
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        1,
        &["owner/tool: not installed and not in the release folder"],
    );
}

#[test]
fn a_full_disk_leaves_the_checkout_and_the_next_run_alone() {
    let host = Host::new("full-disk", "");
    host.checkout();
    host.write("conf/tools.conf", "owner/tool github tool\n");
    // Larger than what the limit lets a process write, and hard to compress.
    let noise = (0u32..60_000)
        .map(|n| sha256_hex(&n.to_le_bytes()))
        .collect::<String>();
    host.release(REPO, "v2.0.0", &format!("{}# {noise}\n", script("2.0.0")));
    let run = host.run(
        Command::new("bash")
            .args(["-c", "trap '' XFSZ; ulimit -f 1024; exec \"$@\"", "bash"])
            .arg(env!("CARGO_BIN_EXE_shdeps"))
            .arg("update")
            .env_clear()
            .envs(
                host.command(&[])
                    .get_envs()
                    .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned()))),
            )
            .env("SHDEPS_RELEASE_DIR", host.dir.join("folder")),
    );
    assert_run(&run, 1, &["owner/tool: "]);
    host.assert_untouched_checkout();
    let left = fs::read_dir(host.dir.join("share/owner")).unwrap().count();
    assert_eq!(left, 1, "staging files stay behind");
    let (run, _) = host.without_folder(&["--force", "update"]);
    assert_run(&run, 0, &[]);
    host.assert_untouched_checkout();
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 2.0.0");
}

#[test]
fn a_run_killed_before_the_switch_can_be_finished_later() {
    let host = Host::new("killed", "");
    host.checkout();
    host.write("conf/tools.conf", "owner/tool github tool\n");
    // The start test runs the staged program, which is the moment between
    // staging and switching.
    let once = host.dir.join("killed-once");
    host.release(
        REPO,
        "v2.0.0",
        &format!(
            "#!/bin/sh\nif [ ! -e '{0}' ]; then : >'{0}'; kill -9 \"$PPID\"; fi\necho tool 2.0.0\n",
            once.display()
        ),
    );
    let run = host.with_folder(&["update"]);
    assert_eq!(run.code, None, "{}", run.shown);
    assert!(once.exists());
    assert_eq!(host.installed("tool"), "tool 1.0.0");

    // Without the folder and without GitHub there is nothing to finish it
    // with. That is a warning, and the command still works.
    let (run, _) = host.without_folder(&["update"]);
    assert_run(&run, 0, &["owner/tool"]);
    let unfinished = || {
        assert_eq!(host.installed("tool"), "tool 1.0.0");
        assert_eq!(host.row(), "github:repo");
        // The interrupted run may have changed something, so its record stays.
        assert_eq!(host.open_changes(), 1);
        let (health, _) = host.without_folder(&["health"]);
        assert!(
            !health.shown.contains("blocked-transition"),
            "{}",
            health.shown
        );
    };
    unfinished();
    // Another folder without the release does not decide it either.
    fs::rename(host.dir.join("folder"), host.dir.join("good")).unwrap();
    fs::create_dir(host.dir.join("folder")).unwrap();
    mode(&host.dir.join("folder"), 0o700);
    host.ship("owner/other/releases.json", b"[]");
    let kept = "1 kept, not in the release folder: owner/tool";
    let run = host.with_folder(&["update"]);
    assert_run(&run, 0, &[kept]);
    // The old provider is still the current one, so there is nothing to clean.
    assert!(!run.shown.contains("warning"), "{}", run.shown);
    unfinished();
    // Once it is known that there is no asset any more, only a person can
    // decide, and has to be told so.
    host.metadata(REPO, "v2.0.0", &["tool-plan9.zip"]);
    let run = host.with_folder(&["update"]);
    assert_run(
        &run,
        1,
        &["ambiguous interrupted method transition for owner/tool"],
    );
    fs::remove_dir_all(host.dir.join("folder")).unwrap();
    fs::rename(host.dir.join("good"), host.dir.join("folder")).unwrap();

    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(
        (host.row().as_str(), host.installed("tool").as_str()),
        ("github:release", "tool 2.0.0")
    );
}

#[test]
fn a_hook_installs_from_the_folder_too() {
    let host = Host::new("hook", "owner/tool custom tool\n");
    host.write(
        "conf/hooks.d/owner/tool.sh",
        "exists() { return 1; }\ninstall() { shdeps_github_release_install owner/tool tool; }\n",
    );
    symlink(
        env!("CARGO_BIN_EXE_shdeps"),
        host.dir.join("fakebin/shdeps"),
    )
    .unwrap();
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(
        (host.row().as_str(), host.installed("tool").as_str()),
        ("custom", "tool 1.0.0")
    );
    assert_run(&host.with_folder(&["update"]), 0, &[]);

    host.release(REPO, "v0.9.0", &script("0.9.0"));
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 1.0.0");
    host.write(
        &format!("folder/owner/tool/v0.9.0/{}", asset("tool")),
        "damaged",
    );
    fs::remove_file(host.dir.join("bin/tool")).unwrap();
    assert_run(
        &host.with_folder(&["update"]),
        1,
        &["does not match SHA256SUMS"],
    );
}

#[test]
fn a_custom_hook_can_require_a_published_checksum_for_its_release() {
    let host = Host::new("hook-required-checksum", "tool custom tool\n");
    host.write(
        "conf/hooks.d/tool.sh",
        "exists() { return 1; }\ninstall() { SHDEPS_REQUIRE_RELEASE_CHECKSUM=1 shdeps_github_release_install tool tool owner/tool; }\n",
    );
    symlink(
        env!("CARGO_BIN_EXE_shdeps"),
        host.dir.join("fakebin/shdeps"),
    )
    .unwrap();
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    assert_run(
        &host.with_folder(&["update"]),
        1,
        &["no published checksum"],
    );
    assert!(!host.dir.join("bin/tool").exists());

    let name = asset("tool");
    let sum = format!("{name}.sha256");
    let archive = fs::read(host.dir.join(format!("folder/{REPO}/v1.0.0/{name}"))).unwrap();
    host.ship(
        &format!("{REPO}/v1.0.0/{sum}"),
        format!("{}  {name}\n", sha256_hex(&archive)).as_bytes(),
    );
    host.metadata(REPO, "v1.0.0", &[&name, &sum]);
    assert_run(&host.with_folder(&["update"]), 0, &[]);
    assert_eq!(host.installed("tool"), "tool 1.0.0");
}

const SHDEPS: &str = "cgraf78/shdeps";

/// Puts an installed shdeps of version `tag` below `share`.
fn install_shdeps(host: &Host, tag: &str) {
    for file in [
        "shdeps.sh",
        "install.sh",
        "README.md",
        "LICENSE",
        "man/man1/shdeps.1",
        "lua/shdeps.lua",
        "lua/shdeps/core.lua",
        "lua/shdeps/bootstrap.lua",
    ] {
        host.write(&format!("share/shdeps/{file}"), tag);
    }
    host.program(
        "share/shdeps/shdeps",
        &format!("#!/bin/sh\necho shdeps {tag}\n"),
    );
    host.write(
        "share/shdeps/.shdeps-install.json",
        format!(
            r#"{{"schema":1,"method":"release","version":"{tag}","tag":"{tag}","repo":"{SHDEPS}"}}"#
        ),
    );
}

/// Ships shdeps as its own releases are, packed from an installed one.
fn ship_shdeps(host: &Host, tag: &str) {
    let machine = match std::env::consts::ARCH {
        "arm64" => "aarch64",
        arch => arch,
    };
    let name = format!("shdeps-{tag}-linux-{machine}-musl.tar.gz");
    install_shdeps(host, tag);
    fs::remove_file(host.dir.join("share/shdeps/.shdeps-install.json")).unwrap();
    let archive = host.dir.join("shdeps.tar.gz");
    let packed = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(host.dir.join("share/shdeps"))
        .arg(".")
        .status()
        .unwrap();
    assert!(packed.success());
    let archive = fs::read(archive).unwrap();
    let sum = format!("{}  {name}\n", sha256_hex(&archive));
    host.ship(&format!("{SHDEPS}/{tag}/{name}"), &archive);
    host.ship(&format!("{SHDEPS}/{tag}/{name}.sha256"), sum.as_bytes());
    host.metadata(SHDEPS, tag, &[&name, &format!("{name}.sha256")]);
}

/// Runs a command as another, newer shdeps would for the installed one.
fn for_installed_shdeps(host: &Host, args: &[&str]) -> Run {
    host.run(
        host.command(args)
            .env("SHDEPS_DIR", host.dir.join("share/shdeps"))
            .env("SHDEPS_RELEASE_DIR", host.dir.join("folder")),
    )
}

#[test]
fn updates_shdeps_itself() {
    let host = Host::new("self-update", "");
    let (old, new) = ("20260101-000000-aaaaaaaa", "20260202-000000-bbbbbbbb");
    ship_shdeps(&host, new);
    for command in ["self-update", "update"] {
        install_shdeps(&host, old);
        // An earlier check of GitHub is no reason to skip the folder.
        let stamp = shdeps::stamp::remote_path(&host.dir.join("state"), "shdeps", "self-update");
        fs::create_dir_all(stamp.parent().unwrap()).unwrap();
        fs::write(&stamp, "9999999999\n").unwrap();
        // What waits comes from GitHub, so a folder does not settle it.
        host.refuse("shdeps", "20260303-000000-cccccccc");
        let run = for_installed_shdeps(&host, &[command]);
        assert_run(&run, 0, &["shdeps: using release folder"]);
        assert!(
            host.read("share/shdeps/shdeps").contains(new),
            "{}",
            run.shown
        );
        assert_eq!(fs::read_to_string(&stamp).unwrap(), "9999999999\n");
        assert_eq!(host.refused("shdeps"), [true, true]);
        let run = for_installed_shdeps(&host, &["self-update"]);
        assert_run(&run, 0, &[&format!("no update available ({new})")]);
    }

    // Never back to an older one.
    ship_shdeps(&host, old);
    install_shdeps(&host, new);
    let run = for_installed_shdeps(&host, &["self-update"]);
    assert_run(&run, 0, &[&format!("no update available ({new})")]);
    assert_eq!(host.refused("shdeps"), [true, true]);
}

#[test]
fn shdeps_itself_is_updated_by_the_first_update_after_its_approval() {
    let host = Host::new("self-santa", "");
    let (old, new) = ("20260101-000000-aaaaaaaa", "20260202-000000-bbbbbbbb");
    ship_shdeps(&host, new);
    install_shdeps(&host, old);
    host.santa("Blocked (Unknown)\n");
    let run = |command: &str| {
        let mut command = host.command(&[command]);
        command.env("SHDEPS_DIR", host.dir.join("share/shdeps"));
        host.on_github(SHDEPS, &mut command)
    };

    // Only a Mac has Santa.
    if cfg!(target_os = "macos") {
        // This command always tries and leaves nothing behind.
        let refused = format!("this system refused to start shdeps {new}");
        assert_run(&run("self-update"), 1, &[&refused]);
        assert_eq!(host.refused("shdeps"), [false, false]);

        let waits = format!("shdeps {new} waits for your approval in Santa");
        assert_run(&run("update"), 0, &[&waits]);
        assert!(host.read("share/shdeps/shdeps").contains(old));
        // Within an hour an update does not check again by itself.
        assert!(!run("update").shown.contains(new));
        assert_eq!(host.refused("shdeps"), [true, true]);
        host.santa("Allowed by rule\n");
    }
    assert_run(&run("update"), 0, &[]);
    assert!(host.read("share/shdeps/shdeps").contains(new));
    assert_eq!(host.refused("shdeps"), [false, false]);

    // An approval is one reason to check, which must not fail in silence.
    host.refuse("shdeps", "20260303-000000-cccccccc");
    host.write(
        &format!("folder/{SHDEPS}/releases.json"),
        format!("[\"{new}\", \"tag\", damaged"),
    );
    let failed = "update self-check failed";
    let shown = run("update").shown;
    assert_eq!(shown.contains(failed), cfg!(target_os = "macos"), "{shown}");
    assert!(!run("update").shown.contains(failed));

    // Nor does it concern an installation that no release can replace.
    host.refuse("shdeps", "20260303-000000-cccccccc");
    host.write("share/shdeps/.shdeps-install.json", "damaged");
    assert_run(&run("update"), 0, &[]);
    assert_eq!(host.refused("shdeps"), [true, true]);
}

#[test]
fn a_damaged_shdeps_release_is_reported_and_the_installed_one_stays() {
    let host = Host::new("self-damaged", "owner/tool github:release tool\n");
    let (old, new) = ("20260101-000000-aaaaaaaa", "20260202-000000-bbbbbbbb");
    host.release(REPO, "v1.0.0", &script("1.0.0"));
    install_shdeps(&host, old);
    // Not in the folder is fine.
    let kept = "shdeps: kept, not in the release folder";
    assert_run(&for_installed_shdeps(&host, &["self-update"]), 0, &[kept]);
    assert_run(&for_installed_shdeps(&host, &["update"]), 0, &[]);

    ship_shdeps(&host, new);
    install_shdeps(&host, old);
    let released = host.dir.join(format!("folder/{SHDEPS}/{new}"));
    for file in fs::read_dir(released).unwrap() {
        fs::write(file.unwrap().path(), "damaged").unwrap();
    }
    host.release(REPO, "v2.0.0", &script("2.0.0"));
    for command in ["self-update", "update"] {
        let run = for_installed_shdeps(&host, &[command]);
        assert_run(&run, 1, &["does not match SHA256SUMS"]);
        assert!(host.read("share/shdeps/shdeps").contains(old));
    }
    assert_eq!(host.installed("tool"), "tool 2.0.0", "the others go on");
}
