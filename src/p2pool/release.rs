//! P2Pool's releases: the newest one for this platform, its
//! download checked against the SHA-256 published beside it, unpacked into
//! its own version folder, with the previous version kept to roll back to.
//! A release that also publishes a signed `SHA256SUMS` (a minisign
//! signature or P2Pool's keyless Sigstore bundle) is held to Pickaxe's own
//! rule (`crate::update::trust`): its signature must verify and its archive
//! match the signed checksum. The signed set must carry `release.json`
//! (store format, minimum Pickaxe). Every download goes through a `Feed`.
use super::feed::{Feed, FeedError, GitHub};
use crate::update::trust::{Trust, Unsigned};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The BCH P2Pool fork whose releases Pickaxe installs.
pub const REPOSITORY: &str = "CyberAshven/BitcoinCash-p2poolv2";
/// Every release, newest first: `releases/latest` skips pre-releases, and
/// P2Pool has published only pre-releases so far.
pub(crate) const RELEASES: &str =
    "https://api.github.com/repos/CyberAshven/BitcoinCash-p2poolv2/releases?per_page=30";
/// The largest archive Pickaxe downloads.
const ARCHIVE_LIMIT: usize = 256 << 20;

/// The node binary inside a release archive.
pub const BINARY: &str = if cfg!(windows) {
    "p2poolv2.exe"
} else {
    "p2poolv2"
};

/// This platform's archive among a release's assets, as P2Pool's release
/// workflow names them.
pub fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("p2poolv2_node-x86_64-pc-windows-msvc.zip"),
        ("linux", "x86_64") => Some("p2poolv2_node-x86_64-unknown-linux-gnu.tar.xz"),
        ("linux", "aarch64") => Some("p2poolv2_node-aarch64-unknown-linux-gnu.tar.xz"),
        ("macos", "aarch64") => Some("p2poolv2_node-aarch64-apple-darwin.tar.xz"),
        _ => None,
    }
}

fn platform_asset() -> Result<&'static str, String> {
    asset_name().ok_or_else(|| {
        format!(
            "P2Pool publishes no release for {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })
}

/// A release that has this platform's archive and its `.sha256`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub published_at: String,
    pub prerelease: bool,
    pub asset: String,
    pub asset_url: String,
    pub sha256_url: String,
    /// The SHA-256 GitHub itself records for the archive (its `digest`),
    /// a second source besides the published `.sha256` file.
    pub digest: Option<[u8; 32]>,
    /// The release's checksum file with the signature files found beside it
    /// (boxed: rarely there, and `Release` rides in enums).
    pub signed_sums: Option<Box<SignedSums>>,
}

/// A release's checksum file and what signs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedSums {
    pub sums_url: String,
    /// The minisign signature of the checksum file, when published.
    pub minisig_url: Option<String>,
    /// The keyless Sigstore bundle of the checksum file, when published.
    pub bundle_url: Option<String>,
    /// `release.json` (store format, minimum Pickaxe), when published.
    pub release_json_url: Option<String>,
}

impl Release {
    /// Whether this release can count as signed: it publishes a checksum
    /// file with a minisign signature and Pickaxe has a P2Pool key, or with
    /// a Sigstore bundle and Pickaxe has P2Pool's workflow policy.
    pub fn may_be_signed(&self) -> bool {
        use crate::update::trust::{P2POOL_SIGSTORE, P2POOL_TRUSTED_KEYS};
        self.signed_sums.as_deref().is_some_and(|signed| {
            (signed.minisig_url.is_some() && !P2POOL_TRUSTED_KEYS.is_empty())
                || (signed.bundle_url.is_some() && P2POOL_SIGSTORE.is_some())
        })
    }

    /// Its tag and, when GitHub gives the archive's digest, the build: a
    /// release rebuilt on the same tag then reads as a different one.
    pub fn label(&self) -> String {
        match self.digest {
            Some(digest) => labelled(&self.tag, &hex::encode(digest)),
            None => self.tag.clone(),
        }
    }

    /// How its download is checked, for status lines.
    pub fn signature_text(&self) -> &'static str {
        if self.may_be_signed() {
            "signed SHA256SUMS, verified before it installs"
        } else {
            "unsigned: checked against its published SHA-256 only"
        }
    }
}

/// The newest release in GitHub's release list with `asset` and its
/// `.sha256` beside it; drafts and releases without them are skipped.
pub fn newest(releases: &serde_json::Value, asset: &str) -> Option<Release> {
    let item = |release: &serde_json::Value, name: &str| {
        release["assets"]
            .as_array()?
            .iter()
            .find(|item| item["name"].as_str() == Some(name))
            .cloned()
    };
    let download = |release: &serde_json::Value, name: &str| {
        item(release, name)?["browser_download_url"]
            .as_str()
            .map(str::to_owned)
    };
    let digest = |release: &serde_json::Value| {
        let text = item(release, asset)?["digest"].as_str()?.to_owned();
        hex::decode(text.strip_prefix("sha256:")?)
            .ok()?
            .try_into()
            .ok()
    };
    releases
        .as_array()?
        .iter()
        .filter(|release| !release["draft"].as_bool().unwrap_or(false))
        .filter_map(|release| {
            let signed_sums = crate::update::trust::SUMS_NAMES.iter().find_map(|name| {
                let sums_url = download(release, name)?;
                let minisig_url = download(release, &crate::update::trust::signature_name(name));
                let bundle_url = download(release, &crate::update::trust::bundle_name(name));
                if minisig_url.is_none() && bundle_url.is_none() {
                    return None;
                }
                Some(Box::new(SignedSums {
                    sums_url,
                    minisig_url,
                    bundle_url,
                    release_json_url: download(release, "release.json"),
                }))
            });
            Some(Release {
                tag: release["tag_name"].as_str()?.to_owned(),
                published_at: release["published_at"].as_str().unwrap_or("").to_owned(),
                prerelease: release["prerelease"].as_bool().unwrap_or(false),
                asset: asset.to_owned(),
                asset_url: download(release, asset)?,
                sha256_url: download(release, &format!("{asset}.sha256"))?,
                digest: digest(release),
                signed_sums,
            })
        })
        .max_by(|a, b| a.published_at.cmp(&b.published_at))
}

/// The installed P2Pool, as `installed.json` records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub tag: String,
    pub binary: PathBuf,
    /// The archive's SHA-256, as published and checked.
    pub sha256: String,
    pub installed_at: u64,
    /// Its checksum file carried a trusted signature (written only when
    /// true, so older Pickaxe versions still read the record).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub signed: bool,
    /// The store format its signed `release.json` named, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_format: Option<u32>,
    /// The version before it, kept to roll back to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Box<Installed>>,
}

impl Installed {
    /// Its tag and build, as `Release::label` names a release.
    pub fn label(&self) -> String {
        labelled(&self.tag, &self.sha256)
    }

    /// Whether `release` is this very build: the same tag, and the same
    /// archive when GitHub gives its digest. P2Pool's releases are rebuilt
    /// on the same tag (`v0.0.1-alpha`), so the tag alone cannot tell.
    fn is(&self, release: &Release) -> bool {
        self.tag == release.tag
            && release
                .digest
                .is_none_or(|digest| self.sha256.eq_ignore_ascii_case(&hex::encode(digest)))
    }

    /// This build with `current` to roll back to. The same build again keeps the
    /// one it had; another one (a new tag, or this tag rebuilt) becomes it.
    pub(super) fn after(self, current: Installed) -> Self {
        let previous = if current.sha256.eq_ignore_ascii_case(&self.sha256) {
            current.previous
        } else {
            Some(Box::new(Installed {
                previous: None,
                ..current
            }))
        };
        Self { previous, ..self }
    }

    /// The version to go back to, with this one to return to.
    pub(super) fn the_one_before(mut self) -> Result<Self, String> {
        let previous = self
            .previous
            .take()
            .ok_or("there is no earlier P2Pool version to go back to")?;
        if !previous.binary.is_file() {
            return Err(format!("{} is gone", previous.binary.display()));
        }
        Ok(Self {
            previous: Some(Box::new(self)),
            ..*previous
        })
    }

    /// Whether `release` is the build that somebody, or the update worker, went
    /// back from: the other one of the two, installed later. It is not put in
    /// again by itself. The one from before an update is, when it is the newest
    /// again because its successor was withdrawn.
    pub fn went_back_from(&self, release: &Release) -> bool {
        let previous = self.previous.as_ref();
        previous.is_some_and(|previous| {
            previous.installed_at >= self.installed_at && previous.is(release)
        })
    }
}

/// `tag build 1a2b3c4d`: the first 8 hex digits of the archive's SHA-256.
fn labelled(tag: &str, sha256: &str) -> String {
    match sha256.get(..8) {
        Some(build) => format!("{tag} build {build}"),
        None => tag.to_owned(),
    }
}

fn record_path(home: &Path) -> PathBuf {
    home.join("installed.json")
}

/// The installed version, if any.
pub fn installed(home: &Path) -> Result<Option<Installed>, String> {
    match std::fs::read_to_string(record_path(home)) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| format!("{}: {error}", record_path(home).display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", record_path(home).display())),
    }
}

/// What the release list says about the installed version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    UpToDate(String),
    /// A release other than the installed one is the newest (or none is
    /// installed).
    Available {
        current: Option<String>,
        release: Release,
    },
}

/// Compares the newest release with the installed version: a new tag, or
/// the same tag rebuilt, is available.
pub fn compare(installed: Option<&Installed>, newest: Release) -> Check {
    match installed {
        Some(current) if current.is(&newest) => Check::UpToDate(current.tag.clone()),
        current => Check::Available {
            current: current.map(|current| current.tag.clone()),
            release: newest,
        },
    }
}

/// Reads P2Pool's release list from GitHub and compares it with the
/// installed version.
pub fn check(home: &Path) -> Result<Check, String> {
    check_with(home, &GitHub).map_err(String::from)
}

/// `check` through `feed`.
pub fn check_with(home: &Path, feed: &dyn Feed) -> Result<Check, FeedError> {
    let asset = platform_asset().map_err(FeedError::Failed)?;
    let list = feed.get(RELEASES, "application/vnd.github+json", 4 << 20)?;
    let list: serde_json::Value = serde_json::from_slice(&list)
        .map_err(|error| FeedError::Failed(format!("P2Pool's release list: {error}")))?;
    let mut newest = newest(&list, asset).ok_or_else(|| {
        FeedError::Failed(format!(
            "no release of {REPOSITORY} has {asset} and its .sha256"
        ))
    })?;
    let installed = installed(home).map_err(FeedError::Failed)?;
    // Without GitHub's digest, the published .sha256 tells whether the
    // installed tag was rebuilt.
    if newest.digest.is_none()
        && installed
            .as_ref()
            .is_some_and(|current| current.tag == newest.tag)
    {
        let published = feed.get(&newest.sha256_url, "*/*", 64 << 10)?;
        newest.digest = Some(
            parse_sha256(&String::from_utf8_lossy(&published), &newest.asset)
                .map_err(FeedError::Failed)?,
        );
    }
    Ok(compare(installed.as_ref(), newest))
}

/// What `verify_with` established about a release before it installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub trust: Trust,
    /// The archive's SHA-256: the published `.sha256`, which equals the
    /// signed checksum when the release is signed.
    pub sha256: [u8; 32],
    /// The signed `release.json`, when the signed set had one.
    pub info: Option<ReleaseInfo>,
}

/// What a release's `release.json` says; unknown keys are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseInfo {
    pub tag: String,
    pub store_format: u32,
    #[serde(default)]
    pub min_pickaxe: Option<String>,
}

/// Downloads `release` from GitHub, checks it (see `verify_with`) and
/// installs it.
pub fn install(home: &Path, release: &Release) -> Result<Installed, String> {
    let verified = verify_with(release, &GitHub)?;
    install_verified(home, release, &verified, &GitHub)
}

/// Checks `release` without installing it: its published SHA-256 against
/// the one GitHub records (when the release list gives it) and, when the
/// release can count as signed, its signature over the checksum file, the
/// archive's entry in it, and `release.json`. A signature that is present
/// but does not verify is an error, so such a release never installs.
pub fn verify_with(release: &Release, feed: &dyn Feed) -> Result<Verified, String> {
    use crate::update::trust;
    let published = feed.get(&release.sha256_url, "*/*", 64 << 10)?;
    let expected = parse_sha256(&String::from_utf8_lossy(&published), &release.asset)?;
    if release.digest.is_some_and(|digest| digest != expected) {
        return Err(format!(
            "{}: its .sha256 file and GitHub's own digest disagree; nothing was installed",
            release.asset
        ));
    }
    let signed = match release.signed_sums.as_deref() {
        Some(signed) if release.may_be_signed() => signed,
        Some(_) => {
            return Ok(Verified {
                trust: Trust::Unsigned(Unsigned::NoKey),
                sha256: expected,
                info: None,
            })
        }
        None => {
            return Ok(Verified {
                trust: Trust::Unsigned(Unsigned::NoSignature),
                sha256: expected,
                info: None,
            })
        }
    };
    let sums = feed.get(&signed.sums_url, "*/*", 64 << 10)?;
    let minisig = signed
        .minisig_url
        .as_deref()
        .map(|url| feed.get(url, "*/*", 4 << 10))
        .transpose()?;
    let bundle = signed
        .bundle_url
        .as_deref()
        .map(|url| feed.get(url, "*/*", 256 << 10))
        .transpose()?;
    let minisig = minisig.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    let bundle = bundle.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    let trust = trust::verify_release(
        &sums,
        minisig.as_deref(),
        bundle.as_deref(),
        &release.tag,
        trust::P2POOL_TRUSTED_KEYS,
        trust::P2POOL_SIGSTORE.as_ref(),
    );
    judge(release, &sums, trust, expected, feed)
}

/// What `trust` (the verdict on the checksum file `sums`) means for
/// `release`, whose published SHA-256 is `expected`: signed, its entry in
/// the signed sums must be `expected` and the signed set must carry this
/// release's `release.json` (P2Pool publishes one with every signed set, so
/// a set without it is refused rather than installed with an unknown store
/// format); no key to check with counts as unsigned; any other verdict is
/// an error.
fn judge(
    release: &Release,
    sums: &[u8],
    trust: Trust,
    expected: [u8; 32],
    feed: &dyn Feed,
) -> Result<Verified, String> {
    match trust {
        Trust::Signed { .. } | Trust::SignedSigstore { .. } => {
            let text = std::str::from_utf8(sums)
                .map_err(|_| "SHA256SUMS is not text; nothing was installed".to_owned())?;
            let entry = crate::update::trust::sums_entry(text, &release.asset)
                .map_err(|error| format!("{error}; nothing was installed"))?;
            if entry != expected {
                return Err(format!(
                    "{}: its .sha256 file and the signed SHA256SUMS disagree; nothing was installed",
                    release.asset
                ));
            }
            let info = signed_info(release, text, feed)?.ok_or_else(|| {
                "the signed SHA256SUMS lists no release.json; nothing was installed".to_owned()
            })?;
            Ok(Verified {
                trust,
                sha256: expected,
                info: Some(info),
            })
        }
        Trust::Unsigned(Unsigned::NoKey) => Ok(Verified {
            trust,
            sha256: expected,
            info: None,
        }),
        Trust::Unsigned(why) => Err(format!(
            "{}: {}; nothing was installed",
            release.asset,
            why.why()
        )),
    }
}

/// The `release.json` of a release whose checksum file (`sums`) is signed:
/// `None` when the signed set does not list it. Listed, it must be the very
/// file the signature covers and name this release's tag.
fn signed_info(
    release: &Release,
    sums: &str,
    feed: &dyn Feed,
) -> Result<Option<ReleaseInfo>, String> {
    const NAME: &str = "release.json";
    let listed = match crate::update::trust::sums_entry(sums, NAME) {
        Ok(listed) => listed,
        Err(error) if error.contains(&format!("names no {NAME}")) => return Ok(None),
        Err(error) => return Err(format!("{error}; nothing was installed")),
    };
    let url = release
        .signed_sums
        .as_deref()
        .and_then(|signed| signed.release_json_url.as_deref())
        .ok_or_else(|| {
            format!(
                "the signed checksums list {NAME} but the release has none; nothing was installed"
            )
        })?;
    let bytes = feed.get(url, "*/*", 64 << 10)?;
    if sha256(&bytes) != listed {
        return Err(format!(
            "{NAME} is not the file the signed SHA256SUMS lists; nothing was installed"
        ));
    }
    let info: ReleaseInfo = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{NAME}: {error}; nothing was installed"))?;
    if info.tag != release.tag {
        return Err(format!(
            "{NAME} is for {}, not {}: the signed set does not belong to this release; \
             nothing was installed",
            info.tag, release.tag
        ));
    }
    Ok(Some(info))
}

/// Downloads `release`'s archive, installs it if it is the file `verified`
/// vouches for, and records whether it is signed and its store format.
pub fn install_verified(
    home: &Path,
    release: &Release,
    verified: &Verified,
    feed: &dyn Feed,
) -> Result<Installed, String> {
    record(home, fetch(home, release, verified, feed)?)
}

/// The first half of `install_verified`: the release lies unpacked beside the
/// others, and installed.json does not name it yet.
pub(super) fn fetch(
    home: &Path,
    release: &Release,
    verified: &Verified,
    feed: &dyn Feed,
) -> Result<Installed, String> {
    let archive = feed.get(
        &release.asset_url,
        "application/octet-stream",
        ARCHIVE_LIMIT,
    )?;
    let unpacked = unpack(
        home,
        &release.tag,
        &release.asset,
        &archive,
        verified.sha256,
    )?;
    Ok(Installed {
        signed: verified.trust.is_signed(),
        store_format: verified.info.as_ref().map(|info| info.store_format),
        ..unpacked
    })
}

/// The SHA-256 a `.sha256` file publishes: `HEX`, `HEX  NAME` or
/// `HEX *NAME`; a line that names a file must name `asset`.
pub(crate) fn parse_sha256(text: &str, asset: &str) -> Result<[u8; 32], String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hex_text) = parts.next() else {
            continue;
        };
        if let Some(name) = parts.next() {
            let name = name.trim_start_matches('*');
            let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
            if name != asset {
                continue;
            }
        }
        let bytes = hex::decode(hex_text).map_err(|_| format!("bad SHA-256 {hex_text}"))?;
        return bytes
            .try_into()
            .map_err(|_| format!("bad SHA-256 {hex_text}"));
    }
    Err(format!("the .sha256 file names no checksum for {asset}"))
}

/// Installs a downloaded archive whose SHA-256 must be `expected` and records
/// it, keeping the version before it.
pub fn install_archive(
    home: &Path,
    tag: &str,
    asset: &str,
    archive: &[u8],
    expected: [u8; 32],
) -> Result<Installed, String> {
    record(home, unpack(home, tag, asset, archive, expected)?)
}

/// Unpacks a downloaded archive whose SHA-256 must be `expected` into
/// `versions/<tag>-<first 12 hex of its SHA-256>` and finds the node binary. A
/// tag rebuilt gets a folder of its own, so the build before it stays to roll
/// back to.
fn unpack(
    home: &Path,
    tag: &str,
    asset: &str,
    archive: &[u8],
    expected: [u8; 32],
) -> Result<Installed, String> {
    let actual = sha256(archive);
    if actual != expected {
        return Err(format!(
            "{asset}: the download's SHA-256 is {}, not the published {}; nothing was installed",
            hex::encode(actual),
            hex::encode(expected)
        ));
    }
    let versions = home.join("versions");
    let sha256 = hex::encode(expected);
    let folder = safe_name(&format!("{tag}-{}", &sha256[..12]));
    let staging = versions.join(format!(".{folder}.partial"));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|error| format!("{}: {error}", staging.display()))?;
    let archive_path = staging.join(safe_name(asset));
    std::fs::write(&archive_path, archive)
        .map_err(|error| format!("{}: {error}", archive_path.display()))?;
    let unpacked = extract(&archive_path, &staging);
    let _ = std::fs::remove_file(&archive_path);
    unpacked?;
    let found = find_binary(&staging, 3)
        .ok_or_else(|| format!("{asset} has no {BINARY}; nothing was installed"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&found, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("{}: {error}", found.display()))?;
    }
    let destination = versions.join(&folder);
    if destination.exists() {
        std::fs::remove_dir_all(&destination)
            .map_err(|error| format!("{}: {error}", destination.display()))?;
    }
    std::fs::rename(&staging, &destination)
        .map_err(|error| format!("{}: {error}", destination.display()))?;
    Ok(Installed {
        tag: tag.to_owned(),
        binary: destination.join(found.strip_prefix(&staging).unwrap_or(&found)),
        sha256,
        installed_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
        signed: false,
        store_format: None,
        previous: None,
    })
}

/// Names `new` in installed.json, with the version before it to roll back to.
fn record(home: &Path, new: Installed) -> Result<Installed, String> {
    let record = match installed(home)? {
        Some(current) => new.after(current),
        None => new,
    };
    save(home, &record)?;
    Ok(record)
}

pub(super) fn save(home: &Path, record: &Installed) -> Result<(), String> {
    let text = serde_json::to_string_pretty(record).map_err(|error| error.to_string())?;
    let path = record_path(home);
    super::store::step(&path)?;
    super::write_atomically(&path, text.as_bytes())
}

/// Goes back to the version before the installed one; the installed one
/// becomes the version to go back to.
pub fn rollback(home: &Path) -> Result<Installed, String> {
    let previous = installed(home)?
        .ok_or("P2Pool is not installed")?
        .the_one_before()?;
    save(home, &previous)?;
    Ok(previous)
}

/// The SHA-256 of `bytes`.
pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(bytes));
    out
}

/// A tag or file name safe as one path component.
fn safe_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    match safe.trim_matches('.') {
        "" => "_".into(),
        trimmed => trimmed.to_owned(),
    }
}

/// Unpacks `archive` (zip or tar.xz) into `into` with the system's `tar`,
/// which Windows 10 and later, Linux and macOS have; it refuses members
/// outside the folder.
fn extract(archive: &Path, into: &Path) -> Result<(), String> {
    let output = crate::child_process::command("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .output()
        .map_err(|error| format!("unpack with tar: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "unpack {}: {}",
            archive.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// The node binary in `dir` or a folder below it, at most `depth` deep.
fn find_binary(dir: &Path, depth: usize) -> Option<PathBuf> {
    let entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
    entries
        .iter()
        .find(|entry| entry.file_name() == BINARY && entry.path().is_file())
        .map(|entry| entry.path())
        .or_else(|| {
            (depth > 0)
                .then(|| {
                    entries
                        .iter()
                        .filter(|entry| entry.path().is_dir())
                        .find_map(|entry| find_binary(&entry.path(), depth - 1))
                })
                .flatten()
        })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// False where P2Pool publishes no archive for this platform (Windows
    /// ARM64, macOS x86_64). Tests that check for, download or install a
    /// release return early there: the code they test cannot run.
    pub(crate) fn p2pool_ships_here() -> bool {
        asset_name().is_some()
    }

    fn asset(name: &str) -> serde_json::Value {
        json!({ "name": name, "browser_download_url": format!("https://example.test/{name}") })
    }

    #[test]
    fn the_newest_release_with_this_platforms_archive_and_checksum_wins() {
        let zip = "p2poolv2_node-x86_64-pc-windows-msvc.zip";
        let list = json!([
            { "tag_name": "v0.0.3", "draft": true, "published_at": "2026-12-01T00:00:00Z",
              "assets": [asset(zip), asset(&format!("{zip}.sha256"))] },
            { "tag_name": "v0.0.2", "prerelease": true, "published_at": "2026-11-01T00:00:00Z",
              "assets": [asset(zip)] },
            { "tag_name": "v0.0.1-alpha", "prerelease": true, "published_at": "2026-10-18T00:00:00Z",
              "assets": [
                  { "name": zip, "browser_download_url": format!("https://example.test/{zip}"),
                    "digest": format!("sha256:{}", "cd".repeat(32)) },
                  asset(&format!("{zip}.sha256")),
                  asset("other.tar.xz")
              ] },
            { "tag_name": "v0.0.0", "published_at": "2026-01-01T00:00:00Z",
              "assets": [asset(zip), asset(&format!("{zip}.sha256"))] }
        ]);
        let release = newest(&list, zip).unwrap();
        assert_eq!(release.tag, "v0.0.1-alpha");
        assert!(release.prerelease);
        assert_eq!(release.asset_url, format!("https://example.test/{zip}"));
        assert_eq!(
            release.sha256_url,
            format!("https://example.test/{zip}.sha256")
        );
        assert_eq!(release.digest, Some([0xcd; 32]));
        // No signed checksum file published: it installs as unsigned.
        assert_eq!(release.signed_sums, None);
        assert!(!release.may_be_signed());
        assert!(newest(&list, "p2poolv2_node-riscv64.tar.xz").is_none());
        let current = Installed {
            tag: "v0.0.1-alpha".into(),
            binary: "x".into(),
            sha256: "CD".repeat(32),
            installed_at: 0,
            signed: false,
            store_format: None,
            previous: None,
        };
        assert_eq!(
            compare(Some(&current), release.clone()),
            Check::UpToDate("v0.0.1-alpha".into())
        );
        assert_eq!(release.label(), "v0.0.1-alpha build cdcdcdcd");
        assert_eq!(current.label(), "v0.0.1-alpha build CDCDCDCD");
        // The same tag rebuilt: GitHub's digest differs from the installed
        // archive's, so it is available.
        let rebuilt = Installed {
            sha256: "cd".repeat(31) + "ce",
            ..current.clone()
        };
        assert!(matches!(
            compare(Some(&rebuilt), release.clone()),
            Check::Available { current: Some(ref tag), .. } if tag == "v0.0.1-alpha"
        ));
        // With no digest to compare, the tag decides (check() reads the
        // .sha256 file first).
        let undigested = Release {
            digest: None,
            ..release.clone()
        };
        assert_eq!(undigested.label(), "v0.0.1-alpha");
        assert_eq!(
            compare(Some(&rebuilt), undigested),
            Check::UpToDate("v0.0.1-alpha".into())
        );
        // Another tag is available whatever its digest.
        let older = Installed {
            tag: "v0.0.0".into(),
            ..current
        };
        assert!(matches!(
            compare(Some(&older), release.clone()),
            Check::Available { current: Some(ref tag), .. } if tag == "v0.0.0"
        ));
        assert!(matches!(
            compare(None, release),
            Check::Available { current: None, .. }
        ));
    }

    #[test]
    fn a_minisign_signature_counts_only_with_a_key_in_the_build() {
        let zip = "p2poolv2_node-x86_64-pc-windows-msvc.zip";
        let list = json!([{ "tag_name": "v0.0.3", "published_at": "2026-12-01T00:00:00Z",
            "assets": [asset(zip), asset(&format!("{zip}.sha256")),
                       asset("SHA256SUMS"), asset("SHA256SUMS.minisig")] }]);
        let release = newest(&list, zip).unwrap();
        assert_eq!(
            release.signed_sums.as_deref(),
            Some(&SignedSums {
                sums_url: "https://example.test/SHA256SUMS".into(),
                minisig_url: Some("https://example.test/SHA256SUMS.minisig".into()),
                bundle_url: None,
                release_json_url: None,
            })
        );
        // No P2Pool minisign key in this build: this one is not signed.
        assert!(!release.may_be_signed());
    }

    #[test]
    fn newest_finds_the_sigstore_bundle_and_release_json_beside_sha256sums() {
        let zip = "p2poolv2_node-x86_64-pc-windows-msvc.zip";
        let list = json!([{ "tag_name": "v0.0.3", "published_at": "2026-12-01T00:00:00Z",
            "assets": [asset(zip), asset(&format!("{zip}.sha256")),
                       asset("SHA256SUMS.txt"), asset("SHA256SUMS.txt.sigstore.json"),
                       asset("release.json")] }]);
        let release = newest(&list, zip).unwrap();
        let signed = release.signed_sums.as_deref().unwrap();
        assert_eq!(signed.sums_url, "https://example.test/SHA256SUMS.txt");
        assert_eq!(
            signed.bundle_url,
            Some("https://example.test/SHA256SUMS.txt.sigstore.json".into())
        );
        assert_eq!(signed.minisig_url, None);
        assert_eq!(
            signed.release_json_url,
            Some("https://example.test/release.json".into())
        );
        assert!(release.may_be_signed());
    }

    #[test]
    fn a_sums_file_with_no_signature_beside_it_is_not_signed() {
        let zip = "p2poolv2_node-x86_64-pc-windows-msvc.zip";
        let list = json!([{ "tag_name": "v0.0.3", "published_at": "2026-12-01T00:00:00Z",
            "assets": [asset(zip), asset(&format!("{zip}.sha256")),
                       asset("SHA256SUMS.txt"), asset("release.json")] }]);
        let release = newest(&list, zip).unwrap();
        assert_eq!(release.signed_sums, None);
        assert!(!release.may_be_signed());
    }

    #[test]
    fn a_sha256_file_names_this_archive_or_only_a_checksum() {
        let sum = "ab".repeat(32);
        assert_eq!(parse_sha256(&sum, "a.zip").unwrap(), [0xab; 32]);
        assert_eq!(
            parse_sha256(&format!("{} *dist/a.zip\n", sum), "a.zip").unwrap(),
            [0xab; 32]
        );
        assert!(parse_sha256(&format!("{sum}  b.zip"), "a.zip")
            .unwrap_err()
            .contains("no checksum for a.zip"));
        assert!(parse_sha256("xyz", "a.zip").is_err());
        assert_eq!(safe_name("../v1/../2"), "_v1_.._2");
        assert_eq!(safe_name(".."), "_");
    }

    /// An archive of this platform's kind holding `files` under `top/`.
    pub(crate) fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let dir = super::super::test_dir("archive");
        let top = dir.join("p2poolv2_node");
        std::fs::create_dir_all(&top).unwrap();
        for (name, bytes) in files {
            std::fs::write(top.join(name), bytes).unwrap();
        }
        let name = asset_name().unwrap_or("p2poolv2_node.tar.xz");
        let out = dir.join(name);
        let mut tar = crate::child_process::command("tar");
        if name.ends_with(".zip") {
            tar.arg("-a").arg("-c").arg("-f");
        } else {
            tar.arg("-c").arg("-J").arg("-f");
        }
        let status = tar
            .arg(&out)
            .arg("-C")
            .arg(&dir)
            .arg("p2poolv2_node")
            .status()
            .unwrap();
        assert!(status.success());
        let bytes = std::fs::read(&out).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        bytes
    }

    #[test]
    fn a_verified_archive_installs_and_rolls_back_and_a_wrong_one_installs_nothing() {
        let home = super::super::test_dir("install");
        let asset = asset_name().unwrap_or("p2poolv2_node.tar.xz");
        let first = archive(&[(BINARY, b"node one"), ("README.md", b"hi")]);
        let sum = sha256(&first);
        // A download that is not the published file installs nothing.
        let error = install_archive(&home, "v1", asset, b"swapped", sum).unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
        assert_eq!(installed(&home).unwrap(), None);
        let one = install_archive(&home, "v1", asset, &first, sum).unwrap();
        assert_eq!(std::fs::read(&one.binary).unwrap(), b"node one");
        let folder = format!("v1-{}", &hex::encode(sum)[..12]);
        assert!(one.binary.starts_with(home.join("versions").join(folder)));
        assert_eq!(one.previous, None);
        let second = archive(&[(BINARY, b"node two")]);
        let two = install_archive(&home, "v2", asset, &second, sha256(&second)).unwrap();
        assert_eq!(std::fs::read(&two.binary).unwrap(), b"node two");
        assert_eq!(two.previous.as_ref().unwrap().tag, "v1");
        assert_eq!(installed(&home).unwrap().unwrap(), two);
        // Back to v1; v2 is now the one to go back to.
        let back = rollback(&home).unwrap();
        assert_eq!(back.tag, "v1");
        assert_eq!(back.previous.as_ref().unwrap().tag, "v2");
        assert_eq!(
            std::fs::read(&installed(&home).unwrap().unwrap().binary).unwrap(),
            b"node one"
        );
        // An archive without the binary installs nothing either.
        let empty = archive(&[("README.md", b"no node")]);
        let error = install_archive(&home, "v3", asset, &empty, sha256(&empty)).unwrap_err();
        assert!(error.contains(BINARY), "{error}");
        assert_eq!(installed(&home).unwrap().unwrap().tag, "v1");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_tag_rebuilt_installs_beside_the_build_before_it() {
        let home = super::super::test_dir("rebuilt");
        let asset = asset_name().unwrap_or("p2poolv2_node.tar.xz");
        let first = archive(&[(BINARY, b"alpha build one")]);
        let one = install_archive(&home, "v0.0.1-alpha", asset, &first, sha256(&first)).unwrap();
        // The same build again keeps what there was to roll back to.
        let again = install_archive(&home, "v0.0.1-alpha", asset, &first, sha256(&first)).unwrap();
        assert_eq!(again.previous, None);
        assert_eq!(again.binary, one.binary);
        // The tag rebuilt: its own folder, and the first build kept.
        let second = archive(&[(BINARY, b"alpha build two")]);
        let two = install_archive(&home, "v0.0.1-alpha", asset, &second, sha256(&second)).unwrap();
        assert_ne!(two.binary, one.binary);
        assert_eq!(std::fs::read(&two.binary).unwrap(), b"alpha build two");
        assert_eq!(two.previous.as_deref().unwrap().binary, one.binary);
        assert_eq!(std::fs::read(&one.binary).unwrap(), b"alpha build one");
        // Reinstalling it keeps the first build to go back to.
        let three =
            install_archive(&home, "v0.0.1-alpha", asset, &second, sha256(&second)).unwrap();
        assert_eq!(three.previous.as_deref().unwrap().binary, one.binary);
        let back = rollback(&home).unwrap();
        assert_eq!(std::fs::read(&back.binary).unwrap(), b"alpha build one");
        std::fs::remove_dir_all(home).unwrap();
    }

    use super::super::feed::tests::FakeFeed;
    use super::super::feed::FeedError;

    const SUMS_URL: &str = "https://example.test/SHA256SUMS.txt";
    const BUNDLE_URL: &str = "https://example.test/SHA256SUMS.txt.sigstore.json";
    const RELEASE_JSON_URL: &str = "https://example.test/release.json";

    pub(crate) fn feed_release(digest: Option<[u8; 32]>, signed: bool) -> Release {
        let name = asset_name().unwrap_or("p2poolv2_node.tar.xz");
        Release {
            tag: "v0.0.2".into(),
            published_at: String::new(),
            prerelease: true,
            asset: name.into(),
            asset_url: format!("https://example.test/{name}"),
            sha256_url: format!("https://example.test/{name}.sha256"),
            digest,
            signed_sums: signed.then(|| {
                Box::new(SignedSums {
                    sums_url: SUMS_URL.into(),
                    minisig_url: None,
                    bundle_url: Some(BUNDLE_URL.into()),
                    release_json_url: Some(RELEASE_JSON_URL.into()),
                })
            }),
        }
    }

    /// P2Pool's release v0.0.1-alpha as its signing workflow
    /// (release-sign.yml) published it: the checksum file, its keyless
    /// Sigstore bundle and release.json, byte for byte.
    pub(crate) const REAL_TAG: &str = "v0.0.1-alpha";
    pub(crate) const REAL_SUMS: &[u8] = include_bytes!("testdata/v0.0.1-alpha-SHA256SUMS.txt");
    pub(crate) const REAL_BUNDLE: &[u8] =
        include_bytes!("testdata/v0.0.1-alpha-SHA256SUMS.txt.sigstore.json");
    pub(crate) const REAL_RELEASE_JSON: &[u8] =
        include_bytes!("testdata/v0.0.1-alpha-release.json");
    /// An archive the real checksum file lists.
    const REAL_ASSET: &str = "p2poolv2_node-x86_64-unknown-linux-gnu.tar.xz";

    /// The real release with its archive `asset`, at example URLs.
    fn real_release(asset: &str) -> Release {
        Release {
            tag: REAL_TAG.into(),
            asset: asset.into(),
            asset_url: format!("https://example.test/{asset}"),
            sha256_url: format!("https://example.test/{asset}.sha256"),
            ..feed_release(None, true)
        }
    }

    /// A feed with the real signed set (the checksum file as `sums`) and
    /// the archive's `.sha256` taken from its line in the real sums.
    fn real_feed(release: &Release, sums: &[u8]) -> FakeFeed {
        let entry = crate::update::trust::sums_entry(
            std::str::from_utf8(REAL_SUMS).unwrap(),
            &release.asset,
        )
        .unwrap();
        FakeFeed::new()
            .with(
                &release.sha256_url,
                format!("{}  {}\n", hex::encode(entry), release.asset),
            )
            .with(SUMS_URL, sums)
            .with(BUNDLE_URL, REAL_BUNDLE)
            .with(RELEASE_JSON_URL, REAL_RELEASE_JSON)
    }

    // What: the real signed P2Pool release set verifies under P2Pool's
    // pinned Sigstore policy, offline, and its release.json reads.
    // Why: a fixture cannot fake a Sigstore bundle; this is the release
    // every Pickaxe installs by itself.
    // Look here if: P2POOL_SIGSTORE, the bundle check or release.json
    // reading changes.
    #[test]
    fn the_real_p2pool_release_set_verifies_and_reads_release_json() {
        let release = real_release(REAL_ASSET);
        let feed = real_feed(&release, REAL_SUMS);
        let verified = verify_with(&release, &feed).unwrap();
        assert_eq!(
            verified.trust,
            Trust::SignedSigstore {
                identity: "https://github.com/CyberAshven/BitcoinCash-p2poolv2/.github/workflows/release-sign.yml@refs/heads/main".into()
            }
        );
        let info = verified.info.unwrap();
        assert_eq!(info.tag, REAL_TAG);
        let json: serde_json::Value = serde_json::from_slice(REAL_RELEASE_JSON).unwrap();
        assert_eq!(
            u64::from(info.store_format),
            json["store_format"].as_u64().unwrap()
        );
        assert_eq!(info.min_pickaxe, None);
    }

    // What: one changed hex digit in another archive's line of the real
    // checksum file breaks the signature, and nothing installs.
    // Look here if: a tampered checksum file verifies.
    #[test]
    fn a_changed_byte_in_the_real_sums_file_is_refused() {
        let release = real_release(REAL_ASSET);
        let mut sums = REAL_SUMS.to_vec();
        assert!(!std::str::from_utf8(&sums)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .ends_with(REAL_ASSET));
        sums[0] = if sums[0] == b'0' { b'1' } else { b'0' };
        let feed = real_feed(&release, &sums);
        let error = verify_with(&release, &feed).unwrap_err();
        assert!(error.contains(Unsigned::BadSignature.why()), "{error}");
        assert!(error.contains("nothing was installed"), "{error}");
    }

    #[test]
    fn an_unsigned_release_verifies_on_its_published_sha256_and_reads_no_release_json() {
        let release = feed_release(Some([0xab; 32]), false);
        let feed = FakeFeed::new()
            .with(
                &release.sha256_url,
                format!("{}  {}\n", "ab".repeat(32), release.asset),
            )
            .with(RELEASE_JSON_URL, r#"{"tag":"v0.0.2","store_format":14}"#);
        let verified = verify_with(&release, &feed).unwrap();
        assert_eq!(verified.trust, Trust::Unsigned(Unsigned::NoSignature));
        assert_eq!(verified.sha256, [0xab; 32]);
        assert_eq!(verified.info, None);
        assert_eq!(feed.requests(), vec![release.sha256_url.clone()]);
    }

    #[test]
    fn a_bundle_that_is_not_json_stops_the_install() {
        let release = feed_release(None, true);
        let feed = FakeFeed::new()
            .with(&release.sha256_url, "ab".repeat(32))
            .with(
                SUMS_URL,
                format!("{}  {}\n", "ab".repeat(32), release.asset),
            )
            .with(BUNDLE_URL, "this is not a bundle");
        let error = verify_with(&release, &feed).unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
    }

    #[test]
    fn the_signed_verdict_must_match_the_published_sha256_and_the_signed_entry() {
        let release = feed_release(None, true);
        let sums = |hash: &str| format!("{hash}  {}\n", release.asset);
        let signed = || Trust::SignedSigstore {
            identity: "workflow".into(),
        };
        let judged = |trust: Trust, sums: String| {
            judge(
                &release,
                sums.as_bytes(),
                trust,
                [0xab; 32],
                &FakeFeed::new(),
            )
        };
        let json = r#"{"tag":"v0.0.2","store_format":14}"#;
        let listed = |sums: String| {
            format!(
                "{sums}{}  release.json\n",
                hex::encode(sha256(json.as_bytes()))
            )
        };
        let verified = judge(
            &release,
            listed(sums(&"ab".repeat(32))).as_bytes(),
            signed(),
            [0xab; 32],
            &FakeFeed::new().with(RELEASE_JSON_URL, json),
        )
        .unwrap();
        assert_eq!(verified.sha256, [0xab; 32]);
        assert_eq!(verified.trust, signed());
        assert_eq!(verified.info.unwrap().store_format, 14);
        // A signed set without release.json.
        let error = judged(signed(), sums(&"ab".repeat(32))).unwrap_err();
        assert!(error.contains("lists no release.json"), "{error}");
        // One byte off in the signed entry.
        let error = judged(signed(), sums(&format!("{}ac", "ab".repeat(31)))).unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
        // The archive is not in the signed sums.
        let error = judged(signed(), format!("{}  other.zip\n", "ab".repeat(32))).unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
        // Sums that are not text.
        let error = judge(
            &release,
            &[0xff, 0xfe],
            signed(),
            [0xab; 32],
            &FakeFeed::new(),
        )
        .unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
        // A bad signature installs nothing; no key to check with is unsigned.
        let error = judged(
            Trust::Unsigned(Unsigned::BadSignature),
            sums(&"ab".repeat(32)),
        )
        .unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
        let verified = judged(Trust::Unsigned(Unsigned::NoKey), sums(&"00".repeat(32))).unwrap();
        assert_eq!(verified.trust, Trust::Unsigned(Unsigned::NoKey));
        assert_eq!(verified.info, None);
    }

    #[test]
    fn the_signed_verdict_reads_release_json_through_the_feed() {
        let release = feed_release(None, true);
        let json = r#"{"tag":"v0.0.2","store_format":14}"#;
        let sums = format!(
            "{}  {}\n{}  release.json\n",
            "ab".repeat(32),
            release.asset,
            hex::encode(sha256(json.as_bytes()))
        );
        let feed = FakeFeed::new().with(RELEASE_JSON_URL, json);
        let trust = Trust::SignedSigstore {
            identity: "workflow".into(),
        };
        let verified = judge(&release, sums.as_bytes(), trust, [0xab; 32], &feed).unwrap();
        assert_eq!(verified.info.unwrap().store_format, 14);
    }

    #[test]
    fn sums_without_a_signature_beside_them_are_unsigned_and_never_fetched() {
        let mut release = feed_release(None, true);
        release.signed_sums.as_mut().unwrap().bundle_url = None;
        assert!(!release.may_be_signed());
        let feed = FakeFeed::new().with(&release.sha256_url, "ab".repeat(32));
        let verified = verify_with(&release, &feed).unwrap();
        assert_eq!(verified.trust, Trust::Unsigned(Unsigned::NoKey));
        assert_eq!(verified.sha256, [0xab; 32]);
        assert_eq!(feed.requests(), vec![release.sha256_url.clone()]);
    }

    #[test]
    fn the_sha256_file_and_githubs_digest_disagreeing_stops_the_install() {
        let release = feed_release(Some([0xcd; 32]), false);
        let feed = FakeFeed::new().with(&release.sha256_url, "ab".repeat(32));
        let error = verify_with(&release, &feed).unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
    }

    #[test]
    fn a_failed_download_is_an_error_naming_the_cause() {
        let release = feed_release(None, false);
        let feed =
            FakeFeed::new().with_error(&release.sha256_url, FeedError::Failed("proxy down".into()));
        let error = verify_with(&release, &feed).unwrap_err();
        assert!(error.contains("proxy down"), "{error}");
    }

    #[test]
    fn the_signed_set_must_carry_this_releases_release_json() {
        let release = feed_release(None, true);
        let good = r#"{"tag":"v0.0.2","store_format":14,"min_pickaxe":"0.0.9","extra":1}"#;
        let sums = |json: &str| {
            format!(
                "{}  {}\n{}  release.json\n",
                "ab".repeat(32),
                release.asset,
                hex::encode(sha256(json.as_bytes()))
            )
        };
        let read = |json: &str, listed: &str| {
            let feed = FakeFeed::new().with(RELEASE_JSON_URL, json);
            signed_info(&release, &sums(listed), &feed)
        };
        let info = read(good, good).unwrap().unwrap();
        assert_eq!(info.tag, "v0.0.2");
        assert_eq!(info.store_format, 14);
        assert_eq!(info.min_pickaxe.as_deref(), Some("0.0.9"));
        // A release.json that is not the signed one.
        let error = read(good, "{}").unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
        // A signed release.json of another release.
        let other = r#"{"tag":"v0.0.1","store_format":14}"#;
        let error = read(other, other).unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
        // Not listed in the signed sums: no info, no error.
        let feed = FakeFeed::new();
        let plain = format!("{}  {}\n", "ab".repeat(32), release.asset);
        assert_eq!(signed_info(&release, &plain, &feed), Ok(None));
        assert!(feed.requests().is_empty());
    }

    #[test]
    fn install_verified_records_signed_and_the_store_format() {
        let home = super::super::test_dir("verified");
        let release = feed_release(None, true);
        let bytes = archive(&[(BINARY, b"node signed")]);
        let feed = FakeFeed::new().with(&release.asset_url, bytes.clone());
        let verified = Verified {
            trust: Trust::SignedSigstore {
                identity: "workflow".into(),
            },
            sha256: sha256(&bytes),
            info: Some(ReleaseInfo {
                tag: "v0.0.2".into(),
                store_format: 14,
                min_pickaxe: None,
            }),
        };
        let installed = install_verified(&home, &release, &verified, &feed).unwrap();
        assert!(installed.signed);
        assert_eq!(installed.store_format, Some(14));
        assert_eq!(super::installed(&home).unwrap().unwrap(), installed);
        // A download that is not the verified archive installs nothing more.
        let feed = FakeFeed::new().with(&release.asset_url, "swapped");
        let error = install_verified(&home, &release, &verified, &feed).unwrap_err();
        assert!(error.contains("nothing was installed"), "{error}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn an_unsigned_install_records_no_signature_and_no_store_format() {
        let home = super::super::test_dir("unsigned-install");
        let release = feed_release(None, false);
        let bytes = archive(&[(BINARY, b"node")]);
        let feed = FakeFeed::new().with(&release.asset_url, bytes.clone());
        let verified = Verified {
            trust: Trust::Unsigned(Unsigned::NoSignature),
            sha256: sha256(&bytes),
            info: None,
        };
        let installed = install_verified(&home, &release, &verified, &feed).unwrap();
        assert!(!installed.signed);
        assert_eq!(installed.store_format, None);
        let text = std::fs::read_to_string(home.join("installed.json")).unwrap();
        assert!(
            !text.contains("store_format") && !text.contains("\"signed\""),
            "{text}"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn an_older_installed_json_without_store_format_still_reads() {
        let old = r#"{"tag":"v1","binary":"/x/p2poolv2","sha256":"ab","installed_at":3}"#;
        let record: Installed = serde_json::from_str(old).unwrap();
        assert_eq!(record.store_format, None);
        let newer = r#"{"tag":"v1","binary":"/x","sha256":"ab","installed_at":3,"future":true}"#;
        assert!(serde_json::from_str::<Installed>(newer).is_ok());
    }

    #[test]
    fn check_with_reads_the_list_and_fetches_the_sha256_for_a_rebuilt_tag() {
        if !p2pool_ships_here() {
            return;
        }
        let home = super::super::test_dir("check-with");
        let name = asset_name().unwrap_or("p2poolv2_node.tar.xz");
        let list = json!([{ "tag_name": "v0.0.1-alpha", "published_at": "2026-12-01T00:00:00Z",
            "assets": [asset(name), asset(&format!("{name}.sha256"))] }]);
        let sha_url = format!("https://example.test/{name}.sha256");
        let feed = FakeFeed::new()
            .with(RELEASES, list.to_string())
            .with(&sha_url, "cd".repeat(32));
        // Nothing installed: available, and the .sha256 is not read.
        assert!(matches!(
            check_with(&home, &feed).unwrap(),
            Check::Available { current: None, .. }
        ));
        assert_eq!(feed.requests(), vec![RELEASES.to_string()]);
        // The same tag installed with another build: available again.
        save(
            &home,
            &Installed {
                tag: "v0.0.1-alpha".into(),
                binary: "x".into(),
                sha256: "ab".repeat(32),
                installed_at: 0,
                signed: false,
                store_format: None,
                previous: None,
            },
        )
        .unwrap();
        match check_with(&home, &feed).unwrap() {
            Check::Available { release, .. } => assert_eq!(release.digest, Some([0xcd; 32])),
            other => panic!("{other:?}"),
        }
        // A rate limit comes through as one.
        let limited = FakeFeed::new().with_error(
            RELEASES,
            FeedError::RateLimited(std::time::Duration::from_secs(90)),
        );
        assert_eq!(
            check_with(&home, &limited).unwrap_err(),
            FeedError::RateLimited(std::time::Duration::from_secs(90))
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    #[ignore = "reads P2Pool's release list from GitHub"]
    fn p2pools_release_list_has_this_platforms_archive() {
        let home = super::super::test_dir("live-check");
        let check = check(&home).unwrap();
        eprintln!("{check:?}");
        assert!(matches!(check, Check::Available { current: None, .. }));
        std::fs::remove_dir_all(home).unwrap();
    }
}
