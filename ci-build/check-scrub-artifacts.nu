#!/usr/bin/env nu

# Guard against the broken-prose shapes a mechanical tracker-id scrub leaves
# behind when it deletes a reference token but not the punctuation or words
# that depended on it: a parenthetical left with a comma or semicolon
# touching its open or close paren, an empty parenthetical or empty
# markdown link text, a sentence or parenthetical that opens straight onto
# a bare possessive with no noun before it, a line reduced to bare
# punctuation with no words left (a comment or table cell gutted to a lone
# period or comma), and the reduced-relative-clause shape where the deleted
# id was the subject of "fixed", "removes", "removed", "moved", or "closed"
# (a noun phrase immediately followed by one of those verbs with no subject
# between them).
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

def bare-punctuation-line [line: string]: nothing -> bool {
    let trimmed = ($line | str trim | str trim --left --char '#' | str trim --left --char '/' | str trim --left --char '*' | str trim)
    ($trimmed | str length) > 0 and ($trimmed =~ '^[.,;:]+$')
}

# A scrubbed tracker id can also have been the subject of a reduced relative
# clause ("the gap [an id] fixed" = "the gap [that an id] fixed"), rather
# than a sentence-initial subject; deleting it then leaves one of these verbs
# with no subject between it and the word before it, which misreads as that
# word's own agent. Like the other checks above, this stays a short, curated
# word list rather than general grammar inference:
# "NOUN verb" is ordinary, correct English far more often than it is this
# defect (a gerund or common noun is a perfectly good subject - "lowering
# removes just one", "the room removes the row"), so flagging every such
# bigram floods the gate with false positives across the existing tree.
# Narrowing to the exact words this scrub left behind keeps the gate able to
# pass on the current tree while still catching a repeat of the same defect.
const MISSING_SUBJECT_VERBS = [fixed, removes, removed, moved, closed]

# A subordinator can never be directly followed by a bare finite verb with
# nothing acting as a subject in between, so this half needs no curated
# noun list to stay false-positive-free.
const SUBORDINATORS = [when, after, before, while, once, since, although, because, until, unless]

# The specific noun-phrase heads this scrub stranded directly before one of
# `MISSING_SUBJECT_VERBS`. Add to this list only for a confirmed instance of
# the same defect, not for every noun that could grammatically precede one of
# these verbs - that is what floods the gate (see above).
const STRANDED_NOUNS = [shape, primitive, drift, gap]

def line-words [line: string]: nothing -> list<string> {
    ($line | str downcase | split row -r "[^a-zA-Z0-9_'-]+" | where {|w| ($w | str length) > 0 })
}

def missing-subject [line: string]: nothing -> bool {
    let words = (line-words $line)
    for i in 0..<($words | length) {
        if (($words | get $i) in $MISSING_SUBJECT_VERBS) and $i >= 1 {
            let w1 = ($words | get ($i - 1))
            if ($w1 in $SUBORDINATORS) or ($w1 in $STRANDED_NOUNS) {
                return true
            }
        }
    }
    false
}

# Any defect shape on one line, as a short label, or null when clean.
def scrub-defect [line: string]: nothing -> any {
    if (dangling-open $line) or (dangling-close $line) {
        "dangling punctuation beside a parenthesis"
    } else if (empty-bracket $line) {
        "empty parenthetical or link text"
    } else if (bare-possessive $line) {
        "bare possessive with no referent before it"
    } else if (bare-punctuation-line $line) {
        "line reduced to bare punctuation"
    } else if (missing-subject $line) {
        "verb with no subject in the preceding clause"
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
        ["Same read-then-act shape closed on the consume path." true]
        ["relink was the takeover primitive removes, so a rotated sub is now" true]
        ["the same drift fixed for the unread queries." true]
        ["the same gap fixed for the author." true]
        ["orphaned when removed the enclave landing menu;" true]
        ["impossible to create after moved create-chat into the live" true]
        ["A later fix closed the same read-then-act shape on the consume path." false]
        ["relink was the takeover primitive a later fix removed, so a rotated sub is now" false]
        ["A follow-up fixed the same drift for the unread queries." false]
        ["the same gap a follow-up fixed for the author." false]
        ["orphaned when a prior change removed the enclave landing menu;" false]
        ["impossible to create after a prior change moved create-chat into the live" false]
        ["It closed the ticket once the tests passed." false]
        ["This fixed the flaky test." false]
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
        for pair in (open --raw $file | lines | enumerate) {
            if not (is-comment-line $pair.item) {
                continue
            }
            if ($pair.item | str contains $MARKER) {
                continue
            }
            let defect = (scrub-defect $pair.item)
            if $defect != null {
                $problems = ($problems | append $"($file):($pair.index + 1): ($defect): ($pair.item | str trim)")
            }
        }
    }

    if ($problems | is-not-empty) {
        print --stderr "Scrub artifact: a tracker-id or reference removal left dangling punctuation, an empty parenthetical, a bare possessive, a punctuation-only line, or a verb with no subject behind. Fix the prose (or mark a line that must keep the shape with `PSTD-1.2.5: ignore-line`):"
        for p in $problems { print --stderr $"  ($p)" }
        exit 1
    }
    print $"check-scrub-artifacts: ($md_files | length) markdown files and ($code_files | length) code files checked, no scrub artifacts found."
}
