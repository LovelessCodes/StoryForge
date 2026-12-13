//! Optimum (https://github.com/StratumServer/Optimum) integration.
//!
//! Optimum is a client-side performance fork of Vintage Story. It is not a mod
//! and it does not ship a client: releases publish a per-platform *overlay*
//! (`Optimum-v<version>-<rid>-overlay.tar.gz`) beside a machine-readable
//! manifest (`optimum-manifest-<rid>.json`) that names the archive, its
//! SHA-256, the assemblies the patch rewrites and every staged file with its
//! own hash.
//!
//! Installing means, in order: download and hash-check the archive, extract it
//! and hash-check every staged file, run the overlay's own CLI
//! (`optimum patch --game-dir <dir> --overlay <dir> --json`) against a game
//! folder, then hash-check the assemblies the CLI says it wrote.
//!
//! Story Forge versions are shared by profiles, so the patch never touches the
//! version the user picked: the base version is copied to `<version>+optimum`
//! and the copy is patched. Vanilla and Optimum then coexist as two versions
//! and a profile picks either.
//!
//! Optimum publishes overlays for Linux x86_64 and Windows x86_64 only.
//! Everywhere else the feature reports `unsupported-system` and the UI hides
//! it, exactly like RiftLauncher does.
//!
//! A loopback test origin (`STORYFORGE_OPTIMUM_ORIGIN`) exists so the whole
//! flow can be exercised without published payloads. It is honoured only for
//! `http://127.0.0.1:<port>/` with no path, nothing in a shipped build sets it,
//! and a build that finds it set logs it.

use std::{
    collections::HashMap,
    fs::{self, File},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{atomic::AtomicBool, Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{command, AppHandle, State};
use tauri_plugin_zustand::ManagerExt;
use tokio::io::{AsyncBufReadExt, BufReader as TokioBufReader};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use super::client_fork::{
    self, app_data_dir, cached_archive_is_valid, copy_base, download_archive, finish_install,
    install_cancellation, is_cancelled, read_version_from_record, require_ready_base,
    ArchiveDownload, CachedManifest, ForkEmitter, ForkPlatform, ForkProgress, ForkStatus,
    InstallGuard, ManifestFailure, MAX_MANIFEST_BYTES,
};
use super::errors::UiError;
use super::utils::{
    is_safe_relative_path, lock, require_managed_path, sha256_file, versions_folder,
    versions_subdir, CleanupTarget,
};
use super::versions::OPTIMUM_SUFFIX;
use crate::{log_debug, log_error, log_info};

/// Folder the patch keeps its own state in, inside the game folder.
const OPTIMUM_STATE_FOLDER: &str = ".optimum";
/// Windows of the patch's own completion record.
const OPTIMUM_PATCH_MANIFEST: &str = "manifest.json";
/// Overlay marker written by the packaging script.
const OPTIMUM_VERSION_FILE: &str = "version";

/// The game assembly Optimum 0.3.20's API patcher cannot find on its own.
///
/// The CLI patches `VintagestoryAPI.dll` from the copy it keeps in
/// `.optimum/vanilla`, and the patcher's Cecil resolver only looks beside that
/// copy, in its `Lib` folder and in the contracts folder. The game's own
/// `Lib/cairo-sharp.dll` is therefore invisible, the new GUI-metrics patch
/// throws `AssemblyResolutionException`, and the whole run reports
/// `patch-conflict` (StratumServer/Optimum#140). Upstream merged the resolver
/// fix, but no overlay with it has been released yet.
const API_PATCHER_LIB_ASSEMBLY: &str = "cairo-sharp.dll";

/// Hard ceilings, mirroring what the overlay manifest parser in RiftLauncher
/// refuses. They exist so a hostile or corrupt document cannot make the
/// verification pass unbounded. The manifest ceiling itself is shared by both
/// client forks ([`client_fork::MAX_MANIFEST_BYTES`]).
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_OVERLAY_FILES: usize = 10_000;
const MAX_LINE_LENGTH: usize = 64 * 1024;

/// One patch run has four targets, each its own patcher process with a
/// five-minute bound, so twenty minutes is the CLI's own worst case.
const PATCH_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const SIGKILL_GRACE: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The `net10.0` channel the overlay's CLI needs. Optimum's runtimeconfig asks
/// for `Microsoft.NETCore.App 10.0.0`; the game's own channel mapping reaches
/// 10.0 from 1.22.x, and 1.22.0 is a real release, so asking for its runtime is
/// the same download the game itself would use.
const OPTIMUM_DOTNET_PROBE_VERSION: &str = "1.22.0";

// ── Version naming ──────────────────────────────────────────────────────────

/// Whether a version name is an Optimum build.
pub fn is_optimum_version(version: &str) -> bool {
    version.ends_with(OPTIMUM_SUFFIX)
}

/// The name an Optimum build of `base` is registered under.
pub fn optimum_version_name(base: &str) -> String {
    format!("{base}{OPTIMUM_SUFFIX}")
}

/// The Optimum version installed in a game folder, when there is one.
///
/// The patch writes `.optimum/manifest.json` with its own record; the version
/// file is the overlay's marker, kept as a fallback for a folder whose manifest
/// did not survive.
pub(crate) fn read_optimum_version(dir: &Path) -> Option<String> {
    if let Some(version) = read_version_from_record(
        dir,
        OPTIMUM_STATE_FOLDER,
        OPTIMUM_PATCH_MANIFEST,
        "optimumVersion",
    ) {
        return Some(version);
    }
    let marker = dir.join(OPTIMUM_STATE_FOLDER).join(OPTIMUM_VERSION_FILE);
    fs::read_to_string(marker)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

// ── Platform / origin ───────────────────────────────────────────────────────

/// Optimum's platform and loopback test-hook configuration.
const PLATFORM: ForkPlatform = ForkPlatform {
    tag: "optimum",
    display: "Optimum",
    origin_var: "STORYFORGE_OPTIMUM_ORIGIN",
    rid_var: "STORYFORGE_OPTIMUM_RID",
    host_rids: &[("linux", "linux-x64"), ("windows", "win-x64")],
    test_rids: &["linux-x64", "win-x64"],
};

/// The runtime identifier Optimum publishes an overlay for on this host.
///
/// macOS and every non-x64 architecture are deliberately absent: an overlay is
/// a per-platform payload, and offering one for a platform it was not built for
/// hands the player a patch that cannot run.
pub fn host_rid() -> Option<&'static str> {
    PLATFORM.host_rid()
}

/// A loopback test origin, when one was configured for development.
fn test_origin() -> Option<String> {
    PLATFORM.test_origin()
}

/// The effective rid: the host's, unless a loopback test origin explicitly
/// overrides it so the flow can be exercised on a machine Optimum has no
/// payload for. The override only exists beside the test origin.
fn effective_rid() -> Option<String> {
    PLATFORM.effective_rid()
}

fn manifest_url(rid: &str, version: Option<&str>) -> String {
    if let Some(origin) = test_origin() {
        return format!("{origin}/optimum-manifest-{rid}.json");
    }
    match version {
        Some(version) => format!(
            "https://github.com/StratumServer/Optimum/releases/download/v{version}/optimum-manifest-{rid}.json"
        ),
        None => format!(
            "https://github.com/StratumServer/Optimum/releases/latest/download/optimum-manifest-{rid}.json"
        ),
    }
}

fn archive_url(optimum_version: &str, filename: &str) -> String {
    match test_origin() {
        Some(origin) => format!("{origin}/{filename}"),
        None => format!(
            "https://github.com/StratumServer/Optimum/releases/download/v{optimum_version}/{filename}"
        ),
    }
}

// ── Manifest ────────────────────────────────────────────────────────────────

/// One assembly the patch rewrites, and the donor it rewrites it from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimumTarget {
    pub assembly: String,
    pub donor: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mod_name: Option<String>,
}

/// One staged file, as the packaging walk recorded it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimumFile {
    pub path: String,
    pub size: u64,
    /// Bare lowercase hex; the `sha256:` prefix is stripped at parse time.
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimumArchive {
    pub filename: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimumManifest {
    pub manifest_version: u32,
    pub optimum_version: String,
    pub supported_game_versions: Vec<String>,
    pub rid: String,
    pub archive: OptimumArchive,
    pub targets: Vec<OptimumTarget>,
    pub files: Vec<OptimumFile>,
}

/// The raw wire shape, validated into [`OptimumManifest`] by [`parse_manifest`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawManifest {
    manifest_version: u32,
    optimum_version: String,
    supported_game_versions: Vec<String>,
    rid: String,
    archive: RawArchive,
    #[serde(default)]
    targets: Vec<RawTarget>,
    #[serde(default)]
    files: Vec<RawFile>,
}

#[derive(Deserialize)]
struct RawArchive {
    filename: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTarget {
    assembly: String,
    donor: String,
    mode: String,
    mod_name: Option<String>,
}

#[derive(Deserialize)]
struct RawFile {
    path: String,
    size: u64,
    sha256: String,
}

/// `sha256:` followed by 64 lowercase hex chars, the one spelling the
/// packaging script writes.
fn read_hash(value: &str) -> Option<String> {
    let hex = value.strip_prefix("sha256:")?;
    if hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Some(hex.to_string())
    } else {
        None
    }
}

fn valid_game_versions(raw: &[String]) -> Vec<String> {
    raw.iter()
        .filter_map(|entry| semver::Version::parse(entry).ok())
        .map(|version| version.to_string())
        .collect()
}

/// Reads one overlay manifest. Anything wrong with the version, platform,
/// archive name or archive hash answers `None`: this document is the only thing
/// standing between a downloaded archive and a child process, so a bad header
/// refuses the whole document.
fn parse_manifest(text: &str) -> Option<OptimumManifest> {
    let raw: RawManifest = serde_json::from_str(text).ok()?;
    if raw.manifest_version != 1 {
        return None;
    }
    let optimum_version = semver::Version::parse(&raw.optimum_version)
        .ok()?
        .to_string();
    if raw.rid != "linux-x64" && raw.rid != "win-x64" {
        return None;
    }
    let supported_game_versions = valid_game_versions(&raw.supported_game_versions);
    if supported_game_versions.is_empty() {
        return None;
    }
    // The archive name is built from the version and platform rather than
    // matched by pattern, so this check cannot drift from the download URL.
    let expected_filename = format!("Optimum-v{optimum_version}-{}-overlay.tar.gz", raw.rid);
    if raw.archive.filename != expected_filename {
        return None;
    }
    if raw.archive.size == 0 || raw.archive.size > MAX_ARCHIVE_BYTES {
        return None;
    }
    let archive_sha256 = read_hash(&raw.archive.sha256)?;

    let targets = raw
        .targets
        .into_iter()
        .filter(|target| {
            is_safe_relative_path(&target.assembly)
                && is_safe_relative_path(&target.donor)
                && !target.mode.is_empty()
                && target.mode.len() <= 64
        })
        .map(|target| OptimumTarget {
            assembly: target.assembly,
            donor: target.donor,
            mode: target.mode,
            mod_name: target.mod_name,
        })
        .collect();

    let files: Vec<OptimumFile> = raw
        .files
        .into_iter()
        .filter(|file| is_safe_relative_path(&file.path) && file.size <= MAX_ARCHIVE_BYTES)
        .filter_map(|file| {
            let sha256 = read_hash(&file.sha256)?;
            Some(OptimumFile {
                path: file.path,
                size: file.size,
                sha256,
            })
        })
        .take(MAX_OVERLAY_FILES)
        .collect();
    // Nothing runs unless every staged file was named and hashed here, so a
    // manifest that vouches for nothing is refused.
    if files.is_empty() {
        return None;
    }

    Some(OptimumManifest {
        manifest_version: 1,
        optimum_version,
        supported_game_versions,
        rid: raw.rid,
        archive: OptimumArchive {
            filename: raw.archive.filename,
            size: raw.archive.size,
            sha256: archive_sha256,
        },
        targets,
        files,
    })
}

static MANIFEST_CACHE: OnceLock<Mutex<Option<CachedManifest<OptimumManifest>>>> = OnceLock::new();

fn manifest_cache() -> &'static Mutex<Option<CachedManifest<OptimumManifest>>> {
    MANIFEST_CACHE.get_or_init(|| Mutex::new(None))
}

/// Reads one manifest, the latest release or a pinned one. Only the latest is
/// cached: a pinned release is asked for once and then reused from the overlay
/// cache on disk.
async fn fetch_manifest(
    client: &reqwest::Client,
    version: Option<&str>,
) -> Result<OptimumManifest, ManifestFailure> {
    let rid = effective_rid().ok_or(ManifestFailure::UnsupportedSystem)?;
    let response = client
        .get(manifest_url(&rid, version))
        .send()
        .await
        .map_err(|error| {
            log_error!("[optimum] manifest request failed: {error}");
            ManifestFailure::Unreachable
        })?;
    if response.status() == reqwest::StatusCode::NOT_FOUND
        || response.status() == reqwest::StatusCode::GONE
    {
        return Err(ManifestFailure::NotPublished);
    }
    if !response.status().is_success() {
        log_error!("[optimum] manifest request returned {}", response.status());
        return Err(ManifestFailure::Unreachable);
    }
    if let Some(length) = response.content_length() {
        if length > MAX_MANIFEST_BYTES {
            return Err(ManifestFailure::Unreadable);
        }
    }
    let bytes = response.bytes().await.map_err(|error| {
        log_error!("[optimum] manifest read failed: {error}");
        ManifestFailure::Unreachable
    })?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ManifestFailure::Unreadable);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| ManifestFailure::Unreadable)?;
    let manifest = parse_manifest(text).ok_or_else(|| {
        log_error!("[optimum] manifest did not survive validation");
        ManifestFailure::Unreadable
    })?;
    if manifest.rid != rid {
        return Err(ManifestFailure::UnsupportedSystem);
    }
    if version.is_none() {
        *lock(manifest_cache()) = Some(CachedManifest {
            manifest: manifest.clone(),
            fetched_at: Instant::now(),
        });
    }
    Ok(manifest)
}

/// The cached manifest, or a fresh one. `refresh` forces the network read the
/// UI asks for when the install sheet opens.
///
/// Optimum caches the parsed manifest inside [`fetch_manifest`], so the shared
/// read-through is asked not to cache the fresh value itself.
async fn manifest_for_session(
    client: &reqwest::Client,
    refresh: bool,
    version: Option<&str>,
) -> Result<OptimumManifest, ManifestFailure> {
    if let Some(version) = version {
        return fetch_manifest(client, Some(version)).await;
    }
    client_fork::manifest_for_session(
        manifest_cache(),
        refresh,
        false,
        fetch_manifest(client, None),
    )
    .await
}

// ── Status command ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimumManifestInfo {
    pub optimum_version: String,
    pub supported_game_versions: Vec<String>,
    pub rid: String,
    pub archive_size: u64,
}

/// The status of the Optimum feature on this host.
pub type OptimumStatus = ForkStatus<OptimumManifestInfo>;

#[command]
pub async fn get_optimum_status(
    client: State<'_, Arc<reqwest::Client>>,
    refresh: Option<bool>,
) -> Result<OptimumStatus, UiError> {
    log_info!("get_optimum_status: refresh={refresh:?}");
    let client: &reqwest::Client = &client;
    let rid = effective_rid();
    if rid.is_none() {
        return Ok(OptimumStatus {
            platform_supported: false,
            rid: None,
            reason: Some(ManifestFailure::UnsupportedSystem.reason().to_string()),
            manifest: None,
        });
    }
    let rid = rid.unwrap_or_default();
    match manifest_for_session(client, refresh.unwrap_or(false), None).await {
        Ok(manifest) => Ok(OptimumStatus {
            platform_supported: true,
            rid: Some(rid),
            reason: None,
            manifest: Some(OptimumManifestInfo {
                optimum_version: manifest.optimum_version,
                supported_game_versions: manifest.supported_game_versions,
                rid: manifest.rid,
                archive_size: manifest.archive.size,
            }),
        }),
        Err(failure) => {
            log_info!(
                "[optimum] no usable manifest this session: {}",
                failure.reason()
            );
            Ok(OptimumStatus {
                platform_supported: true,
                rid: Some(rid),
                reason: Some(failure.reason().to_string()),
                manifest: None,
            })
        }
    }
}

// ── Release list ────────────────────────────────────────────────────────────

const RELEASES_API: &str =
    "https://api.github.com/repos/StratumServer/Optimum/releases?per_page=100";
const VERSIONS_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Deserialize)]
struct ReleaseEntry {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Stable release tags from a GitHub releases document, newest first. Anything
/// that is not a plain version is dropped, so a tag the installer could not
/// fetch a manifest for never reaches the picker.
fn release_versions(body: &str) -> Vec<String> {
    let Ok(releases) = serde_json::from_str::<Vec<ReleaseEntry>>(body) else {
        return Vec::new();
    };
    let mut versions: Vec<semver::Version> = releases
        .iter()
        .filter(|release| !release.draft && !release.prerelease)
        .filter_map(|release| {
            semver::Version::parse(release.tag_name.trim().trim_start_matches('v')).ok()
        })
        .collect();
    versions.sort_by(|a, b| b.cmp(a));
    versions.dedup();
    versions
        .into_iter()
        .map(|version| version.to_string())
        .collect()
}

/// Release tags together with the moment they were fetched.
type CachedVersions = Option<(Instant, Vec<String>)>;

static VERSIONS_CACHE: OnceLock<Mutex<CachedVersions>> = OnceLock::new();

fn versions_cache() -> &'static Mutex<CachedVersions> {
    VERSIONS_CACHE.get_or_init(|| Mutex::new(None))
}

/// The Optimum releases a user can pick from, newest first. An empty list means
/// the release list could not be read, and the sheet offers the latest release
/// only, exactly as before this existed.
#[command]
pub async fn list_optimum_versions(
    client: State<'_, Arc<reqwest::Client>>,
) -> Result<Vec<String>, UiError> {
    if test_origin().is_some() {
        return Ok(Vec::new());
    }
    if let Some((fetched_at, versions)) = lock(versions_cache()).clone() {
        if fetched_at.elapsed() < VERSIONS_TTL {
            return Ok(versions);
        }
    }

    let client: &reqwest::Client = &client;
    let body = match client
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => response.text().await.unwrap_or_default(),
        Ok(response) => {
            log_error!("[optimum] release list returned {}", response.status());
            String::new()
        }
        Err(error) => {
            log_error!("[optimum] release list failed: {error}");
            String::new()
        }
    };
    let versions = release_versions(&body);
    *lock(versions_cache()) = Some((Instant::now(), versions.clone()));
    Ok(versions)
}

// ── Progress emitter ────────────────────────────────────────────────────────

/// Progress payload sent on the install event.
pub type OptimumProgress = ForkProgress;

/// Emits [`OptimumProgress`] on the install event.
pub type OptimumEmitter = ForkEmitter;

fn cancelled_error() -> UiError {
    client_fork::cancelled_error("Optimum")
}

// ── Extraction / verification ───────────────────────────────────────────────

/// Extracts the overlay tarball into `stage`, refusing anything that is not a
/// plain file or directory, and returns the folder inside it (the archive wraps
/// everything in `Optimum-v<version>-<rid>-overlay/`).
fn extract_overlay(archive: &Path, stage: &Path) -> Result<PathBuf, UiError> {
    if stage.exists() {
        fs::remove_dir_all(stage).map_err(|error| {
            UiError::io(format!("Failed to clear {}: {error}", stage.display()))
        })?;
    }
    fs::create_dir_all(stage)
        .map_err(|error| UiError::io(format!("Failed to create {}: {error}", stage.display())))?;

    let file = File::open(archive)
        .map_err(|error| UiError::io(format!("Failed to open {}: {error}", archive.display())))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let entries = tar.entries().map_err(|error| {
        UiError::new("extract_error", format!("Invalid overlay archive: {error}"))
    })?;
    for entry in entries {
        let mut entry = entry.map_err(|error| {
            UiError::new("extract_error", format!("Bad archive entry: {error}"))
        })?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            return Err(UiError::new(
                "extract_error",
                "Optimum overlay holds an entry that is not a plain file or folder",
            ));
        }
        let relative = entry
            .path()
            .map_err(|error| UiError::new("extract_error", format!("Bad archive path: {error}")))?
            .into_owned();
        let Some(relative) = relative.to_str() else {
            return Err(UiError::new("extract_error", "Archive path is not UTF-8"));
        };
        if !is_safe_relative_path(relative) {
            return Err(UiError::new(
                "extract_error",
                "Optimum overlay holds a path that escapes the archive",
            ));
        }
        let target = stage.join(relative);
        if kind.is_dir() {
            fs::create_dir_all(&target).map_err(|error| {
                UiError::io(format!("Failed to create {}: {error}", target.display()))
            })?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    UiError::io(format!("Failed to create {}: {error}", parent.display()))
                })?;
            }
            entry.unpack(&target).map_err(|error| {
                UiError::io(format!("Failed to extract {}: {error}", target.display()))
            })?;
        }
    }

    // Step into the archive's single wrapping folder, the way a game build's
    // `vintagestory/` is stepped into, so callers point at the overlay root.
    let mut top_level: Vec<PathBuf> = fs::read_dir(stage)
        .map_err(|error| UiError::io(format!("Failed to read {}: {error}", stage.display())))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    if top_level.len() == 1 && top_level[0].is_dir() {
        return Ok(top_level.remove(0));
    }
    Err(UiError::new(
        "extract_error",
        "Optimum overlay archive has no wrapping folder",
    ))
}

/// Makes the CLI executable on unix; the tar crate preserves mode, but an
/// archive that lost it must not make the whole install fail.
#[cfg(unix)]
fn ensure_executable(path: &Path) -> Result<(), UiError> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)
        .map_err(|error| UiError::io(format!("Failed to stat {}: {error}", path.display())))?
        .permissions();
    permissions.set_mode(permissions.mode() | 0o755);
    fs::set_permissions(path, permissions)
        .map_err(|error| UiError::io(format!("Failed to chmod {}: {error}", path.display())))
}

#[cfg(not(unix))]
fn ensure_executable(_path: &Path) -> Result<(), UiError> {
    Ok(())
}

fn relative_forward_slash(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(segment) => parts.push(segment.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Every file under `root`, as forward-slashed relative paths. Refuses symlinks
/// and anything that is not a plain file or folder.
fn list_staged_files(root: &Path) -> Result<Vec<String>, UiError> {
    let mut found = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).min_depth(1) {
        let entry = entry.map_err(|error| {
            UiError::new("io_error", format!("Failed to walk overlay: {error}"))
        })?;
        let file_type = entry.file_type();
        if file_type.is_dir() {
            continue;
        }
        if !file_type.is_file() {
            return Err(UiError::new(
                "verify_error",
                "Staged overlay holds an entry that is not a plain file",
            ));
        }
        let Some(relative) = relative_forward_slash(root, entry.path()) else {
            return Err(UiError::new(
                "verify_error",
                "Staged overlay holds an unreadable path",
            ));
        };
        found.push(relative);
    }
    Ok(found)
}

/// The root manifest file the packaging walk cannot list because it is written
/// after the walk. Both the legacy name and the current RID-specific name are
/// accepted.
fn is_unlisted_manifest_file(path: &str, manifest: &OptimumManifest) -> bool {
    path == "optimum-manifest.json" || path == format!("optimum-manifest-{}.json", manifest.rid)
}

/// Whether the staged overlay is byte for byte the one the manifest published.
fn verify_staged_overlay(root: &Path, manifest: &OptimumManifest) -> Result<(), UiError> {
    let staged = list_staged_files(root)?;
    let listed: HashMap<&str, &OptimumFile> = manifest
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();

    for path in &staged {
        if is_unlisted_manifest_file(path, manifest) {
            continue;
        }
        if !listed.contains_key(path.as_str()) {
            return Err(UiError::new(
                "verify_error",
                format!("Optimum overlay holds a file the manifest does not name: {path}"),
            ));
        }
    }

    for file in &manifest.files {
        let path = root.join(file.path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let metadata = fs::metadata(&path).map_err(|_| {
            UiError::new(
                "verify_error",
                format!("Optimum overlay is missing {}", file.path),
            )
        })?;
        if !metadata.is_file() || metadata.len() != file.size {
            return Err(UiError::new(
                "verify_error",
                format!("Optimum overlay file has the wrong size: {}", file.path),
            ));
        }
        if sha256_file(&path)? != file.sha256 {
            return Err(UiError::new(
                "verify_error",
                format!("Optimum overlay file failed its hash: {}", file.path),
            ));
        }
    }
    Ok(())
}

// ── Output verification ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct PatchManifest {
    #[serde(rename = "optimumVersion")]
    optimum_version: String,
    #[serde(default)]
    targets: Vec<PatchTarget>,
}

#[derive(Deserialize)]
struct PatchTarget {
    assembly: String,
    #[serde(rename = "patchedHash")]
    patched_hash: String,
}

/// Whether the patch really wrote what it says it wrote.
///
/// Every target the overlay manifest names has to appear in
/// `<game-dir>/.optimum/manifest.json` and every hash recorded there has to
/// match the file sitting at that path now. This catches the half patch a
/// failed donor leaves behind, which still exits 0.
fn verify_patched_output(game_dir: &Path, manifest: &OptimumManifest) -> Result<(), UiError> {
    if manifest.targets.is_empty() {
        return Err(UiError::new(
            "verify_error",
            "Optimum overlay names no patched assemblies",
        ));
    }
    let state_path = game_dir
        .join(OPTIMUM_STATE_FOLDER)
        .join(OPTIMUM_PATCH_MANIFEST);
    let text = fs::read_to_string(&state_path)
        .map_err(|_| UiError::new("verify_error", "Optimum patch left no completion record"))?;
    let state: PatchManifest = serde_json::from_str(&text)
        .map_err(|_| UiError::new("verify_error", "Optimum completion record is unreadable"))?;
    if state.optimum_version != manifest.optimum_version {
        return Err(UiError::new(
            "verify_error",
            "Optimum completion record is for another version",
        ));
    }
    for target in &manifest.targets {
        let record = state
            .targets
            .iter()
            .find(|entry| entry.assembly == target.assembly)
            .ok_or_else(|| {
                UiError::new(
                    "verify_error",
                    format!("Optimum patch did not write {}", target.assembly),
                )
            })?;
        let expected = read_hash(&record.patched_hash).ok_or_else(|| {
            UiError::new("verify_error", "Optimum completion record holds a bad hash")
        })?;
        let path = game_dir.join(target.assembly.replace('/', std::path::MAIN_SEPARATOR_STR));
        let metadata = fs::metadata(&path).map_err(|_| {
            UiError::new(
                "verify_error",
                format!("Patched assembly is missing: {}", target.assembly),
            )
        })?;
        if !metadata.is_file() || sha256_file(&path)? != expected {
            return Err(UiError::new(
                "verify_error",
                format!("Patched assembly failed its hash: {}", target.assembly),
            ));
        }
    }
    Ok(())
}

// ── CLI runner ──────────────────────────────────────────────────────────────

/// Makes the game's `Lib` visible to the API patcher's backup-based resolver.
///
/// Optimum 0.3.20 patches `VintagestoryAPI.dll` from `.optimum/vanilla`, then
/// resolves its dependencies from that folder and `.optimum/vanilla/Lib` only
/// (see [`API_PATCHER_LIB_ASSEMBLY`]). Copying the one assembly the patch
/// resolves into that `Lib` is the workaround upstream documented in issue #140;
/// it becomes a no-op once a fixed overlay searches the game folder itself.
///
/// A missing source file is not an error. The overlay may target a layout that
/// does not ship `cairo-sharp`, and a patch that never resolves it still works.
fn seed_api_patcher_lib(game_dir: &Path) -> Result<(), UiError> {
    let source = game_dir.join("Lib").join(API_PATCHER_LIB_ASSEMBLY);
    if !source.is_file() {
        return Ok(());
    }
    let backup_lib = game_dir
        .join(OPTIMUM_STATE_FOLDER)
        .join("vanilla")
        .join("Lib");
    let destination = backup_lib.join(API_PATCHER_LIB_ASSEMBLY);
    if destination.is_file() {
        return Ok(());
    }
    fs::create_dir_all(&backup_lib).map_err(|error| {
        UiError::io(format!(
            "Failed to prepare the Optimum patch backup: {error}"
        ))
    })?;
    fs::copy(&source, &destination).map_err(|error| {
        UiError::io(format!(
            "Failed to prepare the Optimum patch backup: {error}"
        ))
    })?;
    Ok(())
}

/// The ten failure tokens the CLI itself can send.
const WIRE_REASONS: [&str; 10] = [
    "bad-input",
    "unsupported-version",
    "patch-conflict",
    "decompile-failed",
    "assemble-failed",
    "verification-failed",
    "output-exists",
    "source-unavailable",
    "cancelled",
    "engine-internal",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliResult {
    Ok,
    Failed(&'static str),
}

/// Folds the CLI's NDJSON stdout into one verdict.
///
/// The protocol is one compact JSON object per line: `progress` while it works,
/// `log` whenever it has something to say, and exactly one terminal `result`.
/// Messages and details are parsed and dropped here; what crosses is a token
/// out of a closed set and a progress number.
#[derive(Default)]
struct OptimumOutputReader {
    last_progress: u8,
    result: Option<CliResult>,
    /// The CLI's own explanation for a failed run, kept for the log. The UI
    /// still keys off the reason token, but the detail is what makes a support
    /// report actionable (0.3.20's `patch-conflict` is an example).
    failure_detail: Option<String>,
}

impl OptimumOutputReader {
    fn push_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        match parsed.get("type").and_then(Value::as_str) {
            Some("progress") => {
                let Some(progress) = parsed.get("progress").and_then(Value::as_f64) else {
                    return;
                };
                let clamped = progress.clamp(0.0, 99.0) as u8;
                if clamped > self.last_progress {
                    self.last_progress = clamped;
                }
            }
            Some("result") if self.result.is_none() => {
                if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
                    self.result = Some(CliResult::Ok);
                } else {
                    let reason = parsed
                        .get("reason")
                        .and_then(Value::as_str)
                        .and_then(|reason| {
                            WIRE_REASONS.iter().find(|wire| **wire == reason).copied()
                        })
                        .unwrap_or("engine-internal");
                    self.failure_detail = parsed
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|message| !message.is_empty())
                        .map(|message| message.chars().take(512).collect());
                    self.result = Some(CliResult::Failed(reason));
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self) -> Option<CliResult> {
        self.result
    }
}

/// The `dotnet` command the overlay's CLI starts its patcher with.
const DOTNET_MUXER: &str = if cfg!(windows) {
    "dotnet.exe"
} else {
    "dotnet"
};

/// The environment the child runs with, built rather than inherited: a .NET
/// apphost needs somewhere to find its runtime and somewhere to write temporary
/// files, and nothing else the launcher happens to carry.
fn child_environment(dotnet_root: &Path) -> Vec<(String, String)> {
    const FORWARDED: [&str; 9] = [
        "HOME",
        "USERPROFILE",
        "SystemRoot",
        "SystemDrive",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
        "DOTNET_ROOT",
    ];
    let mut environment: Vec<(String, String)> = FORWARDED
        .iter()
        .filter_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| (key.to_string(), value))
        })
        .collect();
    environment.push(("PATH".to_string(), child_path(dotnet_root)));
    environment.push((
        "DOTNET_ROOT".to_string(),
        dotnet_root.to_string_lossy().into_owned(),
    ));
    environment.push(("DOTNET_NOLOGO".to_string(), "1".to_string()));
    environment.push(("DOTNET_CLI_TELEMETRY_OPTOUT".to_string(), "1".to_string()));
    environment
}

/// `dotnet_root` followed by the inherited search path.
///
/// The overlay reaches its patcher through `Optimum.Patcher.dll` at its own
/// root and starts it as a bare `dotnet` command. A `PATH` without the muxer's
/// folder fails with an exit status of `-1` and an empty message, so the patch
/// reports `patch-conflict` for its first target without saying why. On a
/// desktop install the host's own runtime is on `PATH`; inside a sandbox it is
/// not, and only the runtime the launcher provisioned is there to point at.
///
/// Only prepended when that folder actually holds the muxer: a system root that
/// keeps it elsewhere leaves `PATH` as it was, and the bare `dotnet` lookup
/// falls through to the rest of the path as before.
fn child_path(dotnet_root: &Path) -> String {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    if !dotnet_root.join(DOTNET_MUXER).is_file() {
        return inherited.to_string_lossy().into_owned();
    }
    let mut paths = vec![dotnet_root.to_path_buf()];
    paths.extend(std::env::split_paths(&inherited));
    std::env::join_paths(paths)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| inherited.to_string_lossy().into_owned())
}

fn cli_file_name() -> &'static str {
    if cfg!(windows) {
        "optimum.exe"
    } else {
        "optimum"
    }
}

/// Which signal a stop request sends to a run tree; the Windows side ignores
/// it and force-kills either way.
#[derive(Clone, Copy)]
enum StopSignal {
    Term,
    Kill,
}

/// Kills the whole run, not just the process the installer spawned: each target
/// is its own patcher process, and killing only the parent would leave
/// grandchildren rewriting assemblies inside the game folder.
#[cfg(unix)]
fn kill_run_tree(pid: u32, signal: StopSignal) {
    let signal = match signal {
        StopSignal::Term => nix::sys::signal::Signal::SIGTERM,
        StopSignal::Kill => nix::sys::signal::Signal::SIGKILL,
    };
    super::utils::signal_process_group(pid, signal);
}

#[cfg(windows)]
fn kill_run_tree(pid: u32, _signal: StopSignal) {
    let _ = std::process::Command::new(super::utils::taskkill_executable())
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunStop {
    Cancelled,
    TimedOut,
}

/// Turns an exit code and a folded stdout into one verdict.
fn read_run_outcome(
    exit_code: Option<i32>,
    result: Option<CliResult>,
    stop: Option<RunStop>,
) -> Result<(), &'static str> {
    match stop {
        Some(RunStop::Cancelled) => return Err("cancelled"),
        Some(RunStop::TimedOut) => return Err("timed-out"),
        None => {}
    }
    if exit_code == Some(0) {
        return match result {
            Some(CliResult::Ok) => Ok(()),
            Some(CliResult::Failed(reason)) => Err(reason),
            None => Err("no-result"),
        };
    }
    if exit_code == Some(2) {
        return Err("bad-input");
    }
    match result {
        Some(CliResult::Failed(reason)) => Err(reason),
        _ => Err("no-result"),
    }
}

/// Runs the overlay CLI once and reports what it made of the folder.
///
/// Bounded by a wall clock with a SIGKILL behind it, a cut-down environment,
/// no shell, and a progress reader that drops everything the child wrote but a
/// token. Never panics on a child that failed to spawn, hung or died.
async fn run_optimum_cli(
    cli: &Path,
    args: &[String],
    cwd: &Path,
    dotnet_root: &Path,
    token: CancellationToken,
    emitter: Option<OptimumEmitter>,
) -> Result<(), UiError> {
    let mut command = tokio::process::Command::new(cli);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in child_environment(dotnet_root) {
        command.env(key, value);
    }
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().map_err(|error| {
        log_error!("[optimum] failed to start the CLI: {error}");
        UiError::new(
            "optimum_spawn_failed",
            format!("Failed to start Optimum: {error}"),
        )
    })?;
    let pid = child.id();

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut reader = OptimumOutputReader::default();
        if let Some(stdout) = stdout {
            let mut lines = TokioBufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        if line.len() > MAX_LINE_LENGTH {
                            continue;
                        }
                        reader.push_line(&line);
                        if let Some(emitter) = &emitter {
                            let progress = 70 + (reader.last_progress * 29) / 100;
                            emitter.emit("patch", progress, None);
                        }
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
        }
        (reader.finish(), reader.failure_detail)
    });

    let stderr_task = tokio::spawn(async move {
        if let Some(stderr) = stderr {
            let mut lines = TokioBufReader::new(stderr).lines();
            let mut printed = 0u32;
            while let Ok(Some(line)) = lines.next_line().await {
                if printed < 200 {
                    log_debug!("[optimum] patch stderr: {line}");
                    printed += 1;
                }
            }
        }
    });

    let wait = child.wait();
    tokio::pin!(wait);
    let deadline = tokio::time::Instant::now() + PATCH_TIMEOUT;

    let mut exit_code: Option<i32> = None;
    let stop = tokio::select! {
        result = &mut wait => {
            exit_code = result.ok().and_then(|status| status.code());
            None
        }
        _ = tokio::time::sleep_until(deadline) => Some(RunStop::TimedOut),
        _ = token.cancelled() => Some(RunStop::Cancelled),
    };

    if stop.is_some() {
        if let Some(pid) = pid {
            kill_run_tree(pid, StopSignal::Term);
        }
        let graceful = tokio::time::timeout(SIGKILL_GRACE, &mut wait).await;
        if graceful.is_err() {
            if let Some(pid) = pid {
                kill_run_tree(pid, StopSignal::Kill);
            }
            let _ = (&mut wait).await;
        }
    }

    let _ = stderr_task.await;
    let (result, failure_detail) = stdout_task.await.unwrap_or((None, None));

    match read_run_outcome(exit_code, result, stop) {
        Ok(()) => Ok(()),
        Err(reason) => {
            if let Some(detail) = failure_detail {
                log_error!("[optimum] CLI failure detail: {detail}");
            }
            Err(UiError::new("optimum_patch_failed", reason))
        }
    }
}

/// Whether the runtime the overlay needs is installed, asked before the patch
/// promises anything. The overlay is framework-dependent `net10.0`; a machine
/// without it gets an apphost that prints an install hint and exits non-zero.
async fn probe_cli(cli: &Path, cwd: &Path, dotnet_root: &Path) -> bool {
    let mut command = tokio::process::Command::new(cli);
    command
        .arg("--version")
        .current_dir(cwd)
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, value) in child_environment(dotnet_root) {
        command.env(key, value);
    }
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, command.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

// ── Install ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimumInstallResult {
    pub version: String,
    pub optimum_version: String,
}

static INSTALL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Installs or updates Optimum for `base_version`.
///
/// The base version is copied to `<base>+optimum` (first install) and the copy
/// is patched with the newest overlay that supports the base, or with the
/// release named by `optimum_version`. An existing `+optimum` folder is patched
/// in place instead, which updates or downgrades it: the patch's backups under
/// `.optimum/vanilla/` make every later run converge rather than compound.
#[command]
pub async fn install_optimum(
    app: AppHandle,
    client: State<'_, Arc<reqwest::Client>>,
    base_version: String,
    optimum_version: Option<String>,
    emitevent: String,
) -> Result<OptimumInstallResult, UiError> {
    let _install_guard = InstallGuard::acquire(&INSTALL_ACTIVE).ok_or_else(|| {
        UiError::new("optimum_busy", "Another Optimum install is already running")
    })?;
    let client: &reqwest::Client = &client;

    let (emitter, token, _listener_guard) = install_cancellation(&app, &emitevent);

    log_info!("[optimum] install requested for base {base_version}");
    emitter.emit("manifest", 0, None);

    if is_optimum_version(&base_version) {
        return Err(UiError::new(
            "optimum_bad_input",
            "Optimum must be installed for a vanilla version",
        ));
    }

    let pinned = match optimum_version.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => Some(
            semver::Version::parse(raw)
                .map_err(|_| UiError::new("optimum_bad_input", "That is not an Optimum version"))?
                .to_string(),
        ),
        _ => None,
    };

    let manifest = match manifest_for_session(client, false, pinned.as_deref()).await {
        Ok(manifest) => manifest,
        Err(failure) => {
            return Err(UiError::new(
                "optimum_manifest_unavailable",
                failure.reason(),
            ));
        }
    };
    if !manifest
        .supported_game_versions
        .iter()
        .any(|version| version == &base_version)
    {
        return Err(UiError::new(
            "optimum_unsupported_version",
            match &pinned {
                Some(version) => format!("Optimum {version} has no build for this game version"),
                None => "Optimum has no build for this game version yet".to_string(),
            },
        ));
    }

    // The base may be managed or linked; the Optimum build always lands in the
    // managed versions folder so it is scanned and removable like any version.
    let base_dir = require_ready_base(&app, &base_version, "optimum_incomplete_version")?;

    let app_data = app_data_dir(&app)?;
    let target_name = optimum_version_name(&base_version);
    let target_dir = versions_folder(app.clone())?
        .join(versions_subdir(app.clone()))
        .join(&target_name);
    require_managed_path(&app, &target_dir, "Versions path")?;

    let updating = target_dir.is_dir();
    let mut cleanup: Option<CleanupTarget> = None;
    if updating {
        if read_optimum_version(&target_dir).is_none() {
            return Err(UiError::new(
                "optimum_target_exists",
                format!("A folder named {target_name} already exists"),
            ));
        }
        log_info!(
            "[optimum] updating existing build at {}",
            target_dir.display()
        );
    } else {
        cleanup = Some(CleanupTarget::defer(target_dir.clone()));
    }

    // The overlay cache is verified once per version and platform; a later
    // install reuses it without touching the network for the payload.
    let overlay_dir = app_data
        .join("optimum")
        .join("overlays")
        .join(format!("{}-{}", manifest.optimum_version, manifest.rid));
    let verified_marker = overlay_dir.join(".verified");
    let overlay_ready = verified_marker.is_file()
        && fs::read_to_string(&verified_marker)
            .map(|marker| marker.trim() == manifest.archive.sha256)
            .unwrap_or(false);

    if !overlay_ready {
        let downloads_dir = app_data.join("optimum").join("downloads");
        let staging_dir = app_data
            .join("optimum")
            .join("staging")
            .join(format!("{}-{}", manifest.optimum_version, manifest.rid));
        fs::create_dir_all(&downloads_dir)
            .map_err(|error| UiError::io(format!("Failed to create overlay cache: {error}")))?;
        let archive_path = downloads_dir.join(&manifest.archive.filename);
        let archive_ok = cached_archive_is_valid(
            &archive_path,
            manifest.archive.size,
            &manifest.archive.sha256,
        );
        if !archive_ok {
            let url = archive_url(&manifest.optimum_version, &manifest.archive.filename);
            log_info!("[optimum] downloading {url}");
            emitter.emit("download", 5, None);
            let emitter_for_progress = emitter.clone();
            let size = manifest.archive.size;
            download_archive(
                client,
                &ArchiveDownload {
                    url: &url,
                    dest: &archive_path,
                    expected_size: manifest.archive.size,
                    expected_sha256: &manifest.archive.sha256,
                    max_bytes: MAX_ARCHIVE_BYTES,
                    product: "Optimum",
                    archive: "overlay archive",
                },
                &token,
                move |written, _total| {
                    let progress = 5 + ((written as f64 / size as f64) * 25.0) as u64;
                    emitter_for_progress.emit("download", progress.min(30) as u8, None);
                },
            )
            .await?;
        }

        emitter.emit("extract", 32, None);
        let staged_root = extract_overlay(&archive_path, &staging_dir)?;
        emitter.emit("verify", 40, None);
        if is_cancelled(&token) {
            return Err(cancelled_error());
        }
        verify_staged_overlay(&staged_root, &manifest)?;

        // Move the verified tree into place under its final name.
        if overlay_dir.exists() {
            fs::remove_dir_all(&overlay_dir)
                .map_err(|error| UiError::io(format!("Failed to clear overlay cache: {error}")))?;
        }
        if let Some(parent) = overlay_dir.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| UiError::io(format!("Failed to create overlay cache: {error}")))?;
        }
        fs::rename(&staged_root, &overlay_dir).map_err(|error| {
            UiError::io(format!(
                "Failed to move verified overlay into place: {error}"
            ))
        })?;
        let _ = fs::remove_dir_all(&staging_dir);
        fs::write(&verified_marker, &manifest.archive.sha256)
            .map_err(|error| UiError::io(format!("Failed to write overlay marker: {error}")))?;
    } else {
        log_info!(
            "[optimum] reusing verified overlay at {}",
            overlay_dir.display()
        );
    }

    // The overlay CLI is framework-dependent net10.0; make sure the runtime is
    // there before a patch is promised. 1.22.0 maps to the 10.0 channel and the
    // runtime is reused when the game already downloaded it.
    let use_system_dotnet = app
        .zustand()
        .get::<bool>("settings", "useSystemDotnet")
        .unwrap_or(true);
    emitter.emit("runtime", 45, None);
    let dotnet_root = super::dotnet::ensure_dotnet(
        &app,
        &app_data,
        OPTIMUM_DOTNET_PROBE_VERSION,
        0,
        use_system_dotnet,
    )
    .await?;

    let cli = overlay_dir.join(cli_file_name());
    ensure_executable(&cli)?;
    if !probe_cli(&cli, &overlay_dir, &dotnet_root).await {
        return Err(UiError::new(
            "optimum_runtime_missing",
            "The .NET runtime Optimum needs is not available",
        ));
    }
    if is_cancelled(&token) {
        return Err(cancelled_error());
    }

    copy_base(
        updating,
        &base_dir,
        &target_dir,
        &emitter,
        &token,
        (50, 70),
        &PLATFORM,
    )?;

    // Seed the backup the API patcher resolves from before the CLI runs; see
    // `seed_api_patcher_lib`. Safe on every overlay, and required to get past
    // 0.3.20's resolver bug.
    seed_api_patcher_lib(&target_dir)?;

    emitter.emit("patch", 70, None);
    let args = vec![
        "patch".to_string(),
        "--game-dir".to_string(),
        target_dir.to_string_lossy().into_owned(),
        "--overlay".to_string(),
        overlay_dir.to_string_lossy().into_owned(),
        "--json".to_string(),
    ];
    let patch_result = run_optimum_cli(
        &cli,
        &args,
        &overlay_dir,
        &dotnet_root,
        token.clone(),
        Some(emitter.clone()),
    )
    .await;
    if let Err(error) = patch_result {
        if error.name == "cancelled" {
            emitter.emit("cancelled", 0, None);
        } else {
            log_error!("[optimum] patch failed: {}", error.message);
        }
        return Err(error);
    }

    emitter.emit("verify", 97, None);
    verify_patched_output(&target_dir, &manifest)?;

    finish_install(
        &mut cleanup,
        &emitter,
        &PLATFORM,
        &manifest.optimum_version,
        &target_name,
        &target_dir,
    );
    Ok(OptimumInstallResult {
        version: target_name,
        optimum_version: manifest.optimum_version,
    })
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::utils::hex_lower;
    use sha2::{Digest, Sha256};
    use std::io::Write;

    fn manifest_json(rid: &str, files: &[(&str, &str, u64)]) -> String {
        let files: Vec<Value> = files
            .iter()
            .map(|(path, sha, size)| {
                serde_json::json!({ "path": path, "size": size, "sha256": format!("sha256:{sha}") })
            })
            .collect();
        serde_json::json!({
            "manifestVersion": 1,
            "optimumVersion": "0.3.19",
            "supportedGameVersions": ["1.22.7"],
            "rid": rid,
            "archive": {
                "filename": format!("Optimum-v0.3.19-{rid}-overlay.tar.gz"),
                "size": 1234,
                "sha256": format!("sha256:{}", "a".repeat(64)),
            },
            "targets": [
                { "assembly": "VintagestoryLib.dll", "donor": "VintagestoryLib.Donor.dll", "mode": "transplant" }
            ],
            "files": files,
        })
        .to_string()
    }

    #[test]
    fn parses_a_valid_manifest() {
        let text = manifest_json("linux-x64", &[(".optimum/version", &"b".repeat(64), 7)]);
        let manifest = parse_manifest(&text).expect("manifest should parse");
        assert_eq!(manifest.optimum_version, "0.3.19");
        assert_eq!(manifest.rid, "linux-x64");
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].sha256, "b".repeat(64));
    }

    #[test]
    fn rejects_bad_manifests() {
        // Wrong archive name for the declared version.
        let text = manifest_json("linux-x64", &[(".optimum/version", &"b".repeat(64), 7)]).replace(
            "Optimum-v0.3.19-linux-x64-overlay.tar.gz",
            "Optimum-v9.9.9-linux-x64-overlay.tar.gz",
        );
        assert!(parse_manifest(&text).is_none());

        // Uppercase hex and unprefixed hashes are not what the script writes.
        let text = manifest_json("linux-x64", &[("a", &"B".repeat(64), 1)]);
        assert!(parse_manifest(&text).is_none());
        let text = manifest_json("linux-x64", &[("a", &"b".repeat(64), 1)]).replace("sha256:", "");
        assert!(parse_manifest(&text).is_none());

        // Path traversal and absolute paths.
        let text = manifest_json("linux-x64", &[("../evil", &"b".repeat(64), 1)]);
        assert!(parse_manifest(&text).is_none());
        let text = manifest_json("linux-x64", &[("/etc/passwd", &"b".repeat(64), 1)]);
        assert!(parse_manifest(&text).is_none());
        let text = manifest_json("linux-x64", &[("a\\b", &"b".repeat(64), 1)]);
        assert!(parse_manifest(&text).is_none());

        // Empty file list vouches for nothing.
        let text = manifest_json("linux-x64", &[]);
        assert!(parse_manifest(&text).is_none());

        // Unknown platform.
        let text = manifest_json("osx-arm64", &[("a", &"b".repeat(64), 1)]);
        assert!(parse_manifest(&text).is_none());
    }

    #[test]
    fn drops_invalid_supported_versions() {
        let text = manifest_json("linux-x64", &[("a", &"b".repeat(64), 1)])
            .replace(r#"["1.22.7"]"#, r#"["1.22.7", "garbage"]"#);
        let manifest = parse_manifest(&text).expect("manifest should parse");
        assert_eq!(manifest.supported_game_versions, vec!["1.22.7"]);
    }

    #[test]
    fn version_naming_helpers() {
        assert!(is_optimum_version("1.22.7+optimum"));
        assert!(!is_optimum_version("1.22.7"));
        assert_eq!(optimum_version_name("1.22.7"), "1.22.7+optimum");
    }

    #[test]
    fn release_list_keeps_stable_versions_newest_first() {
        let body = r#"[
            {"tag_name": "v0.4.8"},
            {"tag_name": "v0.4.10"},
            {"tag_name": "v0.5.0-rc.1", "prerelease": true},
            {"tag_name": "nightly"},
            {"tag_name": "v0.4.8"},
            {"tag_name": "v0.3.9", "draft": true}
        ]"#;
        assert_eq!(release_versions(body), vec!["0.4.10", "0.4.8"]);
        assert!(release_versions("not json").is_empty());
        assert!(release_versions("[]").is_empty());
    }

    #[test]
    fn ndjson_reader_folds_progress_and_result() {
        let mut reader = OptimumOutputReader::default();
        reader.push_line(r#"{"type":"progress","progress":5}"#);
        assert_eq!(reader.last_progress, 5);
        reader.push_line(r#"{"type":"progress","progress":3}"#);
        assert_eq!(reader.last_progress, 5, "backwards ticks are dropped");
        reader.push_line(r#"{"type":"progress","progress":120}"#);
        assert_eq!(reader.last_progress, 99, "progress is clamped");
        reader.push_line(r#"{"type":"log","message":"hello"}"#);
        reader.push_line(r#"{"type":"result","ok":true}"#);
        assert_eq!(reader.finish(), Some(CliResult::Ok));
    }

    #[test]
    fn ndjson_reader_reads_failure_reasons() {
        let mut reader = OptimumOutputReader::default();
        reader.push_line(r#"{"type":"result","ok":false,"reason":"patch-conflict"}"#);
        assert_eq!(reader.finish(), Some(CliResult::Failed("patch-conflict")));

        let mut reader = OptimumOutputReader::default();
        reader.push_line(r#"{"type":"result","ok":false,"reason":"who knows"}"#);
        assert_eq!(reader.finish(), Some(CliResult::Failed("engine-internal")));

        let mut reader = OptimumOutputReader::default();
        reader.push_line("not json");
        assert_eq!(reader.finish(), None);
    }

    #[test]
    fn ndjson_reader_keeps_the_cli_failure_detail() {
        let mut reader = OptimumOutputReader::default();
        reader.push_line(
            r#"{"type":"result","ok":false,"reason":"patch-conflict","message":"failed to patch VintagestoryAPI.dll (exit 134): cairo-sharp"}"#,
        );
        assert_eq!(reader.finish(), Some(CliResult::Failed("patch-conflict")));
        assert_eq!(
            reader.failure_detail.as_deref(),
            Some("failed to patch VintagestoryAPI.dll (exit 134): cairo-sharp")
        );
    }

    fn environment_value(environment: &[(String, String)], key: &str) -> Option<String> {
        environment
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    }

    #[test]
    fn child_environment_leads_path_with_the_runtime_folder() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(DOTNET_MUXER), b"").unwrap();

        let environment = child_environment(dir.path());
        assert_eq!(
            environment_value(&environment, "DOTNET_ROOT"),
            Some(dir.path().to_string_lossy().into_owned())
        );
        let path = environment_value(&environment, "PATH").expect("PATH is always set");
        let mut entries = std::env::split_paths(&path);
        assert_eq!(
            entries.next().as_deref(),
            Some(dir.path()),
            "a bare `dotnet` lookup has to reach the launcher's runtime first"
        );
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        assert_eq!(
            entries.collect::<Vec<_>>(),
            std::env::split_paths(&inherited).collect::<Vec<_>>(),
            "the inherited search path is kept behind the runtime"
        );
    }

    #[test]
    fn child_path_is_unchanged_without_a_muxer_in_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        assert_eq!(
            child_path(dir.path()),
            inherited.to_string_lossy().into_owned(),
            "a system root that keeps its muxer elsewhere must not shadow the host path"
        );
    }

    #[test]
    fn seeds_the_api_patcher_lib_from_the_game_folder() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("Lib")).unwrap();
        fs::write(
            dir.path().join("Lib").join(API_PATCHER_LIB_ASSEMBLY),
            b"assembly",
        )
        .unwrap();

        seed_api_patcher_lib(dir.path()).unwrap();
        assert_eq!(
            fs::read(
                dir.path()
                    .join(OPTIMUM_STATE_FOLDER)
                    .join("vanilla")
                    .join("Lib")
                    .join(API_PATCHER_LIB_ASSEMBLY)
            )
            .unwrap(),
            b"assembly"
        );

        // An existing copy is left alone: an update must not overwrite state
        // the previous patch run already recorded.
        fs::write(
            dir.path()
                .join(OPTIMUM_STATE_FOLDER)
                .join("vanilla")
                .join("Lib")
                .join(API_PATCHER_LIB_ASSEMBLY),
            b"seeded",
        )
        .unwrap();
        seed_api_patcher_lib(dir.path()).unwrap();
        assert_eq!(
            fs::read(
                dir.path()
                    .join(OPTIMUM_STATE_FOLDER)
                    .join("vanilla")
                    .join("Lib")
                    .join(API_PATCHER_LIB_ASSEMBLY)
            )
            .unwrap(),
            b"seeded"
        );
    }

    #[test]
    fn seeding_is_a_noop_without_the_game_lib() {
        let dir = tempfile::tempdir().unwrap();
        seed_api_patcher_lib(dir.path()).unwrap();
        assert!(!dir.path().join(OPTIMUM_STATE_FOLDER).exists());
    }

    #[test]
    fn run_outcomes_follow_the_contract() {
        assert!(read_run_outcome(Some(0), Some(CliResult::Ok), None).is_ok());
        assert_eq!(
            read_run_outcome(Some(0), None, None),
            Err("no-result"),
            "exit 0 without a terminal result is not a success"
        );
        assert_eq!(
            read_run_outcome(Some(2), Some(CliResult::Ok), None),
            Err("bad-input")
        );
        assert_eq!(
            read_run_outcome(Some(1), Some(CliResult::Failed("assemble-failed")), None),
            Err("assemble-failed")
        );
        assert_eq!(
            read_run_outcome(None, Some(CliResult::Ok), Some(RunStop::TimedOut)),
            Err("timed-out")
        );
        assert_eq!(
            read_run_outcome(None, Some(CliResult::Ok), Some(RunStop::Cancelled)),
            Err("cancelled")
        );
    }

    fn write_overlay_archive(root: &Path, files: &[(&str, &[u8])]) -> PathBuf {
        let archive_path = root.join("overlay.tar.gz");
        let file = File::create(&archive_path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, bytes) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    format!("Optimum-v0.3.19-linux-x64-overlay/{path}"),
                    *bytes,
                )
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        archive_path
    }

    #[test]
    fn extracts_steps_into_wrapper_and_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let body = b"hello".to_vec();
        let archive = write_overlay_archive(dir.path(), &[(".optimum/version", &body)]);
        let stage = dir.path().join("stage");
        let root = extract_overlay(&archive, &stage).unwrap();
        assert!(root.ends_with("Optimum-v0.3.19-linux-x64-overlay"));
        assert_eq!(fs::read(root.join(".optimum/version")).unwrap(), body);

        let digest = hex_lower(Sha256::digest(&body).as_slice());
        let manifest = OptimumManifest {
            manifest_version: 1,
            optimum_version: "0.3.19".to_string(),
            supported_game_versions: vec!["1.22.7".to_string()],
            rid: "linux-x64".to_string(),
            archive: OptimumArchive {
                filename: "Optimum-v0.3.19-linux-x64-overlay.tar.gz".to_string(),
                size: 1,
                sha256: "a".repeat(64),
            },
            targets: vec![],
            files: vec![OptimumFile {
                path: ".optimum/version".to_string(),
                size: body.len() as u64,
                sha256: digest.clone(),
            }],
        };
        assert!(verify_staged_overlay(&root, &manifest).is_ok());

        // The root manifest is allowed unlisted.
        let mut f = File::create(root.join("optimum-manifest.json")).unwrap();
        f.write_all(b"{}").unwrap();
        assert!(verify_staged_overlay(&root, &manifest).is_ok());

        // Anything else unlisted fails.
        fs::write(root.join("extra.dll"), b"x").unwrap();
        assert!(verify_staged_overlay(&root, &manifest).is_err());
        fs::remove_file(root.join("extra.dll")).unwrap();

        // A tampered file fails.
        fs::write(root.join(".optimum/version"), b"tampered").unwrap();
        assert!(verify_staged_overlay(&root, &manifest).is_err());
    }

    #[test]
    fn rejects_archives_with_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("unsafe.tar.gz");
        let file = File::create(&archive_path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        header.set_cksum();
        // A backslash is a legal filename character on unix, and the packaging
        // format never produces one; the extractor refuses it.
        builder
            .append_data(&mut header, "optimum/a\\b", &b"x"[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();

        let stage = dir.path().join("stage");
        assert!(extract_overlay(&archive_path, &stage).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_a_fake_cli_and_folds_its_output() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("optimum");
        fs::write(
            &cli,
            "#!/bin/sh\necho '{\"type\":\"progress\",\"progress\":10}'\necho '{\"type\":\"result\",\"ok\":true}'\nexit 0\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&cli).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&cli, permissions).unwrap();

        let result = run_optimum_cli(
            &cli,
            &[],
            dir.path(),
            dir.path(),
            CancellationToken::new(),
            None,
        )
        .await;
        assert!(result.is_ok(), "fake CLI should succeed: {result:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_cli_without_result_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("optimum");
        fs::write(&cli, "#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = fs::metadata(&cli).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&cli, permissions).unwrap();

        let result = run_optimum_cli(
            &cli,
            &[],
            dir.path(),
            dir.path(),
            CancellationToken::new(),
            None,
        )
        .await;
        assert_eq!(
            result.unwrap_err().message,
            "no-result",
            "exit 0 without a terminal result must fail"
        );
    }

    /// Exercises the real published overlay end to end: manifest parse,
    /// archive download and hash check, extraction, and per-file verification.
    /// Network-dependent, so ignored by default; run with
    /// `cargo test optimum::tests::real -- --ignored`.
    #[tokio::test]
    #[ignore = "network"]
    async fn real_overlay_downloads_extracts_and_verifies() {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent("StoryForge/test")
            .build()
            .unwrap();
        let rid = "linux-x64";
        let manifest_text = client
            .get(format!(
                "https://github.com/StratumServer/Optimum/releases/latest/download/optimum-manifest-{rid}.json"
            ))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let manifest = parse_manifest(&manifest_text).expect("real manifest should parse");
        assert_eq!(manifest.rid, rid);
        assert!(!manifest.files.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join(&manifest.archive.filename);
        download_archive(
            &client,
            &ArchiveDownload {
                url: &archive_url(&manifest.optimum_version, &manifest.archive.filename),
                dest: &archive_path,
                expected_size: manifest.archive.size,
                expected_sha256: &manifest.archive.sha256,
                max_bytes: MAX_ARCHIVE_BYTES,
                product: "Optimum",
                archive: "overlay archive",
            },
            &CancellationToken::new(),
            |_, _| {},
        )
        .await
        .expect("archive should download and hash-check");

        let stage = dir.path().join("staging");
        let root = extract_overlay(&archive_path, &stage).expect("overlay should extract");
        verify_staged_overlay(&root, &manifest).expect("every staged file should verify");
    }
}
