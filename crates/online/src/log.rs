//! The servers' log: one channel of lines, kept in a ring and pushed to
//! subscribers (the frontend's console, the debug server's log stream and
//! from there Code Designer Studio's "PS2 Online" output channel).

use std::{
    collections::VecDeque,
    fmt,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::sync::broadcast;

/// Lines kept for a subscriber that joins late.
const BACKLOG: usize = 2000;
/// Lines a slow subscriber may fall behind before it misses some.
const CHANNEL: usize = 4096;

/// How serious a line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Packet-level detail (hex dumps of every message).
    Debug,
    /// What a server did.
    Info,
    /// Something a client or the configuration got wrong.
    Warn,
    /// Something that stops a server working.
    Error,
}

impl Level {
    /// The level's name as written in lines and settings.
    pub fn name(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warning",
            Self::Error => "error",
        }
    }

    /// The level named `name` (`debug`, `info`, `warn`/`warning`, `error`).
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "debug" | "trace" => Some(Self::Debug),
            "info" | "information" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// One line of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// When it was written, in milliseconds since the Unix epoch.
    pub time_ms: u64,
    /// How serious it is.
    pub level: Level,
    /// The server that wrote it (`DNS`, `DNAS`, `MUIS`, ...).
    pub server: &'static str,
    /// The text.
    pub text: String,
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] [{}] {}", self.level.name(), self.server, self.text)
    }
}

/// The log every server writes to.
#[derive(Debug)]
pub struct Log {
    backlog: Mutex<VecDeque<Entry>>,
    sender: broadcast::Sender<Entry>,
    level: Level,
}

impl Log {
    /// A log that keeps lines at `level` and above.
    pub fn new(level: Level) -> Self {
        Self {
            backlog: Mutex::new(VecDeque::with_capacity(BACKLOG)),
            sender: broadcast::channel(CHANNEL).0,
            level,
        }
    }

    /// Whether lines at `level` are kept (to skip building a hex dump
    /// nobody keeps).
    pub fn enabled(&self, level: Level) -> bool {
        level >= self.level
    }

    /// The lines kept so far, and every line from now on.
    pub fn subscribe(&self) -> (Vec<Entry>, broadcast::Receiver<Entry>) {
        let backlog = self.backlog.lock().expect("log lock");
        // Subscribing under the lock: no line falls between the two.
        (backlog.iter().cloned().collect(), self.sender.subscribe())
    }

    /// Writes a line.
    pub fn write(&self, level: Level, server: &'static str, text: impl Into<String>) {
        if !self.enabled(level) {
            return;
        }
        let entry = Entry { time_ms: now_ms(), level, server, text: text.into() };
        let mut backlog = self.backlog.lock().expect("log lock");
        if backlog.len() == BACKLOG {
            backlog.pop_front();
        }
        backlog.push_back(entry.clone());
        let _ = self.sender.send(entry);
    }

    /// Writes an info line.
    pub fn info(&self, server: &'static str, text: impl Into<String>) {
        self.write(Level::Info, server, text);
    }

    /// Writes a warning.
    pub fn warn(&self, server: &'static str, text: impl Into<String>) {
        self.write(Level::Warn, server, text);
    }

    /// Writes an error.
    pub fn error(&self, server: &'static str, text: impl Into<String>) {
        self.write(Level::Error, server, text);
    }

    /// Writes a debug line, built only if debug lines are kept.
    pub fn debug(&self, server: &'static str, text: impl FnOnce() -> String) {
        if self.enabled(Level::Debug) {
            self.write(Level::Debug, server, text());
        }
    }
}

/// Milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscribers_get_the_backlog_then_new_lines() {
        let log = Log::new(Level::Info);
        log.info("DNS", "first");
        log.debug("DNS", || unreachable!("debug lines are not built at info"));
        let (backlog, mut live) = log.subscribe();
        assert_eq!(backlog.len(), 1);
        assert_eq!(backlog[0].to_string(), "[info] [DNS] first");
        log.warn("MAS", "second");
        let next = live.try_recv().unwrap();
        assert_eq!((next.level, next.server, next.text.as_str()), (Level::Warn, "MAS", "second"));
    }

    #[test]
    fn the_backlog_is_bounded() {
        let log = Log::new(Level::Info);
        for i in 0..BACKLOG + 5 {
            log.info("DME", i.to_string());
        }
        let (backlog, _) = log.subscribe();
        assert_eq!(backlog.len(), BACKLOG);
        assert_eq!(backlog[0].text, "5");
    }
}
