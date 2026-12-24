#[cfg(any(not(windows), test))]
use flate2::read::GzDecoder;
use futures::StreamExt;
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    future::Future,
    io::{Cursor, Read, Write},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use thiserror::Error;
#[cfg(any(windows, test))]
use zip::ZipArchive;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASE_API: &str = "https://api.github.com/repos/Binary-Brawlers/ronin-cli/releases/latest";
const MAX_ARCHIVE_BYTES: usize = 25 * 1024 * 1024;
const MAX_BINARY_BYTES: u64 = 50 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 1024 * 1024;
/// Last release check, relative to the user's home directory.
const UPDATE_CHECK_CACHE: &str = ".ronin/update-check.json";

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    Updated { from: Version, to: Version },
    Current { version: Version },
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateCheck {
    Available { current: Version, latest: Version },
    Current { version: Version },
}

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("Ronin updates are not available for {0}")]
    UnsupportedPlatform(String),
    #[error("could not check for Ronin updates: {0}")]
    Request(#[from] reqwest::Error),
    #[error("the latest Ronin release is invalid: {0}")]
    InvalidRelease(String),
    #[error("the downloaded Ronin archive failed checksum verification")]
    ChecksumMismatch,
    #[error("the downloaded Ronin archive is invalid: {0}")]
    InvalidArchive(String),
    #[error("could not replace the Ronin executable: {0}")]
    Install(#[from] std::io::Error),
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

/// On-disk record of the last successful release check.
#[derive(Debug, Serialize, Deserialize)]
struct CachedUpdateCheck {
    checked_at_unix_secs: u64,
    latest_version: String,
}

pub async fn update() -> Result<UpdateOutcome, UpdateError> {
    let target = match platform_target(std::env::consts::OS, std::env::consts::ARCH) {
        Ok(target) => target,
        Err(error) => return Err(error),
    };
    let archive_name = archive_name(std::env::consts::OS, target);
    let current = match current_version() {
        Ok(version) => version,
        Err(error) => return Err(error),
    };
    let client = match release_client() {
        Ok(client) => client,
        Err(error) => return Err(error),
    };
    let release = match latest_release(&client).await {
        Ok(release) => release,
        Err(error) => return Err(error),
    };
    let latest = match release_version(&release.tag_name) {
        Ok(version) => version,
        Err(error) => return Err(error),
    };
    if latest <= current {
        return Ok(UpdateOutcome::Current { version: current });
    }

    let archive_url = match asset_url(&release, &archive_name) {
        Ok(url) => url,
        Err(error) => return Err(error),
    };
    let checksum_url = match asset_url(&release, "SHA256SUMS") {
        Ok(url) => url,
        Err(error) => return Err(error),
    };
    let archive = match download(&client, archive_url, MAX_ARCHIVE_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => return Err(error),
    };
    let manifest = match download(&client, checksum_url, MAX_CHECKSUM_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => return Err(error),
    };
    let expected = match checksum_for(&manifest, &archive_name) {
        Ok(checksum) => checksum,
        Err(error) => return Err(error),
    };
    let actual = format!("{:x}", Sha256::digest(&archive));
    if actual != expected {
        return Err(UpdateError::ChecksumMismatch);
    }

    let binary = match extract_binary(&archive, std::env::consts::OS) {
        Ok(binary) => binary,
        Err(error) => return Err(error),
    };
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => return Err(UpdateError::Install(error)),
    };
    if let Err(error) = replace_executable(&executable, &binary) {
        return Err(UpdateError::Install(error));
    }
    Ok(UpdateOutcome::Updated {
        from: current,
        to: latest,
    })
}

/// Checks GitHub for a newer compatible release without downloading it.
pub async fn check() -> Result<UpdateCheck, UpdateError> {
    if let Err(error) = platform_target(std::env::consts::OS, std::env::consts::ARCH) {
        return Err(error);
    }
    let current = match current_version() {
        Ok(version) => version,
        Err(error) => return Err(error),
    };
    match fetch_latest_version().await {
        Ok(latest) => Ok(classify_update(current, latest)),
        Err(error) => Err(error),
    }
}

/// Like [`check`], but answers from `~/.ronin/update-check.json` when that
/// cache is younger than `ttl`, so frequent launches do not hit GitHub. A
/// missing, expired, or corrupt cache triggers a fresh check whose result is
/// written back best effort; a failed write never fails the check.
pub async fn check_cached(home: &Path, ttl: Duration) -> Result<UpdateCheck, UpdateError> {
    check_cached_with(home, ttl, fetch_latest_version()).await
}

/// [`check_cached`] with the release lookup supplied by the caller. `fetch` is
/// only awaited when the cache cannot answer.
async fn check_cached_with(
    home: &Path,
    ttl: Duration,
    fetch: impl Future<Output = Result<Version, UpdateError>>,
) -> Result<UpdateCheck, UpdateError> {
    if let Err(error) = platform_target(std::env::consts::OS, std::env::consts::ARCH) {
        return Err(error);
    }
    let current = match current_version() {
        Ok(version) => version,
        Err(error) => return Err(error),
    };
    let cache_path = home.join(UPDATE_CHECK_CACHE);
    let now_unix_secs = unix_now_secs();
    if let Ok(raw) = fs::read(&cache_path) {
        if let Some(latest) = fresh_cached_version(&raw, now_unix_secs, ttl) {
            return Ok(classify_update(current, latest));
        }
    }
    let latest = match fetch.await {
        Ok(latest) => latest,
        Err(error) => return Err(error),
    };
    write_update_cache(&cache_path, now_unix_secs, &latest);
    Ok(classify_update(current, latest))
}

/// Fetches the latest release from GitHub and parses its version.
async fn fetch_latest_version() -> Result<Version, UpdateError> {
    let client = match release_client() {
        Ok(client) => client,
        Err(error) => return Err(error),
    };
    match latest_release(&client).await {
        Ok(release) => release_version(&release.tag_name),
        Err(error) => Err(error),
    }
}

fn unix_now_secs() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs(),
        Err(_) => 0,
    }
}

/// The cached latest version, if `raw` parses and was written less than `ttl`
/// ago. A timestamp in the future (clock moved back) counts as expired.
fn fresh_cached_version(raw: &[u8], now_unix_secs: u64, ttl: Duration) -> Option<Version> {
    let cached = match serde_json::from_slice::<CachedUpdateCheck>(raw) {
        Ok(cached) => cached,
        Err(_) => return None,
    };
    let age_secs = match now_unix_secs.checked_sub(cached.checked_at_unix_secs) {
        Some(age_secs) => age_secs,
        None => return None,
    };
    if age_secs >= ttl.as_secs() {
        return None;
    }
    Version::parse(&cached.latest_version).ok()
}

/// Atomically records the latest version; errors are ignored because the
/// cache is only an optimization.
fn write_update_cache(path: &Path, now_unix_secs: u64, latest: &Version) {
    let Some(directory) = path.parent() else {
        return;
    };
    let record = CachedUpdateCheck {
        checked_at_unix_secs: now_unix_secs,
        latest_version: latest.to_string(),
    };
    let Ok(json) = serde_json::to_vec(&record) else {
        return;
    };
    if fs::create_dir_all(directory).is_err() {
        return;
    }
    let Ok(mut temp) = NamedTempFile::new_in(directory) else {
        return;
    };
    if temp.write_all(&json).is_ok() {
        let _ = temp.persist(path);
    }
}

fn classify_update(current: Version, latest: Version) -> UpdateCheck {
    if latest > current {
        UpdateCheck::Available { current, latest }
    } else {
        UpdateCheck::Current { version: current }
    }
}

fn current_version() -> Result<Version, UpdateError> {
    Version::parse(VERSION).map_err(|error| UpdateError::InvalidRelease(error.to_string()))
}

fn release_client() -> Result<Client, UpdateError> {
    // The read timeout catches stalled sockets; the total timeout bounds a
    // slow-but-alive archive download.
    match Client::builder()
        .user_agent(format!("ronin/{VERSION}"))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(300))
        .build()
    {
        Ok(client) => Ok(client),
        Err(error) => Err(UpdateError::Request(error)),
    }
}

/// Sends a GET and rejects non-success statuses.
async fn get_checked(client: &Client, url: &str) -> Result<reqwest::Response, UpdateError> {
    let response = match client.get(url).send().await {
        Ok(response) => response,
        Err(error) => return Err(UpdateError::Request(error)),
    };
    match response.error_for_status() {
        Ok(response) => Ok(response),
        Err(error) => Err(UpdateError::Request(error)),
    }
}

async fn latest_release(client: &Client) -> Result<Release, UpdateError> {
    let response = match get_checked(client, RELEASE_API).await {
        Ok(response) => response,
        Err(error) => return Err(error),
    };
    match response.json().await {
        Ok(release) => Ok(release),
        Err(error) => Err(UpdateError::Request(error)),
    }
}

fn platform_target(os: &str, arch: &str) -> Result<&'static str, UpdateError> {
    match (os, arch) {
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-musl"),
        ("windows", "x86_64") => Ok("x86_64-pc-windows-msvc"),
        _ => Err(UpdateError::UnsupportedPlatform(format!("{os}/{arch}"))),
    }
}

fn archive_name(os: &str, target: &str) -> String {
    let extension = if os == "windows" { "zip" } else { "tar.gz" };
    format!("ronin-{target}.{extension}")
}

fn release_version(tag: &str) -> Result<Version, UpdateError> {
    let value = match tag.strip_prefix("ronin-v") {
        Some(value) => value,
        None => {
            return Err(UpdateError::InvalidRelease(format!(
                "unexpected release tag {tag}"
            )))
        }
    };
    Version::parse(value).map_err(|error| UpdateError::InvalidRelease(error.to_string()))
}

fn asset_url<'a>(release: &'a Release, name: &str) -> Result<&'a str, UpdateError> {
    match release.assets.iter().find(|asset| asset.name == name) {
        Some(asset) => Ok(asset.browser_download_url.as_str()),
        None => Err(UpdateError::InvalidRelease(format!("missing {name}"))),
    }
}

async fn download(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>, UpdateError> {
    let response = match get_checked(client, url).await {
        Ok(response) => response,
        Err(error) => return Err(error),
    };
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(UpdateError::InvalidRelease("download is too large".into()));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return Err(UpdateError::Request(error)),
        };
        if body.len() + chunk.len() > limit {
            return Err(UpdateError::InvalidRelease("download is too large".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn checksum_for(manifest: &[u8], archive_name: &str) -> Result<String, UpdateError> {
    let manifest = match std::str::from_utf8(manifest) {
        Ok(manifest) => manifest,
        Err(_) => {
            return Err(UpdateError::InvalidRelease(
                "checksum manifest is not UTF-8".into(),
            ))
        }
    };
    // A valid line is exactly `<checksum> <name>`, where `*name` marks binary mode.
    let mut matches = manifest.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next(), fields.next()) {
            (Some(checksum), Some(name), None) if name.trim_start_matches('*') == archive_name => {
                Some(checksum)
            }
            _ => None,
        }
    });
    let checksum = match matches.next() {
        Some(checksum) => checksum,
        None => {
            return Err(UpdateError::InvalidRelease(format!(
                "missing checksum for {archive_name}"
            )))
        }
    };
    if matches.next().is_some()
        || checksum.len() != 64
        || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(UpdateError::InvalidRelease(
            "checksum manifest contains an invalid entry".into(),
        ));
    }
    Ok(checksum.to_ascii_lowercase())
}

fn invalid_archive(error: impl std::fmt::Display) -> UpdateError {
    UpdateError::InvalidArchive(error.to_string())
}

/// Reads at most `limit` bytes, failing if the stream holds more. Archive
/// headers can lie about sizes (or decompress far beyond them), so the
/// declared size is never trusted for the actual read.
fn read_limited(reader: impl Read, limit: u64) -> Result<Vec<u8>, UpdateError> {
    let mut bytes = Vec::new();
    if let Err(error) = reader.take(limit.saturating_add(1)).read_to_end(&mut bytes) {
        return Err(invalid_archive(error));
    }
    if bytes.len() as u64 > limit {
        return Err(UpdateError::InvalidArchive(
            "archive contains an oversized file".into(),
        ));
    }
    Ok(bytes)
}

/// Extracts the Ronin executable from a release archive for `os`. Each
/// format is compiled only where it ships (plus tests), so the archive
/// crates can be platform-gated.
fn extract_binary(archive: &[u8], os: &str) -> Result<Vec<u8>, UpdateError> {
    match os {
        #[cfg(any(windows, test))]
        "windows" => extract_zip_binary(archive),
        #[cfg(any(not(windows), test))]
        os if os != "windows" => extract_tar_gz_binary(archive),
        _ => Err(UpdateError::UnsupportedPlatform(os.to_string())),
    }
}

#[cfg(any(not(windows), test))]
fn extract_tar_gz_binary(archive: &[u8]) -> Result<Vec<u8>, UpdateError> {
    let decoder = GzDecoder::new(Cursor::new(archive));
    let mut archive = tar::Archive::new(decoder);
    let mut binary = None;
    let entries = match archive.entries() {
        Ok(entries) => entries,
        Err(error) => return Err(invalid_archive(error)),
    };
    for entry in entries {
        let mut entry = match entry {
            Ok(entry) => entry,
            Err(error) => return Err(invalid_archive(error)),
        };
        let is_ronin = match entry.path() {
            Ok(path) => path.as_ref() == Path::new("ronin"),
            Err(error) => return Err(invalid_archive(error)),
        };
        if !is_ronin || !entry.header().entry_type().is_file() {
            return Err(UpdateError::InvalidArchive(
                "expected exactly one regular file named ronin".into(),
            ));
        }
        if binary.is_some() || entry.size() > MAX_BINARY_BYTES {
            return Err(UpdateError::InvalidArchive(
                "archive contains duplicate or oversized files".into(),
            ));
        }
        match read_limited(&mut entry, MAX_BINARY_BYTES) {
            Ok(bytes) => binary = Some(bytes),
            Err(error) => return Err(error),
        }
    }
    match binary {
        Some(bytes) => Ok(bytes),
        None => Err(UpdateError::InvalidArchive("archive is empty".into())),
    }
}

#[cfg(any(windows, test))]
fn extract_zip_binary(archive: &[u8]) -> Result<Vec<u8>, UpdateError> {
    let mut archive = match ZipArchive::new(Cursor::new(archive)) {
        Ok(archive) => archive,
        Err(error) => return Err(invalid_archive(error)),
    };
    if archive.len() != 1 {
        return Err(UpdateError::InvalidArchive(
            "expected exactly one regular file named ronin.exe".into(),
        ));
    }
    let mut entry = match archive.by_index(0) {
        Ok(entry) => entry,
        Err(error) => return Err(invalid_archive(error)),
    };
    if entry.name() != "ronin.exe" || !entry.is_file() || entry.size() > MAX_BINARY_BYTES {
        return Err(UpdateError::InvalidArchive(
            "expected exactly one regular file named ronin.exe".into(),
        ));
    }
    read_limited(&mut entry, MAX_BINARY_BYTES)
}

fn replace_executable(destination: &Path, binary: &[u8]) -> Result<(), std::io::Error> {
    let parent = match destination.parent() {
        Some(parent) => parent,
        None => return Err(std::io::Error::other("executable has no parent directory")),
    };
    let mut replacement = match NamedTempFile::new_in(parent) {
        Ok(file) => file,
        Err(error) => return Err(error),
    };
    if let Err(error) = replacement.write_all(binary) {
        return Err(error);
    }
    if let Err(error) = replacement.as_file().sync_all() {
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = replacement
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))
        {
            return Err(error);
        }
    }
    #[cfg(windows)]
    let result = self_replace::self_replace(replacement.path());
    #[cfg(not(windows))]
    let result = match replacement.persist(destination) {
        Ok(_) => Ok(()),
        Err(error) => Err(error.error),
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn archive(path: &str, contents: &[u8], entry_type: tar::EntryType) -> Vec<u8> {
        let mut output = Vec::new();
        {
            let encoder = GzEncoder::new(&mut output, Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(entry_type);
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            if let Err(error) = builder.append_data(&mut header, path, Cursor::new(contents)) {
                panic!("append: {error}");
            }
            if let Err(error) = builder.finish() {
                panic!("finish: {error}");
            }
        }
        output
    }

    fn zip_archive(path: &str, contents: &[u8]) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        {
            let mut archive = ZipWriter::new(&mut output);
            if let Err(error) = archive.start_file(path, SimpleFileOptions::default()) {
                panic!("start: {error}");
            }
            if let Err(error) = archive.write_all(contents) {
                panic!("write: {error}");
            }
            if let Err(error) = archive.finish() {
                panic!("finish: {error}");
            }
        }
        output.into_inner()
    }

    /// Unwraps a test result without `unwrap`, naming the failing step.
    fn ok<T, E: std::fmt::Display>(result: Result<T, E>, step: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{step}: {error}"),
        }
    }

    #[test]
    fn maps_release_targets() {
        assert_eq!(
            ok(platform_target("macos", "aarch64"), "target"),
            "aarch64-apple-darwin"
        );
        assert_eq!(
            ok(platform_target("linux", "x86_64"), "target"),
            "x86_64-unknown-linux-musl"
        );
        assert_eq!(
            ok(platform_target("windows", "x86_64"), "target"),
            "x86_64-pc-windows-msvc"
        );
        assert!(platform_target("windows", "aarch64").is_err());
        assert_eq!(
            archive_name("windows", "x86_64-pc-windows-msvc"),
            "ronin-x86_64-pc-windows-msvc.zip"
        );
    }

    #[test]
    fn parses_only_ronin_release_tags() {
        assert_eq!(
            ok(release_version("ronin-v1.2.3"), "version"),
            Version::new(1, 2, 3)
        );
        assert!(release_version("v1.2.3").is_err());
        assert!(release_version("ronin-vlatest").is_err());
    }

    #[test]
    fn classifies_only_newer_versions_as_updates() {
        assert_eq!(
            classify_update(Version::new(1, 2, 3), Version::new(1, 3, 0)),
            UpdateCheck::Available {
                current: Version::new(1, 2, 3),
                latest: Version::new(1, 3, 0),
            }
        );
        assert_eq!(
            classify_update(Version::new(1, 2, 3), Version::new(1, 2, 3)),
            UpdateCheck::Current {
                version: Version::new(1, 2, 3),
            }
        );
        assert_eq!(
            classify_update(Version::new(2, 0, 0), Version::new(1, 9, 9)),
            UpdateCheck::Current {
                version: Version::new(2, 0, 0),
            }
        );
    }

    #[test]
    fn selects_an_exact_unique_checksum() {
        let name = "ronin-aarch64-apple-darwin.tar.gz";
        let hash = "a".repeat(64);
        assert_eq!(
            ok(
                checksum_for(format!("{hash}  {name}\n").as_bytes(), name),
                "checksum"
            ),
            hash
        );
        assert_eq!(
            ok(
                checksum_for(format!("{hash} *{name}\n").as_bytes(), name),
                "binary-mode checksum"
            ),
            hash
        );
        assert!(checksum_for(format!("{hash}  other-{name}\n").as_bytes(), name).is_err());
        assert!(checksum_for(format!("{hash}  {name} extra\n").as_bytes(), name).is_err());
        assert!(
            checksum_for(format!("{hash}  {name}\n{hash}  {name}\n").as_bytes(), name).is_err()
        );
    }

    #[test]
    fn extracts_only_the_expected_regular_file() {
        assert_eq!(
            ok(
                extract_binary(
                    &archive("ronin", b"binary", tar::EntryType::Regular),
                    "linux"
                ),
                "tar"
            ),
            b"binary"
        );
        assert!(extract_binary(
            &archive("other", b"binary", tar::EntryType::Regular),
            "linux"
        )
        .is_err());
        assert!(extract_binary(
            &archive("ronin", b"target", tar::EntryType::Symlink),
            "linux"
        )
        .is_err());
        assert_eq!(
            ok(
                extract_binary(&zip_archive("ronin.exe", b"binary"), "windows"),
                "zip"
            ),
            b"binary"
        );
        assert!(extract_binary(&zip_archive("other.exe", b"binary"), "windows").is_err());
    }

    #[test]
    fn bounded_reads_reject_streams_larger_than_the_limit() {
        // An endless stream models a decompression bomb; it must not hang.
        assert!(matches!(
            read_limited(std::io::repeat(7), 1024),
            Err(UpdateError::InvalidArchive(_))
        ));
        match read_limited(Cursor::new(vec![1u8; 1024]), 1024) {
            Ok(bytes) => assert_eq!(bytes.len(), 1024),
            Err(error) => panic!("exact-limit read failed: {error}"),
        }
        assert!(read_limited(Cursor::new(vec![1u8; 1025]), 1024).is_err());
    }

    #[test]
    fn release_client_builds_with_timeouts() {
        assert!(release_client().is_ok());
    }

    #[test]
    fn replaces_a_binary_and_sets_executable_permissions() {
        let directory = ok(tempfile::tempdir(), "tempdir");
        let destination = directory.path().join("ronin");
        ok(fs::write(&destination, b"old"), "write");
        ok(replace_executable(&destination, b"new"), "replace");
        assert_eq!(ok(fs::read(&destination), "read"), b"new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                ok(fs::metadata(destination), "metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
    }

    fn cache_json(checked_at_unix_secs: u64, latest_version: &str) -> Vec<u8> {
        serde_json::json!({
            "checked_at_unix_secs": checked_at_unix_secs,
            "latest_version": latest_version,
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn cached_versions_are_used_only_while_fresh_and_valid() {
        let ttl = Duration::from_secs(3600);
        let now = 1_000_000;
        assert_eq!(
            fresh_cached_version(&cache_json(now - 10, "1.2.3"), now, ttl),
            Some(Version::new(1, 2, 3))
        );
        // Expired, written in the future, unparsable version, or corrupt JSON.
        assert_eq!(
            fresh_cached_version(&cache_json(now - 3600, "1.2.3"), now, ttl),
            None
        );
        assert_eq!(
            fresh_cached_version(&cache_json(now + 10, "1.2.3"), now, ttl),
            None
        );
        assert_eq!(
            fresh_cached_version(&cache_json(now, "latest"), now, ttl),
            None
        );
        assert_eq!(fresh_cached_version(b"{not json", now, ttl), None);
    }

    #[tokio::test]
    async fn check_cached_answers_from_a_fresh_cache_without_fetching() {
        let home = ok(tempfile::tempdir(), "tempdir");
        let cache_path = home.path().join(UPDATE_CHECK_CACHE);
        let ttl = Duration::from_secs(3600);
        let current = ok(current_version(), "current version");
        let newer = Version::new(current.major + 1, 0, 0);
        write_update_cache(&cache_path, unix_now_secs(), &newer);
        let fetch = async { panic!("a fresh cache must not fetch") };
        assert_eq!(
            ok(check_cached_with(home.path(), ttl, fetch).await, "check"),
            UpdateCheck::Available {
                current: current.clone(),
                latest: newer,
            }
        );

        write_update_cache(&cache_path, unix_now_secs(), &Version::new(0, 0, 1));
        let fetch = async { panic!("a fresh cache must not fetch") };
        assert_eq!(
            ok(check_cached_with(home.path(), ttl, fetch).await, "check"),
            UpdateCheck::Current { version: current }
        );
    }

    #[tokio::test]
    async fn check_cached_refetches_and_rewrites_an_expired_cache() {
        let home = ok(tempfile::tempdir(), "tempdir");
        let cache_path = home.path().join(UPDATE_CHECK_CACHE);
        let ttl = Duration::from_secs(3600);
        let current = ok(current_version(), "current version");
        let newer = Version::new(current.major + 1, 0, 0);
        write_update_cache(&cache_path, unix_now_secs() - 7200, &Version::new(0, 0, 1));

        // A failed fetch is reported and leaves the old record in place.
        let failed = async { Err(UpdateError::InvalidRelease("offline".into())) };
        assert!(check_cached_with(home.path(), ttl, failed).await.is_err());

        let fetched = newer.clone();
        assert_eq!(
            ok(
                check_cached_with(home.path(), ttl, async { Ok(fetched) }).await,
                "check"
            ),
            UpdateCheck::Available {
                current,
                latest: newer.clone(),
            }
        );
        let raw = ok(fs::read(&cache_path), "read cache");
        assert_eq!(
            fresh_cached_version(&raw, unix_now_secs(), ttl),
            Some(newer)
        );
    }
}
