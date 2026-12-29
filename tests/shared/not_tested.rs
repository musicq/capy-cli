//! What a test says when it can't check something on this computer. It passes then, so this must not be hidden as the
//! rest of what a passing test prints. CI collects these lines (.github/workflows/ci.yml).

use std::io::Write;

/// The tests' part of the environment: ways to hold commands that have to work here, with blanks between them. On a
/// computer that is known to have them, a sandbox that doesn't start is a failure
pub const MUST_WORK: &str = "CAPY_TEST_MUST_SANDBOX";

/// `why` begins with what is missing: `no fish here`
pub fn not_tested(why: impl std::fmt::Display) {
    // `cargo test` catches only what the print macros write. In one piece, as tests run at the same time
    let line = format!("not tested: {why}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// No sandbox starts here in this way (`bubblewrap`, `sandbox-exec`, …)
#[allow(dead_code)] // Not every test program has one
pub fn no_sandbox(way: &str) {
    let must = std::env::var(MUST_WORK).unwrap_or_default();
    assert!(
        !must.split_whitespace().any(|name| name == way),
        "{way} has to work here ({MUST_WORK}), and it doesn't start"
    );
    not_tested(format_args!("{way} can't start here"));
}
