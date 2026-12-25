//! Per-process console (`console = true`): keeps the most recent output lines
//! in memory for process.console and feeds process.input to the child's stdin.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{Local, SecondsFormat};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, watch};

/// Longer lines are cut in the buffer (not in logfile/stdout), which bounds
/// its memory together with console_lines.
const MAX_LINE_BYTES: usize = 8 * 1024;

/// Lines accepted by process.input but not yet read by the child.
const INPUT_QUEUE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
    /// Echo of a line sent with process.input or stop_command.
    Stdin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleLine {
    pub seq: u64,
    pub time: String,
    pub stream: Stream,
    pub text: String,
}

/// Result of process.console. `next` is the `since` of the following request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleChunk {
    pub lines: Vec<ConsoleLine>,
    pub next: u64,
    /// Lines between `since` and the first returned one are already gone.
    pub dropped: bool,
}

/// Ring buffer of the last `capacity` lines. Survives restarts of the
/// process, so the output of a crashed run stays readable.
pub struct ConsoleBuffer {
    capacity: usize,
    lines: Mutex<VecDeque<ConsoleLine>>,
    /// Sequence number of the newest line; wakes waiting readers.
    last: watch::Sender<u64>,
}

impl ConsoleBuffer {
    pub fn new(capacity: usize) -> Self {
        // Numbering starts at the current time in ms instead of 0, so cursors
        // from before a restart of procd are older than every new line and
        // clients just continue instead of silently missing output.
        let base = Local::now().timestamp_millis().max(0) as u64;
        Self { capacity, lines: Mutex::default(), last: watch::Sender::new(base) }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<ConsoleLine>> {
        self.lines.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, stream: Stream, text: &str) {
        let time = Local::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut end = text.len().min(MAX_LINE_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let text = text[..end].to_owned();
        let mut lines = self.lock();
        let seq = *self.last.borrow() + 1;
        if lines.len() >= self.capacity {
            lines.pop_front();
        }
        lines.push_back(ConsoleLine { seq, time, stream, text });
        // Under the lock, so numbers and order always agree.
        self.last.send_replace(seq);
    }

    /// With `since`: the oldest `limit` lines after it. Without (or with a
    /// cursor from the future, e.g. after a clock step): the newest `limit`.
    pub fn read(&self, since: Option<u64>, limit: usize) -> ConsoleChunk {
        let lines = self.lock();
        let last = *self.last.borrow();
        let first = last + 1 - lines.len() as u64;
        let (skip, dropped) = match since.filter(|s| *s <= last) {
            Some(since) => ((since + 1).saturating_sub(first) as usize, since + 1 < first),
            None => (lines.len().saturating_sub(limit), false),
        };
        let lines: Vec<_> = lines.iter().skip(skip).take(limit).cloned().collect();
        let next = lines.last().map_or(last, |l| l.seq);
        ConsoleChunk { lines, next, dropped }
    }

    /// Like `read`, but waits up to `wait` for a line newer than `since`.
    pub async fn read_wait(&self, since: Option<u64>, limit: usize, wait: Duration) -> ConsoleChunk {
        if let Some(since) = since {
            let mut last = self.last.subscribe();
            // `!=` rather than `>`: a cursor from the future returns at once.
            let _ = tokio::time::timeout(wait, last.wait_for(|l| *l != since)).await;
        }
        self.read(since, limit)
    }
}

/// Writes queued lines to the child's stdin from a separate task, so a child
/// that doesn't read can't block API requests. Dropping all senders closes stdin.
pub fn spawn_input(mut stdin: ChildStdin) -> mpsc::Sender<String> {
    let (tx, mut rx) = mpsc::channel::<String>(INPUT_QUEUE);
    tokio::spawn(async move {
        while let Some(mut line) = rx.recv().await {
            line.push('\n');
            if stdin.write_all(line.as_bytes()).await.is_err() {
                return; // child closed its stdin or is gone
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(c: &ConsoleChunk) -> Vec<&str> {
        c.lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn cursor_limit_and_dropped_lines() {
        let b = ConsoleBuffer::new(3);
        let empty = b.read(None, 10);
        assert!(empty.lines.is_empty() && !empty.dropped);

        b.push(Stream::Stdout, "1");
        b.push(Stream::Stderr, "2");
        let c = b.read(Some(empty.next), 10);
        assert_eq!(texts(&c), ["1", "2"]);
        assert!(!c.dropped);
        assert!(b.read(Some(c.next), 10).lines.is_empty());

        b.push(Stream::Stdout, "3");
        b.push(Stream::Stdout, "4");
        b.push(Stream::Stdout, "5");
        assert_eq!(texts(&b.read(Some(c.next), 10)), ["3", "4", "5"]);
        assert!(!b.read(Some(c.next), 10).dropped);
        assert!(b.read(Some(empty.next), 10).dropped, "1 and 2 were evicted");

        // Without a cursor the newest lines, with one the next page.
        assert_eq!(texts(&b.read(None, 2)), ["4", "5"]);
        let page = b.read(Some(c.next), 2);
        assert_eq!(texts(&page), ["3", "4"]);
        assert_eq!(texts(&b.read(Some(page.next), 2)), ["5"]);

        assert_eq!(texts(&b.read(Some(0), 10)), ["3", "4", "5"], "cursor from an earlier procd run");
        assert_eq!(texts(&b.read(Some(u64::MAX), 10)), ["3", "4", "5"], "cursor from the future");
    }

    #[test]
    fn long_lines_are_cut_at_a_char_boundary() {
        let b = ConsoleBuffer::new(1);
        b.push(Stream::Stdout, &format!("a{}", "ä".repeat(MAX_LINE_BYTES)));
        let len = b.read(None, 1).lines[0].text.len();
        assert_eq!(len, MAX_LINE_BYTES - 1);
    }

    #[tokio::test]
    async fn waits_for_new_lines() {
        let b = std::sync::Arc::new(ConsoleBuffer::new(10));
        let next = b.read(None, 1).next;
        assert!(b.read_wait(Some(next), 10, Duration::from_millis(20)).await.lines.is_empty());

        let writer = std::sync::Arc::clone(&b);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            writer.push(Stream::Stdout, "late");
        });
        let c = tokio::time::timeout(Duration::from_secs(5), b.read_wait(Some(next), 10, Duration::from_secs(30))).await;
        assert_eq!(texts(&c.unwrap()), ["late"]);
    }
}
