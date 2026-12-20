#!/usr/bin/env nu

# Guard against the broken-prose shapes a mechanical tracker-id scrub leaves
# behind when it deletes a reference token but not the punctuation or words
# that depended on it: a parenthetical left with a comma or semicolon
# touching its open or close paren, an empty parenthetical or empty
# markdown link text, a sentence or parenthetical that opens straight onto
# a bare possessive with no noun before it, a parenthetical that opens onto
# a single verb glued straight onto a trailing apostrophe-s (a scrub that
# deleted the tracker id sitting between the verb and that apostrophe-s),
# a line reduced to bare punctuation with no words left (a comment or table
# cell gutted to a lone period or comma), a sentence boundary mid-line that
# opens straight onto a lowercase third-person-singular verb with no
# subject before it, a comment block that opens on a lowercase verb with
# no subject before it, two prepositions left touching each other with
# nothing between them (the deleted id was the object between them), and
# the reduced-relative-clause shape where the deleted id was the subject
# of "fixed", "removes", "removed", "moved", or "closed" (a noun phrase
# immediately followed by one of those verbs with no subject between
# them).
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

def verb-bare-possessive [line: string]: nothing -> bool {
    $line =~ '\([ \t]*[a-zA-Z]+s\x27s\b'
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
# to precede at the start of a comment block. Checked only there (see
# comment-block-boundary): a continuation line that happens to start with one
# of these words after a non-terminal previous line is not a defect.
const BLOCK_START_VERBS = '(boosts|added|moved|adds)'

def comment-start-verb [content: string]: nothing -> bool {
    $content =~ $'^($BLOCK_START_VERBS)\b'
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

# Scrub-prone verbs that a deleted tracker id (the
# sentence's actual subject) used to precede. A capitalized form at the same
# spot is ordinary English and not flagged; a lowercase form directly after
# a sentence boundary mid-line is the tell: the subject before it is gone.
# A comment line is NOT itself treated as a boundary here: `// resolves X`
# as the first line of a doc comment is ordinary style (the implicit
# subject is the function below it), not a scrub artifact.
def subject-less-verb [line: string]: nothing -> bool {
    let verbs = '(did|asks|adds|fixes|resolves|closes|boosts|added|moved)'
    # The char right before the period excludes a digit so an ordered-list
    # marker ("1. resolves ...") is not mistaken for a sentence boundary.
    let after_period = ('[^0-9]\.[ \t]+' + $verbs + '\b')
    $line =~ $after_period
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

# Two more shapes that only show up in CSS block comments, where a clause
# boundary is "once" rather than a period and a reduced relative clause
# ("same posture as fixed") drops the subject that would normally follow
# "as". Both are checked only against CSS comment text (see
# css-comment-lines below): outside CSS, "once adds" never occurs in this
# repo's prose, but a bare semicolon-then-verb or comma-then-verb check
# would flag genuine compound predicates ("Reuses the vocabulary; adds a
# single empty-state", "textarea; add `input-error`") that share a subject
# with the clause before them, so this repo does not check for that shape
# at all, in CSS or elsewhere.
def css-clause-boundary-verb [text: string]: nothing -> bool {
    let verbs = '(migrates|adds?|fix(es)?|resolves|closes)'
    $text =~ ('\bonce[ \t]+' + $verbs + '\b')
}

def css-reduced-relative-verb [text: string]: nothing -> bool {
    $text =~ '\bas (fixed|resolved|closed|added|migrated)\b'
}

# A sentence boundary that lands across a line wrap inside the same CSS
# `/* ... */` block: the previous comment line ends with a `.` or `;` and
# this one opens straight onto a lowercase scrub-prone verb. This is the
# CSS analogue of subject-less-verb, which only looks within one line.
def css-cross-line-verb [prev_ends_clause: bool, text: string]: nothing -> bool {
    let verbs = '(did|asks|migrates|adds?|fix(es)?|resolves|closes)'
    $prev_ends_clause and ($text =~ ('^' + $verbs + '\b'))
}

def strip-comment-marker [text: string]: nothing -> string {
    $text | str trim | str trim --left --char '*' | str trim
}

# CSS `/* ... */` block comments, one record per physical comment line, with
# `prev_ends_clause` true when the previous line of the SAME block ended in
# `.` or `;` (false for a block's first line, and for a comment that opens
# and closes on one line, since those never carry a subject across a wrap).
# CSS has no nested comments, so a simple open/close toggle is enough.
def css-comment-lines [file: string]: nothing -> list<record<index: int, text: string, prev_ends_clause: bool>> {
    mut out = []
    mut in_block = false
    mut carry = false
    for pair in (open --raw $file | lines | enumerate) {
        let raw = $pair.item
        if not $in_block {
            let open_idx = ($raw | str index-of "/*")
            if $open_idx >= 0 {
                let after_open = ($raw | str substring ($open_idx + 2)..)
                let close_idx = ($after_open | str index-of "*/")
                if $close_idx >= 0 {
                    let content = (strip-comment-marker ($after_open | str substring ..<$close_idx))
                    $out = ($out | append {index: $pair.index, text: $content, prev_ends_clause: false})
                } else {
                    let content = (strip-comment-marker $after_open)
                    $out = ($out | append {index: $pair.index, text: $content, prev_ends_clause: false})
                    $in_block = true
                    $carry = ($content =~ '[.;][ \t]*$')
                }
            }
        } else {
            let close_idx = ($raw | str index-of "*/")
            if $close_idx >= 0 {
                let content = (strip-comment-marker ($raw | str substring ..<$close_idx))
                $out = ($out | append {index: $pair.index, text: $content, prev_ends_clause: $carry})
                $in_block = false
                $carry = false
            } else {
                let content = (strip-comment-marker $raw)
                $out = ($out | append {index: $pair.index, text: $content, prev_ends_clause: $carry})
                $carry = ($content =~ '[.;][ \t]*$')
            }
        }
    }
    $out
}

# Any defect shape in a CSS comment line, as a short label, or null when
# clean. Includes the shared shapes (scrub-defect) plus the three CSS-only
# ones above.
def css-scrub-defect [prev_ends_clause: bool, text: string]: nothing -> any {
    let shared = (scrub-defect $text)
    if $shared != null {
        $shared
    } else if (css-cross-line-verb $prev_ends_clause $text) {
        "sentence-initial verb with no subject before it, carried from the line above"
    } else if (css-clause-boundary-verb $text) {
        "clause-boundary verb with no subject before it"
    } else if (css-reduced-relative-verb $text) {
        "reduced relative clause with no subject before \"as\""
    } else {
        null
    }
}

# Any defect shape on one line, as a short label, or null when clean. Does
# NOT include the comment-start-verb shape, which needs the previous line's
# text to tell a block opening from a continuation (see main).
def scrub-defect [line: string]: nothing -> any {
    if (dangling-open $line) or (dangling-close $line) {
        "dangling punctuation beside a parenthesis"
    } else if (empty-bracket $line) {
        "empty parenthetical or link text"
    } else if (bare-possessive $line) {
        "bare possessive with no referent before it"
    } else if (verb-bare-possessive $line) {
        "bare possessive glued onto the preceding verb"
    } else if (bare-punctuation-line $line) {
        "line reduced to bare punctuation"
    } else if (doubled-preposition $line) {
        "two prepositions with the deleted id's object missing between them"
    } else if (subject-less-verb $line) {
        "sentence-initial verb with no subject before it"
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
        ["finalize it (mirrors's remote-control backstop)." true]
        ["# ." true]
        ["// ," true]
        ["needs a mobile reflow. did that reflow for the composer" true]
        ["// first authed response stamps it from the server pref. adds the" true]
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
        ["(this harness's RTCPeerConnection stub has no getTransceivers)" false]
        ["the whole corpus's `(id, vec)` pairs for ranking" false]
        ["Full stop. Did this work as expected?" false]
        ["// resolves the session from." false]
        ["# This fixes the bug." false]
        ["The gate resolves conflicts automatically." false]
        ["this adds the one piece asks for that" false]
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

    let css_cases = [
        [prev_ends_clause text expect];
        [true "migrates templates onto them, and add the" true]
        [false "`[data-mode=\"dark\"]` / high-contrast palettes here." false]
        [true "adds the high-contrast variants." true]
        [false "Applies app-wide once migrates templates onto the tokens; until then" true]
        [false "readable against the dim surface (same posture as fixed" true]
        [false "text-success-content` by accident - same posture as fixed" true]
        [false "readable against the dim surface (same posture as the fix that" false]
        [false "A follow-up migrates templates onto them, and another adds the" false]
        [false "Applies app-wide once a follow-up migrates templates onto the tokens; until then" false]
        [true "A further change adds the high-contrast variants." false]
        [false "dark palette. Same token contract as :root, slate-based dark." false]
    ]
    for case in $css_cases {
        let got = ((css-scrub-defect $case.prev_ends_clause $case.text) != null)
        if $got != $case.expect {
            print --stderr $"self-test failed: expected css defect=($case.expect), got ($got) for \(prev_ends_clause=($case.prev_ends_clause)\): ($case.text)"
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
    let css_files = (glob **/*.css --exclude [common/**] | sort)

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

    for file in $css_files {
        for pair in (css-comment-lines $file) {
            if ($pair.text | str contains $MARKER) {
                continue
            }
            if (exempt-site $file ($pair.index + 1)) {
                continue
            }
            let defect = (css-scrub-defect $pair.prev_ends_clause $pair.text)
            if $defect != null {
                $problems = ($problems | append $"($file):($pair.index + 1): ($defect): ($pair.text)")
            }
        }
    }

    if ($problems | is-not-empty) {
        print --stderr "Scrub artifact: a tracker-id or reference removal left dangling punctuation, an empty parenthetical, a bare possessive, a punctuation-only line, a subject-less comment opener, two touching prepositions, or a verb with no subject behind. Fix the prose (or mark a line that must keep the shape with `PSTD-1.2.5: ignore-line`):"
        for p in $problems { print --stderr $"  ($p)" }
        exit 1
    }
    print $"check-scrub-artifacts: ($md_files | length) markdown files, ($code_files | length) code files, and ($css_files | length) CSS files checked, no scrub artifacts found."
}
