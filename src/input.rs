//! Lines from stdin, shared by the REPL and `browse`.
//!
//! One background thread reads stdin line by line into a channel, and every
//! reader takes lines from that channel. This is what lets `browse` wait for
//! Enter without stealing input: if the user clicks Done in the page instead,
//! no read is left pending in `browse`, so the next line typed still goes to
//! the REPL. All stdin reads must go through here.

use std::io::{self, BufRead};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;

/// What [`try_line`] found.
#[derive(Debug, PartialEq)]
pub enum TryLine {
    /// A line the user entered, with its line ending.
    Line(String),
    /// Nothing entered yet.
    Pending,
    /// Stdin is closed (or unreadable): no more lines will come.
    Eof,
}

/// Waits for the next line of stdin, with its line ending; `None` at EOF.
pub fn next_line() -> Option<String> {
    lines().recv().ok()
}

/// The next line of stdin if one has already been entered, without waiting.
pub fn try_line() -> TryLine {
    match lines().try_recv() {
        Ok(line) => TryLine::Line(line),
        Err(TryRecvError::Empty) => TryLine::Pending,
        Err(TryRecvError::Disconnected) => TryLine::Eof,
    }
}

/// The receiving end of the stdin channel, starting the reader thread the
/// first time it's needed (so programs that never read stdin never touch it).
fn lines() -> MutexGuard<'static, Receiver<String>> {
    static LINES: OnceLock<Mutex<Receiver<String>>> = OnceLock::new();
    LINES
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || send_lines(io::stdin().lock(), &tx));
            Mutex::new(rx)
        })
        .lock()
        .expect("no thread panics while holding the stdin channel")
}

/// Sends each line of `reader` until EOF or a read error. Returning drops the
/// sender, which is how receivers learn that no more lines will come.
fn send_lines(mut reader: impl BufRead, tx: &Sender<String>) {
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                if tx.send(line).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_every_line_then_disconnects() {
        let (tx, rx) = mpsc::channel();
        send_lines(io::Cursor::new("one\ntwo"), &tx);
        drop(tx);
        assert_eq!(rx.try_recv(), Ok("one\n".to_string()));
        assert_eq!(rx.try_recv(), Ok("two".to_string()));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
    }
}
