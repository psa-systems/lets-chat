# psa-systems/common adoption: the pre-commit hook, the release recipes,
# the hook installer, and the justfile guards all come from common/common.just.
# Configure them through the variables below rather than shadowing the shared
# recipes; common/README.md is the authority for every variable here. After a
# fresh clone run `git submodule update --init` so the import resolves.
app := "lets-chat"

# This repo has no compose.dev.yml, so the containerized pre-commit checks run in
# the org rust-builder image (the same one ./dev/cargo uses) via `docker run`.
pre_commit_mode := "docker"
dev_image := "ghcr.io/niceguyit/rust-builder-glibc:v1.2.0-rust1.98.1-trixie"

# The shared hook runs one clippy/compile/test pass in a container. This repo's
# full matrix (standalone + SaaS server, desktop, both clippy passes, fmt, and
# the convention guards) runs on the host as the existing `check` recipe via the
# prepare seam, on the warm ./dev/cargo volume. Because that pass already covers
# clippy and the compile, both container passes are gated off so the hook
# does not redundantly cold-recompile them; the container is left to run fmt plus
# the standalone server test suite (the one step `check` does not cover).
pre_commit_prepare := "check"
# the pre-commit hook is the fmt-only leg (common's default
# hook_layout "pre-push"), and common runs `pre_commit_prepare_fmt` before it,
# which defaults to "inherit", i.e. the whole `check` above on every commit.
# Nothing the fmt leg needs is prepared here, so it runs nothing: a commit costs
# check-tree-ownership plus `cargo fmt --check`, and the full matrix runs once,
# from `just pre-push`.
pre_commit_prepare_fmt := ""
pre_commit_clippy := "false"
pre_commit_compile := "false"
# A memory-constrained host sets CARGO_BUILD_JOBS to cap parallel linking (~50
# statically linked test binaries); --jobs is passed only when it is set.
cargo_jobs_arg := if env("CARGO_BUILD_JOBS", "") == "" { "" } else { "--jobs " + env("CARGO_BUILD_JOBS") }
test_args := "-p lets-chat-server " + cargo_jobs_arg
# cap test-runtime concurrency so the many SQLite pools each integration
# test opens do not storm a busy host and time out (PoolTimedOut). This is the
# libtest harness thread count, separate from the build/link parallelism above;
# override with LC_TEST_THREADS when a host can take more.
test_threads := env("LC_TEST_THREADS", "4")
test_threads_arg := "-- --test-threads " + test_threads

# `check` also reads templates, browser assets, migrations and the CI guard
# scripts, none of which the scope guard's Rust-relevant set (*.rs, Cargo.*,
# .sqlx/) would trigger on. Without these, a templates-only commit would skip
# `just check` entirely.
pre_commit_extra_paths := "server/templates/ server/assets/ server/migrations/ ci-build/ justfile"

# The root Cargo.toml is a virtual workspace and the single version lives at
# [workspace.package] version, so create-release edits it there.
release_layout := "virtual-workspace"

# The cspell version the check-spelling recipe and the specification-push
# pre-push hook run; must match the version the CI check-spelling action pins.
cspell_version := "10.5.2"

# Paths `check-internal-names` skips, extending common's default. The added
# entries hold the product's own public domains (a8n.systems / psa.systems /
# chat.*) and reserved/private IP literals (10.0.0.x, fc00::, fe80::) as
# LOAD-BEARING values, not incidental mentions: the desktop first-party-host
# allowlist and its registrable-domain tests, the help-docs source allowlist,
# the SSRF / private-IP security code and its fixtures, and the operator/user
# docs that legitimately name the deployment. Scrubbing those to placeholders
# would break first-party detection, the SSRF filter and the doc links, so they
# are exempted here instead. Incidental bare host names (nc-01) were
# scrubbed rather than exempted. The cleaner long-term fix is to drop the
# public product domains from the INTERNAL_NAMES_HOSTS pattern itself (that
# secret is owned outside this repo); this list unblocks local develop-merges
# in the meantime.
internal_names_exempt_paths := ".forgejo/workflows/ .gitmodules renovate.json Dockerfile* compose*.yml " + \
    "docs/ README.md CHANGELOG.md justfile " + \
    "desktop/src/main.rs desktop/src/net_guard.rs desktop/src/update.rs desktop/installer/README.md " + \
    "ip-policy/src/lib.rs " + \
    "server/src/routes/help_docs.rs server/src/routes/support_panel.rs server/src/ssrf.rs server/src/geoip.rs server/src/http_client.rs server/src/setup_admin.rs " + \
    "server/locales/en/admin.ftl server/locales/es/admin.ftl server/templates/admin/settings.html " + \
    "services/transcription-agent/README.md ci-build/check-release-pin.nu " + \
    "server/tests/it/routes_help_docs.rs server/tests/it/setup_admin.rs server/tests/it/lc152_resolver_property_pair.rs server/tests/it/db_sessions.rs server/tests/it/lc152_per_site_error_propagation.rs"

# Let this repo's own recipes (check, test, run, build, dev-clean, ...) override
# the same-named ones common.just also defines. Required for the local `default`
# too, since it collides with common's.
set allow-duplicate-recipes := true

import 'common/common.just'

# List available recipes.
default:
    # Note: keep FIRST in the file; just picks the default recipe by source
    # order and never selects an imported one.
    @just --list

# Build args for Docker image builds: inject git metadata so the binary can
# report its exact version. .git is excluded from the Docker context, so the
# args must be computed on the host and forwarded. CARGO_BUILD_JOBS comes from
# the environment, else cargo's `default`.
docker_version_args := '--build-arg CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-default}" --build-arg GIT_HASH="$(git rev-parse --short=12 HEAD 2>/dev/null || echo unknown)" --build-arg GIT_VERSION="$(git describe --tags --always --dirty 2>/dev/null || echo unknown)" --build-arg BUILD_DATE="$(date -u +%Y-%m-%dT%H:%M:%SZ)"'

# Run every check: asset/template conventions, Rust compile, clippy, fmt, and JS, agent and saas tests.
[group('check')]
check: check-asset-color-tokens check-contrast check-file-pickers check-avatar-cache check-table-scroll check-table-shape check-locale-ellipsis check-config-doc-env-vars check-boolean-settings check-single-tab-controller check-revoke-confirm check-confirm-apostrophe check-swap-safe-scripts check-nav-boost check-workflow-secrets check-ui-conventions check-update-injection check-scrub-artifacts check-changelog-section check-count-badge check-release-pin check-server check-server-saas check-desktop check-clippy check-clippy-saas check-fmt test-js test-agent test-saas
    # Note: `test-js` runs the browser-asset node:test suites here too, so
    # `just pre-commit` (whose `pre_commit_prepare := "check"` runs this recipe)
    # covers them alongside the Rust checks.
    # Note: `test-agent` (the transcription agent's bun suite) and
    # `test-saas` (the saas-feature server suite) round this out to every suite CI
    # runs, so a green `just pre-commit` means a green CI.

# Reject raw numbered palette utilities and untokenized selection-highlight backgrounds in the browser assets and templates; both must recolor from the design tokens.
[group('check')]
check-asset-color-tokens:
    nu ci-build/check-asset-color-tokens.nu

# WCAG contrast gate for the palette tokens: text pairs at AA/AAA, plus non-text state fills (sidebar-hover vs sidebar-surface) at the SC 1.4.11 3:1 floor across every palette and mode.
[group('check')]
check-contrast:
    bun server/scripts/contrast-check.mjs

# Reject raw <input type="file"> in templates; every picker goes through partials/file_picker.html.
[group('check')]
check-file-pickers:
    nu ci-build/check-file-pickers.nu

# Reject bare /avatars/{id} URLs in templates; render them versioned via the avatar_url filter so the route can answer immutable ( F11).
[group('check')]
check-avatar-cache:
    nu ci-build/check-avatar-cache.nu

# Reject tables with no horizontal scroll wrapper; a clipping wrapper makes the trailing columns unreachable on a narrow viewport.
[group('check')]
check-table-scroll:
    nu ci-build/check-table-scroll.nu

# Every table is the shared .lc-table inside a .card, and its cells take their padding from the component rather than per-cell utilities.
[group('check')]
check-table-shape:
    nu ci-build/check-table-shape.nu

# Reject U+2026 in the locale catalogs; the ellipsis is three periods.
[group('check')]
check-locale-ellipsis:
    nu ci-build/check-locale-ellipsis.nu

# Every LETS_CHAT_* name docs/public/configuration.md claims must actually be read in server/src.
[group('check')]
check-config-doc-env-vars:
    nu ci-build/check-config-doc-env-vars.nu

# A boolean setting announces as a switch, and only partials/settings_toggle.html hand-rolls the switch markup.
[group('check')]
check-boolean-settings:
    nu ci-build/check-boolean-settings.nu

# Only assets/tabs.js drives the [data-lc-tab] contract; the three consumers go through window.lcInitTabs.
[group('check')]
check-single-tab-controller:
    nu ci-build/check-single-tab-controller.nu

# Every revoke control asks first; a revoke is irreversible and breaks every integration using the credential.
[group('check')]
check-revoke-confirm:
    nu ci-build/check-revoke-confirm.nu

# No apostrophe in a catalog string interpolated into an inline confirm('...'); askama escapes it, the HTML parser hands a bare quote to the JS compiler, and the confirmation silently never runs.
[group('check')]
check-confirm-apostrophe:
    nu ci-build/check-confirm-apostrophe.nu

# Every inline <script> in a template that can render more than once declares how it survives the re-run: data-lc-guard="none|flag|teardown".
[group('check')]
check-swap-safe-scripts:
    # Note: carries its own self-test, so a rule engine that stops asserting fails
    # before the scan.
    nu ci-build/check-swap-safe-scripts.nu

# every anchor in the persistent nav panel is either boosted through the partials/nav_boost.html include (swap #main, keep the socket) or carries hx-boost="false" on purpose, and hx-boost="true" appears nowhere else since a container-level boost is inherited by the sidebar's own htmx controls.
[group('check')]
check-nav-boost:
    nu ci-build/check-nav-boost.nu

# no `--password <value>` argument and no `${{ }}` inside a `run:` body in the publish workflows.
[group('check')]
check-workflow-secrets:
    nu ci-build/check-workflow-secrets.nu

# The convention classes the 2026-08-11 UI audit closed, held closed: palette literals in templates, fake link buttons, open-coded .btn-danger-outline, untokenized borders, clipping table wrappers, raw h1 sizes, the offline page's mode bootstrap and brand name, and the em-dash ban.
[group('check')]
check-ui-conventions:
    nu ci-build/check-ui-conventions.nu

# The self-updater polls where the release publishes: every option_env! update name is injected by the release build, no build arg names a variable nothing reads, and every platform tag the client resolves is pushed.
[group('check')]
check-update-injection:
    nu ci-build/check-update-injection.nu

# A tracker-id scrub must not leave dangling punctuation, an empty parenthetical, a bare possessive, or a punctuation-only line behind. Pre-existing sites that need a human-supplied word rather than a mechanical fix carry an inline ignore marker; everything else must stay clean.
[group('check')]
check-scrub-artifacts:
    nu ci-build/check-scrub-artifacts.nu

# A release/v* branch's Cargo.toml version must have a matching `## [vX.Y.Z]` heading in CHANGELOG.md before its release PR can merge; a no-op on every other branch.
[group('check')]
check-changelog-section:
    nu ci-build/check-changelog-section.nu

# Every numeric count badge renders through partials/unread_badge.html's `badge` macro, so it always carries an aria-label.
[group('check')]
check-count-badge:
    nu ci-build/check-count-badge.nu

# create-release.yml's `uses:` SHA for the common reusable workflow equals `git ls-tree HEAD common`, so a submodule bump that forgets the pin fails fast.
[group('check')]
check-release-pin:
    nu ci-build/check-release-pin.nu

# Check server compilation (standalone)
[group('check')]
check-server:
    ./dev/cargo check -p lets-chat-server

# Check server compilation (saas)
[group('check')]
check-server-saas:
    ./dev/cargo check -p lets-chat-server --no-default-features --features saas

# Check desktop compilation
[group('check')]
check-desktop:
    ./dev/cargo-desktop check -p lets-chat-desktop

# Run clippy lints (standalone server + desktop).
[group('check')]
check-clippy:
    # Note: `-D warnings` matches the CI runner so any new lint that the Rust 1.98.1
    # clippy promotes to a warning fails the local check too, instead of slipping
    # past `just check` and only blowing up after a push.
    ./dev/cargo clippy -p lets-chat-server --all-targets -- -D warnings
    ./dev/cargo-desktop clippy -p lets-chat-desktop -- -D warnings

# Run clippy lints (saas server)
[group('check')]
check-clippy-saas:
    ./dev/cargo clippy -p lets-chat-server --no-default-features --features saas --all-targets -- -D warnings

# Check formatting
[group('check')]
check-fmt:
    ./dev/cargo fmt --check

# Build Docker image for validation (standalone)
[group('check')]
check-docker:
    docker buildx build --tag lets-chat:check {{ docker_version_args }} -f ci-build/Dockerfile.web .

# Build Docker image for validation (saas)
[group('check')]
check-docker-saas:
    docker buildx build --tag lets-chat-saas:check --build-arg BUILD_MODE=saas {{ docker_version_args }} -f ci-build/Dockerfile.web .

# Build Tailwind CSS from source
[group('build')]
build-css:
    cd server && ../dev/bun install --frozen-lockfile
    cd server && ../dev/bun run tailwindcss --input assets/tailwind.css --output assets/tailwind-built.css --minify

# vendor the LiveKit browser SDK same-origin (no CDN at runtime, no CSP change).
[group('build')]
vendor-js:
    # Note: the output is gitignored + produced at build time like
    # tailwind-built.css. sourced from the bun-installed npm package
    # (pinned in package.json + bun.lock, checksummed) instead of a build-time
    # curl whose swallowed failure shipped images with no SDK and dead
    # huddles/stage audio. The npm package's dist/livekit-client.umd.js is
    # already minified (the old jsdelivr .umd.min.js URL was that same file);
    # it is copied to the .min.js name huddle_sfu.js/stage_media.js request.
    # The cp fails loudly if the package layout ever changes.
    cd server && ../dev/bun install --frozen-lockfile
    mkdir -p server/assets/vendor
    cp server/node_modules/livekit-client/dist/livekit-client.umd.js server/assets/vendor/livekit-client.umd.min.js

# Build release binary (standalone)
[group('build')]
build: build-css vendor-js
    ./dev/cargo build --release -p lets-chat-server

# Build release binary (saas)
[group('build')]
build-saas: build-css vendor-js
    ./dev/cargo build --release -p lets-chat-server --no-default-features --features saas

# Build Docker image (standalone)
[group('build')]
build-docker: build-css
    docker buildx build --tag lets-chat:local {{ docker_version_args }} -f ci-build/Dockerfile.web .

# Build Docker image (saas)
[group('build')]
build-docker-saas: build-css
    docker buildx build --tag lets-chat-saas:local --build-arg BUILD_MODE=saas {{ docker_version_args }} -f ci-build/Dockerfile.web .

# Build desktop binaries (Linux x86_64 + Windows x86_64). Outputs land in artifacts/.
[group('build')]
build-desktop: build-desktop-linux build-desktop-windows

# Mirrors the .forgejo/workflows/build-desktop-linux.yml pipeline so a local
# `just build-desktop-linux` produces the same artifact CI publishes. Builds
# via ci-build/Dockerfile.desktop-linux and copies the binary out of the build
# image to artifacts/lets-chat-desktop-linux-x86_64. Bash shebang is required
# so the $(...) substitutions inside docker_version_args expand on the host
# (nu would forward them as literal strings, ending up in the binary).
# Build the Linux x86_64 desktop binary into artifacts/.
[group('build')]
build-desktop-linux:
    #!/usr/bin/env bash
    set -euo pipefail
    docker buildx build --tag lets-chat-desktop:local --load {{ docker_version_args }} -f ci-build/Dockerfile.desktop-linux .
    mkdir -p artifacts
    container=$(docker create lets-chat-desktop:local)
    trap 'docker rm "$container" >/dev/null 2>&1 || true' EXIT
    docker cp "$container:/build/target/release/lets-chat-desktop" artifacts/lets-chat-desktop-linux-x86_64
    echo "Artifact: artifacts/lets-chat-desktop-linux-x86_64"

# Slower than build-desktop-linux (installs tauri-cli first); keep this for
# producing distributables and use build-desktop-linux for fast iteration on
# the binary alone. Copies the binary AND both bundles into artifacts/.
# Build the Linux .deb + .AppImage bundles via the Tauri 2 CLI bundler.
[group('build')]
build-desktop-linux-bundles:
    #!/usr/bin/env bash
    set -euo pipefail
    docker buildx build --tag lets-chat-desktop:bundles --load {{ docker_version_args }} -f ci-build/Dockerfile.desktop-linux-bundles .
    mkdir -p artifacts
    container=$(docker create lets-chat-desktop:bundles)
    trap 'docker rm "$container" >/dev/null 2>&1 || true' EXIT
    docker cp "$container:/build/target/release/lets-chat-desktop" artifacts/lets-chat-desktop-linux-x86_64
    # Bundles land under /build/target/release/bundle/{deb,appimage}/ with
    # version-stamped filenames; copy each whole directory and let the user
    # inspect what's there rather than guessing exact filenames.
    rm -rf artifacts/bundle-linux
    mkdir -p artifacts/bundle-linux
    docker cp "$container:/build/target/release/bundle/deb/." artifacts/bundle-linux/
    docker cp "$container:/build/target/release/bundle/appimage/." artifacts/bundle-linux/
    echo "Artifact: artifacts/lets-chat-desktop-linux-x86_64"
    echo "Bundles in artifacts/bundle-linux/ :"
    ls -1 artifacts/bundle-linux/

# Mirrors .forgejo/workflows/build-desktop-windows.yml. Cross-builds via
# ci-build/Dockerfile.desktop-windows (mingw-w64 toolchain inside the
# rust-builder-glibc-windows image) and copies the binary out to
# artifacts/lets-chat-desktop-windows-x86_64.exe. Bash shebang for the same
# reason as build-desktop-linux.
# Cross-build the Windows x86_64 desktop binary into artifacts/.
[group('build')]
build-desktop-windows:
    #!/usr/bin/env bash
    set -euo pipefail
    docker buildx build --tag lets-chat-desktop-windows:local --load {{ docker_version_args }} -f ci-build/Dockerfile.desktop-windows .
    mkdir -p artifacts
    container=$(docker create lets-chat-desktop-windows:local)
    trap 'docker rm "$container" >/dev/null 2>&1 || true' EXIT
    docker cp "$container:/build/target/x86_64-pc-windows-gnu/release/lets-chat-desktop.exe" artifacts/lets-chat-desktop-windows-x86_64.exe
    echo "Artifact: artifacts/lets-chat-desktop-windows-x86_64.exe"

# Build the macOS .app + .dmg bundles natively on a Mac. UNLIKE the
# Linux/Windows cross-builds above this is NOT dockerized: macOS bundling needs
# the native Apple toolchain (WKWebView frameworks, the Info.plist/entitlements
# merge, the .dmg packager), which only exists on a real macOS host. Produces an
# UNSIGNED, un-notarized bundle (Developer ID signing + notarization + a Mac CI
# runner are deferred, Phase 3), so Gatekeeper will quarantine it on first open:
# right-click the .app -> Open, or `xattr -dr com.apple.quarantine <path>.app`.
# Requires a macOS host with the Xcode command-line tools and tauri-cli 2.x
# (`cargo install tauri-cli --version '^2'`). The bundles land in
# desktop/target/release/bundle/{macos,dmg}/.
[group('build')]
build-desktop-mac:
    cd desktop && cargo tauri build --bundles app,dmg

# a profileable macOS build - identical to build-desktop-mac but with
# the Web Inspector compiled in (the `devtools` feature), so the room/enclave
# navigation can be profiled on real hardware: launch the .app, right-click ->
# Inspect Element (or Develop menu), then the Timeline tab. NOT for distribution
# (keep the shipped installers non-inspectable); use the plain recipes for those.
[group('build')]
build-desktop-mac-devtools:
    cd desktop && cargo tauri build --bundles app --features devtools

# identical to build-desktop-mac but bakes the production server
# (https://chat.psa.systems) as the installed app's default via
# LETS_CHAT_DEFAULT_SERVER_URL (config.rs reads it through option_env!), matching
# what the CI builds bake into the Windows/Linux installers. Use this for the
# .dmg you upload to the PRIVATE package registry (dev.a8n.run/psa-systems-private,
# generic/lets-chat/<version>/) so it can never be a staging build; it is not
# attached to the public release page. Plain build-desktop-mac leaves the
# localhost default for local testing. Keep the URL in sync with the three
# workflows' DESKTOP_RELEASE_SERVER_URL.
#
# Build the production macOS .app + .dmg for the private registry.
[group('build')]
build-desktop-mac-release:
    cd desktop && LETS_CHAT_DEFAULT_SERVER_URL="https://chat.psa.systems" cargo tauri build --bundles app,dmg

# Build args common to every compose recipe so the server logs the right
# git metadata in its banner. Computed on the host because the builder
# image has no git history of its repo to introspect.
compose_env := 'GIT_HASH="$(git rev-parse --short=12 HEAD 2>/dev/null || echo unknown)" GIT_VERSION="$(git describe --tags --always --dirty 2>/dev/null || echo unknown)" BUILD_DATE="$(date -u +%Y-%m-%dT%H:%M:%SZ)"'

# HOST_UID / HOST_GID for compose recipes that run `cargo run` from source
# (dev-web-local{,-saas}, dev-desktop). The container starts as root long
# enough to chown the named volumes, then drops to the host user via
# setpriv so files written into the /work bind mount land owned by the
# developer on the host.
compose_uid := 'HOST_UID="$(id -u)" HOST_GID="$(id -g)"'

# Build and run the production-shape image via Docker Compose (compose.yml) on http://127.0.0.1:8080.
[group('run')]
run:
    # Note: supply the required Bunyip SSO vars (and any optional features) with
    # an env file: copy .env.standalone, fill it in, then run `just run` after
    # adding `env_file: [.env.standalone]` to compose.yml or pass
    # `--env-file .env.standalone` on the command line.
    {{ compose_env }} docker compose --file compose.yml up --build

# Stop the compose.yml container
[group('run')]
run-down:
    docker compose --file compose.yml down

# Start development server (web, standalone) locally on http://localhost:18080.
[group('dev')]
dev-web-local: build-css vendor-js
    # Note: vendor-js beside build-css so the LiveKit SDK is present
    # before the server starts; otherwise huddles/stage audio 404 the moment
    # LiveKit is configured, invisible until then. Precondition: export the four
    # LETS_CHAT_BUNYIP_SSO_* variables, or use dev-web-local-mock.
    {{ compose_uid }} {{ compose_env }} docker compose --file compose.dev-web-local.yml up

# Start the local dev server with a mock OIDC OP (no bunyip needed).
[group('dev')]
dev-web-local-mock: build-css vendor-js
    # Note: DEV ONLY: boots the server for unauthenticated debug routes (e.g.
    # /dev/theme-gallery) and, with's real auth-code flow, authenticated
    # pages too. See dev/mock-oidc.py. vendor-js beside build-css, same
    # reason as dev-web-local.
    {{ compose_uid }} {{ compose_env }} docker compose --file compose.dev-web-local.yml --file compose.dev-web-local-mock-sso.yml up

# Stop the mock-OIDC local dev server (both overlay containers)
[group('dev')]
dev-web-local-mock-down:
    docker compose --file compose.dev-web-local.yml --file compose.dev-web-local-mock-sso.yml down

# Stop the local dev server container
[group('dev')]
dev-web-local-down:
    docker compose --file compose.dev-web-local.yml down

# Stop the local dev server container and remove cargo + data volumes
[group('dev')]
dev-web-local-clean:
    docker compose --file compose.dev-web-local.yml down --volumes

# Start development server (web, saas) locally on http://localhost:18080.
[group('dev')]
dev-web-local-saas: build-css vendor-js
    # Note: vendor-js beside build-css, same reason as dev-web-local.
    # Precondition: export the four LETS_CHAT_BUNYIP_SSO_* variables, or use
    # dev-web-local-saas-mock.
    {{ compose_uid }} {{ compose_env }} docker compose --file compose.dev-web-local-saas.yml up

# Stop the local saas dev server container
[group('dev')]
dev-web-local-saas-down:
    docker compose --file compose.dev-web-local-saas.yml down

# Stop the local saas dev server container and remove cargo + data volumes
[group('dev')]
dev-web-local-saas-clean:
    docker compose --file compose.dev-web-local-saas.yml down --volumes

# Start the local saas dev server with a mock OIDC OP (no bunyip needed).
[group('dev')]
dev-web-local-saas-mock: build-css vendor-js
    # Note: DEV ONLY: boots the saas server for unauthenticated debug routes and,
    # with's real auth-code flow, authenticated pages too. See
    # dev/mock-oidc.py. vendor-js beside build-css, same reason as
    # dev-web-local.
    {{ compose_uid }} {{ compose_env }} docker compose --file compose.dev-web-local-saas.yml --file compose.dev-web-local-mock-sso.yml up

# Stop the saas mock-OIDC local dev server (both overlay containers)
[group('dev')]
dev-web-local-saas-mock-down:
    docker compose --file compose.dev-web-local-saas.yml --file compose.dev-web-local-mock-sso.yml down

# Start development server (desktop).
[group('dev')]
dev-desktop:
    #!/usr/bin/env bash
    # Note: deliberately no vendor-js dependency. The desktop shell runs
    # against a configured server URL and serves no assets of its own, so there
    # is no server here for a vendored SDK to be missing from.
    set -euo pipefail
    # Default XAUTHORITY to the canonical location so compose has a real
    # host path to bind-mount the X11 cookie file from. Touching is a no-op
    # when the file exists; on a fresh login the file is created empty so
    # the mount works, with xhost (below) covering the auth side instead.
    : "${XAUTHORITY:=$HOME/.Xauthority}"
    export XAUTHORITY
    touch "$XAUTHORITY"
    # Grant the local user access to the running X server (when there is
    # one) so the container's GTK can connect without needing to read the
    # cookie file. Silently no-op on Wayland-only sessions or hosts without
    # the xhost utility.
    if [ -n "${DISPLAY:-}" ] && command -v xhost >/dev/null 2>&1; then
        xhost +SI:localuser:"$(id -un)" >/dev/null 2>&1 || true
    fi
    {{ compose_uid }} docker compose --file compose.dev-desktop.yml up

# Stop the desktop dev container
[group('dev')]
dev-desktop-down:
    docker compose --file compose.dev-desktop.yml down

# Run tests (server, standalone)
[group('test')]
test:
    # A memory-constrained host sets CARGO_BUILD_JOBS to cap parallel linking.
    ./dev/cargo test -p lets-chat-server {{ cargo_jobs_arg }} {{ test_threads_arg }}

# Run tests (server, saas)
[group('test')]
test-saas:
    ./dev/cargo test -p lets-chat-server --no-default-features --features saas {{ test_threads_arg }}

# Run the browser-asset unit tests (media-constraints shape).
[group('test')]
test-js:
    # Note: uses Node's built-in test runner, no extra dependency. Globs
    # server/assets/*.test.js.
    node --test 'server/assets/**/*.test.js'

# Run the transcription agent's unit tests.
[group('test')]
test-agent:
    # Note: four files under services/transcription-agent/test/. The suite imports
    # only local modules, not the LiveKit SDK, so no install is needed; runs through
    # the repo's ./dev/bun wrapper since the host carries no bun toolchain.
    cd services/transcription-agent && ../../dev/bun test

# Run desktop crate tests; run this for any PR touching desktop/ since `just check` only compiles it.
[group('test')]
test-desktop:
    # Note: established the pattern: #[cfg(test)] modules in desktop/src/.
    # Desktop is bin-only, so these are in-crate unit tests.
    ./dev/cargo-desktop test -p lets-chat-desktop

# Replay the fixtures in server/tests/fixtures/stt through each service listed in LETS_CHAT_STT_BENCH and print a WER + latency table.
[group('test')]
stt-bench:
    # Note: LETS_CHAT_STT_BENCH format is 'label=provider,url,model[,api_key];...'.
    # The deterministic harness tests run in the normal suite; this is the
    # opt-in live run against real endpoints (see server/tests/stt_comparison.rs).
    ./dev/cargo test -p lets-chat-server --test stt_comparison -- --ignored --nocapture

# Verify the standalone server binary starts and serves the login page.
[group('test')]
verify: build-css vendor-js
    #!/usr/bin/env nu
    # Note: boots with LETS_CHAT_DEV_NO_SSO=1 (the development-only
    # opt-out of the mandatory Bunyip RP, since the smoke has no Bunyip to talk
    # to), runs the release binary just built (dev/server-up shares dev/cargo's
    # target volume, so nothing recompiles in the container), fails fast if the
    # container exits, and checks for the sign-in link the login page always
    # renders.
    let container = "dev-lets-chat-server"
    print "Building release binary..."
    ./dev/cargo build --release -p lets-chat-server
    print ""
    print "Starting server container on port 18080..."
    with-env { HOST_PORT: "18080", LETS_CHAT_DEV_NO_SSO: "1" } { ./dev/server-up --release -p lets-chat-server }
    # Wait for the server to be listening: the prebuilt binary is up in a
    # second or two, the cargo-run fallback can take minutes, so poll for up to
    # 10 minutes but stop as soon as the container has exited.
    mut http_code = "000"
    mut body = ""
    mut seen_alive = false
    for i in 0..600 {
        sleep 1sec
        let alive = (try { ^docker inspect --format '{{{{.State.Running}}' $container | str trim } catch { "false" })
        if $alive != "true" {
            if $seen_alive { break }
            continue
        }
        $seen_alive = true
        $http_code = (try { ^curl --silent --output /dev/null --write-out '%{http_code}' http://127.0.0.1:18080/login } catch { "000" })
        if $http_code == "200" {
            $body = (try { ^curl --silent http://127.0.0.1:18080/login } catch { "" })
            break
        }
    }
    if $http_code != "200" {
        print "FAIL: Server did not become healthy (container exited or 10 minute budget elapsed)"
        try { ^docker logs --tail 80 $container }
        ./dev/server-down | ignore
        exit 1
    }
    ./dev/server-down | ignore
    if $http_code == "200" and ($body | str contains '/auth/bunyip/start') {
        print $"PASS: Server responded with HTTP ($http_code) and the login page"
    } else {
        print $"FAIL: Server responded with HTTP ($http_code), body did not contain the sign-in link"
        exit 1
    }

# Format code
[group('format')]
fmt:
    ./dev/cargo fmt --all

# ── Cleanup ────────────────────────────────────────────────────────────────

# Tear down THIS repo's entire dev footprint: bring down every dev compose stack (web-local, web-local-saas, desktop) plus the compose.yml run stack with their networks and project-scoped volumes, remove the fixed-name cargo/data volumes the `dev/cargo` + `dev/server-up` wrappers create, and delete local build/runtime artifacts (target/, data/, artifacts/ desktop bundles). Supersedes the per-mode dev-web*-clean recipes (each only `down --volumes` for one stack); this one teardown covers every mode at once. Scoped to this repo, safe on a shared host (no host-global prune).
[group: 'cleanup']
dev-clean:
    #!/usr/bin/env nu
    # Each dev mode has its own compose file; `down --remove-orphans --volumes`
    # drops the stack, its default network, and its project-scoped named
    # volumes (cargo-registry/cargo-git/target/data, lets-chat-data) without
    # needing to spell the project-prefixed volume names out by hand.
    let compose_files = [
        "compose.dev-web-local.yml"
        "compose.dev-web-local-saas.yml"
        "compose.dev-desktop.yml"
        "compose.yml"
    ]
    for f in $compose_files {
        if ($f | path exists) {
            docker compose --file $f down --remove-orphans --volumes
        }
    }
    # Fixed-name volumes from the ad-hoc `docker run` wrappers (dev/cargo,
    # dev/cargo-desktop, dev/server-up, dev/bun). These are NOT compose-managed,
    # so `compose down` above never touches them; remove by name, guarded so a
    # missing one is a no-op. The cargo/target volumes are namespaced by the
    # invoking uid, so only this user's own volumes are listed.
    let uid = (^id --user | str trim)
    let vols = [
        $"dev-lets-chat-($uid)-cargo-registry"
        $"dev-lets-chat-($uid)-cargo-git"
        $"dev-lets-chat-($uid)-target"
        "dev-lets-chat-data"
        "dev-lets-chat-bun-cache"
    ]
    let existing = docker volume ls --quiet | lines
    for vol in $vols {
        if $vol in $existing {
            docker volume rm $vol
        }
    }
    # Local build + runtime artifacts: Rust target/, the dev SQLite data/ dir
    # (gitignored bind-mount state), and artifacts/ where the desktop build
    # recipes drop binaries and the deb/appimage bundles (artifacts/bundle-linux/).
    let paths = [target data artifacts]
    for p in $paths {
        if ($p | path exists) {
            rm --recursive $p
            print $"removed ($p)"
        }
    }
    print "dev-clean: done"

# Everything dev-clean does, plus remove the Docker images this repo builds locally (web + saas + desktop check/local/bundles tags) and prune the buildx cache. Run for a from-scratch rebuild.
[group: 'cleanup']
dev-clean-all: dev-clean
    #!/usr/bin/env nu
    let images = [
        "lets-chat:local"
        "lets-chat:check"
        "lets-chat-saas:local"
        "lets-chat-saas:check"
        "lets-chat-desktop:local"
        "lets-chat-desktop:bundles"
        "lets-chat-desktop-windows:local"
    ]
    for img in $images {
        let present = (do { ^docker image inspect $img } | complete).exit_code == 0
        if $present {
            docker image rm $img
        }
    }
    docker buildx prune --force
    print "dev-clean-all: done"
