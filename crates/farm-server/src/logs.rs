//! Per-device log fanout + bounded recent-line buffer.

use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard},
};

use tokio::sync::broadcast;

/// Recent log lines retained for new viewers.
pub const LOG_BACKLOG_CAPACITY: usize = 200;
/// Live log broadcast buffer; slow viewers drop old lines rather than stall.
pub const LOG_CHANNEL_CAPACITY: usize = 256;

/// Bounded log backlog plus live broadcast fanout for one device.
#[derive(Debug)]
pub struct DeviceLogs {
    lines: Mutex<VecDeque<String>>,
    tx: broadcast::Sender<String>,
}

impl Default for DeviceLogs {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceLogs {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(LOG_CHANNEL_CAPACITY);
        Self {
            lines: Mutex::new(VecDeque::with_capacity(LOG_BACKLOG_CAPACITY)),
            tx,
        }
    }

    fn lock_lines(&self) -> MutexGuard<'_, VecDeque<String>> {
        self.lines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Append one line to the bounded backlog and fan it out to subscribers.
    ///
    /// The backlog push and broadcast send happen under the same lock as
    /// [`Self::snapshot_and_subscribe`], so a new viewer gets each line either
    /// in its backlog or on the live channel, never both and never neither.
    pub fn push(&self, line: String) {
        if line.is_empty() {
            return;
        }
        let mut lines = self.lock_lines();
        while lines.len() >= LOG_BACKLOG_CAPACITY {
            lines.pop_front();
        }
        lines.push_back(line.clone());
        let _ = self.tx.send(line);
    }

    /// Clone the backlog and subscribe to live lines atomically with respect
    /// to [`Self::push`].
    pub fn snapshot_and_subscribe(&self) -> (Vec<String>, broadcast::Receiver<String>) {
        let lines = self.lock_lines();
        let snapshot = lines.iter().cloned().collect();
        let rx = self.tx.subscribe();
        (snapshot, rx)
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.lock_lines().iter().cloned().collect()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backlog_is_bounded_and_keeps_newest_lines() {
        let logs = DeviceLogs::new();
        for i in 0..(LOG_BACKLOG_CAPACITY + 5) {
            logs.push(format!("line-{i}"));
        }
        let snapshot = logs.snapshot();
        assert_eq!(snapshot.len(), LOG_BACKLOG_CAPACITY);
        assert_eq!(snapshot.first().map(String::as_str), Some("line-5"));
        assert_eq!(
            snapshot.last().map(String::as_str),
            Some(format!("line-{}", LOG_BACKLOG_CAPACITY + 4).as_str())
        );
    }

    #[test]
    fn empty_lines_are_ignored() {
        let logs = DeviceLogs::new();
        logs.push(String::new());
        assert!(logs.snapshot().is_empty());
    }

    #[test]
    fn subscribers_receive_live_lines_and_backlog() {
        let logs = DeviceLogs::new();
        logs.push("early".to_string());
        let (backlog, mut rx) = logs.snapshot_and_subscribe();
        assert_eq!(backlog, vec!["early"]);
        logs.push("live".to_string());
        assert_eq!(rx.try_recv().expect("live line"), "live");
    }
}
