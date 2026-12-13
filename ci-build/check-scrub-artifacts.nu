#!/usr/bin/env nu

# Guard against the broken-prose shapes a tracker-id removal leaves behind.
#
# `check-tracker-refs` (vendored from `common`) guards against a tracker id
# being present. It says nothing about the punctuation and grammar the id
# left behind once removed: a dangling comma or semicolon touching `(` or
# `)`, a parenthetical left with nothing but whitespace inside, a bare
# preposition ("see", "per") used as a dangling citation lead-in, or a
# comment line reduced to nothing but trailing punctuation. The PSTD-1.2.5
# tracker-id scrub shipped this defect class at thirteen sites in this repo
# (fixed in place; see the prose fix this check ships alongside), the same
# way a sibling repo's copy of the same scrub shipped the comma shape more
# than once past a narrower, comma-only gate before a follow-up widened its
# pattern past that one shape. This check ports that wider pattern here so a
# future scrub pass in this repo cannot reintroduce the class silently.
#
# Scanned set, to stay out of the way of ordinary code (an empty `()` call,
# a trailing comma in a tuple or regex literal): every tracked Markdown
# file's prose lines (fenced code blocks skipped); the comment lines
# (trimmed text starting `#` or `//`) of every tracked `.rs`, `.ts`, `.js`,
# `.nu`, `.yml`, `.yaml`, `.toml` file and `justfile`; the comment lines
# (trimmed text starting `--`) of every tracked `.sql` file; and, for every
# tracked `.html` and `.css` file, the prose inside an Askama/HTML comment
# block (`{# ... #}` or `<!-- ... -->`) or a CSS block comment (`/* ... */`).
# A line carrying the exact text `PSTD-1.2.5: ignore-line` is exempt, same
# as `check-tracker-refs`.
#
# Flags (examples below carry the ignore marker since they are illustrations,
# not the shapes they describe):
#   - a comma or semicolon directly touching `(` or `)`:
#     "(, foo)" / "(foo,)" / "(foo;)" (PSTD-1.2.5: ignore-line)
#   - a parenthetical with nothing but whitespace inside, preceded by
#     whitespace or start of line (so it cannot be an ordinary `foo()` call
#     mentioned in prose): "composer ()" (PSTD-1.2.5: ignore-line)
#   - "see" or "per" immediately preceded by `,` or `;` and immediately
#     followed by `;`, `)`, or `.`, the shape a dangling citation lead-in
#     leaves once its reference is deleted: "; see." / ", per;" (PSTD-1.2.5: ignore-line)
#   - a comment line whose content after the marker is empty or pure
#     punctuation: "#." / "//."
#
# Exits 0 with a summary line when no hit is left, 1 naming every hit.

const LINE_COMMENT_SUFFIXES = [".rs" ".ts" ".js" ".nu" ".just" ".yml" ".yaml" ".toml"]
const SQL_SUFFIXES = [".sql"]
const BLOCK_COMMENT_SUFFIXES = [".html" ".css"]
const SCAN_SUFFIXES = [".md" ".rs" ".ts" ".js" ".nu" ".just" ".yml" ".yaml" ".toml" ".sql" ".html" ".css"]
const EXCLUDE_DIRS = ["common" "target" "node_modules" "dist" "vendor"]
const MARKER = "PSTD-1.2.5: ignore-line"

const DANGLING_RE = '([,;]\s*\)|\(\s*[,;])'
const EMPTY_PAREN_RE = '(^|\s)\(\s*\)'
const BARE_PREPOSITION_RE = '(?i)[,;]\s*(see|per)\s*[;).]'
const COMMENT_PUNCT_ONLY_RE = '^(#|//+|/!|//!|--)\s*[.,;:]+\s*$'

def is_excluded [path: string]: nothing -> bool {
    let parts = ($path | split row "/")
    ($parts | any {|p| $p in $EXCLUDE_DIRS })
}

# "md" scans markdown prose outside fenced code blocks, "line" scans only
# `#`/`//`-prefixed comment lines (or `--` for `.sql`), and "block" scans
# only the prose inside an Askama/HTML or CSS block comment.
def file_mode [file: string]: nothing -> string {
    if ($file | str ends-with ".md") {
        "md"
    } else if ($SQL_SUFFIXES | any {|s| $file | str ends-with $s }) {
        "line"
    } else if ($BLOCK_COMMENT_SUFFIXES | any {|s| $file | str ends-with $s }) {
        "block"
    } else {
        "line"
    }
}

def is_comment_line [line: string, file: string]: nothing -> bool {
    let trimmed = ($line | str trim)
    if ($SQL_SUFFIXES | any {|s| $file | str ends-with $s }) {
        ($trimmed | str starts-with "--")
    } else {
        ($trimmed | str starts-with "#") or ($trimmed | str starts-with "//")
    }
}

def main [--self-test] {
    if $self_test {
        self_test
        return
    }

    let tracked = (
        ^git ls-files --cached --exclude-standard
        | lines
        | where {|l| ($l | str trim) != "" }
    )

    let candidates = (
        $tracked
        | where {|p| not (is_excluded $p) }
        | where {|p| (($SCAN_SUFFIXES | any {|s| $p | str ends-with $s }) or ($p | str ends-with "justfile")) }
        | where {|p| $p | path exists }
        | where {|p| ($p | path type) != "dir" }
    )

    mut hits = []
    mut checked_count = 0
    for file in $candidates {
        let bytes = (open --raw $file | into binary)
        if ($bytes | bytes index-of 0x[00]) != -1 {
            continue
        }
        let text = (try { $bytes | decode utf8 } catch { continue })
        let mode = (file_mode $file)
        let is_prose = ($mode == "md") or ($mode == "block")
        let block_starts = if ($file | str ends-with ".css") { ["/*"] } else { ["{#" "<!--"] }
        let block_ends = if ($file | str ends-with ".css") { ["*/"] } else { ["#}" "-->"] }
        $checked_count += 1

        mut in_block = false
        for pair in ($text | lines | enumerate) {
            let raw_line = $pair.item
            if $mode == "md" and ($raw_line | str trim | str starts-with "```") {
                $in_block = not $in_block
                continue
            }
            if $mode == "md" and $in_block {
                continue
            }
            if $mode == "block" {
                if ($block_starts | any {|t| $raw_line | str contains $t }) {
                    $in_block = true
                }
                let was_in_block = $in_block
                if ($block_ends | any {|t| $raw_line | str contains $t }) {
                    $in_block = false
                }
                if not $was_in_block {
                    continue
                }
            }
            if $mode == "line" and (not (is_comment_line $raw_line $file)) {
                continue
            }
            if ($raw_line | str contains $MARKER) {
                continue
            }

            let shape = (classify $raw_line $is_prose)
            if $shape != null {
                $hits = ($hits | append $"($file):($pair.index + 1): ($shape): ($raw_line | str trim)")
            }
        }
    }

    if ($hits | is-not-empty) {
        for hit in $hits {
            print --stderr $hit
        }
        print --stderr $"FAIL: ($hits | length) scrub artifact\(s) found; rewrite the prose so the removed id's absence needs no visible seam, or mark a line that must keep this shape with `($MARKER)`"
        exit 1
    }

    print $"check-scrub-artifacts: ($checked_count) files checked, no hits"
}

# The shape name a line matches, or null when it matches none. `is_md`
# relaxes the comment-only punctuation-line check to any prose line, since a
# Markdown line carries no comment marker.
def classify [line: string, is_md: bool]: nothing -> any {
    if ($line =~ $DANGLING_RE) {
        return "dangling comma/semicolon touching `(` or `)`"
    }
    if ($line =~ $EMPTY_PAREN_RE) {
        return "parenthetical with nothing but whitespace inside"
    }
    if ($line =~ $BARE_PREPOSITION_RE) {
        return "dangling citation lead-in (\"see\"/\"per\") with its reference removed"
    }
    let trimmed = ($line | str trim)
    if (not $is_md) and $trimmed != "" and ($trimmed =~ $COMMENT_PUNCT_ONLY_RE) {
        return "comment line reduced to bare punctuation"
    }
    null
}

def self_test [] {
    let cases = [
        [line, is_md, expect];
        ["already-claimed identity (, tightened by).", false, "dangling comma/semicolon touching `(` or `)`"]
        ["audience setting (foo,)", false, "dangling comma/semicolon touching `(` or `)`"]
        ["GIF picker in the composer ()", false, "parenthetical with nothing but whitespace inside"]
        ["is wrong (COOKIE_DOMAIN vs the OP host); see.", false, "dangling citation lead-in (\"see\"/\"per\") with its reference removed"]
        ["read token links from this mailbox, per; unset", false, "dangling citation lead-in (\"see\"/\"per\") with its reference removed"]
        ["# .", false, "comment line reduced to bare punctuation"]
        ["#.", false, "comment line reduced to bare punctuation"]
        ["This is an ordinary sentence with a comma, and more words.", true, null]
        ["A fully fine (parenthetical note) stays untouched.", true, null]
        ["# native POST forms, which htmx does not see).", false, null]
        ["# via `env!()` in src/main.rs", false, null]
        ["fn main() {", false, null]
        ["print --stderr \"confirm() called\"", false, null]
    ]

    mut failed = 0
    for case in $cases {
        let got = (classify $case.line $case.is_md)
        if $got != $case.expect {
            print --stderr $"SELF-TEST FAIL: ($case.line | to nuon) expected ($case.expect | to nuon), got ($got | to nuon)"
            $failed += 1
        }
    }

    if $failed > 0 {
        print --stderr $"FAIL: ($failed) self-test case\(s) failed"
        exit 1
    }
    print $"check-scrub-artifacts --self-test: ($cases | length) cases OK"
}
