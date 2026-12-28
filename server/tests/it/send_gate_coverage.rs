//! Guard: every message write path runs the shared send gates.
//!
//! The send rules (posting policy, slow mode, enclave ban, per-user and
//! per-enclave rate limits, new-member cooldown, DM block) live in one helper,
//! `routes::room::check_send_gates`. A write path that forgets to call it
//! silently skips all of them - the exact defect that let a thread reply bypass
//! the posting policy. This lists the human message-send handlers and fails if
//! one stops calling the helper, so a new or edited path cannot drift off it
//! unnoticed. Bridge / webhook ingress paths gate differently by design and are
//! intentionally not listed here.

/// (source file relative to the server crate root, handler fn name).
const WRITE_PATHS: &[(&str, &str)] = &[
    ("src/routes/room.rs", "post_message"),
    ("src/routes/room.rs", "post_thread_reply"),
    ("src/routes/forward.rs", "post_forward"),
    ("src/routes/api.rs", "post_message"),
];

/// The source of the named `async fn`, from its signature to the first
/// column-0 `}` (its own closing brace; every inner brace is indented).
fn fn_source<'a>(src: &'a str, name: &str) -> &'a str {
    let needle = format!("async fn {name}(");
    let start = src
        .find(&needle)
        .unwrap_or_else(|| panic!("fn `{name}` not found"));
    let rest = &src[start..];
    let end = rest.find("\n}").map(|i| i + 2).unwrap_or(rest.len());
    &rest[..end]
}

#[test]
fn every_message_write_path_calls_check_send_gates() {
    // Tests run from the server crate root, so these paths resolve directly.
    for (file, name) in WRITE_PATHS {
        let src = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("read {file}: {e}"));
        let body = fn_source(&src, name);
        assert!(
            body.contains("check_send_gates"),
            "`{name}` ({file}) must call `check_send_gates`: without it the send \
             skips the posting policy, slow mode, enclave ban, rate limits and DM block"
        );
    }
}
