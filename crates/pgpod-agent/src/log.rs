//! Minimal logging to stderr.
//!
//! Not `tracing`: the agent is PID 1 in a container, so its output goes
//! straight to `podman logs` interleaved with PostgreSQL's own. A plain
//! prefixed line is the most legible thing there, and it keeps a
//! subscriber and its formatting machinery out of a binary that has to
//! stay small and statically linked.

//!
//! Each line is formatted in full and written with a single `write_all`.
//! stderr is unbuffered, and `eprintln!` with arguments may issue several
//! `write()`s for one line; with stdout merged into the same podman log,
//! a job report once landed in the middle of a log line and was lost.

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {
        $crate::log::line(&format!("pgpod-agent: {}\n", format!($($arg)*)))
    };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {
        $crate::log::line(&format!("pgpod-agent: WARN {}\n", format!($($arg)*)))
    };
}

/// Write one already-terminated line to stderr in a single call.
pub fn line(text: &str) {
    use std::io::Write as _;
    // Nowhere to report a failure to write a log line to.
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}
