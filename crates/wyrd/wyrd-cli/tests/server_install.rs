//! `wyrd server install` against a mock release service.
//!
//! A [`MockServer`] stands in for the GitHub releases API and its asset
//! downloads, and a fixed test key stands in for the release signing key, so
//! these prove release selection, signature and digest verification, embedded
//! SPA payload verification (`wyrd-server check-spa`), and failure-safe
//! replacement without live GitHub access.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

use ed25519_dalek::{Signer, SigningKey};
use semver::Version;
use sha2::{Digest, Sha256};
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_cli::server::ServerInstaller;

/// Host target every mock release publishes a bundle for.
const TARGET: &str = "x86_64-unknown-linux-gnu";

/// A change that breaks one mock release in a specific way.
type Corruption<'a> = dyn Fn(&mut MockRelease) + 'a;

/// Fixed release signing key for the mock release service.
fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

/// One mock release: its tag, flags, and published assets.
struct MockRelease {
    /// Release tag, such as `v0.2.0`.
    tag: &'static str,
    /// Whether GitHub marks the release a draft.
    draft: bool,
    /// Whether GitHub marks the release a prerelease.
    prerelease: bool,
    /// Asset names and bytes published on the release.
    assets: Vec<(String, Vec<u8>)>,
}

/// Build a gzipped single-executable server bundle whose `wyrd-server` prints
/// `version` normally and handles `check-spa` according to `embedded_spa`,
/// after `edit` alters the staged content root.
///
/// # Panics
/// Panics when the scratch directory or system `tar` fails.
fn bundle_with(version: &str, embedded_spa: bool, edit: impl Fn(&Path)) -> Vec<u8> {
    let work = tempfile::tempdir().expect("scratch directory");
    let content = work.path().join("content");
    std::fs::create_dir_all(&content).expect("content directory");
    let binary = content.join("wyrd-server");
    let check_branch = if embedded_spa {
        "  check-spa)\n    echo 'Embedded SPA assets verified.'\n    exit 0\n    ;;\n"
    } else {
        "  check-spa)\n    echo 'wyrd-server: fatal error: embedded SPA root `/` returned 503 Service Unavailable (expected 200 OK)' >&2\n    exit 70\n    ;;\n"
    };
    std::fs::write(
        &binary,
        format!("#!/bin/sh\ncase \"$1\" in\n{check_branch}esac\necho wyrd-server {version}\n"),
    )
    .expect("binary");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).expect("binary mode");
    edit(&content);
    let archive = work.path().join("bundle.tar.gz");
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&content)
        .arg(".")
        .status()
        .expect("tar runs");
    assert!(status.success(), "tar packs the bundle");
    std::fs::read(archive).expect("bundle bytes")
}

/// A complete embedded-SPA bundle of `version`.
///
/// # Panics
/// Panics when [`bundle_with`] does.
fn bundle(version: &str) -> Vec<u8> {
    bundle_with(version, true, |_| {})
}

/// Remove the bundle-relative file or directory `file` under `content`.
///
/// # Panics
/// Panics when it does not exist or cannot be removed.
fn remove(content: &Path, file: &str) {
    let path = content.join(file);
    if path.is_dir() {
        std::fs::remove_dir_all(path).expect("remove payload directory");
    } else {
        std::fs::remove_file(path).expect("remove payload file");
    }
}

/// Extract a bundle of `version` straight into `versions/<version>` under
/// `root`, as an earlier install would have, after `edit` alters it.
///
/// # Panics
/// Panics when the directory cannot be created or `tar` fails.
fn cache(root: &Path, version: &str, embedded_spa: bool, edit: impl Fn(&Path)) {
    let dir = root.join("versions").join(version);
    std::fs::create_dir_all(&dir).expect("cached version directory");
    let archive = root.join(format!(".cache-{version}.tar.gz"));
    std::fs::write(&archive, bundle_with(version, embedded_spa, |_| {})).expect("cached bundle");
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&dir)
        .status()
        .expect("tar runs");
    assert!(status.success(), "tar extracts the cached bundle");
    std::fs::remove_file(archive).expect("remove cached bundle");
    edit(&dir);
}

/// Assert no leftover `.staging-*` directories remain under `root`.
///
/// # Panics
/// Panics when any staging directory was left behind.
fn assert_no_staging_dirs(root: &Path) {
    let leftover: Vec<_> = std::fs::read_dir(root)
        .expect("install root readable")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".staging-"))
        .map(|entry| entry.path())
        .collect();
    assert!(leftover.is_empty(), "leftover staging dirs: {leftover:?}");
}

/// A correctly signed release of `version` for [`TARGET`].
fn signed_release(tag: &'static str) -> MockRelease {
    let name = format!("wyrd-server-{TARGET}.tar.gz");
    let bytes = bundle(tag.trim_start_matches('v'));
    let sums = format!("{:x}  {name}\n", Sha256::digest(&bytes)).into_bytes();
    let signature = signing_key().sign(&sums).to_bytes().to_vec();
    MockRelease {
        tag,
        draft: false,
        prerelease: false,
        assets: vec![
            (name, bytes),
            ("checksums.txt".to_owned(), sums),
            ("checksums.txt.sig".to_owned(), signature),
        ],
    }
}

/// Serve `releases` from `server` in GitHub's releases API shape.
async fn mount(server: &MockServer, releases: &[MockRelease]) {
    let mut listing = Vec::new();
    for release in releases {
        let mut assets = Vec::new();
        for (name, bytes) in &release.assets {
            let route = format!("/download/{}/{name}", release.tag);
            Mock::given(method("GET"))
                .and(path(route.clone()))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
                .mount(server)
                .await;
            assets.push(serde_json::json!({
                "name": name,
                "browser_download_url": format!("{}{route}", server.uri()),
            }));
        }
        listing.push(serde_json::json!({
            "tag_name": release.tag,
            "draft": release.draft,
            "prerelease": release.prerelease,
            "assets": assets,
        }));
    }
    Mock::given(method("GET"))
        .and(path("/releases"))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing))
        .mount(server)
        .await;
}

/// An installer for `cli_version` against `server`, installing under `root`.
///
/// # Panics
/// Panics when the installer cannot be constructed.
fn installer(server: &MockServer, root: &Path, cli_version: &str) -> ServerInstaller {
    ServerInstaller::new(
        Url::parse(&format!("{}/releases", server.uri())).expect("mock releases URL"),
        signing_key().verifying_key(),
        root.to_path_buf(),
        Version::parse(cli_version).expect("CLI version"),
        TARGET,
    )
    .expect("installer")
}

/// Run the active installation's `wyrd-server` and return what it printed.
///
/// # Panics
/// Panics when no complete installation is active or the binary does not run.
fn run_installed(installer: &ServerInstaller) -> String {
    let installed = installer
        .installed()
        .expect("a complete active installation")
        .expect("an active installation");
    let output = Command::new(installed.binary())
        .output()
        .expect("installed server runs");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// The newest stable, non-draft release by version is installed and run;
/// prereleases, drafts, and newer-by-date older versions are not selected,
/// and an incompatible newest release is refused before download. The
/// install root lies in a config directory that does not exist yet, which
/// installation creates private to the user whatever the umask, so a saved
/// login can later be stored there. A complete cached version activates
/// without downloading its bundle again.
///
/// # Panics
/// Panics when a different release is selected, the refusal differs, or the
/// created config directory is accessible to other users.
#[tokio::test]
async fn server_install_selects_latest_stable() {
    let server = MockServer::start().await;
    let mut prerelease = signed_release("v0.3.0-rc.1");
    prerelease.prerelease = true;
    let mut draft = signed_release("v0.4.0");
    draft.draft = true;
    mount(
        &server,
        &[
            signed_release("v0.2.0"),
            prerelease,
            draft,
            signed_release("v0.2.3"),
            signed_release("v0.1.9"),
        ],
    )
    .await;
    let home = tempfile::tempdir().expect("config home");
    let root = home.path().join("wyrd/server");

    let compatible = installer(&server, &root, "0.2.1");
    let installed = compatible.install().await.expect("install succeeds");
    assert_eq!(installed.version, Version::new(0, 2, 3));
    assert_eq!(
        serde_json::to_value(&installed).expect("install result serializes"),
        serde_json::json!({ "version": "0.2.3", "dir": installed.dir }),
        "`server install --format json` prints exactly the installed version and directory"
    );
    assert_eq!(run_installed(&compatible), "wyrd-server 0.2.3");
    assert!(
        !installed.dir.join("ui").exists(),
        "no retired ui/ directory"
    );
    let config_mode = std::fs::metadata(home.path().join("wyrd"))
        .expect("config directory created")
        .permissions()
        .mode();
    assert_eq!(
        config_mode & 0o077,
        0,
        "config directory mode {config_mode:o}"
    );

    let incompatible = installer(&server, &root, "0.1.0");
    let refused = incompatible
        .install()
        .await
        .expect_err("an incompatible CLI refuses the newest release");
    assert_eq!(refused.code(), "WYRD_CLI_409_SERVER_VERSION_INCOMPATIBLE");
    assert!(refused.to_string().contains("0.2.3"), "{refused}");
    assert_eq!(run_installed(&incompatible), "wyrd-server 0.2.3");

    let offline = MockServer::start().await;
    let mut listed = signed_release("v0.2.4");
    listed.assets.retain(|(name, _)| !name.ends_with(".tar.gz"));
    mount(&offline, &[listed]).await;
    cache(&root, "0.2.4", true, |_| {});
    let reuse = installer(&offline, &root, "0.2.1");
    let reused = reuse
        .install()
        .await
        .expect("a complete cached version activates without a download");
    assert_eq!(reused.version, Version::new(0, 2, 4));
    assert_eq!(run_installed(&reuse), "wyrd-server 0.2.4");
}

/// Assert `refused` is the incomplete-installation refusal naming
/// `versions/<version>` under `root` and telling the user to remove it.
///
/// # Panics
/// Panics when the code, named directory, or recovery differs.
fn assert_incomplete(refused: &wyrd_cli::error::WyrdCliError, root: &Path, version: &str) {
    assert_eq!(
        refused.code(),
        "WYRD_CLI_409_SERVER_INSTALL_INCOMPLETE",
        "{refused}"
    );
    let message = refused.to_string();
    let dir = root.join("versions").join(version);
    assert!(message.contains(&dir.display().to_string()), "{message}");
    assert!(message.contains("remove"), "{message}");
}

/// Each failed update fails closed with a stable code, cleans staging, and
/// leaves the prior verified installation active and runnable, including a
/// correctly signed, checksum-valid executable built without embedded SPA
/// assets (`check-spa` returning 503), missing or empty binaries, and
/// non-executable payloads. Incomplete cached versions (including unembedded
/// binaries) are refused before activation and kept, an incomplete active
/// version is refused, and each refusal's recovery succeeds with a valid
/// embedded control.
///
/// # Panics
/// Panics when a failure is accepted, staging is leaked, its code differs,
/// or the previous installation stops running.
#[tokio::test]
async fn server_install_preserves_previous_on_failure() {
    let root = tempfile::tempdir().expect("install root");
    let first = MockServer::start().await;
    mount(&first, &[signed_release("v0.2.0")]).await;
    installer(&first, root.path(), "0.2.0")
        .install()
        .await
        .expect("initial install");

    let name = format!("wyrd-server-{TARGET}.tar.gz");
    let missing_target = |release: &mut MockRelease| release.assets.retain(|(n, _)| *n != name);
    let unsigned = |release: &mut MockRelease| {
        release.assets.retain(|(n, _)| n != "checksums.txt.sig");
    };
    let altered_sums = |release: &mut MockRelease| {
        let sums = &mut release.assets[1].1;
        sums[0] = if sums[0] == b'0' { b'1' } else { b'0' };
    };
    let altered_bytes = |release: &mut MockRelease| {
        let bytes = &mut release.assets[0].1;
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
    };
    let truncated = |release: &mut MockRelease| {
        let bytes = &mut release.assets[0].1;
        bytes.truncate(bytes.len() / 2);
    };
    let resign = |release: &mut MockRelease, bytes: Vec<u8>| {
        let sums = format!("{:x}  {name}\n", Sha256::digest(&bytes)).into_bytes();
        release.assets[2].1 = signing_key().sign(&sums).to_bytes().to_vec();
        release.assets[0].1 = bytes;
        release.assets[1].1 = sums;
    };
    let not_runnable = |release: &mut MockRelease| resign(release, b"not a gzip archive".to_vec());
    let unembedded_spa =
        |release: &mut MockRelease| resign(release, bundle_with("0.2.1", false, |_| {}));
    let missing_binary = |release: &mut MockRelease| {
        resign(
            release,
            bundle_with("0.2.1", true, |content| remove(content, "wyrd-server")),
        );
    };
    let empty_binary = |release: &mut MockRelease| {
        resign(
            release,
            bundle_with("0.2.1", true, |content| {
                std::fs::write(content.join("wyrd-server"), "").expect("empty binary");
            }),
        );
    };
    let non_executable = |release: &mut MockRelease| {
        resign(
            release,
            bundle_with("0.2.1", true, |content| {
                std::fs::set_permissions(
                    content.join("wyrd-server"),
                    std::fs::Permissions::from_mode(0o644),
                )
                .expect("non-exec mode");
            }),
        );
    };
    let cases: [(&str, &Corruption<'_>); 10] = [
        ("WYRD_CLI_503_SERVER_RELEASE_UNAVAILABLE", &missing_target),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &unsigned),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &altered_sums),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &altered_bytes),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &truncated),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &not_runnable),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &unembedded_spa),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &missing_binary),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &empty_binary),
        ("WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED", &non_executable),
    ];
    for (code, corrupt) in cases {
        let server = MockServer::start().await;
        let mut release = signed_release("v0.2.1");
        corrupt(&mut release);
        mount(&server, &[release]).await;
        let update = installer(&server, root.path(), "0.2.0");
        let refused = update.install().await.expect_err("a bad update fails");
        assert_eq!(refused.code(), code, "{refused}");
        assert_eq!(run_installed(&update), "wyrd-server 0.2.0");
        assert!(
            !root.path().join("versions/0.2.1").exists(),
            "no partial installation"
        );
        assert_no_staging_dirs(root.path());
    }

    let gone = MockServer::start().await;
    let update = installer(&gone, root.path(), "0.2.0");
    let refused = update.install().await.expect_err("no releases listed");
    assert_eq!(refused.code(), "WYRD_CLI_503_SERVER_RELEASE_UNAVAILABLE");
    assert_eq!(run_installed(&update), "wyrd-server 0.2.0");

    // Incomplete cached versions (unembedded binary or empty binary) cannot be
    // activated and leave current untouched until removed.
    let newer = MockServer::start().await;
    mount(&newer, &[signed_release("v0.2.1")]).await;
    let update = installer(&newer, root.path(), "0.2.0");
    let cached = root.path().join("versions/0.2.1");

    cache(root.path(), "0.2.1", false, |_| {});
    let refused = update
        .install()
        .await
        .expect_err("an unembedded cached version is not activated");
    assert_incomplete(&refused, root.path(), "0.2.1");
    assert_eq!(run_installed(&update), "wyrd-server 0.2.0");
    assert!(
        cached.join("wyrd-server").is_file(),
        "the refused cache is kept"
    );
    std::fs::remove_dir_all(&cached).expect("follow the recovery");

    cache(root.path(), "0.2.1", true, |dir| {
        std::fs::write(dir.join("wyrd-server"), "").expect("empty cached binary");
    });
    let refused = update
        .install()
        .await
        .expect_err("an empty cached binary is not activated");
    assert_incomplete(&refused, root.path(), "0.2.1");
    assert_eq!(run_installed(&update), "wyrd-server 0.2.0");
    std::fs::remove_dir_all(&cached).expect("follow the recovery");

    // Valid embedded control installs and runs cleanly.
    update
        .install()
        .await
        .expect("recovered embedded control install");
    assert_eq!(run_installed(&update), "wyrd-server 0.2.1");
    assert_no_staging_dirs(root.path());

    // Corrupting the active version turns `installed()` and reinstall red until removed.
    remove(&cached, "wyrd-server");
    let refused = update
        .installed()
        .expect_err("an incomplete active version is not an installation");
    assert_incomplete(&refused, root.path(), "0.2.1");
    let refused = update
        .install()
        .await
        .expect_err("reinstall does not reactivate the incomplete version");
    assert_incomplete(&refused, root.path(), "0.2.1");
    std::fs::remove_dir_all(&cached).expect("follow the recovery");
    update.install().await.expect("recovered install");
    assert_eq!(run_installed(&update), "wyrd-server 0.2.1");

    let home = tempfile::tempdir().expect("installed CLI config home");
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a closed loopback port");
    let unreachable = Command::new(assert_cmd::cargo::cargo_bin("wyrd"))
        .env("WYRD_CONFIG_HOME", home.path())
        .env("HTTPS_PROXY", format!("http://{closed}"))
        .env("NO_PROXY", "")
        .env_remove("RUST_LOG")
        .args(["server", "install", "--format", "json"])
        .output()
        .expect("installed CLI runs");
    assert_eq!(unreachable.status.code(), Some(69));
    assert!(
        unreachable.stdout.is_empty(),
        "a failed install prints no result"
    );
    let error: serde_json::Value =
        serde_json::from_slice(&unreachable.stderr).expect("stderr is one error document");
    assert_eq!(error["code"], "WYRD_CLI_503_SERVER_RELEASE_UNAVAILABLE");
    assert!(error["remediation"].is_string());
    assert!(!home.path().join("server/current").exists());
}

/// Pack a real compiled `wyrd-server` executable at `binary_path` into a
/// gzipped server bundle tar archive.
///
/// # Panics
/// Panics if the binary cannot be copied or `tar` fails.
fn bundle_from_real_binary(binary_path: &Path) -> Vec<u8> {
    let work = tempfile::tempdir().expect("real bundle scratch");
    let content = work.path().join("content");
    std::fs::create_dir_all(&content).expect("content dir");
    let staged = content.join("wyrd-server");
    std::fs::copy(binary_path, &staged).expect("copy real wyrd-server binary");
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).expect("exec mode");
    let archive = work.path().join("bundle.tar.gz");
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .args(["-C"])
        .arg(&content)
        .arg(".")
        .status()
        .expect("tar runs");
    assert!(status.success(), "tar packs real binary bundle");
    std::fs::read(archive).expect("archive bytes")
}

/// Install a real signed embedded `wyrd-server` binary through
/// [`ServerInstaller`], then verify a real signed unembedded `wyrd-server`
/// build is rejected both as a fresh download and as a cached version while
/// cleaning staging and preserving the working embedded `current` version.
///
/// # Panics
/// Panics if either real compiled binary is absent or any installer invariant fails.
#[tokio::test]
#[ignore = "run with real embedded and unembedded wyrd-server binaries"]
async fn install_real_embedded_and_unembedded_server_binaries() {
    let embedded_bin = assert_cmd::cargo::cargo_bin("wyrd").with_file_name("wyrd-server");
    assert!(
        embedded_bin.is_file(),
        "embedded wyrd-server binary missing at {}",
        embedded_bin.display()
    );
    let unembedded_bin =
        std::path::PathBuf::from(std::env::var("WYRD_TEST_UNEMBEDDED_SERVER_BIN").expect(
            "WYRD_TEST_UNEMBEDDED_SERVER_BIN must point to a real unembedded wyrd-server binary",
        ));
    assert!(
        unembedded_bin.is_file(),
        "unembedded wyrd-server binary missing at {}",
        unembedded_bin.display()
    );

    // Confirm the two fixtures genuinely differ at the real `check-spa` boundary.
    assert!(
        Command::new(&embedded_bin)
            .arg("check-spa")
            .status()
            .expect("embedded check-spa runs")
            .success(),
        "embedded binary must pass check-spa"
    );
    let unembedded_check = Command::new(&unembedded_bin)
        .arg("check-spa")
        .output()
        .expect("unembedded check-spa runs");
    assert!(
        !unembedded_check.status.success(),
        "unembedded binary must fail check-spa"
    );
    assert!(
        String::from_utf8_lossy(&unembedded_check.stderr).contains("503"),
        "expected 503 diagnostic from unembedded binary: {}",
        String::from_utf8_lossy(&unembedded_check.stderr)
    );

    let root = tempfile::tempdir().expect("real install root");
    let embedded_bytes = bundle_from_real_binary(&embedded_bin);
    let unembedded_bytes = bundle_from_real_binary(&unembedded_bin);

    let signed_from_bytes = |tag: &'static str, bytes: Vec<u8>| {
        let name = format!("wyrd-server-{TARGET}.tar.gz");
        let sums = format!("{:x}  {name}\n", Sha256::digest(&bytes)).into_bytes();
        let sig = signing_key().sign(&sums).to_bytes().to_vec();
        MockRelease {
            tag,
            draft: false,
            prerelease: false,
            assets: vec![
                (name, bytes),
                ("checksums.txt".to_owned(), sums),
                ("checksums.txt.sig".to_owned(), sig),
            ],
        }
    };

    // 1. Fresh install of real signed embedded wyrd-server succeeds and passes check-spa.
    let initial_srv = MockServer::start().await;
    mount(&initial_srv, &[signed_from_bytes("v0.2.0", embedded_bytes)]).await;
    let initial = installer(&initial_srv, root.path(), "0.2.0");
    let installed = initial
        .install()
        .await
        .expect("real embedded binary installs");
    assert_eq!(installed.version, Version::new(0, 2, 0));
    assert_no_staging_dirs(root.path());
    assert!(
        Command::new(installed.binary())
            .arg("check-spa")
            .status()
            .expect("installed binary check-spa")
            .success()
    );

    // 2. Fresh signed upgrade carrying the real unembedded wyrd-server is rejected,
    //    cleans staging, leaves no versions/0.2.1, and keeps current at 0.2.0.
    let bad_srv = MockServer::start().await;
    mount(&bad_srv, &[signed_from_bytes("v0.2.1", unembedded_bytes)]).await;
    let upgrade = installer(&bad_srv, root.path(), "0.2.0");
    let refused = upgrade
        .install()
        .await
        .expect_err("real unembedded upgrade must fail closed");
    assert_eq!(refused.code(), "WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED");
    assert!(!root.path().join("versions/0.2.1").exists());
    assert_no_staging_dirs(root.path());
    assert_eq!(
        std::fs::read_link(root.path().join("current")).expect("current link"),
        std::path::PathBuf::from("versions/0.2.0")
    );
    assert!(
        Command::new(root.path().join("current/wyrd-server"))
            .arg("check-spa")
            .status()
            .expect("surviving binary check-spa")
            .success()
    );

    // 3. Cached directory containing the real unembedded wyrd-server cannot be
    //    activated and leaves current untouched at 0.2.0.
    let cached_dir = root.path().join("versions/0.2.1");
    std::fs::create_dir_all(&cached_dir).expect("cached dir");
    std::fs::copy(&unembedded_bin, cached_dir.join("wyrd-server")).expect("copy unembedded");
    std::fs::set_permissions(
        cached_dir.join("wyrd-server"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("exec");
    let cached_refused = upgrade
        .install()
        .await
        .expect_err("cached real unembedded version must not activate");
    assert_incomplete(&cached_refused, root.path(), "0.2.1");
    assert_eq!(
        std::fs::read_link(root.path().join("current")).expect("current link unchanged"),
        std::path::PathBuf::from("versions/0.2.0")
    );
    assert!(
        Command::new(root.path().join("current/wyrd-server"))
            .arg("check-spa")
            .status()
            .expect("surviving binary check-spa after cached rejection")
            .success()
    );
}
