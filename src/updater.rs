//! Self-update against the GitHub releases of this app's repository.
//!
//! The sidebar footer offers two controls: *check for updates*, which asks
//! GitHub for the newest release, and *update*, which downloads that
//! release's asset for the current platform, verifies it against the
//! checksums the release workflow published, swaps it in for the running
//! installation, and restarts the app onto the new version.
//!
//! # Threading
//!
//! Every step is blocking I/O — an HTTP fetch, a download, `ditto` or `tar`
//! extraction, a filesystem swap — so none of it may run on the GPUI main
//! thread, and it would rather not occupy GPUI's shared background pool
//! either. [`check_latest`] and [`install`] are therefore called from a
//! dedicated [`std::thread`] and report back through an unbounded channel,
//! the same shape the agent sessions in `claude.rs` and `pi.rs` use: the UI
//! task awaits the channel with `recv().await`, which yields at await points
//! instead of blocking the main thread.
//!
//! # What gets replaced
//!
//! A macOS build runs from a `MultiCoder.app` bundle, so an update downloads
//! the release zip, extracts the new bundle beside it, renames the running
//! bundle aside to `<name>.app.old` and moves the new one into its place.
//! Relaunching goes through a detached shell that waits for this process to
//! exit and then opens the new bundle with `open -n`, so LaunchServices
//! registers the fresh instance the normal way. A Linux build is a bare
//! binary: its update copies the new binary next to the old one and renames
//! it into place — a same-directory rename, which is atomic and works across
//! filesystems — then `exec`s it, replacing the process image in place.
//!
//! The replaced installation stays at its `.old` backup path so a restart
//! that cannot be triggered can be undone by hand; the next launch removes
//! it ([`cleanup_after_update`]).
//!
//! # Failure handling
//!
//! A failed check or install leaves the running version untouched and is
//! reported to the UI as a failure with a retry; nothing here panics or
//! unwinds across the thread boundary. The download is hashed while it
//! streams, so a corrupt or tampered asset is rejected before anything is
//! extracted or swapped.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
// `Command::exec` swaps the running process for the updated binary on Linux.
// The trait providing it is unix-only and only the non-macOS `restart_into`
// uses it, so the import is gated the same way — an ungated import would be
// unused (and warn) on macOS.
#[cfg(not(target_os = "macos"))]
use std::os::unix::process::CommandExt;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

/// The GitHub API endpoint for the newest published (non-prerelease,
/// non-draft) release of `zikasak/multicoder`. Returns 404 while the
/// repository has no release yet.
const LATEST_RELEASE_API: &str = "https://api.github.com/repos/zikasak/multicoder/releases/latest";

/// GitHub rejects API requests that do not identify a user agent.
const USER_AGENT: &str = "MultiCoder-updater";

/// The suffix the CI workflow gives its release assets, per platform. The
/// workflow only builds macOS arm64 and Linux x86_64; other platforms find
/// no asset and are told so.
#[cfg(target_os = "macos")]
const ASSET_SUFFIX: &str = "-macos-arm64.zip";
#[cfg(not(target_os = "macos"))]
const ASSET_SUFFIX: &str = "-linux-x86_64.tar.gz";

/// What the sidebar's update control is currently doing or showing.
#[derive(Debug)]
pub enum UpdateState {
    /// Never checked; the footer offers the check.
    Idle,
    /// A check is in flight.
    Checking,
    /// The running build is the newest release.
    UpToDate,
    /// A newer release exists; the footer offers to install it.
    Available { release: ReleaseInfo },
    /// The download is in flight; `percent` stays `None` until the first
    /// progress report arrives.
    Downloading {
        release: ReleaseInfo,
        percent: Option<u8>,
    },
    /// The check or install failed. `release` carries the pending release
    /// when the failure happened while installing it, so a retry can go
    /// straight back to downloading it instead of checking again.
    Failed {
        message: String,
        release: Option<ReleaseInfo>,
    },
}

/// The version this build was compiled as, straight from `Cargo.toml`.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// A release newer than the running build: what to install and where it
/// comes from.
#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    /// The release version, e.g. `0.2.0` — the tag's `v` prefix stripped.
    pub version: String,
    /// The release asset for this platform, e.g.
    /// `MultiCoder-0.2.0-macos-arm64.zip`.
    pub asset_name: String,
    /// Where the asset downloads from.
    pub asset_url: String,
}

/// What the install and check threads stream back to the UI.
pub enum UpdateEvent {
    /// The outcome of a release check: `Ok(None)` means the running build is
    /// current (or no release exists yet), `Ok(Some(..))` a newer release,
    /// `Err(..)` the check itself failed.
    Checked(Result<Option<ReleaseInfo>, String>),
    /// The download's percent complete so far.
    Progress(u8),
    /// The install could not be completed. A successful install replaces the
    /// process before this can fire, so only failures arrive here.
    Done(String),
}

/// The path this process replaces to update itself: the `.app` bundle
/// enclosing the executable on macOS, the bare executable elsewhere. `None`
/// when there is nothing to replace — a `cargo run` build sits outside any
/// bundle — and the UI hides its update controls.
pub fn install_target() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(target_os = "macos")]
    {
        // The executable sits at <bundle>/Contents/MacOS/<name>.
        let bundle = exe.parent()?.parent()?.parent()?;
        bundle
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            .then(|| bundle.to_path_buf())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(exe)
    }
}

/// The path a replaced installation is parked at while the new one is tried:
/// the old bundle or binary, renamed next to its replacement.
fn backup_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("multicoder");
    target.with_file_name(format!("{name}.old"))
}

/// Queries GitHub for the newest release and compares it with the running
/// version. `Ok(None)` means the build is current — including the repository
/// having no published release yet, which cannot be newer than anything —
/// and `Ok(Some(release))` carries the asset to install.
pub fn check_latest() -> Result<Option<ReleaseInfo>, String> {
    let response = ureq::get(LATEST_RELEASE_API)
        .header("User-Agent", USER_AGENT)
        .config()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .call();
    let response = match response {
        Ok(response) => response,
        // The repository has no published release yet; nothing can be newer.
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(err) => return Err(format!("could not reach GitHub: {err}")),
    };
    let mut body = response.into_body();
    let text = body
        .read_to_string()
        .map_err(|err| format!("could not read the GitHub response: {err}"))?;
    let release: Value = serde_json::from_str(&text)
        .map_err(|err| format!("could not parse the GitHub response: {err}"))?;
    release_update(&release)
}

/// Pulls the update decision out of a parsed GitHub release payload: the
/// tag's version against the compiled-in one, then the asset for this
/// platform. Split out from [`check_latest`] so the parsing is testable
/// without a network.
fn release_update(release: &Value) -> Result<Option<ReleaseInfo>, String> {
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or("the release carries no tag")?;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let latest = semver::Version::parse(version)
        .map_err(|err| format!("the release tag `{tag}` is not a version: {err}"))?;
    let current = semver::Version::parse(current_version())
        .expect("CARGO_PKG_VERSION is always valid semver");
    if latest <= current {
        return Ok(None);
    }
    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .ok_or("the release carries no assets")?;
    let asset = assets
        .iter()
        .find(|asset| {
            asset
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.ends_with(ASSET_SUFFIX))
        })
        .ok_or("this platform has no release asset")?;
    let asset_name = asset
        .get("name")
        .and_then(Value::as_str)
        .ok_or("the asset carries no name")?;
    let asset_url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or("the asset carries no download URL")?;
    Ok(Some(ReleaseInfo {
        version: version.to_string(),
        asset_name: asset_name.to_string(),
        asset_url: asset_url.to_string(),
    }))
}

/// Finds an asset's checksum in a release's `SHA256SUMS.txt` content. The
/// workflow writes one `<sha256>  <file name>` line per asset.
fn find_checksum(sums: &str, asset_name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (hash, name) = (fields.next()?, fields.next()?);
        (name == asset_name).then(|| hash.to_ascii_lowercase())
    })
}

/// Downloads the release asset, verifies it, swaps it in for the running
/// installation and restarts the app onto the new version. Runs on the
/// caller's thread — the UI hands it a dedicated one — and reports progress
/// and any failure over `events`.
pub fn install(info: &ReleaseInfo, events: mpsc::UnboundedSender<UpdateEvent>) {
    // A successful install replaces this process before returning, so the
    // event only ever reports a failure.
    if let Err(message) = install_inner(info, &events) {
        let _ = events.send(UpdateEvent::Done(message));
    }
}

/// The whole install pipeline; see the module docs for what each step does.
fn install_inner(
    info: &ReleaseInfo,
    events: &mpsc::UnboundedSender<UpdateEvent>,
) -> Result<(), String> {
    let target = install_target().ok_or("this build cannot update itself")?;

    // Stage under a pid-suffixed directory so two running instances never
    // share one. An earlier attempt of this instance may have left files
    // behind; start from a clean slate.
    let staging = std::env::temp_dir().join(format!("multicoder-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)
        .map_err(|err| format!("could not create the staging directory: {err}"))?;

    // Download the asset, hashing it on the way so the checksum can be
    // verified without reading the file a second time.
    let asset = staging.join(&info.asset_name);
    let hash = download_asset(info, &asset, events)?;

    // Verify against the checksums the release workflow published beside
    // the assets; a mismatch means a corrupt or tampered download.
    let sums_url = info
        .asset_url
        .rsplit_once('/')
        .map(|(dir, _)| format!("{dir}/SHA256SUMS.txt"))
        .ok_or("the asset URL is malformed")?;
    let sums = fetch_text(&sums_url)?;
    let expected = find_checksum(&sums, &info.asset_name)
        .ok_or_else(|| format!("the release lists no checksum for {}", info.asset_name))?;
    if hash != expected {
        return Err(format!(
            "{} failed its checksum — the download is corrupt",
            info.asset_name
        ));
    }

    // Unpack beside the download.
    let unpacked = staging.join("unpacked");
    fs::create_dir_all(&unpacked)
        .map_err(|err| format!("could not create the unpack directory: {err}"))?;
    #[cfg(target_os = "macos")]
    {
        // `ditto` extracts the zip while preserving the bundle's structure,
        // code signature and resource forks.
        let asset = asset.to_string_lossy().into_owned();
        let unpacked = unpacked.to_string_lossy().into_owned();
        run("ditto", &["-x", "-k", &asset, &unpacked])?;
        let new_bundle = Path::new(&unpacked).join("MultiCoder.app");
        if !new_bundle.join("Contents/MacOS/multicoder").is_file() {
            return Err("the release asset does not contain a MultiCoder.app bundle".into());
        }
        swap_in(&target, &new_bundle)?;
        restart_into(&target)?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let asset = asset.to_string_lossy().into_owned();
        let unpacked = unpacked.to_string_lossy().into_owned();
        run("tar", &["-xzf", &asset, "-C", &unpacked])?;
        let new_binary = Path::new(&unpacked).join("multicoder-linux-x86_64/multicoder");
        if !new_binary.is_file() {
            return Err("the release asset does not contain the multicoder binary".into());
        }
        swap_in(&target, &new_binary)?;
        restart_into(&target)?;
    }
    Ok(())
}

/// Streams the asset to `dest`, reporting percent complete over `events`,
/// and returns the SHA-256 of what landed on disk.
fn download_asset(
    info: &ReleaseInfo,
    dest: &Path,
    events: &mpsc::UnboundedSender<UpdateEvent>,
) -> Result<String, String> {
    let response = ureq::get(&info.asset_url)
        .header("User-Agent", USER_AGENT)
        .config()
        .timeout_connect(Some(Duration::from_secs(15)))
        // A stalled read fails the download instead of hanging it forever;
        // the total transfer time is deliberately unbounded.
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .call()
        .map_err(|err| format!("could not download {}: {err}", info.asset_name))?;

    let body = response.into_body();
    let total = body.content_length().unwrap_or(0);
    let mut file = fs::File::create(dest)
        .map_err(|err| format!("could not create {}: {err}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut reader = body.into_reader();
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut downloaded = 0_u64;
    let mut reported = 0_u8;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|err| format!("the download of {} failed: {err}", info.asset_name))?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|err| format!("could not write {}: {err}", dest.display()))?;
        hasher.update(&buffer[..read]);
        downloaded += read as u64;
        if let Some(percent) = (downloaded * 100)
            .checked_div(total)
            .map(|percent| percent.min(100) as u8)
            && percent > reported
        {
            reported = percent;
            let _ = events.send(UpdateEvent::Progress(percent));
        }
    }
    drop(file);
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Fetches a small text file — the release checksums — with a short
/// overall timeout.
fn fetch_text(url: &str) -> Result<String, String> {
    let response = ureq::get(url)
        .header("User-Agent", USER_AGENT)
        .config()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .call()
        .map_err(|err| format!("could not fetch the release checksums: {err}"))?;
    let mut body = response.into_body();
    body.read_to_string()
        .map_err(|err| format!("could not read the release checksums: {err}"))
}

/// Runs a packaging tool (`ditto` or `tar`) and turns a non-zero exit into
/// an error carrying its stderr.
fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|err| format!("could not run {program}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{program} failed: {}", stderr.trim()));
    }
    Ok(())
}

/// Moves `new_path` in for the running installation at `target`, parking the
/// replaced files at [`backup_path`]. If the move fails, the old installation
/// is put back so the app still runs.
fn swap_in(target: &Path, new_path: &Path) -> Result<(), String> {
    let backup = backup_path(target);
    // An older backup left by a previous update gives way to this one.
    if backup.is_dir() {
        let _ = fs::remove_dir_all(&backup);
    } else {
        let _ = fs::remove_file(&backup);
    }
    fs::rename(target, &backup)
        .map_err(|err| format!("could not move the running installation aside: {err}"))?;
    let placed = place_new_contents(target, new_path);
    if let Err(err) = placed {
        // Put the old installation back so the app still runs.
        let _ = fs::rename(&backup, target);
        return Err(format!("could not install the new version: {err}"));
    }
    Ok(())
}

/// Moves the extracted `new_path` in for `target`. On macOS the new bundle is
/// renamed into place — the staging directory and any bundle on the same
/// volume, so the rename is atomic. A bundle on another volume (an external
/// drive, say) cannot be renamed to, so `ditto` copies it there instead,
/// preserving structure and signature. Elsewhere the staging directory can
/// live on another filesystem (a tmpfs `/tmp`, say), so the new binary is
/// copied next to the target first and moved in with a same-directory
/// rename: atomic, and filesystem-independent. `fs::copy` carries the
/// executable bit over.
fn place_new_contents(target: &Path, new_path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        match fs::rename(new_path, target) {
            Ok(()) => Ok(()),
            // EXDEV: the bundle lives on another volume; copy it there.
            Err(err) if err.raw_os_error() == Some(18) => {
                let new_path = new_path.to_string_lossy().into_owned();
                let target = target.to_string_lossy().into_owned();
                run("ditto", &[&new_path, &target])
            }
            Err(err) => Err(err.to_string()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let staged = target.with_file_name(format!(
            "{}.new",
            target
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("multicoder")
        ));
        let result = fs::copy(new_path, &staged).and_then(|_| fs::rename(&staged, target));
        let _ = fs::remove_file(&staged);
        result.map_err(|err| err.to_string())
    }
}

/// Wraps a path for `/bin/sh -c`, so spaces and quotes in it survive.
#[cfg(target_os = "macos")]
fn shell_quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

/// Hands the running app over to the new version: a detached shell waits
/// for this process to exit and then opens the new bundle through
/// LaunchServices, which registers the fresh instance the normal way.
/// `open -n` starts it even while the old instance is still shutting down.
/// Never returns on success — the process exits right after spawning.
#[cfg(target_os = "macos")]
fn restart_into(bundle: &Path) -> Result<(), String> {
    let command = format!(
        "sleep 0.5; open -n {}",
        shell_quote(&bundle.to_string_lossy())
    );
    Command::new("/bin/sh")
        .args(["-c", &command])
        .spawn()
        .map_err(|err| {
            format!("the update is installed, but the app could not be restarted: {err}")
        })?;
    std::process::exit(0);
}

/// Replaces this process with the new binary: `exec` swaps the process
/// image in place, so no window exists in which two instances run. Never
/// returns on success.
#[cfg(not(target_os = "macos"))]
fn restart_into(exe: &Path) -> Result<(), String> {
    // `exec` hands back the `std::io::Error` directly rather than a `Result`,
    // and only ever does so on failure — on success the process image has
    // already been replaced and this line is never reached.
    let err = Command::new(exe).exec();
    Err(format!(
        "the update is installed, but the app could not be restarted: {err} — \
         open MultiCoder again to run the new version"
    ))
}

/// Removes the backup a previous update left behind — the replaced bundle
/// or binary parked at `<name>.old` next to this installation. Called once
/// at startup, when the new version is already running.
pub fn cleanup_after_update() {
    let Some(target) = install_target() else {
        return;
    };
    let backup = backup_path(&target);
    if backup.is_dir() {
        let _ = fs::remove_dir_all(backup);
    } else {
        let _ = fs::remove_file(backup);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The running build's version, as a parsed semver.
    fn current() -> semver::Version {
        semver::Version::parse(current_version()).expect("CARGO_PKG_VERSION is valid semver")
    }

    /// A version one patch above the running build — always "newer",
    /// whatever version the test binary was compiled as.
    fn newer() -> semver::Version {
        let mut version = current();
        version.patch += 1;
        version
    }

    /// A GitHub release payload shaped like the real API's: a `tag_name`
    /// and the asset list, with the one asset CI would publish for this
    /// platform.
    fn payload(tag: &str, asset_name: &str) -> Value {
        serde_json::json!({
            "tag_name": tag,
            "assets": [
                {
                    "name": asset_name,
                    "browser_download_url": format!("https://example.com/{asset_name}"),
                }
            ],
        })
    }

    /// The platform's CI asset name for a version, e.g.
    /// `MultiCoder-0.2.0-macos-arm64.zip`.
    fn platform_asset(version: &semver::Version) -> String {
        format!("MultiCoder-{version}{ASSET_SUFFIX}")
    }

    #[test]
    fn newer_releases_are_offered_with_their_platform_asset() {
        let version = newer();
        let asset = platform_asset(&version);
        // Tags arrive with or without the `v` prefix; both must parse.
        for tag in [format!("v{version}"), version.to_string()] {
            let update = release_update(&payload(&tag, &asset)).expect("check should succeed");
            let update = update.expect("a newer release should be offered");
            assert_eq!(update.version, version.to_string());
            assert_eq!(update.asset_name, asset);
            assert_eq!(update.asset_url, format!("https://example.com/{asset}"));
        }
    }

    #[test]
    fn current_and_older_releases_are_no_update() {
        // Equal or older must never be offered: no reinstall, no downgrade.
        let older = semver::Version::new(
            current().major,
            current().minor,
            current().patch.saturating_sub(1),
        );
        for version in [current(), older] {
            let asset = platform_asset(&version);
            let update = release_update(&payload(&format!("v{version}"), &asset))
                .expect("check should succeed");
            assert!(
                update.is_none(),
                "{version} should not be offered as an update"
            );
        }
    }

    #[test]
    fn unusable_releases_are_reported_as_errors() {
        // An asset for another platform: nothing installable here.
        let other = payload(&format!("v{}", newer()), "some-other-platform.tar.gz");
        assert!(release_update(&other).is_err());
        // A tag that is not a version at all.
        let garbage = payload("not-a-version", &platform_asset(&newer()));
        assert!(release_update(&garbage).is_err());
    }

    #[test]
    fn checksums_are_found_by_asset_name() {
        let sums = "aaa111  MultiCoder-0.2.0-macos-arm64.zip\n\
                    bbb222  multicoder-0.2.0-linux-x86_64.tar.gz\n\
                    ccc333  SHA256SUMS.txt\n";
        assert_eq!(
            find_checksum(sums, "MultiCoder-0.2.0-macos-arm64.zip").as_deref(),
            Some("aaa111")
        );
        // Hashes are compared case-insensitively against the download's.
        assert_eq!(
            find_checksum(sums, "multicoder-0.2.0-linux-x86_64.tar.gz").as_deref(),
            Some("bbb222")
        );
        assert_eq!(find_checksum(sums, "missing.zip"), None);
    }

    /// A failed install — the extracted version cannot be moved in — must
    /// leave the running installation exactly as it was: this is what keeps
    /// a bad update from bricking the app.
    #[test]
    fn a_failed_install_restores_the_running_installation() {
        let dir = std::env::temp_dir().join(format!("multicoder-swap-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // The "running installation": a bundle directory on macOS, a bare
        // binary file elsewhere — whichever shape `install_target` returns.
        #[cfg(target_os = "macos")]
        let target = {
            let bundle = dir.join("MultiCoder.app");
            fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
            fs::write(bundle.join("Contents/MacOS/multicoder"), b"old").unwrap();
            bundle
        };
        #[cfg(not(target_os = "macos"))]
        let target = {
            let exe = dir.join("multicoder");
            fs::write(&exe, b"old").unwrap();
            exe
        };

        // Nothing was extracted, so moving the new version in must fail.
        let missing = dir.join("does-not-exist");
        assert!(
            swap_in(&target, &missing).is_err(),
            "a missing new version should fail the swap"
        );

        // The old installation is back in place, untouched.
        #[cfg(target_os = "macos")]
        let marker = target.join("Contents/MacOS/multicoder");
        #[cfg(not(target_os = "macos"))]
        let marker = target.clone();
        assert_eq!(fs::read(marker).unwrap(), b"old");

        fs::remove_dir_all(&dir).ok();
    }

    /// Live check against the GitHub API: the request itself — TLS, headers,
    /// timeouts — is the part the offline tests cannot exercise. Runs only
    /// with `cargo test -- --ignored`; needs network access.
    #[test]
    #[ignore]
    fn live_check_latest() {
        if let Err(message) = check_latest() {
            panic!("the release check failed: {message}");
        }
    }
}
