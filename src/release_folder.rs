//! Releases from a local folder, for machines without internet access.
//!
//! [`RELEASE_DIR_ENV`] names a folder that somebody filled and checked on
//! another machine. It stands in for GitHub's release API and downloads, one
//! level below everything that chooses, verifies, tries, and activates a
//! release, so none of that differs from an online run:
//!
//! ```text
//! SHA256SUMS                           "<sha256>  <path>" for every other file
//! <owner>/<repo>/releases.json         what GitHub's releases API returns
//! <owner>/<repo>/<tag>/<asset name>    one downloaded release asset
//! ```
//!
//! `<owner>/<repo>` is the name that the configuration uses. The addresses in
//! `releases.json` can have another one, because GitHub answers for a renamed
//! repository under its new name.
//!
//! The folder never falls back to the network. What it does not hold is an
//! error with [`NotInFolder`] as its payload, which callers tell apart from a
//! damaged file. Every file is read once and checked in memory, so changing it
//! between check and use has no effect.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, Metadata};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::checksum;
use crate::github;
use crate::http::{Client, Curl};

/// Names the folder. Unset and empty both mean GitHub.
pub(crate) const RELEASE_DIR_ENV: &str = "SHDEPS_RELEASE_DIR";

const SUMS: &str = "SHA256SUMS";
const RELEASES: &str = "releases.json";

/// Where release metadata and assets come from in this run.
pub(crate) enum Source {
    /// GitHub, over the network.
    GitHub(Curl),
    /// The folder that the user named.
    Folder(ReleaseFolder),
}

impl Source {
    /// Selects the source from the environment. A folder that cannot be used is
    /// an error and never a reason to ask GitHub instead.
    pub(crate) fn from_env() -> io::Result<Self> {
        match std::env::var_os(RELEASE_DIR_ENV).filter(|path| !path.is_empty()) {
            None => Ok(Self::GitHub(Curl)),
            Some(path) => ReleaseFolder::open(Path::new(&path)).map(Self::Folder),
        }
    }

    /// Returns the folder's path when releases come from one.
    pub(crate) fn folder(&self) -> Option<&Path> {
        match self {
            Self::GitHub(_) => None,
            Self::Folder(folder) => Some(&folder.root),
        }
    }

    fn client(&self) -> &dyn Client {
        match self {
            Self::GitHub(curl) => curl,
            Self::Folder(folder) => folder,
        }
    }
}

impl Client for Source {
    fn get(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
        self.client().get(url, token)
    }

    fn get_metadata(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
        self.client().get_metadata(url, token)
    }

    fn get_github_asset(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
        self.client().get_github_asset(url, token)
    }

    fn redirect_location(&self, url: &str) -> io::Result<Option<String>> {
        self.client().redirect_location(url)
    }

    fn is_local(&self) -> bool {
        self.client().is_local()
    }
}

/// The folder has no entry for what was asked. Not a sign of damage.
#[derive(Debug)]
pub(crate) struct NotInFolder(String);

impl fmt::Display for NotInFolder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} is not in the release folder", self.0)
    }
}

impl std::error::Error for NotInFolder {}

/// Whether `error` says that the release folder has no such entry.
pub(crate) fn is_not_in_folder(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|payload| payload.is::<NotInFolder>())
}

/// A checked release folder.
#[derive(Debug)]
pub(crate) struct ReleaseFolder {
    root: PathBuf,
    /// The folder itself. Everything is opened from here, so that nobody who
    /// can rename one of its parents can slip in another folder after the check.
    dir: File,
    /// SHA-256 by relative path.
    sums: BTreeMap<String, String>,
    /// Where the assets of each release that was asked for are, by the address
    /// that its metadata gives them.
    assets: Mutex<BTreeMap<String, String>>,
}

impl ReleaseFolder {
    /// Opens and checks the folder.
    pub(crate) fn open(root: &Path) -> io::Result<Self> {
        Self::check(root).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot use release folder {}: {error}", root.display()),
            )
        })
    }

    fn check(root: &Path) -> io::Result<Self> {
        if root.to_str().is_none() {
            return Err(invalid("the path is not valid UTF-8"));
        }
        if !root.is_absolute() {
            return Err(invalid("the path is not absolute"));
        }
        // Without a final slash, which would follow a link.
        let path = root.components().collect::<PathBuf>();
        let dir = open_plain(None, path.as_os_str(), Kind::Dir)?;
        private(&dir.metadata()?)?;
        let sums = read_sums(&dir)
            .map_err(|error| io::Error::new(error.kind(), format!("{SUMS}: {error}")))?;
        Ok(Self {
            root: root.to_path_buf(),
            dir,
            sums,
            assets: Mutex::default(),
        })
    }

    /// Reads one file and checks it against its line in `SHA256SUMS`.
    fn read(&self, relative: &str) -> io::Result<Vec<u8>> {
        let Some(expected) = self.sums.get(relative) else {
            return Err(match open_below(&self.dir, relative) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => absent(relative),
                _ => invalid(&format!("release folder: {relative}: not in {SUMS}")),
            });
        };
        let failed = |error: io::Error| {
            io::Error::new(error.kind(), format!("release folder: {relative}: {error}"))
        };
        let mut bytes = Vec::new();
        open_below(&self.dir, relative)
            .and_then(|mut file| file.read_to_end(&mut bytes))
            .map_err(failed)?;
        if checksum::sha256_hex(&bytes) != *expected {
            return Err(failed(invalid(&format!("does not match {SUMS}"))));
        }
        Ok(bytes)
    }
}

impl ReleaseFolder {
    /// Returns a repository's release metadata and learns its assets' places.
    fn releases(&self, repo: &str) -> io::Result<Vec<u8>> {
        let path = format!("{repo}/{RELEASES}");
        let bytes = self.read(&path)?;
        let releases = github::parse_releases(&String::from_utf8_lossy(&bytes))
            .map_err(|error| invalid(&format!("release folder: {path}: {error}")))?;
        let mut assets = self.assets.lock().expect("release folder lock");
        for release in releases {
            for asset in release.assets {
                let path = format!("{repo}/{}/{}", release.tag, asset.name);
                if !plain(&path) {
                    return Err(invalid(&format!(
                        "release folder: {repo}/{RELEASES}: a tag or an asset name is no file name"
                    )));
                }
                // Two configured names can lead to one repository.
                if self.sums.contains_key(&path) || !assets.contains_key(&asset.url) {
                    assets.insert(asset.url, path);
                }
            }
        }
        Ok(bytes)
    }
}

impl Client for ReleaseFolder {
    fn get(&self, url: &str, _token: Option<&str>) -> io::Result<Vec<u8>> {
        if let Some(repo) = releases_repo(url) {
            return self.releases(repo);
        }
        let path = self
            .assets
            .lock()
            .expect("release folder lock")
            .get(url)
            .cloned();
        self.read(&path.ok_or_else(|| absent(url))?)
    }

    fn get_github_asset(&self, url: &str, _token: Option<&str>) -> io::Result<Vec<u8>> {
        Err(absent(url))
    }

    fn is_local(&self) -> bool {
        true
    }
}

fn absent(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, NotInFolder(what.to_owned()))
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_owned())
}

/// Accepts only what no other user can change. The sums cannot vouch for
/// themselves.
#[cfg(unix)]
fn private(metadata: &Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    // SAFETY: geteuid has no preconditions and cannot fail.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(invalid("it belongs to another user"));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(invalid("others can write to it"));
    }
    Ok(())
}

#[cfg(not(unix))]
fn private(_metadata: &Metadata) -> io::Result<()> {
    Ok(())
}

fn read_sums(dir: &File) -> io::Result<BTreeMap<String, String>> {
    let mut file = open_plain(Some(dir), SUMS.as_ref(), Kind::File)?;
    private(&file.metadata()?)?;
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    parse_sums(&content)
}

fn parse_sums(content: &str) -> io::Result<BTreeMap<String, String>> {
    let mut sums = BTreeMap::new();
    for (index, line) in content.lines().enumerate() {
        let malformed = || invalid(&format!("line {} is malformed", index + 1));
        let (sum, path) = line.split_once("  ").ok_or_else(malformed)?;
        if sum.len() != 64 || !sum.bytes().all(|byte| byte.is_ascii_hexdigit()) || !plain(path) {
            return Err(malformed());
        }
        if sums
            .insert(path.to_owned(), sum.to_ascii_lowercase())
            .is_some()
        {
            return Err(invalid(&format!("{path} is named twice")));
        }
    }
    if sums.is_empty() {
        return Err(invalid("it is empty"));
    }
    Ok(sums)
}

/// Whether a path stays below the folder and has one spelling only.
fn plain(path: &str) -> bool {
    !path.is_empty()
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\\'))
}

/// Opens a regular file below `dir` without following any link.
fn open_below(dir: &File, relative: &str) -> io::Result<File> {
    let (parents, name) = match relative.rsplit_once('/') {
        Some((parents, name)) => (parents, name),
        None => ("", relative),
    };
    let mut parent = None;
    for part in parents.split('/').filter(|part| !part.is_empty()) {
        let next = open_plain(
            Some(parent.as_ref().unwrap_or(dir)),
            part.as_ref(),
            Kind::Dir,
        )?;
        parent = Some(next);
    }
    open_plain(
        Some(parent.as_ref().unwrap_or(dir)),
        name.as_ref(),
        Kind::File,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
}

/// Opens one entry of `dir`, or an absolute path, if it is what `kind` says and
/// no link to it.
#[cfg(unix)]
fn open_plain(dir: Option<&File>, name: &OsStr, kind: Kind) -> io::Result<File> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::ffi::OsStrExt as _;

    let wrong = || {
        invalid(match kind {
            Kind::Dir => "it is not a directory, or a link",
            Kind::File => "it is not a regular file, or a link",
        })
    };
    let name = std::ffi::CString::new(name.as_bytes())?;
    // O_NONBLOCK: opening a pipe must not wait for a writer.
    let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    if kind == Kind::Dir {
        flags |= libc::O_DIRECTORY;
    }
    let dir = dir.map_or(libc::AT_FDCWD, |dir| dir.as_raw_fd());
    // SAFETY: `name` is a C string and `dir` an open directory for the call.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => wrong(),
            _ => error,
        });
    }
    // SAFETY: the descriptor is new and has no other owner.
    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    let right = match kind {
        Kind::Dir => metadata.is_dir(),
        Kind::File => metadata.is_file(),
    };
    if right { Ok(file) } else { Err(wrong()) }
}

#[cfg(not(unix))]
fn open_plain(_dir: Option<&File>, _name: &OsStr, _kind: Kind) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Returns `owner/repo` of a releases API request.
fn releases_repo(url: &str) -> Option<&str> {
    let (repo, _) = url
        .strip_prefix("https://api.github.com/repos/")?
        .split_once("/releases?")?;
    (github::releases_url(repo) == url).then_some(repo)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{ReleaseFolder, is_not_in_folder, parse_sums, releases_repo};
    use crate::checksum::sha256_hex;
    use crate::github;
    use crate::http::Client;

    const DOWNLOAD: &str = "https://github.com/owner/tool/releases/download/v1";

    /// GitHub's answer for a release `v1` of a repository.
    fn releases_json(repo: &str) -> Vec<u8> {
        format!(
            r#"[{{"tag_name":"v1","assets":[{{"name":"tool.tar.gz","browser_download_url":"https://github.com/{repo}/releases/download/v1/tool.tar.gz"}},{{"name":"unshipped.zip","browser_download_url":"https://github.com/{repo}/releases/download/v1/unshipped.zip"}}]}}]"#
        )
        .into_bytes()
    }

    /// A folder with one release of `owner/tool`.
    fn folder(name: &str) -> PathBuf {
        let root = crate::test_support::temp_dir(&format!("release-folder-{name}"));
        private_dir(&root);
        add(
            &root,
            "owner/tool/releases.json",
            &releases_json("owner/tool"),
        );
        add(&root, "owner/tool/v1/tool.tar.gz", b"archive");
        root
    }

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).unwrap();
        set_mode(path, 0o700);
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn add(root: &Path, path: &str, bytes: &[u8]) {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, bytes).unwrap();
        let sums = root.join("SHA256SUMS");
        let mut content = fs::read_to_string(&sums).unwrap_or_default();
        content.push_str(&format!("{}  {path}\n", sha256_hex(bytes)));
        fs::write(&sums, content).unwrap();
        set_mode(&sums, 0o600);
    }

    fn refusal(root: &Path) -> String {
        ReleaseFolder::open(root).unwrap_err().to_string()
    }

    /// Opens the folder and asks for `owner/tool` as an update does.
    fn opened(root: &Path) -> ReleaseFolder {
        let folder = ReleaseFolder::open(root).unwrap();
        folder
            .get_metadata(&github::releases_url("owner/tool"), None)
            .unwrap();
        folder
    }

    fn asset(folder: &ReleaseFolder, name: &str) -> std::io::Result<Vec<u8>> {
        folder.get(&format!("{DOWNLOAD}/{name}"), None)
    }

    #[test]
    fn answers_for_what_it_holds_and_names_what_it_does_not() {
        let root = folder("answers");
        let folder = ReleaseFolder::open(&root).unwrap();
        assert!(folder.is_local());
        assert_eq!(
            folder
                .get_metadata(&github::releases_url("owner/tool"), None)
                .unwrap(),
            releases_json("owner/tool")
        );
        assert_eq!(asset(&folder, "tool.tar.gz").unwrap(), b"archive");
        assert_eq!(folder.redirect_location(DOWNLOAD).unwrap(), None);

        for url in [
            github::releases_url("owner/other"),
            format!("{DOWNLOAD}/unshipped.zip"),
            format!("{DOWNLOAD}/../../../../../etc/passwd"),
            "https://example.com/tool.tar.gz".to_owned(),
        ] {
            let error = folder.get(&url, Some("token")).unwrap_err();
            assert!(is_not_in_folder(&error), "{url}: {error}");
        }
        let error = folder
            .get_github_asset(
                "https://api.github.com/repos/owner/tool/releases/assets/1",
                None,
            )
            .unwrap_err();
        assert!(is_not_in_folder(&error));
    }

    #[test]
    fn finds_assets_of_a_renamed_repository_under_the_configured_name() {
        let root = folder("renamed");
        add(&root, "old/name/releases.json", &releases_json("new/name"));
        add(&root, "old/name/v1/tool.tar.gz", b"renamed");
        let folder = opened(&root);
        folder
            .get_metadata(&github::releases_url("old/name"), None)
            .unwrap();
        assert_eq!(
            folder
                .get(
                    "https://github.com/new/name/releases/download/v1/tool.tar.gz",
                    None
                )
                .unwrap(),
            b"renamed"
        );
        assert_eq!(asset(&folder, "tool.tar.gz").unwrap(), b"archive");
    }

    #[test]
    fn a_release_cannot_name_a_place_outside_of_the_folder() {
        for (tag, asset) in [
            ("../../..", "secret"),
            ("v1", "../secret"),
            ("", "secret"),
            ("v1\\u001b[2J", "secret"),
        ] {
            let root = folder("outside");
            let json = format!(
                r#"[{{"tag_name":"{tag}","assets":[{{"name":"{asset}","browser_download_url":"https://github.com/owner/evil/releases/download/v1/secret"}}]}}]"#
            );
            add(&root, "owner/evil/releases.json", json.as_bytes());
            let error = ReleaseFolder::open(&root)
                .unwrap()
                .get_metadata(&github::releases_url("owner/evil"), None);
            // The parser leaves out a release without a tag.
            if !tag.is_empty() {
                let error = error.unwrap_err().to_string();
                assert!(error.contains("no file name"), "{error}");
            }
        }
    }

    #[test]
    fn a_folder_that_is_put_in_its_place_later_is_not_used() {
        let root = folder("swapped");
        let folder = opened(&root);
        let away = root.with_extension("away");
        let _ = fs::remove_dir_all(&away);
        fs::rename(&root, &away).unwrap();
        fs::create_dir_all(root.join("owner/tool/v1")).unwrap();
        fs::write(root.join("owner/tool/v1/tool.tar.gz"), b"other").unwrap();
        assert_eq!(asset(&folder, "tool.tar.gz").unwrap(), b"archive");
    }

    #[test]
    fn a_damaged_file_is_not_called_absent() {
        let root = folder("damaged");
        let folder = opened(&root);
        let archive = root.join("owner/tool/v1/tool.tar.gz");
        let refusal = |expected: &str| {
            let error = asset(&folder, "tool.tar.gz").unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!is_not_in_folder(&error), "{error}");
        };

        fs::write(&archive, b"changed").unwrap();
        refusal("does not match SHA256SUMS");
        fs::remove_file(&archive).unwrap();
        refusal("owner/tool/v1/tool.tar.gz");

        let elsewhere = root.with_extension("elsewhere");
        private_dir(&elsewhere);
        fs::write(elsewhere.join("tool.tar.gz"), b"archive").unwrap();
        std::os::unix::fs::symlink(elsewhere.join("tool.tar.gz"), &archive).unwrap();
        refusal("link");
        // A link in the middle of the path leads out of the folder too.
        fs::remove_dir_all(root.join("owner/tool/v1")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("owner/tool/v1")).unwrap();
        refusal("link");

        // Nobody vouches for a file without a line.
        fs::create_dir_all(root.join("owner/stray")).unwrap();
        fs::write(root.join("owner/stray/releases.json"), b"[]").unwrap();
        add(&root, "owner/broken/releases.json", b"{not json");
        let folder = ReleaseFolder::open(&root).unwrap();
        for (repo, expected) in [
            ("owner/stray", "not in SHA256SUMS"),
            ("owner/broken", "owner/broken/releases.json"),
        ] {
            let error = folder
                .get_metadata(&github::releases_url(repo), None)
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!is_not_in_folder(&error), "{error}");
        }
    }

    #[test]
    fn an_unusable_folder_is_refused_when_it_is_opened() {
        let relative = Path::new("release-folder");
        assert!(refusal(relative).contains("not absolute"));

        let root = folder("unusable");
        assert!(refusal(&root.join("missing")).contains("cannot use release folder"));
        assert!(refusal(&root.join("SHA256SUMS")).contains("not a directory"));
        let link = root.with_extension("link");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(refusal(&link).contains("not a directory"));
        assert!(refusal(&link.join("")).contains("not a directory"));
        use std::os::unix::ffi::OsStrExt as _;
        let unreadable = std::ffi::OsStr::from_bytes(b"/srv/\xff");
        assert!(refusal(Path::new(unreadable)).contains("UTF-8"));

        for path in [root.clone(), root.join("SHA256SUMS")] {
            let mode = if path == root { 0o700 } else { 0o600 };
            for others in [0o020, 0o002] {
                set_mode(&path, mode | others);
                assert!(refusal(&root).contains("others can write"));
            }
            set_mode(&path, mode);
        }
        assert!(ReleaseFolder::open(&root).is_ok());

        fs::remove_file(root.join("SHA256SUMS")).unwrap();
        assert!(refusal(&root).contains("SHA256SUMS"));
    }

    #[test]
    fn sums_have_one_strict_form() {
        let sum = sha256_hex(b"");
        assert!(parse_sums(&format!("{sum}  a/b c\n{}  d", sum.to_uppercase())).is_ok());
        for content in [
            String::new(),
            "\n".to_owned(),
            format!("{sum} a\n"),
            format!("{sum}  \n"),
            format!("{sum}  /a\n"),
            format!("{sum}  a/../b\n"),
            format!("{sum}  ./a\n"),
            format!("{sum}  a//b\n"),
            format!("{sum}  a/\n"),
            format!("{sum}  a\\b\n"),
            format!("{sum}  a\tb\n"),
            format!("{}  a\n", &sum[1..]),
            format!("{}g  a\n", &sum[1..]),
            format!("{sum}  a\n{sum}  a\n"),
            format!("# comment\n{sum}  a\n"),
        ] {
            assert!(parse_sums(&content).is_err(), "{content:?}");
        }
    }

    #[test]
    fn only_the_first_page_of_releases_is_a_metadata_request() {
        assert_eq!(
            releases_repo(&github::releases_url("owner/tool")),
            Some("owner/tool")
        );
        assert_eq!(
            releases_repo("https://api.github.com/repos/owner/tool/releases?page=2"),
            None
        );
    }
}
