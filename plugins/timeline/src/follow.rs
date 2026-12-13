//! Other machines' lanes, live: while the timeline is on screen, one stream per remote host to
//! that host's own `_timeline-follow` (contrib/remote's `remote_agents.sh follow-timeline`), each
//! read by a thread that keeps the newest payload. Every tick takes what arrived and merges the
//! last lanes of every host in ([`Builder::merge`]), so a host that is slow or unreachable keeps
//! showing its last lanes. Hidden, the streams stop: nothing talks to the other machines.

use std::io::{BufRead, BufReader};
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tx_client::remote;
use tx_core::TxCore;

use super::model::{Builder, Payload};

/// A stream that ended (a dropped link) is started again after this long.
const RETRY: Duration = Duration::from_secs(5);

/// One host's stream and the newest payload it delivered, not yet taken.
struct Stream {
    child: Child,
    newest: Arc<Mutex<Option<Payload>>>,
    /// It delivered lanes: until then, the host is loading.
    delivered: bool,
}

impl Stream {
    fn start(core: &TxCore, host: &str, days: &str) -> std::io::Result<Self> {
        let mut child = remote::follow_timeline(core, host, days)?;
        let stdout = child.stdout.take().expect("follow_timeline pipes stdout");
        let newest = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&newest);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                // an empty line is the follower's heartbeat; a line that does not parse is
                // another tx's format
                if let Ok(payload) = serde_json::from_str::<Payload>(&line) {
                    *slot.lock().expect("the reader never panics holding it") = Some(payload);
                }
            }
        });
        Ok(Self {
            child,
            newest,
            delivered: false,
        })
    }
}

struct Host {
    name: String,
    stream: Option<Stream>,
    started: Option<Instant>,
    /// The lanes it last delivered.
    lanes: Option<Payload>,
}

pub struct Remote {
    hosts: Vec<Host>,
    /// The history the streams were started for (whole days).
    days: String,
}

impl Remote {
    pub fn new(core: &TxCore) -> Self {
        Self {
            hosts: remote::hosts(core)
                .into_iter()
                .map(|name| Host {
                    name,
                    stream: None,
                    started: None,
                    lanes: None,
                })
                .collect(),
            days: String::new(),
        }
    }

    /// Keeps a stream to every host while `on_screen` (restarting one that ended, and all when
    /// the window needs another number of days), stops them otherwise, and takes what arrived.
    pub fn tick(&mut self, core: &TxCore, on_screen: bool, window: f64) {
        let days = format!("{}", (window / 1440.0).ceil().max(1.0));
        if !on_screen || days != self.days {
            self.stop();
            self.days = days;
        }
        for host in &mut self.hosts {
            if let Some(stream) = &mut host.stream {
                if let Some(payload) = stream.newest.lock().expect("never poisoned").take() {
                    host.lanes = Some(payload);
                    stream.delivered = true;
                }
                if stream.child.try_wait().ok().flatten().is_some() {
                    host.stream = None;
                }
            }
            let due = host.started.is_none_or(|at| at.elapsed() >= RETRY);
            if on_screen && host.stream.is_none() && due {
                host.started = Some(Instant::now());
                host.stream = Stream::start(core, &host.name, &self.days).ok();
            }
        }
    }

    /// Waits up to `timeout` for every host's first lanes (a snapshot's single look), then
    /// stops the streams.
    pub fn wait(&mut self, core: &TxCore, window: f64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline && self.hosts.iter().any(|host| host.lanes.is_none()) {
            self.tick(core, true, window);
            std::thread::sleep(Duration::from_millis(100));
        }
        self.stop();
    }

    /// The hosts whose stream has not delivered lanes yet: just started, restarted after a
    /// dropped link, or waiting to be.
    pub fn loading(&self) -> Vec<String> {
        self.hosts
            .iter()
            .filter(|host| !host.stream.as_ref().is_some_and(|stream| stream.delivered))
            .map(|host| host.name.clone())
            .collect()
    }

    /// `payload` with every host's last lanes merged in.
    pub fn merge(&self, builder: &Builder, mut payload: Payload) -> Payload {
        for host in &self.hosts {
            if let Some(lanes) = &host.lanes {
                builder.merge(&mut payload, &host.name, lanes.clone());
            }
        }
        payload
    }

    fn stop(&mut self) {
        for host in &mut self.hosts {
            if let Some(mut stream) = host.stream.take() {
                remote::stop(&mut stream.child);
            }
            host.started = None;
        }
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop();
    }
}
