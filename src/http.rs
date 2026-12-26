//! Small HTTP download boundary.
//!
//! Release `self-update` needs network bytes, but the core update planner
//! should stay testable without the network. This module hides the production
//! transport behind a trait and uses `curl` in a way that avoids putting GitHub
//! tokens in process arguments. The token still reaches curl as a header, but
//! via stdin config rather than the command line that other local processes can
//! inspect with `ps`.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::cancellation;

/// HTTP client interface used by installer and self-update workflows.
pub trait Client: Sync {
    /// Downloads `url`, optionally adding a GitHub bearer token.
    fn get(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>>;

    /// Downloads a small metadata response with an aggregate deadline.
    ///
    /// Test clients and callers without a distinct transport policy retain
    /// the normal GET behavior by default.
    fn get_metadata(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
        self.get(url, token)
    }

    /// Downloads a GitHub release asset through the REST asset endpoint.
    fn get_github_asset(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
        self.get(url, token)
    }

    /// Returns the target of one unauthenticated HTTP redirect without
    /// following it.
    ///
    /// Test clients default to "unsupported" so existing fakes keep their
    /// narrow request model. Callers must treat `None` as a cache miss and use
    /// their authoritative fallback.
    fn redirect_location(&self, _url: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    /// Whether the answers come from a local folder instead of GitHub. They
    /// then prove nothing about GitHub: callers must neither use nor write
    /// what remembers its answers, such as freshness stamps.
    fn is_local(&self) -> bool {
        false
    }
}

/// Error payload carrying the final HTTP status of a failed request.
///
/// The transport keeps returning `io::Error` so the `Client` trait and its
/// many test fakes stay untouched; callers that need to distinguish "rate
/// limited" from "missing repo" downcast via `io::Error::get_ref`. Prose
/// stays in `detail`; control flow must use `status()` only.
#[derive(Debug)]
pub struct HttpStatusError {
    status: u16,
    detail: String,
}

impl HttpStatusError {
    /// Creates a payload for a response with `status` and diagnostic prose.
    pub(crate) fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }

    /// Final HTTP status code observed by the transport.
    pub fn status(&self) -> u16 {
        self.status
    }
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "HTTP {}: {}", self.status, self.detail)
    }
}

impl std::error::Error for HttpStatusError {}

/// Error payload for a request that ended without an HTTP answer.
///
/// Displays as curl's own text, which can quote the URL or proxy it was given.
/// Callers that write to logs others can read must use `code()` instead.
#[derive(Debug)]
pub(crate) struct CurlError {
    code: Option<i32>,
    detail: String,
}

impl CurlError {
    /// Creates a payload for curl's exit `code`, `None` when a signal ended it.
    pub(crate) fn new(code: Option<i32>, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    /// curl's exit code, `None` when a signal ended it.
    pub(crate) fn code(&self) -> Option<i32> {
        self.code
    }
}

impl std::fmt::Display for CurlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for CurlError {}

/// Production HTTP client backed by the host `curl` command.
#[derive(Debug, Clone, Copy, Default)]
pub struct Curl;

/// Stall guards applied to every outbound request.
///
/// curl waits forever for a response body that never arrives, so a transfer
/// that connects and then goes quiet blocks the whole run: observed CI stalls
/// spent 35+ minutes inside a single request with no output and no failure.
/// A fixed `--max-time` deadline cannot express the intent here, because large
/// release assets are legitimately slow; `--speed-limit` with `--speed-time`
/// aborts only a transfer that has actually stopped making progress.
///
/// `--retry` covers the transient statuses curl recognizes on its own. It does
/// not mask a rate limit from the GitHub circuit breaker: 403 and 429 responses
/// arrive as completed HTTP transactions, and `--retry` without
/// `--retry-all-errors` leaves those for `github_gate` to observe.
///
/// `run_curl` prepends these to every invocation so the policy has one owner
/// and cannot drift between the GET and redirect paths.
const CURL_STALL_ARGS: [&str; 8] = [
    "--connect-timeout",
    "10",
    "--speed-limit",
    "1024",
    "--speed-time",
    "60",
    "--retry",
    "3",
];

/// Tighter limits for the first try of a release file, after [`CURL_STALL_ARGS`].
///
/// Now and then one connection crawls at a few KB/s for minutes, because its
/// route loses packets, while a new one to the same server is a hundred times
/// faster. So a try that stays below 50 KB/s for ten seconds is given up, and
/// [`download`] goes on over a new connection with the usual limits. On a line
/// that is slow as a whole, that costs one more request, since the data so far
/// is kept.
const CURL_FIRST_TRY_ARGS: [&str; 6] = [
    "--speed-limit",
    "51200",
    "--speed-time",
    "10",
    "--retry",
    "0",
];

/// For the request that fetches the rest of a file, after [`CURL_STALL_ARGS`].
///
/// curl must not try again by itself here: it would append the new body to the
/// part that is already on stdout.
const CURL_REST_ARGS: [&str; 2] = ["--retry", "0"];

/// curl's exit code for a transfer that was too slow or timed out.
const CURL_TIMED_OUT: i32 = 28;

const CURL_GET_ARGS: [&str; 6] = [
    "--fail",
    "--silent",
    "--show-error",
    "--location",
    "--config",
    "-",
];
// GitHub JSON and redirect responses are small. Unlike release assets, they
// need a total retry budget so a resolver with many repositories cannot spend
// the caller's whole deadline in successive waves of individually bounded
// requests.
// One 20-second attempt, one retry, and a fixed one-second delay cap each
// metadata request at about 41 seconds. Stating the arithmetic explicitly is
// important: curl's `--retry-max-time` only decides whether to start another
// attempt and does not terminate an attempt already in flight.
const CURL_METADATA_ARGS: [&str; 6] = ["--max-time", "20", "--retry", "1", "--retry-delay", "1"];
const CURL_REDIRECT_ARGS: [&str; 4] = ["--silent", "--show-error", "--config", "-"];

impl Client for Curl {
    fn get(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
        self.get_with_accept(url, token, GithubAccept::Json)
    }

    fn get_metadata(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
        let config = curl_config(url, token, GithubAccept::Json)?;
        let output = run_curl(&CURL_GET_ARGS, &CURL_METADATA_ARGS, &config)?;
        response(output)
    }

    fn get_github_asset(&self, url: &str, token: Option<&str>) -> io::Result<Vec<u8>> {
        // Defense in depth: the upstream `github::download_asset` already
        // validates the API URL host before reaching here, but this is the
        // only place where the bearer token actually goes on the wire as
        // an Authorization header. Refusing non-api.github.com URLs here
        // means a future caller that skips the github.rs guard cannot
        // accidentally leak the token to a third-party host. Returning an
        // `InvalidInput` error before spawning curl also avoids any
        // exposure of the token to the child process environment.
        if !is_github_api_url(url) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing authenticated GitHub asset download from non-API host: {url}"),
            ));
        }
        self.get_with_accept(url, token, GithubAccept::OctetStream)
    }

    fn redirect_location(&self, url: &str) -> io::Result<Option<String>> {
        let config = redirect_curl_config(url)?;
        let output = run_curl(&CURL_REDIRECT_ARGS, &CURL_METADATA_ARGS, &config)?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(io::Error::other(detail));
        }

        let location = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok((!location.is_empty()).then_some(location))
    }
}

impl Curl {
    fn get_with_accept(
        &self,
        url: &str,
        token: Option<&str>,
        accept: GithubAccept,
    ) -> io::Result<Vec<u8>> {
        let config = curl_config(url, token, accept)?;
        // Only requests to the API carry a token.
        if !is_github_api_url(url) {
            return download(&config);
        }
        let output = run_curl(&CURL_GET_ARGS, &[], &config)?;
        response(output)
    }
}

/// Fetches a file without credentials, and changes the connection once when
/// the first one is too slow (see [`CURL_FIRST_TRY_ARGS`]).
///
/// Whatever goes wrong with the first connection or with the rest of the file,
/// the last word has one request for the whole file with the usual limits and
/// retries, unless the server gave a lasting answer such as 404.
fn download(config: &str) -> io::Result<Vec<u8>> {
    let headers = HeaderFile::create();
    let first_config = match &headers {
        Some(headers) => format!("{config}{}", headers.config_line),
        None => config.to_owned(),
    };
    let first = run_curl(&CURL_GET_ARGS, &CURL_FIRST_TRY_ARGS, &first_config)?;
    if first.status.code() == Some(CURL_TIMED_OUT) {
        let (body, status) = split_status_suffix(first.stdout);
        if let Some(headers) = headers.filter(|_| status == Some(200) && !body.is_empty()) {
            if let Some(whole) = finish(config, body, &headers)? {
                return Ok(whole);
            }
        }
    } else {
        match response(first) {
            Err(error) if may_still_succeed(&error) => {}
            result => return result,
        }
    }
    response(run_curl(&CURL_GET_ARGS, &[], config)?)
}

/// Fetches what is missing after `body` and returns the whole file, or `None`
/// unless the server proves that both parts together are the file: it must
/// answer with a part (206) of a file with the same `ETag`, and this part must
/// be all that was missing. A file can be replaced under its name at any time,
/// a server or cache may send less than was asked for, and curl exits 0 for
/// these answers and for an empty one.
fn finish(config: &str, mut body: Vec<u8>, headers: &HeaderFile) -> io::Result<Option<Vec<u8>>> {
    let Some(etag) = headers.last().strong_etag() else {
        return Ok(None);
    };
    let config = format!(
        "{config}{}continue-at = {}\n",
        headers.config_line,
        body.len()
    );
    let output = run_curl(&CURL_GET_ARGS, &CURL_REST_ARGS, &config)?;
    if !output.status.success() {
        return Ok(None);
    }
    let (rest, status) = split_status_suffix(output.stdout);
    let answer = headers.last();
    if status != Some(206)
        || answer.strong_etag() != Some(etag)
        || answer.content_range != Some(rest_of_file(body.len(), rest.len()))
    {
        return Ok(None);
    }
    body.extend(rest);
    Ok(Some(body))
}

/// The `Content-Range` of an answer with the last `length` bytes of a file, of
/// which the first `offset` bytes are known.
fn rest_of_file(offset: usize, length: usize) -> String {
    let total = offset + length;
    format!("bytes {offset}-{}/{total}", total.saturating_sub(1))
}

/// A private temporary file into which curl writes the headers of a response.
struct HeaderFile {
    path: PathBuf,
    /// Makes curl write there; each request starts the file anew.
    config_line: String,
}

impl HeaderFile {
    /// `None` when there is no place for it. A slow download then starts again
    /// instead of going on.
    fn create() -> Option<Self> {
        static COUNT: AtomicU64 = AtomicU64::new(0);

        let path = std::env::temp_dir().join(format!(
            "shdeps-headers.{}.{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut config_line = String::new();
        push_config_line(&mut config_line, "dump-header", path.to_str()?).ok()?;
        // `create_new` refuses a file or link that someone else put there.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .ok()?;
        Some(Self { path, config_line })
    }

    /// The headers of the last response, which is the one after all redirects.
    /// None of them when the file cannot be read.
    fn last(&self) -> LastResponse {
        LastResponse::parse(&String::from_utf8_lossy(
            &fs::read(&self.path).unwrap_or_default(),
        ))
    }
}

impl Drop for HeaderFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// What the last of several responses says about the file it carries.
#[derive(Default)]
struct LastResponse {
    etag: Option<String>,
    content_range: Option<String>,
}

impl LastResponse {
    fn parse(headers: &str) -> Self {
        let mut last = Self::default();
        for line in headers.lines() {
            if line.starts_with("HTTP/") {
                last = Self::default();
            } else if let Some((name, value)) = line.split_once(':') {
                let value = || Some(value.trim().to_owned());
                if name.eq_ignore_ascii_case("etag") {
                    last.etag = value();
                } else if name.eq_ignore_ascii_case("content-range") {
                    last.content_range = value();
                }
            }
        }
        last
    }

    /// A weak `ETag` does not promise the same bytes, so it counts as none.
    fn strong_etag(&self) -> Option<String> {
        self.etag.clone().filter(|etag| etag.starts_with('"'))
    }
}

/// Whether another request can still succeed: curl's `--retry` would try again,
/// which the first try does not do by itself, or curl could not open the file
/// for the headers (23), which only the first try asks for.
fn may_still_succeed(error: &io::Error) -> bool {
    matches!(
        status_of(error),
        Some(408 | 429 | 500 | 502 | 503 | 504 | 522 | 524)
    ) || matches!(curl_code_of(error), Some(5 | 6 | 23))
}

fn status_of(error: &io::Error) -> Option<u16> {
    let payload = error.get_ref()?.downcast_ref::<HttpStatusError>()?;
    Some(payload.status())
}

fn curl_code_of(error: &io::Error) -> Option<i32> {
    error.get_ref()?.downcast_ref::<CurlError>()?.code()
}

fn run_curl(args: &[&str], request_bounds: &[&str], config: &str) -> io::Result<Output> {
    let mut command = Command::new("curl");
    command
        .args(CURL_STALL_ARGS)
        .args(request_bounds)
        .args(args);
    cancellation::output(command, Some(config.as_bytes()))
}

fn response(output: Output) -> io::Result<Vec<u8>> {
    // Some curl versions report an HTTP error under `--fail` as 56, the code of
    // a lost connection, instead of 22. The status tells the two apart.
    let has_status_trailer = matches!(output.status.code(), Some(0 | 22 | 56));
    let (body, status) = if has_status_trailer {
        split_status_suffix(output.stdout)
    } else {
        (output.stdout, None)
    };
    if output.status.success() {
        return Ok(body);
    }

    let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    // Attach the HTTP status only when curl actually saw a response (status
    // "000" means DNS/connect failure, which is not an HTTP response).
    if let Some(status) = status.filter(|&status| status >= 400) {
        return Err(io::Error::other(HttpStatusError::new(status, detail)));
    }
    Err(io::Error::other(CurlError::new(
        output.status.code(),
        detail,
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GithubAccept {
    Json,
    OctetStream,
}

impl GithubAccept {
    const fn header(self) -> &'static str {
        match self {
            Self::Json => "Accept: application/vnd.github+json",
            Self::OctetStream => "Accept: application/octet-stream",
        }
    }
}

fn curl_config(url: &str, token: Option<&str>, accept: GithubAccept) -> io::Result<String> {
    let mut config = String::new();
    push_config_line(&mut config, "url", url)?;
    push_config_line(&mut config, "user-agent", "shdeps")?;
    // Trailer used by split_status_suffix to recover the final HTTP status
    // even under --fail (which suppresses error bodies but not --write-out).
    config.push_str("write-out = \"\\n%{http_code}\\n\"\n");
    if is_github_api_url(url) {
        push_config_line(&mut config, "header", accept.header())?;
        if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
            push_config_line(
                &mut config,
                "header",
                &format!("Authorization: Bearer {}", token.trim()),
            )?;
        }
    }
    Ok(config)
}

fn redirect_curl_config(url: &str) -> io::Result<String> {
    let mut config = String::new();
    push_config_line(&mut config, "url", url)?;
    push_config_line(&mut config, "user-agent", "shdeps")?;
    // `%{redirect_url}` gives the next hop without following it. Omitting
    // `--location` is intentional: following the redirect would lose the tag
    // identity that this cheap probe is meant to discover.
    config.push_str("output = \"/dev/null\"\n");
    config.push_str("write-out = \"%{redirect_url}\"\n");
    Ok(config)
}

pub(crate) fn is_github_api_url(url: &str) -> bool {
    url.starts_with("https://api.github.com/")
}

fn push_config_line(config: &mut String, key: &str, value: &str) -> io::Result<()> {
    config.push_str(key);
    config.push_str(" = \"");
    config.push_str(&curl_quote(value)?);
    config.push_str("\"\n");
    Ok(())
}

fn curl_quote(value: &str) -> io::Result<String> {
    let mut quoted = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\r' | '\n' => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "curl config values must be single-line",
                ));
            }
            _ => quoted.push(ch),
        }
    }
    Ok(quoted)
}

/// Splits the `--write-out "\n%{http_code}\n"` trailer off curl stdout.
///
/// `%{http_code}` always renders as exactly three digits ("000" when no
/// response was received), so the trailer is a fixed 5-byte shape. When the
/// shape is absent (unexpected transport behavior) the output is returned
/// unchanged so behavior degrades to the pre-trailer contract.
fn split_status_suffix(mut stdout: Vec<u8>) -> (Vec<u8>, Option<u16>) {
    let len = stdout.len();
    if len >= 5
        && stdout[len - 5] == b'\n'
        && stdout[len - 1] == b'\n'
        && stdout[len - 4..len - 1].iter().all(u8::is_ascii_digit)
    {
        let status = std::str::from_utf8(&stdout[len - 4..len - 1])
            .ok()
            .and_then(|digits| digits.parse::<u16>().ok());
        stdout.truncate(len - 5);
        return (stdout, status);
    }
    (stdout, None)
}

#[cfg(test)]
mod tests {
    use super::{
        CURL_GET_ARGS, CURL_METADATA_ARGS, CURL_REDIRECT_ARGS, CURL_STALL_ARGS, GithubAccept,
        curl_config, redirect_curl_config,
    };

    #[test]
    fn curl_get_github_asset_refuses_non_api_github_host() {
        // Defense in depth: if a future caller forgets to validate
        // `api_url` before reaching `get_github_asset`, the http layer
        // itself must refuse the request before the bearer can ever
        // reach the child curl process.
        use super::{Client, Curl};
        let curl = Curl;
        let error = curl
            .get_github_asset("https://attacker.example/api/assets/1", Some("token"))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn curl_config_keeps_api_token_in_stdin_config_not_process_args() {
        let config = curl_config(
            "https://api.github.com/repos/cgraf78/shdeps/releases",
            Some(" t "),
            GithubAccept::Json,
        )
        .unwrap();

        assert!(config.contains("url = \"https://api.github.com/repos/cgraf78/shdeps/releases\""));
        assert!(config.contains("header = \"Authorization: Bearer t\""));
        assert!(config.contains("header = \"Accept: application/vnd.github+json\""));
        assert!(config.contains("user-agent = \"shdeps\""));
        assert!(!config.contains("header = \"User-Agent: shdeps\""));
    }

    #[test]
    fn curl_config_uses_octet_stream_for_github_asset_api_downloads() {
        let config = curl_config(
            "https://api.github.com/repos/owner/repo/releases/assets/123",
            Some("t"),
            GithubAccept::OctetStream,
        )
        .unwrap();

        assert!(config.contains("header = \"Accept: application/octet-stream\""));
        assert!(config.contains("header = \"Authorization: Bearer t\""));
        assert!(!config.contains("Accept: application/vnd.github+json"));
    }

    #[test]
    fn curl_config_omits_github_api_headers_for_asset_downloads() {
        let config = curl_config(
            "https://github.com/owner/repo/releases/download/v1.0.0/tool.tar.gz",
            Some("t"),
            GithubAccept::Json,
        )
        .unwrap();

        assert!(config.contains("user-agent = \"shdeps\""));
        assert!(config.contains("write-out = \"\\n%{http_code}\\n\""));
        assert!(!config.contains("header = \"User-Agent: shdeps\""));
        assert!(!config.contains("Authorization: Bearer"));
        assert!(!config.contains("Accept: application/vnd.github+json"));
    }

    #[test]
    fn curl_config_escapes_quotes_and_backslashes() {
        let config = curl_config(
            "https://example/path\"with\\chars",
            None,
            GithubAccept::Json,
        )
        .unwrap();

        assert!(config.contains("url = \"https://example/path\\\"with\\\\chars\""));
    }

    #[test]
    fn curl_config_rejects_multiline_values() {
        let error =
            curl_config("https://example/\nheader = bad", None, GithubAccept::Json).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn only_the_last_response_describes_the_file() {
        let redirect =
            "HTTP/1.1 200 Connection established\r\n\r\nHTTP/2 302 \r\netag: \"a\"\r\n\r\n";
        for (last, expected) in [
            ("HTTP/2 200 \r\netag: \"b\"\r\n\r\n", Some("\"b\"")),
            (
                "HTTP/1.1 206 Partial Content\r\nETag:\"b:c\"\r\n",
                Some("\"b:c\""),
            ),
            ("HTTP/2 200 \r\netag: W/\"b\"\r\n\r\n", None),
            ("HTTP/2 200 \r\ncontent-length: 5\r\n\r\n", None),
        ] {
            assert_eq!(
                super::LastResponse::parse(&format!("{redirect}{last}"))
                    .strong_etag()
                    .as_deref(),
                expected,
                "{last:?}"
            );
        }
        assert_eq!(super::LastResponse::parse("").strong_etag(), None);

        let range = |headers: &str| super::LastResponse::parse(headers).content_range;
        let first = "HTTP/1.1 206 \r\nContent-Range: bytes 5-9/10\r\n\r\n";
        assert_eq!(range(first).as_deref(), Some("bytes 5-9/10"));
        assert_eq!(range(&format!("{first}HTTP/1.1 206 \r\n\r\n")), None);
        assert_eq!(super::rest_of_file(5, 5), "bytes 5-9/10");
    }

    #[test]
    fn split_status_suffix_strips_write_out_trailer_and_parses_status() {
        let (body, status) = super::split_status_suffix(b"payload\n200\n".to_vec());
        assert_eq!(body, b"payload");
        assert_eq!(status, Some(200));
    }

    #[test]
    fn split_status_suffix_handles_empty_failed_body() {
        // With --fail, curl suppresses the error body; only the trailer remains.
        let (body, status) = super::split_status_suffix(b"\n403\n".to_vec());
        assert!(body.is_empty());
        assert_eq!(status, Some(403));
    }

    #[test]
    fn split_status_suffix_leaves_unexpected_output_untouched() {
        let (body, status) = super::split_status_suffix(b"no trailer here".to_vec());
        assert_eq!(body, b"no trailer here");
        assert_eq!(status, None);
    }

    #[test]
    fn curl_config_appends_write_out_status_trailer() {
        let config = curl_config(
            "https://api.github.com/repos/owner/tool/releases",
            None,
            GithubAccept::Json,
        )
        .unwrap();
        assert!(config.contains("write-out = \"\\n%{http_code}\\n\""));
    }

    #[test]
    fn redirect_curl_config_does_not_follow_or_authenticate() {
        let config = redirect_curl_config("https://github.com/owner/tool/releases/latest").unwrap();

        assert!(config.contains("output = \"/dev/null\""));
        assert!(config.contains("write-out = \"%{redirect_url}\""));
        assert!(!config.contains("Authorization: Bearer"));
        assert!(!CURL_REDIRECT_ARGS.contains(&"--location"));
    }

    #[test]
    fn curl_stall_args_bound_connect_and_stalled_transfers() {
        // Every request is spawned through `run_curl`, which prepends these, so
        // asserting the set here covers the GET and redirect paths at once.
        assert!(CURL_STALL_ARGS.contains(&"--connect-timeout"));
        assert!(CURL_STALL_ARGS.contains(&"--speed-limit"));
        assert!(CURL_STALL_ARGS.contains(&"--speed-time"));

        // A fixed deadline would kill legitimately slow large release assets;
        // the speed guard must stay the mechanism instead.
        assert!(!CURL_STALL_ARGS.contains(&"--max-time"));

        // `--retry-all-errors` would retry 403/429 responses and hide rate
        // limits from the github_gate circuit breaker.
        assert!(!CURL_STALL_ARGS.contains(&"--retry-all-errors"));

        // The per-call arrays must not restate the policy.
        assert!(!CURL_GET_ARGS.contains(&"--connect-timeout"));
        assert!(!CURL_REDIRECT_ARGS.contains(&"--connect-timeout"));
    }

    #[test]
    fn metadata_requests_have_an_aggregate_retry_deadline() {
        assert_eq!(
            CURL_METADATA_ARGS,
            ["--max-time", "20", "--retry", "1", "--retry-delay", "1"]
        );

        // Release assets can be large and must retain progress-based bounds.
        assert!(!CURL_GET_ARGS.contains(&"--max-time"));
    }

    #[cfg(unix)]
    fn failed_output(wait_status: i32, stdout: &str) -> std::io::Error {
        use std::os::unix::process::ExitStatusExt;
        super::response(std::process::Output {
            status: std::process::ExitStatus::from_raw(wait_status),
            stdout: stdout.into(),
            stderr: b"curl: text\n".to_vec(),
        })
        .unwrap_err()
    }

    #[cfg(unix)]
    #[test]
    fn response_reads_the_http_status_under_either_curl_exit() {
        for exit in [22, 56] {
            let error = failed_output(exit << 8, "\n401\n");
            let payload = error.get_ref().unwrap();
            let status = payload.downcast_ref::<super::HttpStatusError>().unwrap();
            assert_eq!(status.status(), 401, "curl exit {exit}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn response_keeps_the_curl_exit_without_an_http_error() {
        // 000: no answer. 200: the connection broke during the body.
        // A signal leaves no exit code.
        for (wait_status, stdout, code) in [
            (7 << 8, "\n000\n", Some(7)),
            (56 << 8, "\n000\n", Some(56)),
            (56 << 8, "[{\n200\n", Some(56)),
            (9, "", None),
        ] {
            let error = failed_output(wait_status, stdout);
            let payload = error.get_ref().unwrap();
            let curl = payload.downcast_ref::<super::CurlError>().unwrap();
            assert_eq!(curl.code(), code);
            assert_eq!(error.to_string(), "curl: text");
        }
    }

    #[test]
    fn http_status_error_exposes_status_and_detail() {
        use super::HttpStatusError;
        let error = HttpStatusError::new(403, "quota exhausted");
        assert_eq!(error.status(), 403);
        assert_eq!(error.to_string(), "HTTP 403: quota exhausted");
    }
}
