//! What a test of a window does when its host finds no window server. CI's
//! runners have one, so there the test fails with the reason: a test that
//! passes without its window would hide that no window opened, since a
//! passing test's output is not shown. Elsewhere, such as over SSH on a Mac,
//! the test says why and checks nothing more.

/// Fails the test in CI, which sets `CI`, and otherwise says that it skips.
pub fn missing(reason: &str) {
    #[expect(
        clippy::disallowed_methods,
        reason = "only CI, which sets this, promises a window server"
    )]
    let ci = std::env::var_os("CI").is_some_and(|it| !it.is_empty() && it != "false");
    assert!(
        !ci,
        "CI has a window server, but the host found none: {reason}"
    );
    eprintln!("skipped: the host cannot open a window here: {reason}");
}
