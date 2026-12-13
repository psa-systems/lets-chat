#!/usr/bin/env nu

# Guard against the broken-prose shapes a mechanical tracker-id scrub leaves
# behind when it deletes a reference token but not the punctuation or words
# that depended on it: a parenthetical left with a comma or semicolon
# touching its open or close paren, an empty parenthetical or empty
# markdown link text, a sentence or parenthetical that opens straight onto
# a bare possessive with no noun before it, and a line reduced to bare
# punctuation with no words left (a comment or table cell gutted to a lone
# period or comma).
#
# Scanned set: Markdown prose (fenced code blocks skipped) in every markdown
# file, plus comment lines in Rust, TypeScript, JS, Nushell, and YAML files
# and the root justfile. Code lines are not scanned: a trailing comma before
# a real paren is ordinary syntax there, not prose.
# A line carrying the exact text `PSTD-1.2.5: ignore-line` is exempt.

const MARKER = "PSTD-1.2.5: ignore-line"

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
    ]
    for case in $cases {
        let got = ((scrub-defect $case.line) != null)
        if $got != $case.expect {
            print --stderr $"self-test failed: expected defect=($case.expect), got ($got) for: ($case.line)"
            exit 1
        }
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
        print --stderr "Scrub artifact: a tracker-id or reference removal left dangling punctuation, an empty parenthetical, a bare possessive, or a punctuation-only line behind. Fix the prose (or mark a line that must keep the shape with `PSTD-1.2.5: ignore-line`):"
        for p in $problems { print --stderr $"  ($p)" }
        exit 1
    }
    print $"check-scrub-artifacts: ($md_files | length) markdown files and ($code_files | length) code files checked, no scrub artifacts found."
}
