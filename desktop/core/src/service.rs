//! Long-running bridge service for the GUI: devices, engine, link, watchdog
//! and the extras the GUI needs (hot-plug rescans, window focus, recording a
//! trigger, identifying a device, live view of the forwarded input).
//!
//! The GUI talks to it through [`ServiceCmd`] and receives [`ServiceEvent`]s
//! from the service thread via a callback.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::controller::{Controller, Watchdog};
use crate::engine::{Engine, EngineProfile, Notice};
use crate::follow::{FollowConfig, MoveReason};
use crate::idle::IdleInhibitor;
use crate::input::{self, DeviceInfo, GrabGuard, InputMsg, InputSet, Waker};
use crate::keymap;
use crate::lowlat::{self, AdapterInfo, AdapterStatus, AdapterTimer, CpuWake, CpuWakeState};
use crate::protocol::{KEY_LEN, Pong};
use crate::rt;
use crate::touch::TouchSettings;
use crate::transport::{KeyState, LatencyStats, Link, LinkConfig};
use crate::trigger::{Action, Combo, KeyAlt};
use crate::window::WindowInfo;

/// Device list check: after hot-plug events (settled), else rarely as a
/// fallback; regularly only where /dev/input cannot be watched.
const HOTPLUG_SETTLE: Duration = Duration::from_millis(200);
const RESCAN_FALLBACK: Duration = Duration::from_secs(30);
const RESCAN_POLL: Duration = Duration::from_secs(2);
const STATUS: Duration = Duration::from_millis(250);
/// Look at the network adapter on the way to the board this often.
const NETWORK_CHECK: Duration = Duration::from_secs(30);
/// At most one log line (journal) about input corrections per this time.
const RESYNC_LOG_GAP: Duration = Duration::from_secs(10);

pub enum ServiceCmd {
    Action(Action),
    /// The focused window (None: none, or not known); it drives the window
    /// rule and the profiles that follow a window.
    Window(Option<WindowInfo>),
    /// Record the next key combination (bridge input is paused meanwhile).
    Record(bool),
    /// Report which selected device produces input.
    Identify(bool),
    /// The profiles' settings changed (mouse, remapped keys; the same
    /// profiles in the same order: added or removed ones need a restart).
    /// Choosing one is [`Action::Profile`].
    Profiles(Vec<EngineProfile>),
    /// Settings for touchpads and touchscreens.
    Touchpad(TouchSettings),
    /// Ping more often while the latency view is visible.
    PingInterval(Duration),
    /// Keep the CPU out of deep sleep states while the bridge is on.
    KeepCpuAwake(bool),
    /// Look at the network adapter and the CPU permissions again now (after
    /// setting up low latency).
    CheckLowLatency,
    /// The board is at another address (set by hand): send there from now
    /// on, with the bridge left as it is (on stays on). A board that moves
    /// by itself (DHCP) is followed by the link, see ServiceEvent::BoardMoved.
    Board(SocketAddr),
    /// The name the link looks up when the board stops answering (its
    /// network name, once known; None: the one it started with).
    FollowName(Option<String>),
    /// Type text on the PlayStation: these key states one after the other
    /// (crate::typing::plan), while the bridge is off.
    Type(Vec<KeyState>),
    CancelTyping,
    Shutdown,
    /// Result of a device scan (internal: the scan runs on its own thread,
    /// the input thread must not stall on sysfs).
    #[doc(hidden)]
    Devices(Result<input::DeviceList, String>),
    /// Result of a network adapter check (internal, own thread as well).
    #[doc(hidden)]
    Network(Option<AdapterInfo>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServiceStatus {
    pub connected: bool,
    pub rtt_ms: Option<f64>,
    /// Median / 95th percentile of the recent round trips.
    pub rtt_p50_ms: Option<f64>,
    pub rtt_p95_ms: Option<f64>,
    /// Recent round trips (ms), oldest first.
    pub rtt_history: Vec<f64>,
    /// One-way time PC -> board (ms): latest, median, 95th percentile and
    /// the recent samples, oldest first (boards that answer PING_TIMED).
    pub up_ms: Option<f64>,
    pub up_p50_ms: Option<f64>,
    pub up_p95_ms: Option<f64>,
    pub up_history: Vec<f64>,
    pub board: Option<Pong>,
    pub active: bool,
    pub pending: bool,
    pub paused: bool,
    pub packets_per_second: u32,
    /// Input event -> packet sent, over the most recent packets.
    pub input_latency: Option<LatencyStats>,
    /// The input path runs with real-time priority.
    pub realtime: bool,
    /// Selected devices that are open / that exist but cannot be opened.
    pub devices_open: usize,
    pub devices_blocked: usize,
    /// How often lost input events (e.g. a button release) were corrected
    /// from the kernel's key state.
    pub input_resyncs: u64,
    /// The CPU is kept out of deep sleep states (see [`CpuWake`]).
    pub cpu_wake: CpuWakeState,
    /// The network adapter towards the board, if it can bundle packets.
    pub adapter: Option<AdapterStatus>,
    /// The packet counter cannot be saved (disk full, read-only).
    pub counter_error: Option<String>,
    /// Profile in effect, and the one chosen by hand or by a trigger.
    pub profile: String,
    pub manual_profile: String,
    /// The board's MAC address and name from its discovery answer, once it
    /// answered (with a search set up, ServiceConfig::follow).
    pub board_mac: Option<String>,
    pub board_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ServiceEvent {
    Status(Box<ServiceStatus>),
    Notice(Notice),
    /// Text form of a recorded combination, e.g. "Ctrl+Alt+P".
    Recorded(String),
    /// A selected device produced a key or button press.
    Identified(PathBuf),
    /// Typing text: `done` of `total` key states sent; `finished` at the end,
    /// with `error` if it stopped early.
    Typing {
        done: usize,
        total: usize,
        finished: bool,
        error: Option<TypingStop>,
    },
    /// What the PlayStation currently receives, e.g. "Shift + A · mouse: left",
    /// and the device whose event last changed it ("" for a command).
    Live {
        text: String,
        device: String,
        state: KeyState,
    },
    /// The board is at `to` now (it got another address): the link sends
    /// there, the bridge stays as it was.
    BoardMoved {
        to: SocketAddr,
        reason: MoveReason,
    },
    Error(String),
    /// The problem reported with this [`ServiceEvent::Error`] text is over
    /// (a device another program held is taken over): the GUI takes it
    /// away if it still shows it.
    ErrorGone(String),
}

/// Why typing did not start or stopped early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypingStop {
    /// The bridge is on (the PlayStation gets the real keyboard).
    BridgeOn,
    /// The board is not reachable, or the PlayStation is off or asleep.
    NotReady,
    /// Cancelled, or the bridge went on meanwhile.
    Cancelled,
}

/// Text being typed: the key states still to send.
struct Typing {
    states: std::collections::VecDeque<KeyState>,
    total: usize,
    next_at: Instant,
}

pub struct ServiceConfig {
    pub config: Config,
    pub key: [u8; KEY_LEN],
    pub board: SocketAddr,
    pub counter_store: Option<PathBuf>,
    /// File noting a network adapter the service switched (see
    /// [`AdapterTimer`]); None = not noted.
    pub adapter_state: Option<PathBuf>,
    /// Look for the board when it stops answering (crate::follow).
    pub follow: Option<FollowConfig>,
}

pub type Sink = Box<dyn Fn(ServiceEvent) + Send>;

pub struct Service {
    tx: Sender<ServiceCmd>,
    waker: Arc<Waker>,
    thread: Option<JoinHandle<()>>,
}

impl Service {
    pub fn start(cfg: ServiceConfig, sink: Sink) -> Result<Self, String> {
        let engine_cfg = cfg.config.engine_config()?;
        let mut link_cfg = LinkConfig::new(cfg.board, cfg.key);
        link_cfg.counter_store = cfg.counter_store;
        link_cfg.realtime = true;
        link_cfg.follow = cfg.follow;
        let link = Arc::new(Link::start(link_cfg).map_err(|e| format!("UDP: {e}"))?);
        let waker = Arc::new(Waker::new().map_err(|e| e.to_string())?);
        let (tx, rx) = mpsc::channel();
        let devices = cfg.config.devices.clone();
        let cpu = CpuWake::new(cfg.config.keep_cpu_awake);
        let touch = cfg.config.touchpad.settings();
        // Puts back what a crashed run left switched.
        let adapter = AdapterTimer::new(cfg.adapter_state);
        let board = cfg.board;
        let w = waker.clone();
        let cmds = tx.clone();
        let thread = thread::Builder::new()
            .name("pshb-service".into())
            .spawn(move || {
                let mut r = Runner::new(Engine::new(engine_cfg), link, devices, sink, w, cmds);
                r.inputs.set_touch_settings(touch);
                r.cpu = cpu;
                r.adapter = adapter;
                r.board = Some(board);
                r.run(rx)
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            waker,
            thread: Some(thread),
        })
    }

    pub fn send(&self, cmd: ServiceCmd) {
        let _ = self.tx.send(cmd);
        self.waker.wake();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.send(ServiceCmd::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Human readable form of a key state for the live view.
pub fn describe_state(s: &KeyState) -> String {
    const MOD_NAMES: [(u8, &str); 8] = [
        (0x01, "Ctrl"),
        (0x02, "Shift"),
        (0x04, "Alt"),
        (0x08, "Super"),
        (0x10, "right Ctrl"),
        (0x20, "right Shift"),
        (0x40, "AltGr"),
        (0x80, "right Super"),
    ];
    let mut parts: Vec<String> = MOD_NAMES
        .iter()
        .filter(|(bit, _)| s.mods & bit != 0)
        .map(|(_, n)| n.to_string())
        .collect();
    if s.keys.contains(&0x01) {
        // Rollover: the keyboard report has 0x01 in every slot.
        parts.push("too many keys".into());
    } else {
        parts.extend(s.keys.iter().filter(|u| **u != 0).map(|u| keymap::usage_name(*u)));
    }
    let buttons: Vec<&str> = [
        (0x01, "left"),
        (0x02, "right"),
        (0x04, "middle"),
        (0x08, "back"),
        (0x10, "forward"),
    ]
    .iter()
    .filter(|(b, _)| s.buttons & b != 0)
    .map(|(_, n)| *n)
    .collect();
    let mut text = if parts.is_empty() {
        "no key".to_string()
    } else {
        parts.join(" + ")
    };
    if !buttons.is_empty() {
        text += &format!(" · mouse: {}", buttons.join(", "));
    }
    text
}

struct Runner {
    ctl: Controller,
    link: Arc<Link>,
    specs: Vec<String>,
    sink: Sink,
    guard: GrabGuard,
    inputs: InputSet,
    /// Back to our own queue: the device scan thread reports through it.
    cmds: Sender<ServiceCmd>,
    waker: Arc<Waker>,
    scan_running: bool,
    next_rescan: Instant,
    realtime: bool,
    blocked: usize,
    recording: Option<BTreeSet<u16>>,
    record_pressed: BTreeSet<u16>,
    /// The focused window, as last reported.
    window: Option<WindowInfo>,
    /// The window changed while recording (applied afterwards).
    window_pending: bool,
    identify: bool,
    last_identify: Option<Instant>,
    last_status: ServiceStatus,
    last_live: Option<KeyState>,
    last_sent: u64,
    last_sent_at: Instant,
    /// Input corrections already written to the log, and when.
    logged_resyncs: u64,
    logged_at: Option<Instant>,
    /// The error shown for devices another program holds (only that
    /// problem in it), taken back once none waits any more.
    grab_wait_error: Option<String>,
    /// Keeps the screen on while the devices are grabbed (the desktop sees
    /// no input then and would turn it off and lock it).
    idle: IdleInhibitor,
    /// Keeps the cores out of deep sleep states while the devices are grabbed.
    cpu: CpuWake,
    /// Where the board is (for the network adapter check).
    board: Option<SocketAddr>,
    /// Switches the bundling of the adapter towards the board off while
    /// the service runs (if the user may).
    adapter: AdapterTimer,
    net_check_running: bool,
    /// A check was asked for while one was running (its result may be old).
    net_check_again: bool,
    next_net_check: Instant,
    typing: Option<Typing>,
    /// The link's moves reported so far (BoardMove::seq).
    moves_seen: u64,
}

impl Runner {
    fn new(
        engine: Engine,
        link: Arc<Link>,
        specs: Vec<String>,
        sink: Sink,
        waker: Arc<Waker>,
        cmds: Sender<ServiceCmd>,
    ) -> Self {
        let guard = GrabGuard::default();
        Self {
            ctl: Controller::new(engine, link.clone()),
            link,
            specs,
            sink,
            inputs: InputSet::new(waker.clone(), guard.clone()),
            guard,
            cmds,
            waker,
            scan_running: false,
            next_rescan: Instant::now(),
            realtime: false,
            blocked: 0,
            recording: None,
            record_pressed: BTreeSet::new(),
            window: None,
            window_pending: false,
            identify: false,
            last_identify: None,
            last_status: ServiceStatus::default(),
            last_live: None,
            last_sent: 0,
            last_sent_at: Instant::now(),
            logged_resyncs: 0,
            logged_at: None,
            grab_wait_error: None,
            idle: IdleInhibitor::new(),
            cpu: CpuWake::new(false),
            board: None,
            adapter: AdapterTimer::new(None),
            net_check_running: false,
            net_check_again: false,
            next_net_check: Instant::now(),
            typing: None,
            moves_seen: 0,
        }
    }

    /// Start typing (see [`ServiceCmd::Type`]). The bridge must be off and
    /// the PlayStation awake; the link sends the states, then releases all.
    fn start_typing(&mut self, states: Vec<KeyState>) {
        self.stop_typing(None);
        let ready = self.link.status().board.is_some_and(|p| {
            p.status & crate::protocol::STATUS_USB_MOUNTED != 0
                && p.status & crate::protocol::STATUS_USB_SUSPENDED == 0
        });
        let refuse = if self.ctl.engine.is_active() || self.ctl.engine.is_pending() {
            Some(TypingStop::BridgeOn)
        } else if !ready {
            Some(TypingStop::NotReady)
        } else {
            None
        };
        if let Some(why) = refuse {
            self.emit(ServiceEvent::Typing {
                done: 0,
                total: states.len(),
                finished: true,
                error: Some(why),
            });
            return;
        }
        self.link.set_active(true);
        self.typing = Some(Typing {
            total: states.len(),
            states: states.into(),
            next_at: Instant::now(),
        });
        self.step_typing();
    }

    /// Send the next key state when it is due.
    fn step_typing(&mut self) {
        let Some(t) = &mut self.typing else { return };
        let now = Instant::now();
        if now < t.next_at {
            return;
        }
        match t.states.pop_front() {
            Some(s) => {
                self.link.set_state(s, None);
                t.next_at = now + crate::typing::EDGE;
                // Progress about every 20 states (each is 15 ms).
                let done = t.total - t.states.len();
                if done % 20 == 0 {
                    let total = t.total;
                    self.emit(ServiceEvent::Typing {
                        done,
                        total,
                        finished: false,
                        error: None,
                    });
                }
            }
            None => self.stop_typing(None),
        }
    }

    /// End typing (done, or `why` it stopped); everything is released.
    fn stop_typing(&mut self, why: Option<TypingStop>) {
        let Some(t) = self.typing.take() else { return };
        // The engine owns the link once the bridge is on (a trigger while
        // typing): it sends its own state then.
        if !self.ctl.engine.is_active() {
            self.link.set_active(false);
        }
        self.emit(ServiceEvent::Typing {
            done: t.total - t.states.len(),
            total: t.total,
            finished: true,
            error: why,
        });
    }

    fn emit(&self, e: ServiceEvent) {
        match &e {
            ServiceEvent::Error(text) => crate::logln!("PS HID Bridge: {text}"),
            ServiceEvent::Notice(n) => crate::log::note(&format!("{n:?}")),
            _ => {}
        }
        (self.sink)(e);
    }

    fn notices(&self, notices: Vec<Notice>) {
        for n in notices {
            self.emit(ServiceEvent::Notice(n));
        }
    }

    /// Apply what the engine asked for: keys forgotten by "release all",
    /// and grab or release the devices. A device that cannot be grabbed
    /// switches the bridge off again.
    fn apply_requests(&mut self) {
        let forgotten = self.ctl.take_forgotten();
        if !forgotten.is_empty() {
            self.inputs.forget(&forgotten);
        }
        while let Some(on) = self.ctl.take_grab_request() {
            let problems = self.inputs.set_grab(on);
            self.report_grab_problems(&problems);
            if problems.iter().any(|m| matches!(m, InputMsg::GrabFailed { .. })) {
                let n = self.ctl.command(Action::Off);
                self.notices(n);
            }
        }
        self.grab_wait_over();
        let grabbed = self.guard.is_grabbed();
        self.idle.set(grabbed);
        self.cpu.set_active(grabbed);
    }

    /// Time passed for the engine (an activation after the keys were
    /// released, see [`crate::engine::SETTLE`]).
    fn tick_engine(&mut self) {
        if self.ctl.deadline().is_some_and(|t| Instant::now() >= t) {
            let n = self.ctl.tick(Instant::now());
            self.notices(n);
            self.apply_requests();
            self.update_live(None);
        }
    }

    /// Devices that could not be grabbed or released: one message for the
    /// GUI, and a line in the log (journal, see [`Runner::emit`]).
    fn report_grab_problems(&mut self, msgs: &[InputMsg]) {
        if let Some(text) = input::grab_problems(msgs) {
            let only_waiting = msgs
                .iter()
                .all(|m| !matches!(m, InputMsg::GrabFailed { .. } | InputMsg::ReleaseFailed { .. }));
            self.grab_wait_error = only_waiting.then(|| text.clone());
            self.emit(ServiceEvent::Error(text)); // logged there
        }
    }

    /// No device waits for another program any more (taken over, or the
    /// bridge is off): the message that said so goes.
    fn grab_wait_over(&mut self) {
        if self.grab_wait_error.is_some() && !self.inputs.grab_wait_reported() {
            let text = self.grab_wait_error.take().unwrap_or_default();
            self.emit(ServiceEvent::ErrorGone(text));
        }
    }

    fn command(&mut self, action: Action) {
        if matches!(action, Action::On | Action::Toggle) {
            self.stop_typing(Some(TypingStop::Cancelled));
        }
        let n = self.ctl.command(action);
        self.notices(n);
        self.apply_requests();
        self.update_live(None);
    }

    /// Tell the GUI when what the PlayStation receives has changed;
    /// `dev`: the device whose event caused it (None for a command).
    fn update_live(&mut self, dev: Option<usize>) {
        let live = self.ctl.last_state();
        if live != self.last_live {
            self.last_live = live;
            if let Some(s) = live {
                let device = dev
                    .and_then(|d| self.inputs.info(d))
                    .map(|d| d.name.clone())
                    .unwrap_or_default();
                self.emit(ServiceEvent::Live {
                    text: describe_state(&s),
                    device,
                    state: s,
                });
            }
        }
    }

    /// Look at the network adapter towards the board (on its own thread:
    /// listing the interfaces asks the kernel over netlink); the result
    /// arrives as [`ServiceCmd::Network`].
    fn check_network(&mut self) {
        self.next_net_check = Instant::now() + NETWORK_CHECK;
        let Some(board) = self.board else {
            return;
        };
        if self.net_check_running {
            self.net_check_again = true;
            return;
        }
        let cmds = self.cmds.clone();
        let waker = self.waker.clone();
        let spawned = thread::Builder::new()
            .name("pshb-netcheck".into())
            .spawn(move || {
                let _ = cmds.send(ServiceCmd::Network(lowlat::adapter_info(board)));
                waker.wake();
            });
        self.net_check_running = spawned.is_ok();
    }

    /// Look at the device list again (on its own thread: walking sysfs
    /// takes a few milliseconds, long enough for the kernel to drop input
    /// events of a fast mouse); [`Self::devices_listed`] applies the result.
    fn rescan(&mut self) {
        self.next_rescan = Instant::now()
            + if self.inputs.watches_hotplug() {
                RESCAN_FALLBACK
            } else {
                RESCAN_POLL
            };
        if self.scan_running {
            return;
        }
        let cmds = self.cmds.clone();
        let waker = self.waker.clone();
        let spawned = thread::Builder::new().name("pshb-devices".into()).spawn(move || {
            let list = input::list_devices().map_err(|e| e.to_string());
            let _ = cmds.send(ServiceCmd::Devices(list));
            waker.wake();
        });
        self.scan_running = spawned.is_ok();
    }

    /// Open newly selected devices and close vanished ones; devices that
    /// stay open keep their grab.
    fn devices_listed(&mut self, list: Result<input::DeviceList, String>) {
        self.scan_running = false;
        let list = match list {
            Ok(l) => l,
            Err(e) => {
                self.emit(ServiceEvent::Error(format!("Device list: {e}")));
                return;
            }
        };
        let selected = input::select(&list.devices, &self.specs);
        let wanted: Vec<DeviceInfo> = selected.iter().filter(|d| d.accessible).cloned().collect();
        self.blocked = selected.len() - wanted.len();
        let watch = input::watch_keyboards(&list.devices, &selected);
        let mut msgs = Vec::new();
        self.inputs.update(&wanted, &watch, &mut msgs);
        self.handle_msgs(&mut msgs);
    }

    fn handle_msgs(&mut self, msgs: &mut Vec<InputMsg>) {
        self.report_grab_problems(msgs);
        let mut grab_failed = false;
        for m in msgs.drain(..) {
            match m {
                InputMsg::Event { dev, event, ts_us } => self.handle_input(dev, event, ts_us),
                InputMsg::Gone { .. } | InputMsg::Hotplug => {
                    self.next_rescan = self.next_rescan.min(Instant::now() + HOTPLUG_SETTLE);
                }
                InputMsg::OpenFailed { path, error } => {
                    self.emit(ServiceEvent::Error(format!(
                        "Opening {}: {error}",
                        path.display()
                    )));
                }
                InputMsg::GrabFailed { .. } => grab_failed = true,
                // Reported above.
                InputMsg::GrabWaiting { .. } | InputMsg::ReleaseFailed { .. } => {}
                InputMsg::GrabTaken {
                    name,
                    waited,
                    reported,
                    ..
                } => {
                    let text = format!(
                        "PS HID Bridge: \u{201c}{name}\u{201d} was held by another program; taken over after {} ms",
                        waited.as_millis()
                    );
                    // A short wait is usual (another program's hotkey):
                    // only for the diagnostics report.
                    if reported {
                        crate::logln!("{text}");
                    } else {
                        crate::log::note(&text);
                    }
                }
            }
        }
        if grab_failed {
            self.command(Action::Off);
        }
        self.grab_wait_over();
    }

    fn status(&mut self) {
        let resyncs = self.inputs.resyncs();
        if resyncs != self.logged_resyncs && self.logged_at.is_none_or(|t| t.elapsed() >= RESYNC_LOG_GAP) {
            self.logged_at = Some(Instant::now());
            crate::logln!(
                "PS HID Bridge: input corrected {} time(s) from the kernel's key state ({resyncs} in total); \
                 the kernel had dropped events because the input thread fell behind",
                resyncs - self.logged_resyncs
            );
            self.logged_resyncs = resyncs;
        }
        let st = self.link.status();
        if let Some(m) = st.last_move.filter(|m| m.seq != self.moves_seen) {
            self.moves_seen = m.seq;
            self.board = Some(m.to);
            // Possibly another adapter on the way there.
            self.check_network();
            self.emit(ServiceEvent::BoardMoved {
                to: m.to,
                reason: m.reason,
            });
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last_sent_at).as_secs_f64();
        let pps = if dt > 0.0 {
            ((st.packets_sent - self.last_sent) as f64 / dt).round() as u32
        } else {
            0
        };
        self.last_sent = st.packets_sent;
        self.last_sent_at = now;
        let history: Vec<f64> = st.rtt_history.iter().copied().collect();
        let status = ServiceStatus {
            connected: st.is_connected(),
            rtt_ms: st.rtt.map(|d| d.as_secs_f64() * 1000.0),
            rtt_p50_ms: percentile(&history, 0.50),
            rtt_p95_ms: percentile(&history, 0.95),
            rtt_history: history,
            up_ms: st.oneway.as_ref().map(|o| o.last_us / 1000.0),
            up_p50_ms: st.oneway.as_ref().map(|o| o.p50_us / 1000.0),
            up_p95_ms: st.oneway.as_ref().map(|o| o.p95_us / 1000.0),
            up_history: st.oneway.map(|o| o.history_ms).unwrap_or_default(),
            board: st.board,
            active: self.ctl.engine.is_active(),
            pending: self.ctl.engine.is_pending(),
            paused: self.ctl.engine.is_paused(),
            packets_per_second: pps,
            input_latency: self.link.input_latency(),
            realtime: self.realtime && self.link.timer_is_realtime(),
            devices_open: self.inputs.len(),
            devices_blocked: self.blocked,
            input_resyncs: self.inputs.resyncs(),
            cpu_wake: self.cpu.state(),
            adapter: self.adapter.status(),
            counter_error: self.link.counter_error(),
            profile: self.profile_name(self.ctl.engine.profile()),
            manual_profile: self.profile_name(self.ctl.engine.manual_profile()),
            board_mac: st.board_mac,
            board_name: st.board_name,
        };
        if status != self.last_status {
            self.last_status = status.clone();
            self.emit(ServiceEvent::Status(Box::new(status)));
        }
    }

    fn profile_name(&self, index: usize) -> String {
        self.ctl
            .engine
            .profiles()
            .get(index)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    }

    fn handle_input(&mut self, dev: usize, event: crate::engine::Event, ts_us: Option<u64>) {
        // Releases of keys held since before the recording still belong to
        // the engine (it would keep them pressed otherwise).
        // (Keys of watched keyboards count too: a trigger may be recorded there.)
        let engine_release =
            matches!(event.key(), Some((code, false)) if !self.record_pressed.contains(&code));
        // Left and right click work the app (also "Stop") and are no trigger.
        let click = matches!(event.key(), Some((keymap::BTN_LEFT | keymap::BTN_RIGHT, _)));
        if let Some(rec) = &mut self.recording
            && !engine_release
            && !click
        {
            if let Some((code, down)) = event.key() {
                if down {
                    rec.insert(code);
                    self.record_pressed.insert(code);
                } else {
                    self.record_pressed.remove(&code);
                    if self.record_pressed.is_empty() && !rec.is_empty() {
                        // Modifiers first, then the rest, as the user expects to read it.
                        let mut codes: Vec<u16> = rec.iter().copied().collect();
                        codes.sort_by_key(|c| (keymap::modifier_bit(*c).is_none(), *c));
                        let combo = Combo(codes.into_iter().map(|c| KeyAlt(vec![c])).collect());
                        let text = normalize_modifiers(&combo.to_text());
                        self.recording = None;
                        self.emit(ServiceEvent::Recorded(text));
                        self.apply_pending_window();
                    }
                }
            }
            return;
        }
        // Forward first; everything below is for the GUI and may wait.
        let notices = self.ctl.handle(event, Instant::now(), ts_us);
        self.apply_requests();
        if self.typing.is_some() && (self.ctl.engine.is_active() || self.ctl.engine.is_pending()) {
            self.stop_typing(Some(TypingStop::Cancelled));
        }
        self.notices(notices);
        if self.identify
            && let Some((_, true)) = event.key()
            && self
                .last_identify
                .is_none_or(|t| t.elapsed() > Duration::from_millis(300))
            && let Some(d) = self.inputs.info(dev)
        {
            self.last_identify = Some(Instant::now());
            self.emit(ServiceEvent::Identified(d.path.clone()));
        }
        self.update_live(Some(dev));
    }

    fn window(&mut self, info: Option<WindowInfo>) {
        self.window = info;
        if self.recording.is_some() {
            // Never let the window rule grab while a trigger is recorded.
            self.window_pending = true;
            return;
        }
        let n = self.ctl.window(self.window.as_ref());
        self.apply_requests();
        self.notices(n);
    }

    fn apply_pending_window(&mut self) {
        if std::mem::take(&mut self.window_pending) {
            self.window(self.window.clone());
        }
    }

    fn shutdown(&mut self) {
        self.ctl.shutdown();
        self.apply_requests();
        self.adapter.set_active(false);
        let mut msgs = Vec::new();
        self.inputs.update(&[], &[], &mut msgs);
    }

    fn run(mut self, rx: Receiver<ServiceCmd>) {
        self.realtime = rt::make_current_thread_realtime(rt::PRIORITY).is_ok();
        // The adapter sends at once as long as the service runs (as soon as
        // the check below has found it).
        self.adapter.set_active(true);
        self.rescan();
        let watchdog = Watchdog::start(self.link.clone(), self.guard.clone(), Duration::from_secs(1));
        let mut next_status = Instant::now();
        let mut msgs = Vec::new();
        loop {
            watchdog.feed();
            // Commands from the GUI
            loop {
                match rx.try_recv() {
                    Ok(ServiceCmd::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                        self.shutdown();
                        drop(watchdog);
                        // Dropping the last Link reference sends the
                        // release to the board, rate limit or not.
                        return;
                    }
                    Ok(ServiceCmd::Action(a)) => self.command(a),
                    Ok(ServiceCmd::Window(w)) => self.window(w),
                    Ok(ServiceCmd::Record(on)) => {
                        if on {
                            // Never record while the PlayStation gets the keys.
                            self.command(Action::Off);
                        }
                        self.recording = on.then(BTreeSet::new);
                        self.record_pressed.clear();
                        if !on {
                            self.apply_pending_window();
                        }
                    }
                    Ok(ServiceCmd::Identify(on)) => self.identify = on,
                    Ok(ServiceCmd::Profiles(profiles)) => {
                        self.ctl.engine.set_profiles(profiles);
                        // The window's profile, found among the new ones.
                        self.window(self.window.clone());
                    }
                    Ok(ServiceCmd::Touchpad(t)) => self.inputs.set_touch_settings(t),
                    Ok(ServiceCmd::PingInterval(d)) => self.link.set_ping_interval(d),
                    Ok(ServiceCmd::KeepCpuAwake(on)) => self.cpu.set_enabled(on),
                    Ok(ServiceCmd::CheckLowLatency) => {
                        self.cpu.check();
                        self.check_network();
                    }
                    Ok(ServiceCmd::Board(addr)) => {
                        self.link.set_board(addr);
                        self.board = Some(addr);
                        // Possibly another adapter on the way there.
                        self.check_network();
                    }
                    Ok(ServiceCmd::FollowName(name)) => self.link.set_follow_name(name),
                    Ok(ServiceCmd::Type(states)) => self.start_typing(states),
                    Ok(ServiceCmd::CancelTyping) => self.stop_typing(Some(TypingStop::Cancelled)),
                    Ok(ServiceCmd::Devices(list)) => self.devices_listed(list),
                    Ok(ServiceCmd::Network(found)) => {
                        self.net_check_running = false;
                        self.adapter.set_adapter(found);
                        if std::mem::take(&mut self.net_check_again) {
                            self.check_network();
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            // Input (or a wake-up for a command), until the next periodic job
            let now = Instant::now();
            let mut due = self.next_rescan.min(next_status).min(self.next_net_check);
            if let Some(t) = &self.typing {
                due = due.min(t.next_at);
            }
            if let Some(t) = self.ctl.deadline() {
                due = due.min(t);
            }
            let timeout = due.saturating_duration_since(now);
            self.inputs.wait(timeout, &mut msgs);
            self.handle_msgs(&mut msgs);
            self.tick_engine();
            self.step_typing();
            let now = Instant::now();
            if now >= self.next_rescan {
                self.rescan();
            }
            if now >= self.next_net_check {
                // Permissions may have been set up meanwhile, too.
                self.cpu.check();
                self.check_network();
            }
            if now >= next_status {
                next_status = now + STATUS;
                self.status();
            }
            if watchdog.take_fired() {
                self.emit(ServiceEvent::Error("Watchdog: devices were released.".into()));
                // Bring the engine in line with what the watchdog did.
                self.command(Action::Off);
            }
        }
    }
}

/// Nearest-rank percentile (q in 0..=1) of the samples.
pub fn percentile(samples: &[f64], q: f64) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut v = samples.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    let rank = ((q * v.len() as f64).ceil() as usize).clamp(1, v.len());
    Some(v[rank - 1])
}

/// "LEFTCTRL+LEFTALT+P" style names from recording -> "Ctrl+Alt+P".
fn normalize_modifiers(text: &str) -> String {
    text.split('+')
        .map(|p| match p {
            "LEFTCTRL" | "RIGHTCTRL" => "Ctrl",
            "LEFTSHIFT" | "RIGHTSHIFT" => "Shift",
            "LEFTMETA" | "RIGHTMETA" => "Super",
            other => other,
        })
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_text() {
        let s = KeyState {
            mods: 0x02,
            keys: [0x04, 0, 0, 0, 0, 0],
            buttons: 0x01,
        };
        assert_eq!(describe_state(&s), "Shift + A · mouse: left");
        assert_eq!(describe_state(&KeyState::default()), "no key");
    }

    #[test]
    fn percentiles() {
        let v: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&v, 0.5), Some(50.0));
        assert_eq!(percentile(&v, 0.95), Some(95.0));
        assert_eq!(percentile(&[3.0], 0.95), Some(3.0));
        assert_eq!(percentile(&[], 0.5), None);
    }

    #[test]
    fn recorded_combo_text() {
        assert_eq!(normalize_modifiers("LEFTCTRL+Alt+P"), "Ctrl+Alt+P");
        assert!(Combo::parse(&normalize_modifiers("LEFTCTRL+Alt+P")).is_ok());
    }

    /// Answers pings; counts INPUT packets with RELEASE_ALL and with keys.
    fn fake_board(key: [u8; KEY_LEN]) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicBool>) {
        fake_board_session(key, 77)
    }

    /// A board on this PC that answers pings with `session_id`.
    fn fake_board_session(
        key: [u8; KEY_LEN],
        session_id: u64,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicBool>) {
        let (addr, stop, _) = fake_board_counting(key, session_id);
        (addr, stop)
    }

    /// Also counts the INPUT packets it gets.
    fn fake_board_counting(
        key: [u8; KEY_LEN],
        session_id: u64,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use crate::crypto::PacketKey;
        use crate::protocol::{Direction, PacketType, Ping, STATUS_USB_MOUNTED};
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let addr = sock.local_addr().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s2 = stop.clone();
        let inputs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let i2 = inputs.clone();
        thread::spawn(move || {
            let key = PacketKey::new(&key);
            let mut buf = [0u8; 256];
            let mut counter = 1;
            while !s2.load(std::sync::atomic::Ordering::Acquire) {
                let Ok((n, from)) = sock.recv_from(&mut buf) else {
                    continue;
                };
                let Ok((h, payload)) = key.open(Direction::AppToBoard, &buf[..n]) else {
                    continue;
                };
                if h.ptype == PacketType::Input as u8 {
                    i2.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
                if h.ptype == PacketType::Ping as u8 {
                    let ping = Ping::decode(&payload);
                    let pong = Pong {
                        t_app_us: ping.t_app_us,
                        seq: ping.seq,
                        session_id,
                        status: STATUS_USB_MOUNTED,
                        ..Default::default()
                    };
                    counter += 1;
                    let pkt = key.seal(Direction::BoardToApp, PacketType::Pong, counter, &pong.encode());
                    let _ = sock.send_to(&pkt, from);
                }
            }
        });
        (addr, stop, inputs)
    }

    #[test]
    fn a_board_that_moves_by_itself_is_followed() {
        use crate::follow::Finder;
        // The network: the board answers discovery where `at` says.
        use std::sync::Mutex;
        struct Net(Mutex<std::net::SocketAddr>);
        impl Finder for Net {
            fn find_mac(&self, _mac: &str) -> Option<std::net::SocketAddr> {
                Some(*self.0.lock().unwrap())
            }
            fn probe(&self, ip: std::net::Ipv4Addr) -> Option<(String, String)> {
                (self.0.lock().unwrap().ip() == ip).then(|| ("02:68:9d:96:c3:3d".into(), "board".into()))
            }
            fn resolve(&self, _host: &str) -> Vec<std::net::IpAddr> {
                Vec::new()
            }
        }
        let key = [6u8; KEY_LEN];
        let (a, stop_a) = fake_board_session(key, 77);
        let net = Arc::new(Net(Mutex::new(a)));
        let (tx, rx) = mpsc::channel();
        let sink: Sink = Box::new(move |e| {
            let _ = tx.send(e);
        });
        let svc = Service::start(
            ServiceConfig {
                config: Config::default(),
                key,
                board: a,
                counter_store: None,
                adapter_state: None,
                follow: Some(FollowConfig {
                    name: None,
                    mac: None,
                    finder: net.clone(),
                }),
            },
            sink,
        )
        .unwrap();
        let wait_for = |want: &dyn Fn(&ServiceEvent) -> bool, within: Duration| -> Option<ServiceEvent> {
            let end = Instant::now() + within;
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                match rx.recv_timeout(left) {
                    Ok(ServiceEvent::Notice(Notice::Deactivated)) => panic!("the bridge went off"),
                    Ok(e) if want(&e) => return Some(e),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
            None
        };
        // Who the board is, once it answers.
        let known =
            |e: &ServiceEvent| matches!(e, ServiceEvent::Status(s) if s.connected && s.board_mac.is_some());
        let Some(ServiceEvent::Status(st)) = wait_for(&known, Duration::from_secs(2)) else {
            panic!("no MAC address learned")
        };
        assert_eq!(st.board_mac.as_deref(), Some("02:68:9d:96:c3:3d"));
        assert_eq!(st.board_name.as_deref(), Some("board"));
        svc.send(ServiceCmd::Action(Action::On));
        assert!(
            wait_for(
                &|e| *e == ServiceEvent::Notice(Notice::Activated),
                Duration::from_millis(500)
            )
            .is_some()
        );
        // Gone from its address without a word, there at another one.
        stop_a.store(true, std::sync::atomic::Ordering::Release);
        let (b, stop_b) = fake_board_session(key, 77);
        *net.0.lock().unwrap() = b;
        let moved = wait_for(
            &|e| matches!(e, ServiceEvent::BoardMoved { .. }),
            Duration::from_secs(4),
        );
        assert_eq!(
            moved,
            Some(ServiceEvent::BoardMoved {
                to: b,
                reason: MoveReason::Discovery
            })
        );
        let back = |e: &ServiceEvent| matches!(e, ServiceEvent::Status(s) if s.connected);
        let Some(ServiceEvent::Status(st)) = wait_for(&back, Duration::from_secs(2)) else {
            panic!("not connected at the new address")
        };
        assert!(st.active, "the bridge stays on");
        drop(svc);
        stop_b.store(true, std::sync::atomic::Ordering::Release);
    }

    #[test]
    fn types_text_while_the_bridge_is_off() {
        let key = [5u8; KEY_LEN];
        let (board, stop, inputs) = fake_board_counting(key, 77);
        let (tx, rx) = mpsc::channel();
        let sink: Sink = Box::new(move |e| {
            let _ = tx.send(e);
        });
        let svc = Service::start(
            ServiceConfig {
                config: Config::default(),
                key,
                board,
                counter_store: None,
                adapter_state: None,
                follow: None,
            },
            sink,
        )
        .unwrap();
        let wait_for = |want: &dyn Fn(&ServiceEvent) -> bool, within: Duration| -> Option<ServiceEvent> {
            let end = Instant::now() + within;
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                match rx.recv_timeout(left) {
                    Ok(e) if want(&e) => return Some(e),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
            None
        };
        assert!(
            wait_for(
                &|e| matches!(e, ServiceEvent::Status(s) if s.connected),
                Duration::from_secs(2)
            )
            .is_some()
        );
        let before = inputs.load(std::sync::atomic::Ordering::Acquire);
        let states = crate::typing::plan("Hi!", &crate::typing::US).unwrap();
        let n = states.len();
        svc.send(ServiceCmd::Type(states));
        let done = wait_for(
            &|e| matches!(e, ServiceEvent::Typing { finished: true, .. }),
            Duration::from_secs(3),
        );
        assert_eq!(
            done,
            Some(ServiceEvent::Typing {
                done: n,
                total: n,
                finished: true,
                error: None
            })
        );
        // Every state went out (and a release at the end).
        let sent = inputs.load(std::sync::atomic::Ordering::Acquire) - before;
        assert!(sent > n, "{sent} INPUT packets for {n} states");

        // Not while the bridge is on.
        svc.send(ServiceCmd::Action(Action::On));
        svc.send(ServiceCmd::Type(
            crate::typing::plan("x", &crate::typing::US).unwrap(),
        ));
        let refused = wait_for(
            &|e| matches!(e, ServiceEvent::Typing { finished: true, .. }),
            Duration::from_secs(1),
        );
        assert!(matches!(
            refused,
            Some(ServiceEvent::Typing {
                error: Some(TypingStop::BridgeOn),
                ..
            })
        ));
        drop(svc);
        stop.store(true, std::sync::atomic::Ordering::Release);
    }

    #[test]
    fn service_reacts_at_once_and_stops_quickly() {
        let key = [3u8; KEY_LEN];
        let (board, stop) = fake_board(key);
        let (tx, rx) = mpsc::channel();
        let sink: Sink = Box::new(move |e| {
            let _ = tx.send(e);
        });
        let svc = Service::start(
            ServiceConfig {
                config: Config::default(),
                key,
                board,
                counter_store: None,
                adapter_state: None,
                follow: None,
            },
            sink,
        )
        .unwrap();
        let wait_for = |want: &dyn Fn(&ServiceEvent) -> bool, within: Duration| -> bool {
            let end = Instant::now() + within;
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                match rx.recv_timeout(left) {
                    Ok(e) if want(&e) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
            false
        };
        assert!(wait_for(
            &|e| matches!(e, ServiceEvent::Status(s) if s.connected),
            Duration::from_secs(2)
        ));
        // Commands wake the service thread: no waiting for its 250 ms timer.
        let t = Instant::now();
        svc.send(ServiceCmd::Action(Action::On));
        assert!(wait_for(
            &|e| *e == ServiceEvent::Notice(Notice::Activated),
            Duration::from_millis(500)
        ));
        assert!(t.elapsed() < Duration::from_millis(100), "{:?}", t.elapsed());
        svc.send(ServiceCmd::Action(Action::Off));
        assert!(wait_for(
            &|e| *e == ServiceEvent::Notice(Notice::Deactivated),
            Duration::from_millis(500)
        ));
        let t = Instant::now();
        drop(svc);
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
        stop.store(true, std::sync::atomic::Ordering::Release);
    }

    #[test]
    fn board_moves_while_the_bridge_is_on() {
        let key = [4u8; KEY_LEN];
        let (a, stop_a) = fake_board_session(key, 77);
        let (tx, rx) = mpsc::channel();
        let sink: Sink = Box::new(move |e| {
            let _ = tx.send(e);
        });
        let svc = Service::start(
            ServiceConfig {
                config: Config::default(),
                key,
                board: a,
                counter_store: None,
                adapter_state: None,
                follow: None,
            },
            sink,
        )
        .unwrap();
        // Events until `want` (None: timed out); a Deactivated meanwhile fails.
        let wait_for = |want: &dyn Fn(&ServiceEvent) -> bool, within: Duration| -> Option<ServiceEvent> {
            let end = Instant::now() + within;
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                match rx.recv_timeout(left) {
                    Ok(ServiceEvent::Notice(Notice::Deactivated)) => panic!("the bridge went off"),
                    Ok(e) if want(&e) => return Some(e),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
            None
        };
        let session = |e: &ServiceEvent, id: u64| matches!(e, ServiceEvent::Status(s) if s.connected && s.board.as_ref().map(|p| p.session_id) == Some(id));
        assert!(wait_for(&|e| session(e, 77), Duration::from_secs(2)).is_some());
        svc.send(ServiceCmd::Action(Action::On));
        assert!(
            wait_for(
                &|e| *e == ServiceEvent::Notice(Notice::Activated),
                Duration::from_millis(500)
            )
            .is_some()
        );

        // The board is gone from its address and answers at another one.
        stop_a.store(true, std::sync::atomic::Ordering::Release);
        let (b, stop_b) = fake_board_session(key, 88);
        svc.send(ServiceCmd::Board(b));
        let moved =
            wait_for(&|e| session(e, 88), Duration::from_secs(2)).expect("connected to the new address");
        let ServiceEvent::Status(st) = moved else {
            unreachable!()
        };
        assert!(st.active, "the bridge stays on");
        drop(svc);
        stop_b.store(true, std::sync::atomic::Ordering::Release);
    }
}
