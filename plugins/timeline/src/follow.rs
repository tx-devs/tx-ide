//! Live companion session (`tx timeline follow [--key NAME] [--open]`): a separate `tx` process
//! that attaches a real nested tmux client and switches it whenever the linked timeline's cursor
//! moves, treating local agents and remote `<host>:<agent>` agents identically.

use std::ffi::CStr;
use std::io::{self, IsTerminal, Write};
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use tx_client::show::Show;
use tx_client::tmux::{
    FOLLOW_CHANNEL_OPTION, FOLLOW_PANE_OPTION, FOLLOW_SID_OPTION, FOLLOW_TARGET_OPTION, Ui,
};
use tx_client::views::{self, ViewKind, ViewRequest};
use tx_core::TxCore;

use crate::focus::{self, FocusEntry};

const POLL_INTERVAL: Duration = Duration::from_millis(80);
/// Brief settle delay when switching between local or already-proxied sessions during key-repeat.
const LOCAL_DEBOUNCE: Duration = Duration::from_millis(80);
/// Longer dwell before opening a brand-new SSH remote proxy for an unproxied remote lane.
const REMOTE_OPEN_DWELL: Duration = Duration::from_millis(350);
const SWITCH_RETRY_DELAY: Duration = Duration::from_millis(30);
const DETACH_WAIT_TIMEOUT: Duration = Duration::from_millis(1_500);

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_signal: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_stop_signal as *const () as usize;
    action.sa_flags = 0;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: async-signal-safe handler writing an AtomicBool.
        unsafe {
            let _ = libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

fn stdin_tty_path() -> Option<String> {
    // SAFETY: `ttyname` returns a pointer to a static NUL-terminated path or null.
    let pointer = unsafe { libc::ttyname(libc::STDIN_FILENO) };
    if pointer.is_null() {
        return None;
    }
    // SAFETY: non-null return from `ttyname` is a valid C string.
    let text = unsafe { CStr::from_ptr(pointer) }.to_str().ok()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// Raw stdin guard used ONLY while no nested `tmux attach-session` child is running.
/// Restores original termios immediately on drop so tmux inherits a normal terminal.
struct IdleRawStdin {
    fd: RawFd,
    original: libc::termios,
}

impl IdleRawStdin {
    fn enter() -> Option<Self> {
        let fd = libc::STDIN_FILENO;
        // SAFETY: standard POSIX termios queries on stdin.
        unsafe {
            if libc::isatty(fd) == 0 {
                return None;
            }
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut original) != 0 {
                return None;
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self { fd, original })
        }
    }

    /// Waits up to `timeout` for a single byte from stdin while idle.
    fn poll_key(&self, timeout: Duration) -> Option<u8> {
        let mut poll_fd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: polling valid stdin fd.
        let ready = unsafe { libc::poll(&mut poll_fd, 1, millis) };
        if ready <= 0 || (poll_fd.revents & libc::POLLIN) == 0 {
            return None;
        }
        let mut byte = 0u8;
        // SAFETY: reading 1 byte after POLLIN on stdin.
        let count = unsafe { libc::read(self.fd, (&mut byte as *mut u8).cast(), 1) };
        (count == 1).then_some(byte)
    }
}

impl Drop for IdleRawStdin {
    fn drop(&mut self) {
        // SAFETY: restoring previously fetched termios on stdin.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

/// Ensures `@tx-follow-pane`, `@tx-follow-channel` and `@tx-follow-target` are cleaned up on exit.
struct PaneCleanup<'a> {
    ui: &'a Ui,
    own_pane: Option<String>,
    own_session: Option<String>,
    owns_follow_session: bool,
}

impl Drop for PaneCleanup<'_> {
    fn drop(&mut self) {
        if let Some(pane) = self.own_pane.as_deref() {
            self.ui.unset_pane_option(pane, FOLLOW_PANE_OPTION);
            self.ui.unset_pane_option(pane, FOLLOW_CHANNEL_OPTION);
        }
        if self.owns_follow_session
            && let Some(session) = self.own_session.as_deref()
        {
            self.ui.unset_session_option(session, FOLLOW_TARGET_OPTION);
            self.ui.unset_session_option(session, FOLLOW_SID_OPTION);
            self.ui.unset_session_option(session, FOLLOW_CHANNEL_OPTION);
        }
        if self.own_pane.is_some() || self.owns_follow_session {
            self.ui.refresh_labels();
        }
    }
}

/// Background proxy opener result for an unproxied `<host>:<agent>` lane.
struct PendingProxy {
    target: String,
    receiver: Receiver<Result<String, String>>,
}

/// Active child `tmux attach-session` running in the foreground of this pane's TTY.
struct ActiveAttach {
    child: Child,
    session: String,
}

/// Creates (or reuses) the managed `timeline-follow[-<key>]` `tx` session and optionally shows it.
pub fn open_session(
    core: &TxCore,
    key: Option<&str>,
    detach: bool,
    show: Show,
) -> Result<Option<String>, String> {
    let ui = Ui::from_core(core);
    let session_name = focus::follow_session_name(key);
    let normalized_key = focus::normalize_key(key);

    if !ui.has_session(&session_name) {
        let mut arguments = core.config().cli_arguments();
        arguments.extend(["timeline".to_owned(), "follow".to_owned()]);
        if let Some(channel) = normalized_key {
            arguments.extend(["--key".to_owned(), channel.to_owned()]);
        }
        let program = tx_core::sdk::tx_bin().to_string_lossy().into_owned();
        views::open(
            &ui,
            &ViewRequest {
                name: &session_name,
                kind: ViewKind::Timeline,
                program: &program,
                arguments: &arguments,
                working_directory: &core.config().directories.data,
                tags: &[],
                parent_id: None,
                bound: normalized_key,
            },
        )
        .map_err(|error| error.to_string())?;
        ui.set_session_option(&session_name, "status", "off")
            .map_err(|error| error.to_string())?;
        let channel_value = normalized_key.unwrap_or(focus::DEFAULT_KEY);
        ui.set_session_option(&session_name, FOLLOW_CHANNEL_OPTION, channel_value)
            .map_err(|error| error.to_string())?;
    }

    if !detach && ui.inside() {
        let pane = std::env::var("TMUX_PANE").ok();
        let client = pane
            .as_deref()
            .and_then(|pane_id| ui.client_for_pane(pane_id))
            .or_else(|| ui.display_message("#{client_name}", None));
        if let Some(client) = client {
            ui.show_session(&client, show, &session_name, pane.as_deref())?;
            return Ok(None);
        }
    }

    if !detach && io::stdin().is_terminal() {
        let error = ui.attach_exec(&format!("={session_name}"));
        return Err(format!("cannot attach tmux: {error}"));
    }

    Ok(Some(session_name))
}

/// Runs the foreground follower loop in the current pane/terminal.
pub fn run(core: &TxCore, key: Option<&str>) -> io::Result<()> {
    install_signal_handlers();

    let ui = Ui::from_core(core);
    let own_pane = ui.current_pane_id();
    let own_session = ui.current_session_name();
    let own_tty = stdin_tty_path()
        .or_else(|| ui.display_message("#{pane_tty}", own_pane.as_deref()));

    let tx_program = tx_core::sdk::tx_bin();
    let tx_arguments = core.config().cli_arguments();
    let channel_label = focus::follow_session_name(key);
    let channel_value = focus::normalize_key(key).unwrap_or(focus::DEFAULT_KEY);
    let owns_follow_session = own_session.as_deref() == Some(channel_label.as_str());

    if let Some(pane) = own_pane.as_deref() {
        let _ = ui.set_pane_option(pane, FOLLOW_PANE_OPTION, "1");
        let _ = ui.set_pane_option(pane, FOLLOW_CHANNEL_OPTION, channel_value);
    }
    if owns_follow_session
        && let Some(session) = own_session.as_deref()
    {
        let _ = ui.set_session_option(session, FOLLOW_CHANNEL_OPTION, channel_value);
    }
    if own_pane.is_some() || owns_follow_session {
        ui.refresh_labels();
    }
    let _cleanup = PaneCleanup {
        ui: &ui,
        own_pane: own_pane.clone(),
        own_session: own_session.clone(),
        owns_follow_session,
    };

    let mut state = FollowerState {
        ui: &ui,
        key,
        own_tty,
        own_session,
        owns_follow_session,
        tx_program,
        tx_arguments,
        channel_label,
        active: None,
        idle_raw: None,
        last_seen_focus: None,
        focus_changed_at: None,
        has_attached_once: false,
        detached_focus_key: None,
        pending_proxy: None,
        remote_error: None,
        last_status_screen: None,
    };

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        if state.step()? {
            break;
        }
    }

    state.detach_active();
    state.idle_raw = None;
    Ok(())
}

struct FollowerState<'a> {
    ui: &'a Ui,
    key: Option<&'a str>,
    own_tty: Option<String>,
    own_session: Option<String>,
    owns_follow_session: bool,
    tx_program: PathBuf,
    tx_arguments: Vec<String>,
    channel_label: String,
    active: Option<ActiveAttach>,
    idle_raw: Option<IdleRawStdin>,
    last_seen_focus: Option<FocusEntry>,
    focus_changed_at: Option<Instant>,
    has_attached_once: bool,
    /// Set when the operator manually detaches (`prefix d`) from a still-live session so we
    /// don't immediately re-attach until focus changes or Enter is pressed.
    detached_focus_key: Option<(String, String)>,
    pending_proxy: Option<PendingProxy>,
    remote_error: Option<(String, String)>,
    last_status_screen: Option<String>,
}

impl FollowerState<'_> {
    /// One tick of the supervisor loop. Returns `Ok(true)` when the operator asked to quit.
    fn step(&mut self) -> io::Result<bool> {
        // 1. Check whether an active nested tmux client exited on its own.
        if let Some(exited_session) = self.poll_active_exit()? {
            self.clear_follow_target();
            if self.ui.has_session(&exited_session)
                && let Some(focus) = &self.last_seen_focus
            {
                self.detached_focus_key = Some((focus.sid.clone(), focus.name.clone()));
            }
        }

        // 2. Poll any in-flight background remote proxy creation.
        self.poll_pending_proxy();

        // 3. Read the shared focus key from tmux.
        let current_focus = focus::read(self.ui, self.key);
        if current_focus != self.last_seen_focus {
            let previous_identity = self
                .last_seen_focus
                .as_ref()
                .map(|entry| (entry.sid.clone(), entry.name.clone()));
            let next_identity = current_focus
                .as_ref()
                .map(|entry| (entry.sid.clone(), entry.name.clone()));
            if previous_identity != next_identity {
                self.detached_focus_key = None;
                self.pending_proxy = None;
                self.remote_error = None;
                self.focus_changed_at = Some(Instant::now());
            }
            self.last_seen_focus = current_focus;
            self.publish_follow_sid();
        }

        // 4. Reconcile active attachment / status screen with the focused lane.
        self.reconcile()?;

        // 5. Wait for the next tick (listening for idle keypresses only when no child owns stdin).
        if self.active.is_some() {
            thread::sleep(POLL_INTERVAL);
            return Ok(false);
        }

        if self.idle_raw.is_none() {
            self.idle_raw = IdleRawStdin::enter();
        }
        let key_byte = match &self.idle_raw {
            Some(raw) => raw.poll_key(POLL_INTERVAL),
            None => {
                thread::sleep(POLL_INTERVAL);
                None
            }
        };
        match key_byte {
            Some(b'q') | Some(0x03) => return Ok(true),
            Some(b'\r') | Some(b'\n') if self.detached_focus_key.is_some() => {
                self.detached_focus_key = None;
                self.focus_changed_at = None;
            }
            _ => {}
        }
        Ok(false)
    }

    fn poll_active_exit(&mut self) -> io::Result<Option<String>> {
        let Some(active) = self.active.as_mut() else {
            return Ok(None);
        };
        match active.child.try_wait()? {
            Some(_) => {
                let session = active.session.clone();
                self.active = None;
                self.last_status_screen = None;
                Ok(Some(session))
            }
            None => Ok(None),
        }
    }

    fn poll_pending_proxy(&mut self) {
        let Some(pending) = &self.pending_proxy else {
            return;
        };
        match pending.receiver.try_recv() {
            Ok(Ok(_session)) => {
                self.pending_proxy = None;
                self.remote_error = None;
            }
            Ok(Err(error)) => {
                let target = pending.target.clone();
                self.pending_proxy = None;
                self.remote_error = Some((target, error));
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                let target = pending.target.clone();
                self.pending_proxy = None;
                self.remote_error = Some((target, "remote proxy opener aborted".to_owned()));
            }
        }
    }

    fn reconcile(&mut self) -> io::Result<()> {
        let Some(entry) = self.last_seen_focus.clone() else {
            self.detach_active();
            self.draw_status(
                &self.channel_label.clone(),
                "waiting for timeline focus",
                "move cursor in tx timeline (or prefix+T)  ·  q quit",
            )?;
            return Ok(());
        };

        let focus_identity = (entry.sid.clone(), entry.name.clone());
        if self.detached_focus_key.as_ref() == Some(&focus_identity) {
            self.detach_active();
            self.draw_status(
                &entry.name,
                "detached",
                "Enter re-attach  ·  move cursor in timeline  ·  q quit",
            )?;
            return Ok(());
        }

        if !entry.live {
            self.detach_active();
            let detail = if entry.meta.is_empty() {
                "ended".to_owned()
            } else {
                format!("ended  ·  {}", entry.meta)
            };
            self.draw_status(
                &entry.name,
                &detail,
                "j/k in timeline  ·  A artifacts  ·  q quit",
            )?;
            return Ok(());
        }

        // Resolve local vs remote session uniformly.
        if let Some((host, agent)) = tx_client::remote::split_target(&entry.name) {
            let proxy_session = tx_client::remote::proxy_session_name(host, agent);
            if self.ui.has_session(&proxy_session) {
                if self.ready_for_local_switch() {
                    self.attach_or_switch(&proxy_session)?;
                }
                return Ok(());
            }

            if let Some(reason) = self
                .remote_error
                .as_ref()
                .filter(|(failed_target, _)| failed_target == &entry.name)
                .map(|(_, reason)| reason.clone())
            {
                self.detach_active();
                self.draw_status(
                    &entry.name,
                    &reason,
                    "move cursor in timeline  ·  q quit",
                )?;
                return Ok(());
            }

            let elapsed = self
                .focus_changed_at
                .map_or(REMOTE_OPEN_DWELL, |since| since.elapsed());
            if elapsed < REMOTE_OPEN_DWELL {
                return Ok(());
            }

            self.detach_active();
            self.draw_status(
                &entry.name,
                "connecting remote proxy...",
                "move cursor in timeline to cancel  ·  q quit",
            )?;

            if self
                .pending_proxy
                .as_ref()
                .is_none_or(|pending| pending.target != entry.name)
            {
                self.start_remote_proxy(&entry.name);
            }
            return Ok(());
        }

        // Local agent session.
        if !self.ui.has_session(&entry.name) {
            self.detach_active();
            self.draw_status(
                &entry.name,
                "session not running",
                "move cursor in timeline  ·  q quit",
            )?;
            return Ok(());
        }

        if self.ready_for_local_switch() {
            self.attach_or_switch(&entry.name)?;
        }
        Ok(())
    }

    fn ready_for_local_switch(&self) -> bool {
        if !self.has_attached_once {
            return true;
        }
        self.focus_changed_at
            .is_none_or(|since| since.elapsed() >= LOCAL_DEBOUNCE)
    }

    fn start_remote_proxy(&mut self, target: &str) {
        let (sender, receiver) = mpsc::channel();
        let worker_ui = self.ui.clone();
        let tx_program = self.tx_program.clone();
        let tx_arguments = self.tx_arguments.clone();
        let target_owned = target.to_owned();
        thread::spawn(move || {
            let result = tx_client::remote::ensure_proxy_via(
                &worker_ui,
                &tx_program,
                &tx_arguments,
                &target_owned,
            );
            let _ = sender.send(result);
        });
        self.pending_proxy = Some(PendingProxy {
            target: target.to_owned(),
            receiver,
        });
    }

    fn attach_or_switch(&mut self, target_session: &str) -> io::Result<()> {
        if self.own_session.as_deref() == Some(target_session) {
            self.detach_active();
            self.draw_status(
                target_session,
                "cannot follow own session",
                "move cursor in timeline  ·  q quit",
            )?;
            return Ok(());
        }

        if let Some(active) = &self.active
            && active.session == target_session
        {
            return Ok(());
        }

        if self.active.is_some()
            && let Some(tty) = self.own_tty.clone()
        {
            let target_flag = format!("={target_session}");
            let switched = self
                .ui
                .run(&["switch-client", "-c", &tty, "-t", &target_flag])
                .is_ok()
                || {
                    thread::sleep(SWITCH_RETRY_DELAY);
                    self.ui
                        .run(&["switch-client", "-c", &tty, "-t", &target_flag])
                        .is_ok()
                };
            if switched {
                if let Some(active) = self.active.as_mut() {
                    active.session = target_session.to_owned();
                }
                self.publish_follow_target(target_session);
                return Ok(());
            }
            // Fall back to a clean respawn if switch-client failed (e.g. client exited mid-race).
            self.detach_active();
        }

        // Restore cooked terminal mode before handing the TTY to tmux.
        self.idle_raw = None;
        self.last_status_screen = None;
        let child = self
            .ui
            .command(&[
                "attach-session",
                "-f",
                "ignore-size",
                "-t",
                &format!("={target_session}"),
            ])
            .env_remove("TMUX")
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;

        self.active = Some(ActiveAttach {
            child,
            session: target_session.to_owned(),
        });
        self.has_attached_once = true;
        self.publish_follow_target(target_session);
        Ok(())
    }

    fn detach_active(&mut self) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        if let Some(tty) = self.own_tty.as_deref() {
            self.ui.quiet(&["detach-client", "-t", tty]);
        }
        let deadline = Instant::now() + DETACH_WAIT_TIMEOUT;
        loop {
            match active.child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = active.child.kill();
                    let _ = active.child.wait();
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(15)),
            }
        }
        self.clear_follow_target();
        self.last_status_screen = None;
    }

    fn publish_follow_sid(&self) {
        if !self.owns_follow_session {
            return;
        }
        let Some(session) = self.own_session.as_deref() else {
            return;
        };
        match &self.last_seen_focus {
            Some(entry) => {
                let token = if tx_client::remote::split_target(&entry.name).is_some()
                    || entry.sid.is_empty()
                {
                    entry.name.as_str()
                } else {
                    entry.sid.as_str()
                };
                let _ = self
                    .ui
                    .set_session_option(session, FOLLOW_SID_OPTION, token);
            }
            None => self.ui.unset_session_option(session, FOLLOW_SID_OPTION),
        }
    }

    fn publish_follow_target(&self, target_session: &str) {
        if self.owns_follow_session
            && let Some(session) = self.own_session.as_deref()
        {
            let _ = self
                .ui
                .set_session_option(session, FOLLOW_TARGET_OPTION, target_session);
        }
        self.ui.refresh_labels();
    }

    fn clear_follow_target(&self) {
        if self.owns_follow_session
            && let Some(session) = self.own_session.as_deref()
        {
            self.ui.unset_session_option(session, FOLLOW_TARGET_OPTION);
        }
        self.ui.refresh_labels();
    }

    fn draw_status(&mut self, title: &str, detail: &str, hint: &str) -> io::Result<()> {
        let rendered = format!("{title}\n{detail}\n{hint}");
        if self.last_status_screen.as_deref() == Some(rendered.as_str()) {
            return Ok(());
        }
        self.last_status_screen = Some(rendered);
        let mut stdout = io::stdout().lock();
        // Reset terminal attributes, clear screen, move home, show cursor cleanly.
        write!(
            stdout,
            "\x1b[0m\x1b[?1049l\x1b[2J\x1b[H\r\n  \x1b[1m{title}\x1b[0m\r\n  \x1b[2m{detail}\x1b[0m\r\n\r\n  \x1b[2m{hint}\x1b[0m\r\n"
        )?;
        stdout.flush()
    }
}
