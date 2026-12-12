//! GitHub release check, version comparison, and SHA-256 verification.
//!
//! Network and checksum code lives here so it can be tested without a window.
//! Replacing the installed binary is [`crate::platform`]'s job. `0.0.0-dev`
//! builds are not release versions: a manual check may report the latest tag,
//! and startup does not download anything.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

pub const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/bstone108/iodd-drive-tool/releases/latest";
pub const LATEST_RELEASE_PAGE: &str =
    "https://github.com/bstone108/iodd-drive-tool/releases/latest";
pub const SUMS_FILE_NAME: &str = "SHA256SUMS";

const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;

/// `YYYY.MM.DD.BB` with the build in `1..=99`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReleaseVersion {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub build: u8,
}

impl ReleaseVersion {
    pub fn dotted(self) -> String {
        format!(
            "{:04}.{:02}.{:02}.{:02}",
            self.year, self.month, self.day, self.build
        )
    }

    pub fn tag(self) -> String {
        format!("v{}", self.dotted())
    }
}

/// How `current` relates to a release published on GitHub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionRelation {
    UpdateAvailable,
    Same,
    CurrentIsNewer,
    NotARelease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    WindowsX64,
    WindowsArm64,
    MacosArm64,
    MacosX64,
    LinuxX64,
    LinuxArm64,
}

impl Target {
    pub fn id(self) -> &'static str {
        match self {
            Self::WindowsX64 => "windows-x64",
            Self::WindowsArm64 => "windows-arm64",
            Self::MacosArm64 => "macos-arm64",
            Self::MacosX64 => "macos-x64",
            Self::LinuxX64 => "linux-x64",
            Self::LinuxArm64 => "linux-arm64",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "windows-x64" => Some(Self::WindowsX64),
            "windows-arm64" => Some(Self::WindowsArm64),
            "macos-arm64" => Some(Self::MacosArm64),
            "macos-x64" => Some(Self::MacosX64),
            "linux-x64" => Some(Self::LinuxX64),
            "linux-arm64" => Some(Self::LinuxArm64),
            _ => None,
        }
    }

    pub fn asset_name(self, version: ReleaseVersion) -> String {
        let ver = version.dotted();
        let id = self.id();
        let ext = match self {
            Self::WindowsX64 | Self::WindowsArm64 => "exe",
            Self::MacosArm64 | Self::MacosX64 => "zip",
            Self::LinuxX64 | Self::LinuxArm64 => "tar.gz",
        };
        format!("iodd-drive-tool-{ver}-{id}.{ext}")
    }

    pub fn current() -> Option<Self> {
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            Some(Self::WindowsX64)
        } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
            Some(Self::WindowsArm64)
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(Self::MacosArm64)
        } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            Some(Self::MacosX64)
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Self::LinuxX64)
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            Some(Self::LinuxArm64)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestRelease {
    pub version: ReleaseVersion,
    pub html_url: String,
    pub assets: Vec<ReleaseAsset>,
}

impl LatestRelease {
    pub fn asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == name)
    }
}

#[derive(Debug)]
pub enum UpdateError {
    Network,
    Http(u16),
    Parse(String),
    Checksum,
    NoAsset(String),
    Io(io::Error),
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network => write!(f, "Couldn't reach GitHub to check for updates."),
            Self::Http(code) => write!(f, "GitHub returned HTTP {code}."),
            Self::Parse(message) | Self::NoAsset(message) => write!(f, "{message}"),
            Self::Checksum => write!(
                f,
                "The downloaded update failed its SHA-256 check and was discarded."
            ),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for UpdateError {}

impl From<io::Error> for UpdateError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// `true` when startup should look for a newer release and download it.
/// `0.0.0-dev` and any other non-release string return `false`.
pub fn should_auto_update(current: &str) -> bool {
    parse_release_version(current).is_some()
}

pub fn parse_release_version(text: &str) -> Option<ReleaseVersion> {
    let text = text.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    let mut parts = text.split('.');
    let year_text = parts.next()?;
    let month_text = parts.next()?;
    let day_text = parts.next()?;
    let build_text = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if year_text.len() != 4
        || [year_text, month_text, day_text, build_text]
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let year: u16 = year_text.parse().ok()?;
    let month: u8 = month_text.parse().ok()?;
    let day: u8 = day_text.parse().ok()?;
    let build: u8 = build_text.parse().ok()?;
    if !(2000..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(1..=99).contains(&build)
    {
        return None;
    }
    Some(ReleaseVersion {
        year,
        month,
        day,
        build,
    })
}

pub fn compare_versions(current: &str, latest: ReleaseVersion) -> VersionRelation {
    match parse_release_version(current) {
        None => VersionRelation::NotARelease,
        Some(parsed) if parsed < latest => VersionRelation::UpdateAvailable,
        Some(parsed) if parsed > latest => VersionRelation::CurrentIsNewer,
        Some(_) => VersionRelation::Same,
    }
}

pub fn user_agent(app_version: &str) -> String {
    let version = app_version.split_whitespace().next().unwrap_or("0");
    format!("iodd-drive-tool/{version}")
}

/// Hex digest for `asset_name` inside a `sha256sum` listing.
///
/// Accepts `HEX  name`, `HEX *name`, and a leading `./`.
pub fn expected_sha256(sums: &str, asset_name: &str) -> Option<String> {
    for raw in sums.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.len() < 64 {
            continue;
        }
        let (hex, rest) = line.split_at(64);
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let mut name = rest.trim_start();
        name = name.strip_prefix('*').unwrap_or(name);
        let base = name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(name)
            .strip_prefix("./")
            .unwrap_or(name);
        let base = base.rsplit(['/', '\\']).next().unwrap_or(base);
        if base == asset_name {
            return Some(hex.to_ascii_lowercase());
        }
    }
    None
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(Sha256::digest(bytes).as_slice())
}

pub fn sha256_file(path: &Path) -> Result<String, UpdateError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex_encode(hasher.finalize().as_slice()))
}

/// Delete `path` when the digest does not match. A match leaves the file in place.
pub fn verify_sha256_file(path: &Path, expected_hex: &str) -> Result<(), UpdateError> {
    let actual = sha256_file(path)?;
    if actual.eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        let _ = fs::remove_file(path);
        Err(UpdateError::Checksum)
    }
}

pub fn parse_release_json(text: &str) -> Result<LatestRelease, UpdateError> {
    let parsed: ReleaseJson = serde_json::from_str(text)
        .map_err(|_| UpdateError::Parse("GitHub's latest release could not be read.".into()))?;
    let version = parse_release_version(&parsed.tag_name).ok_or_else(|| {
        UpdateError::Parse(format!(
            "The latest release tag {} is not YYYY.MM.DD.BB.",
            parsed.tag_name
        ))
    })?;
    let assets = parsed
        .assets
        .into_iter()
        .map(|asset| ReleaseAsset {
            name: asset.name,
            url: asset.browser_download_url,
        })
        .collect();
    Ok(LatestRelease {
        version,
        html_url: parsed.html_url,
        assets,
    })
}

pub fn fetch_latest(app_version: &str) -> Result<LatestRelease, UpdateError> {
    let text = match http_text(app_version, LATEST_RELEASE_URL) {
        Err(UpdateError::Http(404)) => {
            return Err(UpdateError::Parse("No published release yet.".into()));
        }
        other => other?,
    };
    parse_release_json(&text)
}

pub fn download_verified(
    app_version: &str,
    url: &str,
    expected_hex: &str,
    dest: &Path,
) -> Result<(), UpdateError> {
    ensure_https(url)?;
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let result =
        download_to(app_version, url, dest).and_then(|_| verify_sha256_file(dest, expected_hex));
    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

fn download_to(app_version: &str, url: &str, dest: &Path) -> Result<(), UpdateError> {
    let agent = http_agent(app_version);
    let response = agent.get(url).call().map_err(map_ureq)?;
    if let Some(len) = response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok())
    {
        if len > MAX_DOWNLOAD_BYTES {
            return Err(UpdateError::Parse(
                "The update package is unexpectedly large.".into(),
            ));
        }
    }
    let mut reader = response.into_reader();
    let mut file = File::create(dest)?;
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_DOWNLOAD_BYTES {
            return Err(UpdateError::Parse(
                "The update package is unexpectedly large.".into(),
            ));
        }
        file.write_all(&buf[..read])?;
    }
    file.sync_all()?;
    Ok(())
}

pub fn http_text(app_version: &str, url: &str) -> Result<String, UpdateError> {
    ensure_https(url)?;
    let agent = http_agent(app_version);
    let response = agent
        .get(url)
        .set("Accept", "application/vnd.github+json")
        .set("User-Agent", &user_agent(app_version))
        .call()
        .map_err(map_ureq)?;
    let mut reader = response.into_reader().take(MAX_TEXT_BYTES);
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    String::from_utf8(buf)
        .map_err(|_| UpdateError::Parse("GitHub returned text that was not UTF-8.".into()))
}

fn http_agent(app_version: &str) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .timeout_connect(Duration::from_secs(15))
        .redirects(8)
        .user_agent(&user_agent(app_version))
        .build()
}

fn map_ureq(err: ureq::Error) -> UpdateError {
    match err {
        ureq::Error::Status(code, _) => UpdateError::Http(code),
        ureq::Error::Transport(_) => UpdateError::Network,
    }
}

fn ensure_https(url: &str) -> Result<(), UpdateError> {
    if url.starts_with("https://") {
        Ok(())
    } else {
        Err(UpdateError::Parse(
            "Refusing a download that is not HTTPS.".into(),
        ))
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

#[derive(Deserialize)]
struct ReleaseJson {
    tag_name: String,
    html_url: String,
    assets: Vec<AssetJson>,
}

#[derive(Deserialize)]
struct AssetJson {
    name: String,
    browser_download_url: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> ReleaseVersion {
        parse_release_version(text).unwrap()
    }

    #[test]
    fn version_order_rolls_over_days_months_and_builds() {
        assert!(version("2026.12.11.01") < version("2026.12.11.02"));
        assert!(version("2026.12.11.99") < version("2026.12.12.01"));
        assert!(version("2026.12.31.02") < version("2027.01.01.01"));
        assert!(version("2026.01.31.09") < version("2026.02.01.01"));
        assert_eq!(version("v2026.12.11.03"), version("2026.12.11.03"));
        assert_eq!(version("2026.12.11.3").dotted(), "2026.12.11.03");
        assert_eq!(version("2026.12.11.03").tag(), "v2026.12.11.03");
    }

    #[test]
    fn dev_and_garbage_versions_are_not_releases() {
        assert!(parse_release_version("0.0.0-dev").is_none());
        assert!(parse_release_version("v0.0.0-dev").is_none());
        assert!(parse_release_version("2026.13.01.01").is_none());
        assert!(parse_release_version("2026.00.01.01").is_none());
        assert!(parse_release_version("2026.12.00.01").is_none());
        assert!(parse_release_version("2026.12.32.01").is_none());
        assert!(parse_release_version("2026.12.11.00").is_none());
        assert!(parse_release_version("2026.12.11").is_none());
        assert!(parse_release_version("2026.12.11.01.02").is_none());
        assert!(!should_auto_update("0.0.0-dev"));
        assert!(should_auto_update("2026.12.11.01"));
        assert_eq!(
            compare_versions("0.0.0-dev", version("2026.12.11.03")),
            VersionRelation::NotARelease
        );
        assert_eq!(
            compare_versions("2026.12.11.01", version("2026.12.11.03")),
            VersionRelation::UpdateAvailable
        );
        assert_eq!(
            compare_versions("2026.12.11.03", version("2026.12.11.03")),
            VersionRelation::Same
        );
        assert_eq!(
            compare_versions("2026.12.12.01", version("2026.12.11.03")),
            VersionRelation::CurrentIsNewer
        );
    }

    #[test]
    fn every_target_has_its_release_file_name() {
        let version = version("2026.12.11.03");
        let cases = [
            (
                Target::WindowsX64,
                "iodd-drive-tool-2026.12.11.03-windows-x64.exe",
            ),
            (
                Target::WindowsArm64,
                "iodd-drive-tool-2026.12.11.03-windows-arm64.exe",
            ),
            (
                Target::MacosArm64,
                "iodd-drive-tool-2026.12.11.03-macos-arm64.zip",
            ),
            (
                Target::MacosX64,
                "iodd-drive-tool-2026.12.11.03-macos-x64.zip",
            ),
            (
                Target::LinuxX64,
                "iodd-drive-tool-2026.12.11.03-linux-x64.tar.gz",
            ),
            (
                Target::LinuxArm64,
                "iodd-drive-tool-2026.12.11.03-linux-arm64.tar.gz",
            ),
        ];
        for (target, name) in cases {
            assert_eq!(target.asset_name(version), name);
            assert_eq!(Target::parse(target.id()), Some(target));
        }
        assert!(Target::current().is_some());
    }

    #[test]
    fn sha256sums_accepts_gnu_prefixes() {
        let name = "iodd-drive-tool-2026.12.11.03-windows-x64.exe";
        let hex = "ab".repeat(32);
        let other = "c".repeat(64);
        let text = format!("{hex}  ./{name}\n{other} *./SHA256SUMS\n");
        assert_eq!(expected_sha256(&text, name).as_deref(), Some(hex.as_str()));
        assert_eq!(
            expected_sha256(&format!("{} *{name}\n", "de".repeat(32)), name).as_deref(),
            Some("de".repeat(32).as_str())
        );
        assert!(expected_sha256("nope\n", name).is_none());
    }

    #[test]
    fn sha256_matches_hello_and_rejects_a_tampered_file() {
        assert_eq!(
            sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("asset.bin");
        fs::write(&path, b"hello").unwrap();
        verify_sha256_file(&path, &sha256_hex(b"hello")).unwrap();
        assert!(path.is_file());

        fs::write(&path, b"hello").unwrap();
        let mut tampered = fs::read(&path).unwrap();
        tampered[0] ^= 0xff;
        fs::write(&path, tampered).unwrap();
        let err = verify_sha256_file(&path, &sha256_hex(b"hello")).unwrap_err();
        assert!(matches!(err, UpdateError::Checksum));
        assert!(!path.exists());
    }

    #[test]
    fn release_json_selects_the_asset_and_the_sums() {
        let json = r#"{"tag_name":"v2026.12.11.03","html_url":"https://github.com/bstone108/iodd-drive-tool/releases/tag/v2026.12.11.03","assets":[{"name":"iodd-drive-tool-2026.12.11.03-linux-x64.tar.gz","browser_download_url":"https://example.com/a"},{"name":"SHA256SUMS","browser_download_url":"https://example.com/sums"}],"draft":false}"#;
        let release = parse_release_json(json).unwrap();
        assert_eq!(release.version, version("2026.12.11.03"));
        assert_eq!(
            release.asset(SUMS_FILE_NAME).unwrap().url,
            "https://example.com/sums"
        );
        assert_eq!(
            release
                .asset(&Target::LinuxX64.asset_name(release.version))
                .unwrap()
                .url,
            "https://example.com/a"
        );
        assert!(parse_release_json(
            r#"{"tag_name":"0.0.0-dev","html_url":"https://example.com","assets":[]}"#
        )
        .is_err());
    }

    #[test]
    fn user_agent_carries_the_running_version() {
        assert_eq!(user_agent("2026.12.11.03"), "iodd-drive-tool/2026.12.11.03");
        assert_eq!(user_agent("0.0.0-dev"), "iodd-drive-tool/0.0.0-dev");
    }
}
