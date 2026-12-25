// Self-update support for lets-chat-desktop.
//
// the release artifact is pulled from an OCI registry, authenticated as
// the user whose Bunyip login already granted them access to Let's Chat. The
// binaries are membership-gated and are not public, so the previous
// unauthenticated fetch of a Generic Packages URL could never have worked for a
// real user (it answers 401). The updater now:
//
//   1. resolves `{registry}/v2/{repository}/manifests/{tag}` for this platform,
//   2. reads the release version and the single artifact layer off the manifest,
//   3. downloads that one blob and checks it against the layer's SHA-256 digest
//      before `self_replace` swaps the running binary.
//
// The registry is configurable (`LETS_CHAT_UPDATE_REGISTRY_URL`) so an operator
// can mirror it; the shipped default is the membership-gated one. Nothing here
// is Bunyip-specific: the client speaks the OCI distribution API, and a registry
// that diverges from the spec is a registry-side problem.
//
// The credential is the registry token the server hands the webview for the
// signed-in user, forwarded to the native side by the inject.rs bridge and
// stored in the desktop config (see config.rs). `--update` is its own process,
// which is why the token goes through the config file rather than memory.
// `LETS_CHAT_UPDATE_TOKEN` overrides it for a build or a CI check that has no
// GUI session.
//
// every fetch goes through `net_guard`, which validates each redirect
// hop against the public-IP filter (an injected redirect to an internal host is
// refused) and, since, strips the bearer on a cross-origin redirect.
// `LETS_CHAT_UPDATE_URL_ALLOW_PRIVATE=1` exempts ONLY the initial URL from the
// IP filter, for an operator running a private internal registry mirror;
// redirect targets are still validated.
//
// nothing signs the artifact. Distribution is membership-gated and
// authenticated, so the fetch itself is what makes the source trustworthy; the
// digest check catches a corrupt or truncated download and a manifest that has
// drifted from the blob it names. See `update_verify`.
//
// the publisher half of the above landed late. `publish-release.yml`
// now pushes each binary as an OCI artifact under the tags in
// `PUBLISHED_PLATFORM_TAGS` and compiles the coordinates it pushed to into the
// binary, so client and release cannot name different places. The tests at the
// bottom of this file, plus ci-build/check-update-injection.nu, are what hold
// the two halves together.

use crate::config;
use crate::oci::{self, OciError, RegistryRef, RemoteArtifact};
use crate::update_verify;
use std::time::Duration;

/// Registry root the updater pulls from when the operator sets nothing.
///
/// lesson, still applying: the compiled-in default must not drift from
/// where releases actually land, so it is injectable at build time rather than
/// only hardcoded. made that injection real: `publish-release.yml`
/// derives this value from the host it pushes the release artifacts to and
/// passes it as a build arg, so publisher and client cannot disagree.
///
/// The literal below is the fallback for a build with no injection
/// (`dev.a8n.run`, the Forgejo host that serves the membership-gated packages
/// and exposes the OCI endpoint under `/v2/`). Bunyip's OCI proxy is the
/// intended shipped default once that endpoint is published ('s merge
/// gate, still open); an operator points anywhere else with the same env var.
pub const DEFAULT_REGISTRY_URL: &str = match option_env!("LETS_CHAT_UPDATE_REGISTRY_URL") {
    Some(u) if !u.is_empty() => u,
    _ => "https://dev.a8n.run",
};

/// Repository holding the desktop artifacts, `{owner}/{package}` matching the
/// container repository `publish-release.yml` pushes them to. Injected by the
/// same step that sets the registry, for the same reason.
pub const DEFAULT_REPOSITORY: &str = match option_env!("LETS_CHAT_UPDATE_REPOSITORY") {
    Some(r) if !r.is_empty() => r,
    _ => "psa-systems-private/lets-chat",
};

// The two override names, read at build time by the `option_env!` calls above
// (which need a literal) and at run time by `registry_ref`. `publish-release.yml`
// must inject exactly these: a name nothing injects ships the fallback, and an
// injection nothing reads is dead plumbing that still looks like a safeguard.
// was both at once; the tests below reject either direction.
const REGISTRY_URL_VAR: &str = "LETS_CHAT_UPDATE_REGISTRY_URL";
const REPOSITORY_VAR: &str = "LETS_CHAT_UPDATE_REPOSITORY";

const MANIFEST_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

// Upper bound on what we will buffer in memory for hash verification. The
// binary must be fully read to hash it before writing/replacing, so it is held
// in a Vec; the cap turns a hostile/oversized response into a clean error
// instead of an OOM. Generous vs a desktop binary (tens of MiB).
const MAX_ARTIFACT_BYTES: usize = 256 * 1024 * 1024;

/// Why an update check or install failed. Typed rather than a string so the
/// caller can tell an entitlement refusal from a transient network failure and
/// surface the two differently.
#[derive(Debug)]
pub enum UpdateError {
    UnsupportedPlatform,
    Registry(OciError),
    Verify(update_verify::VerifyError),
    Io(String),
    /// The registry URL is not `https`.
    InsecureRegistry(String),
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::UnsupportedPlatform => {
                write!(f, "no release artifact is published for this platform/arch")
            }
            UpdateError::Registry(e) => write!(f, "{e}"),
            UpdateError::Verify(e) => write!(f, "verify downloaded artifact: {e}"),
            UpdateError::Io(e) => write!(f, "{e}"),
            UpdateError::InsecureRegistry(u) => {
                write!(f, "refusing non-https update registry: {u}")
            }
        }
    }
}

impl std::error::Error for UpdateError {}

impl From<OciError> for UpdateError {
    fn from(e: OciError) -> Self {
        UpdateError::Registry(e)
    }
}

impl UpdateError {
    /// True when the registry refused the caller's entitlement. The GUI raises
    /// this one, because unlike a transient outage it does not clear itself.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, UpdateError::Registry(e) if e.is_unauthorized())
    }

    /// True when the registry has no artifact at the coordinate this build was
    /// compiled to poll. that is a misconfiguration, not an outage - it
    /// answers 404 on every check for the life of the binary - so the GUI raises
    /// it on the same grounds as an entitlement refusal.
    pub fn is_not_found(&self) -> bool {
        matches!(self, UpdateError::Registry(e) if e.is_not_found())
    }

    /// True when this build has no published tag to poll at all, because
    /// `platform_tag()` found no entry in `PUBLISHED_PLATFORM_TAGS` for this
    /// OS/arch. Like `is_unauthorized`/`is_not_found`, this cannot clear
    /// itself: no amount of retrying resolves a coordinate the binary was
    /// never given.
    pub fn is_unsupported_platform(&self) -> bool {
        matches!(self, UpdateError::UnsupportedPlatform)
    }

    /// True for the permanent failure classes `spawn_startup_check` raises as
    /// a user-visible notification rather than retrying silently. Kept in one
    /// place so a test can assert each permanent variant is covered here,
    /// independent of the dispatch's own match arms.
    pub fn is_permanent(&self) -> bool {
        self.is_unauthorized() || self.is_not_found() || self.is_unsupported_platform()
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Every tag the release publishes, as `(os, arch, tag)`. This is a contract
/// with `publish-release.yml`, which pushes an OCI artifact under each of these
/// names; the client asked for tags no release step created, so every
/// update check 404'd. The table is the single list both sides are checked
/// against, so adding a platform here without publishing its tag fails the
/// build rather than shipping a binary that polls nothing.
const PUBLISHED_PLATFORM_TAGS: &[(&str, &str, &str)] = &[
    ("linux", "x86_64", "latest-linux-x86_64"),
    ("windows", "x86_64", "latest-windows-x86_64"),
];

/// Tag holding this platform's artifact. `None` on a platform we publish no
/// binary for.
fn platform_tag() -> Option<&'static str> {
    PUBLISHED_PLATFORM_TAGS
        .iter()
        .find(|(os, arch, _)| *os == std::env::consts::OS && *arch == std::env::consts::ARCH)
        .map(|(_, _, tag)| *tag)
}

/// the updater only talks to an `https` registry. The single exception
/// is a loopback host with the dev flag, and `allow_insecure` is always false in
/// release builds (the flag is read only under `debug_assertions`).
fn require_https(registry: &str, allow_insecure: bool) -> Result<(), UpdateError> {
    let url = url::Url::parse(registry)
        .map_err(|_| UpdateError::InsecureRegistry(registry.to_string()))?;
    let loopback = match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.scheme() == "https" || (allow_insecure && url.scheme() == "http" && loopback) {
        Ok(())
    } else {
        Err(UpdateError::InsecureRegistry(registry.to_string()))
    }
}

/// Registry coordinate for this platform's artifact, after env overrides.
pub fn registry_ref() -> Result<RegistryRef, UpdateError> {
    let reference = env_non_empty("LETS_CHAT_UPDATE_TAG")
        .or_else(|| platform_tag().map(str::to_string))
        .ok_or(UpdateError::UnsupportedPlatform)?;
    let registry =
        env_non_empty(REGISTRY_URL_VAR).unwrap_or_else(|| DEFAULT_REGISTRY_URL.to_string());
    #[cfg(debug_assertions)]
    let allow_insecure = env_non_empty("LETS_CHAT_UPDATE_ALLOW_INSECURE").as_deref() == Some("1");
    #[cfg(not(debug_assertions))]
    let allow_insecure = false;
    require_https(&registry, allow_insecure)?;
    Ok(RegistryRef {
        registry,
        repository: env_non_empty(REPOSITORY_VAR).unwrap_or_else(|| DEFAULT_REPOSITORY.to_string()),
        reference,
    })
}

/// Bearer for the registry: the token the server minted for the signed-in user
/// (stored by the bridge), or an explicit override for a headless check.
fn registry_token() -> Option<String> {
    env_non_empty("LETS_CHAT_UPDATE_TOKEN").or_else(config::registry_token)
}

// opt-out for the initial-URL public-IP filter only (redirect hops
// are always validated). Lets an operator point the updater at a private
// internal mirror without disabling redirect-target protection.
fn allow_private_initial() -> bool {
    matches!(
        std::env::var("LETS_CHAT_UPDATE_URL_ALLOW_PRIVATE")
            .ok()
            .as_deref()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

/// Resolve the newest published artifact for this platform.
pub fn fetch_artifact() -> Result<RemoteArtifact, UpdateError> {
    let reference = registry_ref()?;
    let token = registry_token();
    Ok(oci::fetch_artifact(
        &reference,
        token.as_deref(),
        allow_private_initial(),
        MANIFEST_TIMEOUT,
    )?)
}

// Loose semver-ish comparison. Strips a leading `v`, takes the first three
// dot/`-`/`+` separated chunks, parses each as u64 (non-numeric chunks become
// 0), and compares lexicographically. Good enough to tell "v0.2.0" from
// "v0.1.0" and "0.2.0-1-gabc" from "0.2.0"; falls back to string inequality
// for anything more exotic.
pub fn is_newer(remote: &str, local: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> {
        s.trim_start_matches('v')
            .split(['.', '-', '+'])
            .take(4)
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let r = parts(remote);
    let l = parts(local);
    if r == l {
        // Numeric parts identical; fall back to raw-string compare so a
        // dirty/post-tag build does not falsely advertise an update.
        remote.trim_start_matches('v') > local.trim_start_matches('v')
    } else {
        r > l
    }
}

pub fn local_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

// Returns Some(remote_version) if an update is available, None if already on
// the latest, Err on network/authorization/parse failure.
pub fn check() -> Result<Option<String>, UpdateError> {
    let artifact = fetch_artifact()?;
    if is_newer(&artifact.version, local_version()) {
        Ok(Some(artifact.version))
    } else {
        Ok(None)
    }
}

pub enum ApplyOutcome {
    Updated(String),
    AlreadyLatest,
}

// Downloads the platform-appropriate binary and replaces the currently
// running executable in place. Returns AlreadyLatest (no-op) when the
// registry does not advertise a newer version so `--update` is idempotent.
pub fn apply() -> Result<ApplyOutcome, UpdateError> {
    let artifact = fetch_artifact()?;
    if !is_newer(&artifact.version, local_version()) {
        return Ok(ApplyOutcome::AlreadyLatest);
    }
    // The layer digest IS the expected hash; a descriptor without a sha256
    // digest never gets this far (oci::fetch_artifact refuses it).
    let expected_sha256 = artifact
        .sha256_hex()
        .ok_or(UpdateError::Verify(
            update_verify::VerifyError::MissingArtifactHash,
        ))?
        .to_string();

    // Download fully into memory so we can hash BEFORE writing anything to disk
    // or replacing the running binary.
    let body = oci::fetch_blob(
        &artifact,
        registry_token().as_deref(),
        allow_private_initial(),
        DOWNLOAD_TIMEOUT,
        MAX_ARTIFACT_BYTES,
    )?;
    // Length disagreement is caught before the hash so a truncated download
    // says so, instead of surfacing as an opaque digest mismatch.
    if artifact.size > 0 && body.len() as u64 != artifact.size {
        return Err(UpdateError::Io(format!(
            "downloaded {} bytes but the manifest describes {} for {}",
            body.len(),
            artifact.size,
            artifact.blob_url
        )));
    }
    update_verify::verify_artifact_sha256(&body, &expected_sha256).map_err(UpdateError::Verify)?;

    let mut tmp_path = std::env::temp_dir();
    tmp_path.push(format!(
        "lets-chat-desktop-update-{}-{}",
        std::process::id(),
        artifact.version,
    ));

    std::fs::write(&tmp_path, &body)
        .map_err(|e| UpdateError::Io(format!("write {}: {e}", tmp_path.display())))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| UpdateError::Io(format!("chmod +x {}: {e}", tmp_path.display())))?;
    }

    self_replace::self_replace(&tmp_path)
        .map_err(|e| UpdateError::Io(format!("self-replace: {e}")))?;

    // Best-effort cleanup of the staging file; on Windows self-replace may
    // have already consumed it via rename, so failure here is not fatal.
    let _ = std::fs::remove_file(&tmp_path);

    Ok(ApplyOutcome::Updated(artifact.version))
}

// Fire-and-forget background check used at GUI startup. Matches all three arms
// of `check()` so no outcome can be silently dropped.
//
// an update is announced through a native OS notification as well as
// stderr. A GUI launched from a desktop icon has no readable stderr, so the
// stderr line alone left the result invisible in the launch path that matters.
pub fn spawn_startup_check(app: tauri::AppHandle) {
    std::thread::spawn(move || match check() {
        Ok(Some(v)) => {
            let current = local_version();
            eprintln!(
                "lets-chat-desktop: update available: {v} (current: {current}). \
                 Run `lets-chat-desktop --update` to install."
            );
            notify_update_available(&app, &v, current);
        }
        // Already on the latest version: announcing that on every launch is
        // noise on both channels.
        Ok(None) => {}
        // an entitlement refusal is not transient and does not clear
        // itself, so it is raised where the user is looking rather than left on
        // an stderr nobody reads. The check runs at startup, possibly before
        // the user has signed in, so the message says what to do about it.
        Err(e) if e.is_unauthorized() => {
            eprintln!("lets-chat-desktop: update check not authorized: {e}");
            notify(
                &app,
                "Let's Chat updates unavailable",
                "This copy could not prove it is entitled to Let's Chat updates. \
                 Sign in to Let's Chat in the app window, then try again.",
            );
        }
        // the registry answered 404, so this build is polling a
        // coordinate that holds no artifact for its platform. That is as
        // permanent as an entitlement refusal - it cannot clear itself, and no
        // amount of waiting publishes the tag - so it is raised rather than
        // retried in silence on every launch. There is nothing the user can fix
        // in the app, hence the different instruction.
        Err(e) if e.is_not_found() => {
            eprintln!("lets-chat-desktop: no update artifact published: {e}");
            notify(
                &app,
                "Let's Chat updates unavailable",
                "This copy is looking for updates where none are published, so it \
                 cannot update itself. Reinstall from the Let's Chat download page, \
                 or report this to whoever operates your Let's Chat server.",
            );
        }
        // this build has no entry in `PUBLISHED_PLATFORM_TAGS` for its
        // OS/arch, so it polls nothing. That is the same shape as the 404
        // above from the user's point of view - a permanently unpollable
        // coordinate - so it gets the same treatment rather than the silent
        // transient catch-all below.
        Err(e) if e.is_unsupported_platform() => {
            eprintln!("lets-chat-desktop: update check unsupported on this platform: {e}");
            notify(
                &app,
                "Let's Chat updates unavailable",
                "This copy is running on a platform Let's Chat does not publish \
                 updates for, so it cannot update itself. Reinstall from the Let's \
                 Chat download page, or report this to whoever operates your Let's \
                 Chat server.",
            );
        }
        Err(e) => {
            // Deliberate suppression of the USER-facing signal only: a startup
            // update check is best-effort, and a transient outage must not pop
            // a notification on every launch. The cause is still logged, and no
            // caller reads a failed check as "up to date" - this thread is the
            // only consumer of the result. Every class that cannot clear itself
            // (entitlement refusal, missing artifact, unsupported platform) is
            // handled above, so what reaches here is genuinely retryable.
            debug_assert!(
                !e.is_permanent(),
                "a permanent UpdateError variant reached the transient catch-all: {e}"
            );
            eprintln!("lets-chat-desktop: update check failed: {e}");
        }
    });
}

// Native OS notification for an available update, via the notification plugin
// main.rs already registers.
fn notify_update_available(app: &tauri::AppHandle, available: &str, current: &str) {
    notify(
        app,
        "Let's Chat update available",
        &format!(
            "Version {available} is available (you are on {current}). \
             Run `lets-chat-desktop --update` to install."
        ),
    );
}

// Failing to post a notification is logged rather than dropped; the stderr
// line at each call site remains for terminal users.
fn notify(app: &tauri::AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        eprintln!("lets-chat-desktop: could not show notification ({title}): {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// the default update source outlived the org it named. The repo
    /// moved off `a8n-tools` and the constant stayed behind, so a shipped
    /// binary would have polled an owner CI no longer publishes under - a dead
    /// self-updater, discoverable only by users, and unfixable for them
    /// precisely because self-update is what broke.
    ///
    /// Asserting the absence of the stale owner rather than a fixed URL keeps
    /// this honest under the build-time injection: a release build compiles in
    /// whatever registry CI names, so pinning the exact string would fail
    /// whenever CI is doing its job.
    #[test]
    fn default_registry_is_https_and_names_no_stale_org() {
        assert!(
            !DEFAULT_REGISTRY_URL.is_empty(),
            "an empty default leaves the updater with nowhere to poll"
        );
        assert!(
            !DEFAULT_REGISTRY_URL.contains("a8n-tools"),
            "default registry still points at the pre-transfer org: {DEFAULT_REGISTRY_URL}"
        );
        assert!(
            DEFAULT_REGISTRY_URL.starts_with("https://"),
            "the updater refuses plaintext sources: {DEFAULT_REGISTRY_URL}"
        );
        assert!(
            !DEFAULT_REPOSITORY.is_empty() && !DEFAULT_REPOSITORY.contains("a8n-tools"),
            "default repository is unusable: {DEFAULT_REPOSITORY}"
        );
    }

    #[test]
    fn require_https_rejects_plaintext_and_other_schemes() {
        assert!(require_https("https://registry.example", false).is_ok());
        assert!(matches!(
            require_https("http://registry.example", false),
            Err(UpdateError::InsecureRegistry(_))
        ));
        assert!(matches!(
            require_https("ftp://registry.example", false),
            Err(UpdateError::InsecureRegistry(_))
        ));
        assert!(require_https("http://registry.example", true).is_err());
        assert!(require_https("http://127.0.0.1:5000", true).is_ok());
        assert!(require_https("http://127.0.0.1:5000", false).is_err());
        assert!(require_https("ftp://127.0.0.1", true).is_err());
    }

    const PUBLISH_WORKFLOW: &str = ".forgejo/workflows/publish-release.yml";
    const DESKTOP_DOCKERFILES: [&str; 2] = [
        "ci-build/Dockerfile.desktop-linux-bundles",
        "ci-build/Dockerfile.desktop-windows",
    ];

    /// Reads a repo file relative to the workspace root. A missing file fails
    /// the test: the point is that these two sides are checked against each
    /// other, so "could not look" is not an acceptable outcome.
    fn repo_file(rel: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the desktop crate has a parent directory")
            .join(rel);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

    /// Every `key: "value"` in `text` for the given key, in order.
    fn quoted_values_for(text: &str, key: &str) -> Vec<String> {
        let needle = format!("{key}: \"");
        text.split(&needle)
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap_or_default().to_string())
            .collect()
    }

    /// Every `--build-arg NAME=` in `text` whose NAME starts with `prefix`.
    fn build_arg_names_starting_with(text: &str, prefix: &str) -> Vec<String> {
        text.split("--build-arg")
            .skip(1)
            .filter_map(|rest| {
                let name: String = rest
                    .trim_start()
                    .trim_start_matches(['$', '"'])
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                name.starts_with(prefix).then_some(name)
            })
            .collect()
    }

    /// replaces `platform_tag_is_published_for_supported_targets`, which
    /// asserted only that a hardcoded match returned `Some`. It could not fail
    /// while this file had an arm for the target, so it passed for the entire
    /// life of a client that resolved `latest-linux-x86_64` and
    /// `latest-windows-x86_64` against a registry where no release step had ever
    /// created either tag.
    ///
    /// The publisher spells those tags out literally (`tag: "..."` in the push
    /// step) precisely so this comparison is possible. Both directions are
    /// checked: a tag the client resolves that the release does not push is the
    /// original defect, and a tag the release pushes that no client resolves is
    /// an artifact nobody consumes.
    #[test]
    fn every_platform_tag_is_pushed_by_the_release_workflow() {
        let workflow = repo_file(PUBLISH_WORKFLOW);
        let pushed = quoted_values_for(&workflow, "tag");
        assert!(
            !pushed.is_empty(),
            "{PUBLISH_WORKFLOW} pushes no tags at all; the updater has nothing to resolve"
        );
        for (os, arch, tag) in PUBLISHED_PLATFORM_TAGS {
            assert!(
                pushed.iter().any(|p| p.as_str() == *tag),
                "the {os}/{arch} client resolves `{tag}`, which {PUBLISH_WORKFLOW} never pushes \
                 (it pushes {pushed:?})"
            );
        }
        for tag in &pushed {
            assert!(
                PUBLISHED_PLATFORM_TAGS
                    .iter()
                    .any(|(_, _, t)| *t == tag.as_str()),
                "{PUBLISH_WORKFLOW} pushes `{tag}`, which no client ever resolves"
            );
        }
    }

    ///'s safeguard, made real. The workflow injected
    /// `LETS_CHAT_UPDATE_BASE_URL` end to end - workflow arg, Dockerfile `ARG`,
    /// Dockerfile `ENV` - while no Rust source had read that name since,
    /// so every release shipped the hardcoded fallback and the plumbing still
    /// read like a live guard.
    ///
    /// Both directions again: a name a Rust source reads that nothing injects
    /// silently ships the fallback, and an injected name nothing reads is the
    /// dead plumbing above. The read set spans the crate, not just this module:
    /// REGISTRY/REPOSITORY are read here, and's DEFAULT_SERVER_URL is
    /// read by config.rs, so a release server-URL default is covered too.
    #[test]
    fn release_build_injects_exactly_the_overrides_this_module_reads() {
        let read_by_client = [
            REGISTRY_URL_VAR,
            REPOSITORY_VAR,
            crate::config::DEFAULT_SERVER_URL_VAR,
        ];
        let workflow = repo_file(PUBLISH_WORKFLOW);
        let injected = build_arg_names_starting_with(&workflow, "LETS_CHAT_");
        for name in read_by_client {
            assert!(
                injected.contains(&name.to_string()),
                "{PUBLISH_WORKFLOW} does not inject {name}, so a release ships the compiled \
                 fallback (it injects {injected:?})"
            );
        }
        for name in &injected {
            assert!(
                read_by_client.contains(&name.as_str()),
                "{PUBLISH_WORKFLOW} injects {name}, which no Rust source reads"
            );
        }
        // A build arg the Dockerfile never declares is dropped by docker, and one
        // it declares but never exports is invisible to rustc. Either way the
        // injection above would look complete and change nothing.
        for dockerfile in DESKTOP_DOCKERFILES {
            let text = repo_file(dockerfile);
            for name in read_by_client {
                assert!(
                    text.contains(&format!("ARG {name}=")),
                    "{dockerfile} declares no `ARG {name}`, so the build arg is discarded"
                );
                assert!(
                    text.contains(&format!("{name}=${{{name}}}")),
                    "{dockerfile} never exports {name} into the build environment"
                );
            }
            assert!(
                !text.contains("LETS_CHAT_UPDATE_BASE_URL"),
                "{dockerfile} still carries the dead LETS_CHAT_UPDATE_BASE_URL plumbing"
            );
        }
    }

    /// The compiled repository must name the package the release publishes to.
    /// In a release build this constant holds the injected value, so this is the
    /// drift check on the injection itself; in a local build it checks the
    /// fallback. Only the package segment is comparable here: the owner is an
    /// org variable CI resolves and the workflow never spells out.
    #[test]
    fn default_repository_names_the_package_the_workflow_publishes() {
        let workflow = repo_file(PUBLISH_WORKFLOW);
        let package = workflow
            .lines()
            .find_map(|l| l.trim().strip_prefix("PACKAGE_NAME:"))
            .map(str::trim)
            .expect("publish-release.yml sets PACKAGE_NAME");
        let (owner, name) = DEFAULT_REPOSITORY.split_once('/').unwrap_or_else(|| {
            panic!("repository is not {{owner}}/{{package}}: {DEFAULT_REPOSITORY}")
        });
        assert!(
            !owner.is_empty(),
            "repository has no owner: {DEFAULT_REPOSITORY}"
        );
        assert_eq!(
            name, package,
            "the updater polls package `{name}` but the release publishes `{package}`"
        );
    }

    /// `spawn_startup_check` must raise `UnsupportedPlatform` as the same kind
    /// of permanent, user-visible notice as `is_unauthorized`/`is_not_found`,
    /// not drop it into the transient catch-all that is retried silently on
    /// every launch. `is_permanent` is the predicate the catch-all's
    /// `debug_assert` checks, so a future permanent `UpdateError` variant that
    /// forgets to extend it fails loudly instead of shipping a silent no-op.
    #[test]
    fn unsupported_platform_is_permanent_not_transient() {
        let e = UpdateError::UnsupportedPlatform;
        assert!(
            e.is_unsupported_platform(),
            "UnsupportedPlatform must report itself as such"
        );
        assert!(
            e.is_permanent(),
            "UnsupportedPlatform must be a permanent failure, not retryable"
        );
        assert!(
            !e.is_unauthorized() && !e.is_not_found(),
            "UnsupportedPlatform is its own permanent class, distinct from the other two"
        );
    }

    #[test]
    fn version_comparison_still_holds() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("v0.1.0", "0.2.0"));
    }
}
