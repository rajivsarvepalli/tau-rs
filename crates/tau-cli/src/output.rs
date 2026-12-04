//! Writing to standard output.
//!
//! `println!` panics when what it prints cannot be written. That is what happens to
//! `tau models --all | head -3` once `head` has its three lines: the pipe is closed, and the
//! next line has nowhere to go. A program in a pipeline ends quietly then, with the status a
//! shell reports for a program that wrote into a closed pipe. [`say!`] does that.
//!
//! Print mode writes a run's output through its renderer, which goes on to the end of the
//! run whether or not anyone still reads: the work that was asked for is done and saved.
//! What it says on standard error beside that ([`say_aside!`]) is dropped when nobody reads
//! it, for the same reason.

use std::io::Write;

/// The exit status of a program that was writing into a pipe nobody reads any more.
pub(crate) const CLOSED_PIPE: i32 = 141;

/// Write one line to standard output. When nobody reads it any more, leave.
pub(crate) fn line(text: std::fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    let written = out.write_fmt(text).and_then(|()| out.write_all(b"\n")).and_then(|()| out.flush());
    if written.is_err_and(|error| error.kind() == std::io::ErrorKind::BrokenPipe) {
        std::process::exit(CLOSED_PIPE);
    }
}

/// Write one line to standard error. When it cannot be written there is nobody to tell,
/// and that is no reason to stop: what was asked for is done all the same.
pub(crate) fn aside(text: std::fmt::Arguments<'_>) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_fmt(text).and_then(|()| err.write_all(b"\n"));
}

/// `eprintln!` that does not panic when standard error is a pipe nobody reads.
macro_rules! say_aside {
    ($($text:tt)*) => {
        $crate::output::aside(format_args!($($text)*))
    };
}
pub(crate) use say_aside;

/// `println!` for output that may be read through a pipe: see the module's first lines.
macro_rules! say {
    () => {
        $crate::output::line(format_args!(""))
    };
    ($($text:tt)*) => {
        $crate::output::line(format_args!($($text)*))
    };
}
pub(crate) use say;
