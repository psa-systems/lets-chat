# Contributing to lets-chat

lets-chat follows the PSA Systems engineering standard for branching, CI, and releases. Read it before opening your first PR:

**[PSA-A-7: Engineering standard - gitflow branch model and tiered CI](https://niceguyit.myjetbrains.com/youtrack/articles/PSA-A-7)**

## The short version

- **After cloning, run `just install-hooks` once.** It installs the `pre-commit`, `commit-msg` and `pre-push` git hooks the standard requires in every clone; they are not tracked files, so a fresh clone has none until you run it. The `commit-msg` hook's internal-name scan runs only locally, so a clone without the hooks can leak an internal hostname, IP or repo path into a commit message that CI will not catch.
- **Branch off `develop`** and open your PR **into `develop`**. `develop` is the default / integration branch; `main` is the release branch. Both are protected, so there are no direct pushes - everything lands through a PR.
- Your PR runs a **fast check**: fmt + clippy (a `classify` step skips the heavy build on docs/config-only changes), plus a dependency scan (`cargo-audit`) and a secret scan. The **full build and test suite** runs when `develop` is promoted to `main`, not on every PR.
- **Dependency updates** arrive as Renovate PRs against `develop`.
- **Releases** are a `develop` to `main` PR: it runs the full suite as the gate, then tags the release and builds the image.

See PSA-A-7 for the full job breakdown, the exact branch-protection settings, the `.cargo/audit.toml` policy, the new-repo adoption checklist, and the gotchas.
