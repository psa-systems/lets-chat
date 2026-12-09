#!/usr/bin/env nu

# reject any change that modifies, renames, or deletes a migration
# file already committed on `main`.
#
# lets-chat applies its SQLite migrations at runtime via `sqlx::migrate!`
# (server/migrations/{auth,chat,settings}). sqlx records a checksum of each
# migration on first apply and re-verifies it on every start, so modifying,
# renaming, or deleting a migration that has already been applied to any
# database makes that database refuse to boot:
#
#   migration <version> was previously applied but has been modified
#
# Committed migrations are therefore immutable: the only safe change
# is a NEW migration file with the next index. This gate fails any
# PR (and push to main) that Modifies (M), Renames (R), or Deletes (D) a
# migration relative to the merge-base with the base ref. Adding new migration
# files passes.
#
# This exact break took down the mokosh-server v0.4.0 production deploy on
# nc-01. Review discipline alone has already failed, hence this gate.
#
# It fails loud (exit 2) if the diff itself cannot run, so a missing base ref
# or a shallow clone never silently reads as "nothing changed". In CI the
# checkout MUST use `fetch-depth: 0` so the merge-base with `origin/main` is
# available.
#
# A one-time allow-list exempts specific migration paths from this gate. Its
# only sanctioned use is a deliberate, checksum-reconciled edit: the one-time
# tracker-reference scrub rewrote comments in already-shipped migrations, so
# every deployed database must run `lets-chat refresh-migration-checksums`
# (server stopped) on the deploy that carries the scrub, or sqlx refuses to
# boot. The allow-list lives in a data file (one repo-relative path per line,
# `#` comments and blanks ignored) and MUST be emptied once the scrub has
# reached `main`, after which the merge-base diff no longer sees these edits.
#
# Usage: nu ci-build/check-migration-immutability.nu [base_ref] [migrations_dir] [allow_file]
export def main [
    base_ref: string = "origin/main"              # merge-base ref to diff against
    migrations_dir: string = "server/migrations"  # migrations root to guard
    allow_file: string = ""                        # file of one-time-exempt paths, or ""
] {
    # --diff-filter=MRD: only Modified, Renamed, Deleted paths (added files are
    # fine). The three-dot form diffs HEAD against the merge-base of base_ref
    # and HEAD, so unrelated commits already on the base do not register.
    let diff = (do {
        ^git diff --diff-filter=MRD --name-only $"($base_ref)...HEAD" -- $migrations_dir
    } | complete)

    if $diff.exit_code != 0 {
        print --stderr $"error: cannot diff '($migrations_dir)' against '($base_ref)...HEAD':"
        print --stderr $"  ($diff.stderr | str trim)"
        print --stderr "       The base ref must be fetched with full history (CI: fetch-depth: 0)."
        exit 2
    }

    let all_changed = ($diff.stdout | lines | where ($it | str trim | is-not-empty))

    # Load the one-time allow-list, if any, and split changes into exempt and
    # offending. An exempt path is reported so a standing exemption is visible
    # on every run; a non-existent allow_file is a hard fault, never a silent
    # "nothing exempt".
    let allowed = if ($allow_file | str trim | is-empty) {
        []
    } else if ($allow_file | path exists) {
        open --raw $allow_file
        | lines
        | each {|l| $l | str trim }
        | where {|l| $l != "" and not ($l | str starts-with "#") }
    } else {
        print --stderr $"error: allow_file '($allow_file)' does not exist"
        exit 2
    }

    for f in $all_changed {
        if $f in $allowed { print $"EXEMPTED \(one-time scrub, checksum-reconciled on deploy\): ($f)" }
    }
    let changed = ($all_changed | where {|f| $f not-in $allowed })

    if ($changed | is-empty) {
        print "migration immutability OK: no committed migration modified, renamed, or deleted"
        return
    }

    print --stderr "error: the following already-committed migration file(s) were modified, renamed, or deleted:"
    for f in $changed { print --stderr $"  - ($f)" }
    print --stderr ""
    print --stderr "Committed migrations are IMMUTABLE. sqlx checksums every applied migration and a"
    print --stderr "deployed database refuses to boot once the on-disk content disagrees with the"
    print --stderr "recorded checksum. Revert the change and add a NEW migration file (next index)"
    print --stderr "instead of editing, renaming, or deleting an existing one."
    exit 1
}
