#!/usr/bin/env nu

# Guard against the broken-prose shapes a mechanical tracker-id scrub leaves
# behind when it deletes a reference token but not the punctuation or words
# that depended on it: a parenthetical left with a comma or semicolon
# touching its open or close paren, an empty parenthetical or empty
# markdown link text, a sentence or parenthetical that opens straight onto
# a bare possessive with no noun before it, a line reduced to bare
# punctuation with no words left (a comment or table cell gutted to a lone
# period or comma), a comment block that opens on a lowercase verb with no
# subject before it (the deleted id was the sentence's subject), and two
# prepositions left touching each other with nothing between them (the
# deleted id was the object between them).
#
# Scanned set: Markdown prose (fenced code blocks skipped) in every markdown
# file, plus comment lines in Rust, TypeScript, JS, Nushell, and YAML files
# and the root justfile. Code lines are not scanned: a trailing comma before
# a real paren is ordinary syntax there, not prose.
# A line carrying the exact text `PSTD-1.2.5: ignore-line` is exempt.
#
# A handful of sites cannot carry that inline marker: the only thing left on
# the line is a reference host this repo's own secrets/internal-name guard
# refuses to let a commit touch, so adding a marker to the line would block
# the commit that adds it. Those exact file:line pairs are listed in
# EXEMPT_SITES below instead; each one already has its own tracked follow-up
# issue needing a human-authored replacement, not a mechanical fix.

const MARKER = "PSTD-1.2.5: ignore-line"

const EXEMPT_SITES = [
    [file, line];
    ["docs/ROADMAP.md", 9]
    ["docs/ROADMAP.md", 29]
    ["docs/ROADMAP.md", 32]
    ["docs/ROADMAP.md", 35]
    ["docs/ROADMAP.md", 38]
    ["docs/ROADMAP.md", 43]
    ["desktop/installer/README.md", 42]
    ["desktop/installer/README.md", 72]
]

def exempt-site [file: string, line: int]: nothing -> bool {
    ($EXEMPT_SITES | any {|s| ($file | str ends-with $s.file) and $s.line == $line })
}

def dangling-open [line: string]: nothing -> bool {
    $line =~ '\([ \t]*[,;]'
}

def dangling-close [line: string]: nothing -> bool {
    $line =~ '[,;][ \t]*\)'
}

def empty-bracket [line: string]: nothing -> bool {
    $line =~ '\[[ \t]*\]\('
}

def bare-possessive [line: string]: nothing -> bool {
    ($line =~ '\([ \t]*\x27s\b') or ($line =~ '(^|[.!?][ \t]+)\x27s\b')
}

def comment-content [line: string]: nothing -> string {
    ($line | str trim | str trim --left --char '#' | str trim --left --char '/' | str trim --left --char '!' | str trim --left --char '*' | str trim)
}

def bare-punctuation-line [line: string]: nothing -> bool {
    let trimmed = (comment-content $line)
    ($trimmed | str length) > 0 and ($trimmed =~ '^[.,;:]+$')
}

# Prepositions a tracker id was sometimes the object between, left touching
# each other once the id is deleted (for example "closed by" plus a deleted
# id plus "with" collapses the two prepositions together).
def doubled-preposition [line: string]: nothing -> bool {
    $line =~ '\bby[ \t]+with\b'
}

# Scrub-prone verbs a deleted tracker id (the sentence's actual subject) used
# to precede. Shared by comment-start-verb (block-opening line) and
# mid-sentence-subjectless-verb (a sentence boundary mid-line).
const SCRUB_VERBS = '(boosts|added|moved|adds)'

# Checked only at the start of a comment block (see comment-block-boundary): a
# continuation line that happens to start with one of these words after a
# non-terminal previous line is not a defect.
def comment-start-verb [content: string]: nothing -> bool {
    $content =~ $'^($SCRUB_VERBS)\b'
}

# The same subject-less-verb shape, but where the deleted id sat mid-line
# right after a sentence-ending period/!/? instead of at the comment block's
# own start (for example a "main.css)." parenthetical close followed by a
# lone "moved the last two", where a deleted id used to open that sentence).
# Unlike comment-start-verb this does not need comment-block-boundary
# context: the sentence boundary is entirely within the line, so it is
# checked unconditionally in scrub-defect. Strips the comment marker first:
# a doc-comment line opens with a literal `!` (`//!`) or `*` run that would
# otherwise itself look like a sentence-ending punctuation mark.
def mid-sentence-subjectless-verb [line: string]: nothing -> bool {
    (comment-content $line) =~ $'[.!?][ \t]+($SCRUB_VERBS)\b'
}

def ends-sentence [content: string]: nothing -> bool {
    let trimmed = ($content | str trim --right)
    ($trimmed | str ends-with '.') or ($trimmed | str ends-with '!') or ($trimmed | str ends-with '?')
}

# True when the line at $idx opens a new comment block: the file start, a
# non-comment previous line (code or blank), a blank comment separator line,
# or a previous comment line whose prose already ended with a full stop.
# False for an ordinary wrapped continuation, so a comment line that merely
# happens to start with one of comment-start-verb's words mid-sentence is not
# flagged.
def comment-block-boundary [lines: list<string>, idx: int]: nothing -> bool {
    if $idx == 0 {
        true
    } else {
        let prev = ($lines | get ($idx - 1))
        if not (is-comment-line $prev) {
            true
        } else {
            let prev_content = (comment-content $prev)
            ($prev_content | str length) == 0 or (ends-sentence $prev_content)
        }
    }
}

# Any single-line defect shape, as a short label, or null when clean. Does
# NOT include the comment-start-verb shape, which needs the previous line's
# text to tell a block opening from a continuation; callers that have that
# context check comment-start-verb themselves (see main).
def scrub-defect [line: string]: nothing -> any {
    if (dangling-open $line) or (dangling-close $line) {
        "dangling punctuation beside a parenthesis"
    } else if (empty-bracket $line) {
        "empty parenthetical or link text"
    } else if (bare-possessive $line) {
        "bare possessive with no referent before it"
    } else if (bare-punctuation-line $line) {
        "line reduced to bare punctuation"
    } else if (doubled-preposition $line) {
        "two prepositions with the deleted id's object missing between them"
    } else if (mid-sentence-subjectless-verb $line) {
        "mid-line sentence opens on a verb with no subject after a sentence boundary"
    } else {
        null
    }
}

def self-test [] {
    let cases = [
        [line expect];
        ["(, default **Everyone**)" true]
        ["( F11,)." true]
        ["(decision 2026-05-26,) - no cert" true]
        ["(from `common/common.just`,)" true]
        ["(see kick/leave/enclave-delete,)." true]
        ["## [](https://example.invalid/issue/)" true]
        ["That endpoint does not exist yet ('s merge gate), so the release" true]
        ["'s freshness guarantee)." true]
        ["# ." true]
        ["// ," true]
        ["A normal sentence with (a parenthetical) and, a comma." false]
        ["A trailing comma before code, like `foo(a, b)`, is fine in prose." false]
        ["The empty set is written `{}`, not a parenthetical at all." false]
        ["See the config table (default: 60) for details." false]
        ["# closed by with commented template entries, so they need no allowlist." true]
        ["# closed by replacing them with commented template entries." false]
        ["The handler is called by with no arguments." true]
        ["The package depended on by both crates is pinned." false]
        ["# now `.lc-table-wrap` (`overflow-x: auto`, main.css). moved the last two" true]
        ["# now `.lc-table-wrap` (`overflow-x: auto`, main.css). A follow-up moved the last two" false]
        ["# thus this job) on any test failure. adds the `typecheck` stage beside" true]
        ["# thus this job) on any test failure. A follow-up adds the `typecheck` stage beside" false]
        ["# A sentence. Another sentence with a capitalized Added word." false]
    ]
    for case in $cases {
        let got = ((scrub-defect $case.line) != null)
        if $got != $case.expect {
            print --stderr $"self-test failed: expected defect=($case.expect), got ($got) for: ($case.line)"
            exit 1
        }
    }

    if not (exempt-site "docs/ROADMAP.md" 9) {
        print --stderr "self-test failed: exempt-site did not match a listed file:line pair"
        exit 1
    }
    if (exempt-site "docs/ROADMAP.md" 10) {
        print --stderr "self-test failed: exempt-site matched a line not on the list"
        exit 1
    }

    let boundary_cases = [
        [lines idx expect];
        [["// explicitly." "//" "# boosts navigation, swapping"] 2 true]
        [["let x = 1;" "// added the thing"] 1 true]
        [["// so any peer" "// added during the window"] 1 false]
        [["// floated -" "// moved into a different document"] 1 false]
        [["// with. `user` is" "// moved in here"] 1 false]
    ]
    for case in $boundary_cases {
        let got = (comment-block-boundary $case.lines $case.idx)
        if $got != $case.expect {
            print --stderr $"self-test failed: expected boundary=($case.expect), got ($got) for idx ($case.idx) of ($case.lines)"
            exit 1
        }
    }
    if not (comment-start-verb (comment-content "# boosts navigation")) {
        print --stderr "self-test failed: comment-start-verb did not match a listed verb"
        exit 1
    }
    if (comment-start-verb (comment-content "# This guard boosts navigation")) {
        print --stderr "self-test failed: comment-start-verb matched a capitalized, non-initial verb"
        exit 1
    }
}

# Markdown prose lines, fenced code blocks (``` ... ```) excluded.
def md-prose-lines [file: string]: nothing -> list<record<index: int, item: string>> {
    mut out = []
    mut in_fence = false
    for pair in (open --raw $file | lines | enumerate) {
        let trimmed = ($pair.item | str trim)
        if ($trimmed | str starts-with "```") {
            $in_fence = not $in_fence
            continue
        }
        if not $in_fence {
            $out = ($out | append $pair)
        }
    }
    $out
}

def is-comment-line [line: string]: nothing -> bool {
    let trimmed = ($line | str trim)
    ($trimmed | str starts-with "#") or ($trimmed | str starts-with "//") or ($trimmed | str starts-with "*")
}

def main [] {
    self-test

    let md_files = (glob **/*.md --exclude [common/**] | sort)
    let code_files = (
        (glob **/*.rs --exclude [common/**, target/**])
        | append (glob **/*.ts --exclude [common/**, node_modules/**])
        | append (glob **/*.js --exclude [common/**, node_modules/**])
        | append (glob **/*.nu --exclude [common/**])
        | append (glob **/*.{yml,yaml} --exclude [common/**])
        | append (if ("justfile" | path exists) { ["justfile"] } else { [] })
        | sort
    )

    mut problems = []

    for file in $md_files {
        for pair in (md-prose-lines $file) {
            if ($pair.item | str contains $MARKER) {
                continue
            }
            if (exempt-site $file ($pair.index + 1)) {
                continue
            }
            let defect = (scrub-defect $pair.item)
            if $defect != null {
                $problems = ($problems | append $"($file):($pair.index + 1): ($defect): ($pair.item | str trim)")
            }
        }
    }

    for file in $code_files {
        let lines = (open --raw $file | lines)
        for pair in ($lines | enumerate) {
            if not (is-comment-line $pair.item) {
                continue
            }
            if ($pair.item | str contains $MARKER) {
                continue
            }
            if (exempt-site $file ($pair.index + 1)) {
                continue
            }
            mut defect = (scrub-defect $pair.item)
            if $defect == null and (comment-block-boundary $lines $pair.index) and (comment-start-verb (comment-content $pair.item)) {
                $defect = "comment block opens on a verb with no subject before it"
            }
            if $defect != null {
                $problems = ($problems | append $"($file):($pair.index + 1): ($defect): ($pair.item | str trim)")
            }
        }
    }

    if ($problems | is-not-empty) {
        print --stderr "Scrub artifact: a tracker-id or reference removal left dangling punctuation, an empty parenthetical, a bare possessive, a punctuation-only line, a subject-less comment opener, or two touching prepositions behind. Fix the prose (or mark a line that must keep the shape with `PSTD-1.2.5: ignore-line`):"
        for p in $problems { print --stderr $"  ($p)" }
        exit 1
    }
    print $"check-scrub-artifacts: ($md_files | length) markdown files and ($code_files | length) code files checked, no scrub artifacts found."
}
