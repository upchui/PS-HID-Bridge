//! Connection to the board.
//!
//! Input goes out from the thread that produced it: [`Link::set_state`] and
//! [`Link::add_motion`] encrypt and send right away when the rate limit
//! allows it, so an event costs no hand-over to another thread. The rate
//! limit (GCRA) allows on average one INPUT per 0.8 ms with bursts of
//! three: a 1000 Hz mouse is never held back, also not when its clock runs
//! a little fast or key presses come in between (with exactly one per
//! millisecond, a single key press during continuous motion made every
//! mouse report after it wait for the limit), while faster mice are
//! combined into one packet per 0.8 ms.
//!
//! A timer thread sends what has to wait: input held back by the rate limit,
//! a HEARTBEAT with the full key state when nothing else was sent for 50 ms
//! while active, and a PING every second. A receiver thread verifies PONGs,
//! learns the board's session id and measures the round trip time. Only a
//! PONG that answers one of our recent pings counts: a recorded old one
//! must neither switch the session nor fake a connection.
//!
//! The board may get another address (DHCP) while the bridge is on. It says
//! so first, from the old address (MOVED): the receiver switches at once if
//! the notice belongs to the session and is newer than every board packet
//! before it (a recorded one is not). Without a notice a search thread finds
//! it again ([`crate::follow`]).

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::clock;
use crate::counter::{CounterHealth, TxCounter};
use crate::crypto::PacketKey;
use crate::follow::{self, BoardMove, FollowConfig, MoveReason};
use crate::oneway::{OneWay, OneWayStats};
use crate::protocol::{
    Direction, FLAG_RELEASE_ALL, InputPayload, KEY_LEN, Moved, PacketType, Ping, Pong, PongTimed,
    STATUS_TIMED_PING,
};
use crate::rt;

/// Upper bound for key states waiting to be sent (one per send interval).
const MAX_QUEUED_STATES: usize = 64;

/// Packets the rate limit lets out at once after a pause (see
/// [`LinkConfig::min_send_interval`]).
const SEND_BURST: u32 = 3;

/// How many latency samples (input event -> packet sent) are kept.
pub const LATENCY_HISTORY: usize = 1000;

/// DSCP "Expedited Forwarding": low-latency class; Wi-Fi sends it in the
/// voice queue (WMM), Linux qdiscs in their priority band.
const TOS_EF: libc::c_int = 0xB8;
/// SO_PRIORITY 6 is the highest value allowed without CAP_NET_ADMIN.
const SOCKET_PRIORITY: libc::c_int = 6;
/// A PONG must answer a ping sent at most this long ago.
const PONG_MAX_AGE_US: u64 = 2_000_000;
/// The board said it answers PING_TIMED, but nothing came back for this
/// long (other firmware at the address drops PING_TIMED): plain PINGs again
/// until a PONG says otherwise. Shorter than the 3 s after which the link
/// counts as lost, so a downgrade shows no gap.
const TIMED_PING_TRUST_US: u64 = 2_000_000;
/// Earliest next ping after a session hint (hints come per input packet).
const HINT_PING_GAP: Duration = Duration::from_millis(5);

pub struct LinkConfig {
    pub board: SocketAddr,
    pub key: [u8; KEY_LEN],
    /// File that keeps the packet counter floor across restarts.
    pub counter_store: Option<PathBuf>,
    pub heartbeat: Duration,
    pub ping_interval: Duration,
    /// Average spacing of INPUT packets (bursts of [`SEND_BURST`] are
    /// allowed). Shorter than a 1000 Hz mouse's: the debt a key press adds
    /// is paid off during motion, so mouse reports never wait.
    pub min_send_interval: Duration,
    /// Run the timer thread with real-time priority (see [`crate::rt`]).
    pub realtime: bool,
    /// Look for the board when it stops answering (None: stay at `board`).
    pub follow: Option<FollowConfig>,
}

impl LinkConfig {
    pub fn new(board: SocketAddr, key: [u8; KEY_LEN]) -> Self {
        Self {
            board,
            key,
            counter_store: None,
            heartbeat: Duration::from_millis(50),
            ping_interval: Duration::from_secs(1),
            min_send_interval: Duration::from_micros(800),
            realtime: false,
            follow: None,
        }
    }
}

/// Absolute part of the input: modifiers, up to six keys, mouse buttons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyState {
    pub mods: u8,
    pub keys: [u8; 6],
    pub buttons: u8,
}

/// How many round-trip samples the status keeps (for the latency view).
pub const RTT_HISTORY: usize = 120;

#[derive(Clone, Debug, Default)]
pub struct LinkStatus {
    pub session_id: Option<u64>,
    pub last_pong: Option<Instant>,
    pub rtt: Option<Duration>,
    /// Most recent round trips in milliseconds, oldest first.
    pub rtt_history: VecDeque<f64>,
    pub board: Option<Pong>,
    /// One-way time app -> board (boards that answer PING_TIMED).
    pub oneway: Option<OneWayStats>,
    pub packets_sent: u64,
    /// Packets the network stack did not take (send buffer full).
    pub send_failures: u64,
    /// Replies that failed verification (wrong key on one side?).
    pub bad_replies: u64,
    /// Authentic replies that did not answer a recent ping (replayed?).
    pub stale_replies: u64,
    /// Where the packets go now.
    pub board_addr: Option<SocketAddr>,
    /// The latest move to another address (its notice or the search).
    pub last_move: Option<BoardMove>,
    /// The board's MAC address and name from its discovery answer (learned
    /// by the search once it answers; None without a search).
    pub board_mac: Option<String>,
    pub board_name: Option<String>,
}

impl LinkStatus {
    pub fn is_connected(&self) -> bool {
        self.last_pong
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
    }
}

/// Time from an input event (kernel timestamp) until its packet was handed
/// to the network stack, over the last [`LATENCY_HISTORY`] packets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LatencyStats {
    pub p50_us: u32,
    pub p95_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
    pub samples: u32,
    /// Samples recorded since the link started (to tell new ones apart).
    pub total: u64,
}

impl LatencyStats {
    pub fn from_samples(samples: &[u32], total: u64) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut v = samples.to_vec();
        v.sort_unstable();
        let at = |q: f64| v[((q * v.len() as f64).ceil() as usize).clamp(1, v.len()) - 1];
        Some(Self {
            p50_us: at(0.50),
            p95_us: at(0.95),
            p99_us: at(0.99),
            max_us: *v.last().unwrap(),
            samples: v.len() as u32,
            total,
        })
    }
}

struct Shared {
    tx: Mutex<Tx>,
    /// Wakes the timer thread when something is due earlier than it planned.
    timer: Condvar,
    status: Mutex<LinkStatus>,
    session: AtomicU64,
    session_known: AtomicBool,
    stop: AtomicBool,
    /// Our ping clock: CLOCK_MONOTONIC_RAW (not slewed by NTP, see
    /// clock::raw_us; the one-way time compares it with the board's clock)
    /// from `epoch_raw_us` on, plus a random start, so pings of an earlier
    /// run (and recorded answers to them) never match ours.
    epoch_raw_us: u64,
    epoch_offset_us: u64,
    packets_sent: AtomicU64,
    send_failures: AtomicU64,
    latency: Mutex<VecDeque<u32>>,
    latency_total: AtomicU64,
    /// Statistics for `latency_total` samples (computed once per change).
    latency_cache: Mutex<Option<LatencyStats>>,
    timer_realtime: AtomicBool,
    /// The board answers PING_TIMED: ping with it (learned from its PONGs).
    timed_ping: AtomicBool,
    /// When the last PONG arrived (ping clock, 0 = never).
    last_pong_us: AtomicU64,
    /// When the current session was learned (ping clock): answers to pings
    /// sent before waited for the network to be set up (address
    /// resolution) and stay out of the statistics.
    session_since_us: AtomicU64,
    oneway: Mutex<OneWay>,
    /// Whether the packet counter's floor reaches the disk.
    counter_health: Option<CounterHealth>,
    /// The name the search looks up (set later: Link::set_follow_name).
    follow_name: Mutex<Option<String>>,
}

impl Shared {
    fn session(&self) -> Option<u64> {
        self.session_known
            .load(Ordering::Acquire)
            .then(|| self.session.load(Ordering::Relaxed))
    }

    fn micros(&self) -> u64 {
        self.epoch_offset_us + clock::raw_us().saturating_sub(self.epoch_raw_us)
    }

    fn record_latency(&self, event_us: u64) {
        let us = clock::now_us().saturating_sub(event_us).min(u32::MAX as u64) as u32;
        let mut l = self.latency.lock().unwrap();
        if l.len() == LATENCY_HISTORY {
            l.pop_front();
        }
        l.push_back(us);
        self.latency_total.fetch_add(1, Ordering::Release);
    }
}

pub struct Link {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    /// Held while this link sends with its key (see counter::lock_key).
    _key_lock: Option<std::os::unix::net::UnixDatagram>,
}

fn set_int_opt(
    sock: &UdpSocket,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: valid socket and a pointer to an int of the given size.
    let r = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            level,
            name,
            (&value as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Random 64-bit value from the kernel (0 if that fails).
fn random_u64() -> u64 {
    let mut v = 0u64;
    // SAFETY: writes at most 8 bytes into a valid u64.
    unsafe { libc::getrandom((&mut v as *mut u64).cast(), 8, 0) };
    v
}

/// Mark our packets as low-latency traffic (failures are harmless).
/// Connect the socket again: an AF_UNSPEC connect dissolves the association
/// and forgets the source address (the socket is bound to the wildcard
/// address), so connecting again picks the one the route to the board uses
/// now. A connected UDP socket keeps the source address it got first, which
/// is gone after the PC's address changed or it moved to another network.
fn reconnect(sock: &UdpSocket, board: SocketAddr) {
    let unspec = libc::sockaddr {
        sa_family: libc::AF_UNSPEC as libc::sa_family_t,
        sa_data: [0; 14],
    };
    // SAFETY: valid socket and sockaddr of the given size.
    unsafe {
        libc::connect(
            sock.as_raw_fd(),
            &unspec,
            std::mem::size_of::<libc::sockaddr>() as libc::socklen_t,
        )
    };
    let _ = sock.connect(board);
}

/// Sending failed for another reason than a full buffer: connect again, but
/// not more often than this.
const RECONNECT_EVERY: Duration = Duration::from_secs(2);

fn mark_low_latency(sock: &UdpSocket, ipv4: bool) {
    let _ = if ipv4 {
        set_int_opt(sock, libc::IPPROTO_IP, libc::IP_TOS, TOS_EF)
    } else {
        set_int_opt(sock, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, TOS_EF)
    };
    let _ = set_int_opt(sock, libc::SOL_SOCKET, libc::SO_PRIORITY, SOCKET_PRIORITY);
}

impl Link {
    pub fn start(cfg: LinkConfig) -> io::Result<Self> {
        let bind = if cfg.board.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let sock = UdpSocket::bind(bind)?;
        mark_low_latency(&sock, cfg.board.is_ipv4());
        sock.connect(cfg.board)?;
        // Only a safety net: Drop wakes the receiver by shutting the socket down.
        sock.set_read_timeout(Some(Duration::from_secs(1)))?;
        let sock = Arc::new(sock);
        let now = Instant::now();
        // Programs that keep a counter file are the real senders (tests run
        // links side by side with one key and none).
        let key_lock = match cfg.counter_store {
            Some(_) => Some(crate::counter::lock_key(&cfg.key)?),
            None => None,
        };
        let counter = TxCounter::new(cfg.counter_store.clone())?;
        let counter_health = counter.health();
        let tx = Tx {
            sock: sock.clone(),
            board: cfg.board,
            last_reconnect: now,
            key: PacketKey::new(&cfg.key),
            counter,
            heartbeat: cfg.heartbeat,
            limit: RateLimit::new(cfg.min_send_interval, now),
            current: KeyState::default(),
            queue: VecDeque::new(),
            motion: Motion::default(),
            motion_ts: None,
            active: false,
            release_pending: false,
            board_state: None,
            sent_session: None,
            last_send: now - Duration::from_secs(1),
            ping_interval: cfg.ping_interval,
            next_ping: now,
            ping_seq: 0,
            last_ping: now - Duration::from_secs(1),
            timer_due: now,
        };
        let shared = Arc::new(Shared {
            tx: Mutex::new(tx),
            timer: Condvar::new(),
            status: Mutex::new(LinkStatus::default()),
            session: AtomicU64::new(0),
            session_known: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            epoch_raw_us: clock::raw_us(),
            // Below 2^62: room for centuries of microseconds on top.
            epoch_offset_us: (random_u64() >> 2).max(1 << 40),
            packets_sent: AtomicU64::new(0),
            send_failures: AtomicU64::new(0),
            latency: Mutex::new(VecDeque::new()),
            latency_total: AtomicU64::new(0),
            latency_cache: Mutex::new(None),
            counter_health,
            timer_realtime: AtomicBool::new(false),
            timed_ping: AtomicBool::new(false),
            last_pong_us: AtomicU64::new(0),
            session_since_us: AtomicU64::new(0),
            oneway: Mutex::new(OneWay::default()),
            follow_name: Mutex::new(None),
        });

        let rx_thread = {
            let shared = shared.clone();
            let key = PacketKey::new(&cfg.key);
            thread::Builder::new()
                .name("pshb-rx".into())
                .spawn(move || receiver(sock, key, shared))?
        };
        let timer_thread = {
            let shared = shared.clone();
            let realtime = cfg.realtime;
            thread::Builder::new().name("pshb-tx".into()).spawn(move || {
                if realtime {
                    let ok = rt::make_current_thread_realtime(rt::PRIORITY).is_ok();
                    shared.timer_realtime.store(ok, Ordering::Release);
                }
                timer(&shared)
            })?
        };
        // Not joined: its lookups may take seconds, and it ends by itself
        // once the link is gone.
        if let Some(follow) = cfg.follow {
            let weak = Arc::downgrade(&shared);
            thread::Builder::new()
                .name("pshb-follow".into())
                .spawn(move || follower(weak, follow))?;
        }
        Ok(Self {
            shared,
            threads: vec![timer_thread, rx_thread],
            _key_lock: key_lock,
        })
    }

    /// Run `f` on the sending state, then send whatever became due.
    fn with_tx(&self, f: impl FnOnce(&mut Tx)) {
        let mut tx = self.shared.tx.lock().unwrap();
        f(&mut tx);
        tx.pump_and_plan(&self.shared, false);
    }

    /// New key/button state (ignored while inactive). `ts_us`: kernel
    /// timestamp of the event that caused it (for the latency statistics).
    pub fn set_state(&self, state: KeyState, ts_us: Option<u64>) {
        self.with_tx(|tx| {
            if tx.active && state != tx.current {
                tx.current = state;
                tx.queue.push_back((state, ts_us));
                if tx.queue.len() > MAX_QUEUED_STATES {
                    // Far behind: keep the order of the newest states.
                    tx.queue.pop_front();
                }
            }
        });
    }

    /// Relative motion to add (ignored while inactive).
    pub fn add_motion(&self, dx: i32, dy: i32, wheel: i32, pan: i32, ts_us: Option<u64>) {
        self.with_tx(|tx| {
            if tx.active {
                let m = &mut tx.motion;
                m.dx = m.dx.saturating_add(dx.into());
                m.dy = m.dy.saturating_add(dy.into());
                m.wheel = m.wheel.saturating_add(wheel.into());
                m.pan = m.pan.saturating_add(pan.into());
                if tx.motion_ts.is_none() {
                    tx.motion_ts = ts_us;
                }
            }
        });
    }

    /// Active: input is forwarded and kept alive by heartbeats.
    /// Inactive: everything is released once, then only pings are sent.
    pub fn set_active(&self, active: bool) {
        self.with_tx(|tx| {
            if tx.active && !active {
                tx.clear_input();
            }
            tx.active = active;
        });
    }

    pub fn release_all(&self) {
        self.with_tx(Tx::clear_input);
    }

    /// Send to the board at another address from now on (it got a new one
    /// from DHCP). The bridge state, the input held and the packet counter
    /// stay; if the board restarted, its first answer brings the new session
    /// and the input is sent again. Same address family only (the socket is
    /// bound to one).
    pub fn set_board(&self, board: SocketAddr) {
        self.with_tx(|tx| {
            tx.board = board;
            reconnect(&tx.sock, board);
            let now = Instant::now();
            tx.last_reconnect = now;
            tx.next_ping = now; // ask it right away
        });
    }

    /// The name the search looks up from now on (None: the one it started
    /// with), e.g. the board's network name once it is known.
    pub fn set_follow_name(&self, name: Option<String>) {
        *self.shared.follow_name.lock().unwrap() = name;
    }

    pub fn set_ping_interval(&self, interval: Duration) {
        self.with_tx(|tx| {
            tx.ping_interval = interval;
            tx.next_ping = tx.next_ping.min(Instant::now() + interval);
        });
    }

    pub fn status(&self) -> LinkStatus {
        let board = self.shared.tx.lock().unwrap().board;
        let mut st = self.shared.status.lock().unwrap();
        st.board_addr = Some(board);
        if !st.is_connected() && (st.board.is_some() || st.rtt.is_some()) {
            // The board went away: don't keep showing what it last said.
            st.board = None;
            st.rtt = None;
            st.rtt_history.clear();
            self.shared.oneway.lock().unwrap().clear();
        }
        let mut st = st.clone();
        st.oneway = self.shared.oneway.lock().unwrap().stats();
        st.packets_sent = self.shared.packets_sent.load(Ordering::Relaxed);
        st.send_failures = self.shared.send_failures.load(Ordering::Relaxed);
        st
    }

    /// The board answered a ping within the last 3 s (cheaper than `status`).
    pub fn is_connected(&self) -> bool {
        self.shared.status.lock().unwrap().is_connected()
    }

    /// Input latency over the most recent packets (None: no samples yet).
    /// Why the packet counter cannot be saved, while that lasts.
    pub fn counter_error(&self) -> Option<String> {
        self.shared.counter_health.as_ref().and_then(|h| h.error())
    }

    pub fn input_latency(&self) -> Option<LatencyStats> {
        let total = self.shared.latency_total.load(Ordering::Acquire);
        let mut cache = self.shared.latency_cache.lock().unwrap();
        if let Some(c) = *cache
            && c.total == total
        {
            return Some(c);
        }
        // Samples and total change together under the latency lock.
        let (samples, total) = {
            let l = self.shared.latency.lock().unwrap();
            let samples: Vec<u32> = l.iter().copied().collect();
            (samples, self.shared.latency_total.load(Ordering::Acquire))
        };
        *cache = LatencyStats::from_samples(&samples, total);
        *cache
    }

    /// The timer thread got real-time priority (only with `realtime`).
    pub fn timer_is_realtime(&self) -> bool {
        self.shared.timer_realtime.load(Ordering::Acquire)
    }

    /// Wait until the board answered a ping (session known).
    pub fn wait_connected(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.shared.session().is_some() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // Release everything on the board before going away, rate limit or not.
        {
            let mut tx = self.shared.tx.lock().unwrap();
            tx.clear_input();
            tx.pump_and_plan(&self.shared, true);
            // Under the lock: the timer thread checks `stop` holding it, so
            // it cannot miss the wake-up below.
            self.shared.stop.store(true, Ordering::Release);
            // Wake the receiver from recv() at once.
            // SAFETY: plain syscall on our socket.
            unsafe { libc::shutdown(tx.sock.as_raw_fd(), libc::SHUT_RD) };
        }
        self.shared.timer.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn receiver(sock: Arc<UdpSocket>, key: PacketKey, shared: Arc<Shared>) {
    let mut buf = [0u8; 512];
    // The highest counter of the board's authentic answers in its current
    // session: a MOVED notice must be newer (a recorded one is not).
    let mut board_counter: Option<(u64, u64)> = None;
    while !shared.stop.load(Ordering::Acquire) {
        let n = match sock.recv(&mut buf) {
            Ok(0) => continue, // shut down by Drop (or an empty datagram)
            Ok(n) => n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            Err(_) => {
                // e.g. ECONNREFUSED from an ICMP "port unreachable"
                thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        let Ok((h, payload)) = key.open(Direction::BoardToApp, &buf[..n]) else {
            shared.status.lock().unwrap().bad_replies += 1;
            continue;
        };
        // A PONG_TIMED is a PONG with the board's time stamps.
        let (pong, stamps) = if h.ptype == PacketType::Pong as u8 {
            (Pong::decode(&payload), None)
        } else if h.ptype == PacketType::PongTimed as u8 {
            let t = PongTimed::decode(&payload);
            (t.pong, Some((t.board_rx_us, t.board_tx_us)))
        } else if h.ptype == PacketType::Moved as u8 {
            let m = Moved::decode(&payload);
            match board_counter {
                Some((sid, newest))
                    if shared.session() == Some(sid) && m.session_id == sid && h.counter > newest =>
                {
                    board_counter = Some((sid, h.counter));
                    if m.udp_port != 0 && !m.ip.is_unspecified() {
                        move_to(
                            &shared,
                            SocketAddr::new(IpAddr::V4(m.ip), m.udp_port),
                            MoveReason::Notice,
                        );
                    }
                }
                // Another session's, or not newer than what came before.
                _ => shared.status.lock().unwrap().stale_replies += 1,
            }
            continue;
        } else {
            shared.status.lock().unwrap().bad_replies += 1;
            continue;
        };
        let now_us = shared.micros();
        let changed = shared.session() != Some(pong.session_id);
        if pong.is_session_hint() {
            // The board does not know our session (it restarted?). A hint
            // answers nothing we sent and could be replayed, so ask the
            // board directly: the answer to that ping switches the session.
            if changed {
                let mut tx = shared.tx.lock().unwrap();
                tx.ping_soon();
                tx.pump_and_plan(&shared, false);
            }
            continue;
        }
        if pong.t_app_us > now_us || now_us - pong.t_app_us > PONG_MAX_AGE_US {
            shared.status.lock().unwrap().stale_replies += 1;
            continue;
        }
        board_counter = match board_counter {
            Some((sid, newest)) if sid == pong.session_id => Some((sid, newest.max(h.counter))),
            _ => Some((pong.session_id, h.counter)),
        };
        shared.last_pong_us.store(now_us, Ordering::Relaxed);
        shared
            .timed_ping
            .store(pong.status & STATUS_TIMED_PING != 0, Ordering::Relaxed);
        if changed {
            shared.session_since_us.store(now_us, Ordering::Relaxed);
        }
        let measured = pong.t_app_us >= shared.session_since_us.load(Ordering::Relaxed);
        {
            let mut oneway = shared.oneway.lock().unwrap();
            if changed {
                oneway.clear(); // another session: the board's clock started over
            }
            if let Some((board_rx, board_tx)) = stamps.filter(|_| measured) {
                oneway.add(pong.t_app_us, board_rx, board_tx, now_us);
            }
        }
        {
            let mut st = shared.status.lock().unwrap();
            st.session_id = Some(pong.session_id);
            st.last_pong = Some(Instant::now());
            let rtt = Duration::from_micros(now_us - pong.t_app_us);
            st.rtt = Some(rtt);
            if measured {
                if st.rtt_history.len() == RTT_HISTORY {
                    st.rtt_history.pop_front();
                }
                st.rtt_history.push_back(rtt.as_secs_f64() * 1000.0);
            }
            st.board = Some(pong);
        }
        if changed {
            shared.session.store(pong.session_id, Ordering::Relaxed);
            shared.session_known.store(true, Ordering::Release);
            // The new session knows nothing of our state: send it now.
            shared.tx.lock().unwrap().pump_and_plan(&shared, false);
        }
    }
}

/// Send to the board at `to` from now on (it moved: its notice or the
/// search), and note that. The bridge state, the input held and the packet
/// counter stay. False if it is there already (or `to` is of the other
/// address family: the socket is bound to one).
fn move_to(shared: &Shared, to: SocketAddr, reason: MoveReason) -> bool {
    {
        let mut tx = shared.tx.lock().unwrap();
        if tx.board == to || tx.board.is_ipv4() != to.is_ipv4() {
            return false;
        }
        tx.board = to;
        reconnect(&tx.sock, to);
        let now = Instant::now();
        tx.last_reconnect = now;
        tx.next_ping = now; // ask it right away
        tx.pump_and_plan(shared, false);
    }
    let mut st = shared.status.lock().unwrap();
    let seq = st.last_move.map_or(1, |m| m.seq + 1);
    st.last_move = Some(BoardMove { to, reason, seq });
    drop(st);
    crate::logln!("PS HID Bridge: the board is at {to} now ({})", reason.as_str());
    true
}

/// The search for a board that stopped answering (crate::follow), and who
/// the board is once it answers (its MAC address, for the search). Holds
/// the link only weakly: lookups may take seconds, the link does not wait
/// for them when it goes away.
fn follower(shared: Weak<Shared>, cfg: FollowConfig) {
    const TICK: Duration = Duration::from_millis(100);
    let started = Instant::now();
    let mut mac = cfg.mac.clone();
    // The address whose board was asked who it is.
    let mut probed: Option<SocketAddr> = None;
    // After a switch: until then the board may answer at its new address.
    let mut confirm_until: Option<Instant> = None;
    let mut name_at: Option<Instant> = None;
    loop {
        thread::sleep(TICK);
        let (board, last_pong, name) = {
            let Some(s) = shared.upgrade() else { return };
            if s.stop.load(Ordering::Acquire) {
                return;
            }
            let board = s.tx.lock().unwrap().board;
            let last_pong = s.status.lock().unwrap().last_pong;
            let name = s.follow_name.lock().unwrap().clone().or_else(|| cfg.name.clone());
            (board, last_pong, name)
        };
        let now = Instant::now();
        let silent = now.duration_since(last_pong.map_or(started, |t| t.max(started)));
        if silent < follow::LOST {
            confirm_until = None;
            if probed != Some(board) {
                probed = Some(board);
                if let IpAddr::V4(ip) = board.ip()
                    && let Some((m, n)) = cfg.finder.probe(ip)
                {
                    // It answers encrypted pings there: this is the board,
                    // whatever MAC address was known before.
                    mac = Some(m.clone());
                    let Some(s) = shared.upgrade() else { return };
                    let mut st = s.status.lock().unwrap();
                    st.board_mac = Some(m);
                    st.board_name = Some(n);
                }
            }
            continue;
        }
        if confirm_until.is_some_and(|t| now < t) {
            continue;
        }
        // Round after round without a pause; the name not more often than
        // NAME_EVERY.
        let name_due = name.is_some() && name_at.is_none_or(|t| t.elapsed() >= follow::NAME_EVERY);
        if name_due {
            name_at = Some(now);
        }
        let found = follow::search(
            &*cfg.finder,
            board,
            mac.as_deref(),
            name.as_deref().filter(|_| name_due),
        );
        if let Some((to, reason)) = found {
            let Some(s) = shared.upgrade() else { return };
            if s.stop.load(Ordering::Acquire) {
                return;
            }
            if move_to(&s, to, reason) {
                confirm_until = Some(Instant::now() + follow::CONFIRM);
            }
        }
    }
}

/// Sends everything that cannot go out right when it is produced.
fn timer(shared: &Shared) {
    let mut tx = shared.tx.lock().unwrap();
    while !shared.stop.load(Ordering::Acquire) {
        tx.pump_and_plan(shared, false);
        let wait = tx.timer_due.saturating_duration_since(Instant::now());
        tx = shared.timer.wait_timeout(tx, wait).unwrap().0;
    }
}

#[derive(Default)]
struct Motion {
    dx: i64,
    dy: i64,
    wheel: i64,
    pan: i64,
}

impl Motion {
    fn is_zero(&self) -> bool {
        self.dx == 0 && self.dy == 0 && self.wheel == 0 && self.pan == 0
    }

    /// Take what fits into one packet; the rest stays for the next one.
    fn take(&mut self) -> (i16, i16, i8, i8) {
        fn part(v: &mut i64, lo: i64, hi: i64) -> i64 {
            let p = (*v).clamp(lo, hi);
            *v -= p;
            p
        }
        (
            part(&mut self.dx, i16::MIN.into(), i16::MAX.into()) as i16,
            part(&mut self.dy, i16::MIN.into(), i16::MAX.into()) as i16,
            part(&mut self.wheel, i8::MIN.into(), i8::MAX.into()) as i8,
            part(&mut self.pan, i8::MIN.into(), i8::MAX.into()) as i8,
        )
    }
}

/// Rate limit for INPUT packets (GCRA): on average one per `interval`,
/// bursts of [`SEND_BURST`] after a pause.
struct RateLimit {
    interval: Duration,
    /// Theoretical arrival time of the next packet.
    tat: Instant,
}

impl RateLimit {
    fn new(interval: Duration, now: Instant) -> Self {
        Self { interval, tat: now }
    }

    /// A packet may go out up to [`SEND_BURST`] - 1 intervals early.
    fn allows(&self, now: Instant) -> bool {
        now + self.interval * (SEND_BURST - 1) >= self.tat
    }

    /// When [`allows`](Self::allows) becomes true.
    fn allowed_at(&self, now: Instant) -> Instant {
        self.tat
            .checked_sub(self.interval * (SEND_BURST - 1))
            .unwrap_or(now)
    }

    fn sent(&mut self, now: Instant) {
        self.tat = self.tat.max(now) + self.interval;
    }
}

/// Everything about sending, behind one mutex.
///
/// Key/button states are absolute, but every distinct state is sent in
/// order: a key that goes down and up within one interval must still reach
/// the board.
struct Tx {
    sock: Arc<UdpSocket>,
    board: SocketAddr,
    last_reconnect: Instant,
    key: PacketKey,
    counter: TxCounter,
    heartbeat: Duration,
    limit: RateLimit,
    current: KeyState,                        // latest requested state
    queue: VecDeque<(KeyState, Option<u64>)>, // not yet sent, oldest first, with event time
    motion: Motion,
    motion_ts: Option<u64>, // event time of the oldest motion not yet sent
    active: bool,
    release_pending: bool,
    board_state: Option<KeyState>, // what we last sent
    sent_session: Option<u64>,
    last_send: Instant,
    ping_interval: Duration,
    next_ping: Instant,
    ping_seq: u32,
    last_ping: Instant,
    /// When the timer thread wakes up next.
    timer_due: Instant,
}

impl Tx {
    /// Ping as soon as possible (but not more often than every few ms).
    fn ping_soon(&mut self) {
        let at = (self.last_ping + HINT_PING_GAP).max(Instant::now());
        self.next_ping = self.next_ping.min(at);
    }

    fn clear_input(&mut self) {
        self.release_pending = true;
        self.current = KeyState::default();
        self.queue.clear();
        self.motion = Motion::default();
        self.motion_ts = None;
    }

    fn wants_input(&self) -> bool {
        self.release_pending
            || (self.active
                && (!self.queue.is_empty()
                    || !self.motion.is_zero()
                    || self.board_state != Some(self.current)))
    }

    fn send(&mut self, shared: &Shared, ptype: PacketType, payload: &[u8], now: Instant) {
        let counter = self.counter.next_value();
        let pkt = self.key.seal(Direction::AppToBoard, ptype, counter, payload);
        // Never block while holding the Tx lock (the input thread waits on
        // it): a full send buffer drops the packet, the next heartbeat
        // repeats the state.
        // SAFETY: valid buffer for the duration of the call.
        let r = unsafe {
            libc::send(
                self.sock.as_raw_fd(),
                pkt.as_ptr().cast(),
                pkt.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if r == pkt.len() as isize {
            shared.packets_sent.fetch_add(1, Ordering::Relaxed);
        } else if r < 0 {
            shared.send_failures.fetch_add(1, Ordering::Relaxed);
            let kind = io::Error::last_os_error().kind();
            // Not a full buffer, not an ICMP answer from the board's host:
            // the source address may be gone (EINVAL, EADDRNOTAVAIL, ...).
            if !matches!(kind, io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionRefused)
                && now.duration_since(self.last_reconnect) >= RECONNECT_EVERY
            {
                self.last_reconnect = now;
                reconnect(&self.sock, self.board);
            }
        }
        if !matches!(ptype, PacketType::Ping | PacketType::PingTimed) {
            self.last_send = now;
            self.limit.sent(now);
        }
    }

    fn send_input(&mut self, shared: &Shared, sid: u64, now: Instant) {
        let mut event_ts = None;
        let payload = if self.release_pending {
            self.release_pending = false;
            self.board_state = Some(KeyState::default());
            InputPayload {
                session_id: sid,
                flags: FLAG_RELEASE_ALL,
                ..Default::default()
            }
        } else {
            let state = match self.queue.pop_front() {
                Some((s, ts)) => {
                    event_ts = ts;
                    s
                }
                None => self.current,
            };
            if !self.motion.is_zero() {
                event_ts = match (event_ts, self.motion_ts) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            let (dx, dy, wheel, pan) = self.motion.take();
            if self.motion.is_zero() {
                self.motion_ts = None;
            }
            self.board_state = Some(state);
            InputPayload {
                session_id: sid,
                flags: 0,
                mods: state.mods,
                keys: state.keys,
                buttons: state.buttons,
                dx,
                dy,
                wheel,
                pan,
            }
        };
        self.send(shared, PacketType::Input, &payload.encode(), now);
        if let Some(ts) = event_ts {
            shared.record_latency(ts);
        }
    }

    /// Send what is due now (`force`: ignore the rate limit, for shutdown),
    /// then make sure the timer thread wakes up in time for the rest.
    fn pump_and_plan(&mut self, shared: &Shared, force: bool) {
        let now = Instant::now();
        let session = shared.session();
        if session != self.sent_session {
            // New board session: it knows nothing of our state.
            self.board_state = None;
            self.sent_session = session;
        }
        if let Some(sid) = session {
            let mut sent = false;
            while self.wants_input() && (force || self.limit.allows(now)) {
                self.send_input(shared, sid, now);
                sent = true;
                if force {
                    break;
                }
            }
            if !sent && self.active && now >= self.last_send + self.heartbeat {
                let payload = InputPayload {
                    session_id: sid,
                    mods: self.current.mods,
                    keys: self.current.keys,
                    buttons: self.current.buttons,
                    ..Default::default()
                };
                self.send(shared, PacketType::Heartbeat, &payload.encode(), now);
            }
        } else {
            // Without a session the board would drop motion anyway. Key
            // changes from before it are not replayed either: the first
            // packet of the session carries the current state.
            self.motion = Motion::default();
            self.motion_ts = None;
            self.queue.clear();
        }

        if now >= self.next_ping {
            self.ping_seq = self.ping_seq.wrapping_add(1).max(1);
            let ping = Ping {
                t_app_us: shared.micros().max(1),
                seq: self.ping_seq,
            };
            // Boards that can, answer with their time stamps (one-way time);
            // if such answers stopped, ask plainly (TIMED_PING_TRUST_US).
            let answered = ping
                .t_app_us
                .saturating_sub(shared.last_pong_us.load(Ordering::Relaxed))
                < TIMED_PING_TRUST_US;
            let ptype = if shared.timed_ping.load(Ordering::Relaxed) && answered {
                PacketType::PingTimed
            } else {
                PacketType::Ping
            };
            self.send(shared, ptype, &ping.encode(), now);
            self.last_ping = now;
            // Ping faster while we are still looking for the board.
            let interval = if session.is_none() {
                self.ping_interval.min(Duration::from_millis(250))
            } else {
                self.ping_interval
            };
            self.next_ping = now + interval;
        }

        let mut due = self.next_ping;
        if session.is_some() {
            if self.wants_input() {
                due = due.min(self.limit.allowed_at(now));
            }
            if self.active {
                due = due.min(self.last_send + self.heartbeat);
            }
        }
        if due < self.timer_due || self.timer_due <= now {
            self.timer_due = due;
            shared.timer.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PONG_LEN, STATUS_USB_MOUNTED};

    const KEY: [u8; 32] = [9; 32];
    const SESSION: u64 = 0x5E55_1011_0000_0001;

    /// Minimal board: answers pings, records everything else.
    struct FakeBoard {
        sock: UdpSocket,
        key: PacketKey,
        counter: u64,
        /// Current session; input for another one gets a session hint.
        session: u64,
        /// Answer pings with this instead of their own timestamp.
        fake_t_app_us: Option<u64>,
        /// Answer PING_TIMED (and say so in every PONG); board clock origin.
        timed: Option<Instant>,
        /// Without `timed`: drop PING_TIMED silently, like firmware before it.
        ignore_timed: bool,
        /// Where the app's packets came from.
        app: Option<SocketAddr>,
    }

    impl FakeBoard {
        fn new() -> Self {
            Self::bound("127.0.0.1:0")
        }

        /// At this address (all of 127.0.0.0/8 is this machine).
        fn bound(addr: &str) -> Self {
            let sock = UdpSocket::bind(addr).unwrap();
            sock.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            Self {
                sock,
                key: PacketKey::new(&KEY),
                counter: 1000,
                session: SESSION,
                fake_t_app_us: None,
                timed: None,
                ignore_timed: false,
                app: None,
            }
        }

        /// Tell the app that the board is at `to` from now on (MOVED);
        /// returns the datagram.
        fn send_moved(&mut self, to: SocketAddr, session: u64) -> Vec<u8> {
            self.counter += 1;
            let IpAddr::V4(ip) = to.ip() else { unreachable!() };
            let m = Moved {
                session_id: session,
                ip,
                udp_port: to.port(),
            };
            let pkt = self.key.seal(
                Direction::BoardToApp,
                PacketType::Moved,
                self.counter,
                &m.encode(),
            );
            self.sock.send_to(&pkt, self.app.unwrap()).unwrap();
            pkt
        }

        fn reply_timed(&mut self, pong: PongTimed, to: SocketAddr) {
            self.counter += 1;
            let pkt = self.key.seal(
                Direction::BoardToApp,
                PacketType::PongTimed,
                self.counter,
                &pong.encode(),
            );
            self.sock.send_to(&pkt, to).unwrap();
        }

        fn reply(&mut self, pong: Pong, to: SocketAddr) {
            self.counter += 1;
            let pkt = self.key.seal(
                Direction::BoardToApp,
                PacketType::Pong,
                self.counter,
                &pong.encode(),
            );
            assert_eq!(pkt.len(), 10 + PONG_LEN + 16);
            self.sock.send_to(&pkt, to).unwrap();
        }

        fn addr(&self) -> SocketAddr {
            self.sock.local_addr().unwrap()
        }

        /// Collect input/heartbeat packets for `dur`, answering pings.
        fn run_for(&mut self, dur: Duration) -> Vec<(PacketType, InputPayload, u64)> {
            let mut got = Vec::new();
            let end = Instant::now() + dur;
            let mut buf = [0u8; 256];
            while Instant::now() < end {
                let Ok((n, from)) = self.sock.recv_from(&mut buf) else {
                    continue;
                };
                self.app = Some(from);
                let (h, payload) = self.key.open(Direction::AppToBoard, &buf[..n]).unwrap();
                match PacketType::from_u8(h.ptype).unwrap() {
                    t @ (PacketType::Ping | PacketType::PingTimed) => {
                        let board_rx = self.timed.map(|o| o.elapsed().as_micros() as u64);
                        let ping = Ping::decode(&payload);
                        let pong = Pong {
                            t_app_us: self.fake_t_app_us.unwrap_or(ping.t_app_us),
                            seq: ping.seq,
                            session_id: self.session,
                            status: STATUS_USB_MOUNTED
                                | if self.timed.is_some() {
                                    STATUS_TIMED_PING
                                } else {
                                    0
                                },
                            ..Default::default()
                        };
                        match (t, self.timed, board_rx) {
                            (PacketType::PingTimed, Some(origin), Some(board_rx)) => {
                                let board_tx = origin.elapsed().as_micros() as u64;
                                self.reply_timed(
                                    PongTimed {
                                        pong,
                                        board_rx_us: board_rx,
                                        board_tx_us: board_tx,
                                    },
                                    from,
                                );
                            }
                            (PacketType::PingTimed, None, _) if self.ignore_timed => {}
                            (PacketType::PingTimed, ..) => {
                                panic!("PING_TIMED to a board that never offered it")
                            }
                            _ => self.reply(pong, from),
                        }
                    }
                    t => {
                        let p = InputPayload::decode(&payload);
                        if p.session_id != self.session {
                            // Like the board: drop it and tell the app.
                            let hint = Pong {
                                session_id: self.session,
                                ..Default::default()
                            };
                            self.reply(hint, from);
                            continue;
                        }
                        got.push((t, p, h.counter));
                    }
                }
            }
            got
        }
    }

    const A_KEY: KeyState = KeyState {
        mods: 0,
        keys: [0x04, 0, 0, 0, 0, 0],
        buttons: 0,
    };

    /// The key "A" held in what reached the board.
    fn holds_a(got: &[(PacketType, InputPayload, u64)]) -> bool {
        got.iter().any(|(_, p, _)| p.keys[0] == 0x04)
    }

    /// Collect what reaches `board` until the key "A" is there (or `limit`).
    fn until_a(board: &mut FakeBoard, limit: Duration) -> (bool, Duration) {
        let t = Instant::now();
        while t.elapsed() < limit {
            if holds_a(&board.run_for(Duration::from_millis(20))) {
                return (true, t.elapsed());
            }
        }
        (false, t.elapsed())
    }

    /// A link to `board` with the bridge on and "A" held.
    fn holding_a(board: &mut FakeBoard, cfg: impl FnOnce(SocketAddr) -> LinkConfig) -> Link {
        let link = Link::start(cfg(board.addr())).unwrap();
        board.run_for(Duration::from_millis(100));
        assert!(link.wait_connected(Duration::from_millis(500)));
        link.set_active(true);
        link.set_state(A_KEY, None);
        assert!(holds_a(&board.run_for(Duration::from_millis(100))));
        link
    }

    #[test]
    fn the_board_says_where_it_moved() {
        let mut old = FakeBoard::bound("127.0.0.2:0");
        let mut new = FakeBoard::bound("127.0.0.3:0");
        new.counter = 5000; // the same board: its counter goes on
        let link = holding_a(&mut old, |a| LinkConfig::new(a, KEY));
        old.send_moved(new.addr(), SESSION);
        let (held, after) = until_a(&mut new, Duration::from_secs(1));
        assert!(held, "the key held reaches the board at its new address");
        // Within a heartbeat: the board lets go only after 250 ms.
        assert!(after < Duration::from_millis(150), "{after:?}");
        let st = link.status();
        assert_eq!(st.board_addr, Some(new.addr()));
        assert_eq!(
            st.last_move.map(|m| (m.to, m.reason, m.seq)),
            Some((new.addr(), MoveReason::Notice, 1))
        );
        assert!(st.is_connected());
        assert!(
            old.run_for(Duration::from_millis(100)).is_empty(),
            "nothing to the old address"
        );
    }

    #[test]
    fn recorded_or_foreign_move_notices_are_ignored() {
        let mut board = FakeBoard::bound("127.0.0.4:0");
        let link = holding_a(&mut board, |a| LinkConfig::new(a, KEY));
        let elsewhere: SocketAddr = "127.0.0.9:45045".parse().unwrap();
        let before = link.status();
        // Another session's notice.
        board.send_moved(elsewhere, SESSION + 1);
        // One older than the board's answers before it (recorded earlier).
        let counter = board.counter;
        board.counter = 10;
        board.send_moved(elsewhere, SESSION);
        board.counter = counter;
        // One sealed with another key.
        board.key = PacketKey::new(&[7; 32]);
        board.send_moved(elsewhere, SESSION);
        board.key = PacketKey::new(&KEY);
        // A valid one (to where the board is), then the same once more.
        let pkt = board.send_moved(board.addr(), SESSION);
        board.sock.send_to(&pkt, board.app.unwrap()).unwrap();
        assert!(holds_a(&board.run_for(Duration::from_millis(200))));
        let st = link.status();
        assert_eq!(st.board_addr, Some(board.addr()));
        assert_eq!(st.last_move, None);
        assert_eq!(st.stale_replies, before.stale_replies + 3);
        assert_eq!(st.bad_replies, before.bad_replies + 1);
    }

    const MAC: &str = "02:68:9d:96:c3:3d";

    /// The network as the search sees it: the board answers discovery where
    /// it is, a name resolves to `names` (maybe stale, like a cache).
    struct Net {
        at: Mutex<SocketAddr>,
        names: Mutex<Vec<IpAddr>>,
        broadcast: AtomicBool,
        searches: AtomicU64,
    }

    impl Net {
        fn new(at: SocketAddr) -> Arc<Self> {
            Arc::new(Self {
                at: Mutex::new(at),
                names: Mutex::new(Vec::new()),
                broadcast: AtomicBool::new(true),
                searches: AtomicU64::new(0),
            })
        }
    }

    impl follow::Finder for Net {
        fn find_mac(&self, mac: &str) -> Option<SocketAddr> {
            self.searches.fetch_add(1, Ordering::Relaxed);
            (mac == MAC && self.broadcast.load(Ordering::Relaxed)).then(|| *self.at.lock().unwrap())
        }
        fn probe(&self, ip: std::net::Ipv4Addr) -> Option<(String, String)> {
            (self.at.lock().unwrap().ip() == IpAddr::V4(ip)).then(|| (MAC.to_string(), "board".to_string()))
        }
        fn resolve(&self, _host: &str) -> Vec<IpAddr> {
            self.names.lock().unwrap().clone()
        }
    }

    fn following(board: SocketAddr, net: &Arc<Net>, name: Option<&str>, mac: Option<&str>) -> LinkConfig {
        let mut cfg = LinkConfig::new(board, KEY);
        cfg.follow = Some(FollowConfig {
            name: name.map(str::to_string),
            mac: mac.map(str::to_string),
            finder: net.clone(),
        });
        cfg
    }

    #[test]
    fn a_silent_move_is_found_by_the_mac_address() {
        let mut old = FakeBoard::bound("127.0.0.5:0");
        let mut new = FakeBoard::bound("127.0.0.6:0");
        new.counter = 5000;
        let net = Net::new(old.addr());
        // The MAC address is learned once the board answers.
        let link = holding_a(&mut old, |a| following(a, &net, None, None));
        old.run_for(Duration::from_millis(200));
        assert_eq!(link.status().board_mac.as_deref(), Some(MAC));
        // Gone without a word (older firmware, or the notice got lost).
        *net.at.lock().unwrap() = new.addr();
        let (held, after) = until_a(&mut new, Duration::from_secs(4));
        assert!(held);
        // Lost after 1.5 s with the bridge on, then found at once.
        assert!(after < Duration::from_millis(2500), "{after:?}");
        let st = link.status();
        assert_eq!(
            st.last_move.map(|m| (m.to, m.reason)),
            Some((new.addr(), MoveReason::Discovery))
        );
        assert!(link.status().is_connected());
    }

    #[test]
    fn a_name_with_the_old_address_from_a_cache_does_not_count() {
        let mut old = FakeBoard::bound("127.0.0.7:0");
        // Same port: a name gives only the address.
        let mut new = FakeBoard::bound(&format!("127.0.0.8:{}", old.addr().port()));
        new.counter = 5000;
        let net = Net::new(old.addr());
        net.broadcast.store(false, Ordering::Relaxed); // discovery gets no answer (firewall)
        *net.names.lock().unwrap() = vec![old.addr().ip()];
        let link = holding_a(&mut old, |a| following(a, &net, Some("board.test"), Some(MAC)));
        *net.at.lock().unwrap() = new.addr();
        // The name still gives the old address: no move.
        let (held, _) = until_a(&mut new, Duration::from_millis(2500));
        assert!(!held);
        assert_eq!(link.status().board_addr, Some(old.addr()));
        assert!(net.searches.load(Ordering::Relaxed) >= 1);
        // The cache catches up: the next search (3 s after the first) finds it.
        *net.names.lock().unwrap() = vec![old.addr().ip(), new.addr().ip()];
        let (held, _) = until_a(&mut new, Duration::from_secs(3));
        assert!(held);
        let st = link.status();
        assert_eq!(
            st.last_move.map(|m| (m.to, m.reason)),
            Some((new.addr(), MoveReason::Name))
        );
    }

    #[test]
    fn the_search_goes_on_without_a_pause_also_with_the_bridge_off() {
        let mut old = FakeBoard::bound("127.0.0.10:0");
        let mut new = FakeBoard::bound("127.0.0.11:0");
        new.counter = 5000;
        let net = Net::new(old.addr());
        let link = Link::start(following(old.addr(), &net, None, Some(MAC))).unwrap();
        old.run_for(Duration::from_millis(200));
        assert!(link.wait_connected(Duration::from_millis(500)));
        // Gone, and nowhere to be found for a while (switched off).
        net.broadcast.store(false, Ordering::Relaxed);
        *net.at.lock().unwrap() = new.addr();
        thread::sleep(follow::LOST + Duration::from_millis(1000));
        let searches = net.searches.load(Ordering::Relaxed);
        assert!(searches >= 5, "round after round, {searches} in a second");
        // Back (at another address): found at once.
        net.broadcast.store(true, Ordering::Relaxed);
        let t = Instant::now();
        while link.status().board_addr != Some(new.addr()) && t.elapsed() < Duration::from_secs(2) {
            new.run_for(Duration::from_millis(20));
        }
        assert_eq!(link.status().board_addr, Some(new.addr()));
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    }

    #[test]
    fn a_start_at_an_old_address_finds_the_board_by_its_name() {
        let old: SocketAddr = "127.0.0.12:45045".parse().unwrap(); // nothing there
        let mut board = FakeBoard::bound("127.0.0.13:45045");
        let net = Net::new(board.addr());
        net.broadcast.store(false, Ordering::Relaxed);
        *net.names.lock().unwrap() = vec![board.addr().ip()];
        let link = Link::start(following(old, &net, Some("board.test"), Some(MAC))).unwrap();
        let t = Instant::now();
        while !link.status().is_connected() && t.elapsed() < Duration::from_secs(4) {
            board.run_for(Duration::from_millis(50));
        }
        assert!(link.status().is_connected());
        assert!(t.elapsed() < Duration::from_millis(2500), "{:?}", t.elapsed());
        assert_eq!(link.status().board_addr, Some(board.addr()));
    }

    #[test]
    fn one_way_time_from_timed_pings() {
        let mut board = FakeBoard::new();
        board.timed = Some(Instant::now());
        let mut cfg = LinkConfig::new(board.addr(), KEY);
        cfg.ping_interval = Duration::from_millis(10);
        let link = Link::start(cfg).unwrap();
        board.run_for(Duration::from_millis(400));
        let st = link.status();
        assert!(st.is_connected());
        let ow = st.oneway.expect("one-way time from PONG_TIMED");
        assert!(ow.history_ms.len() >= 5, "{}", ow.history_ms.len());
        // Over loopback: well below the round trip, below a few ms. Median
        // against median: the latest round trip alone may be quicker than
        // most (a busy machine, e.g. CI).
        assert!(ow.p50_us < 5_000.0, "{ow:?}");
        let mut rtts: Vec<f64> = st.rtt_history.iter().map(|ms| ms * 1000.0).collect();
        rtts.sort_by(f64::total_cmp);
        let rtt_p50_us = rtts[rtts.len() / 2];
        assert!(
            ow.p50_us <= rtt_p50_us + 1.0,
            "one way {ow:?}, round trips {rtts:?} µs"
        );
    }

    #[test]
    fn reconnecting_keeps_the_socket_working() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(100));
        assert!(link.wait_connected(Duration::from_millis(500)));
        reconnect(&link.shared.tx.lock().unwrap().sock, board.addr());
        board.run_for(Duration::from_millis(1500));
        let st = link.status();
        assert!(st.last_pong.unwrap().elapsed() < Duration::from_millis(1200));
    }

    #[test]
    fn plain_pings_again_when_timed_pings_go_unanswered() {
        // The board offered PING_TIMED, then firmware without it took its
        // place (it drops PING_TIMED): the link pings plainly again before
        // it would count as lost.
        let mut board = FakeBoard::new();
        board.timed = Some(Instant::now());
        let mut cfg = LinkConfig::new(board.addr(), KEY);
        cfg.ping_interval = Duration::from_millis(50);
        let link = Link::start(cfg).unwrap();
        board.run_for(Duration::from_millis(300));
        assert!(link.status().is_connected());
        board.timed = None;
        board.ignore_timed = true;
        board.run_for(Duration::from_micros(TIMED_PING_TRUST_US) + Duration::from_millis(500));
        let st = link.status();
        assert!(st.is_connected());
        assert!(st.last_pong.unwrap().elapsed() < Duration::from_millis(300));
    }

    #[test]
    fn plain_pings_to_boards_without_time_stamps() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        // run_for panics on a PING_TIMED to this board.
        board.run_for(Duration::from_millis(100));
        assert!(link.wait_connected(Duration::from_millis(500)));
        assert!(link.status().oneway.is_none());
    }

    #[test]
    fn connects_sends_input_heartbeats_and_releases() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(100));
        assert!(link.wait_connected(Duration::from_millis(500)));
        let st = link.status();
        assert_eq!(st.session_id, Some(SESSION));
        assert!(st.rtt.is_some());

        link.set_active(true);
        link.set_state(
            KeyState {
                mods: 0x02,
                keys: [0x04, 0, 0, 0, 0, 0],
                buttons: 0,
            },
            None,
        );
        for _ in 0..10 {
            link.add_motion(10, -5, 0, 0, None);
        }
        let got = board.run_for(Duration::from_millis(220));
        let inputs: Vec<_> = got.iter().filter(|(t, ..)| *t == PacketType::Input).collect();
        assert!(!inputs.is_empty());
        assert!(inputs.iter().all(|(_, p, _)| p.session_id == SESSION));
        // Activation may first send the (empty) full state; the latest has the key.
        assert_eq!(inputs.last().unwrap().1.keys[0], 0x04);
        assert_eq!(inputs.last().unwrap().1.mods, 0x02);
        let sum_dx: i32 = inputs.iter().map(|(_, p, _)| p.dx as i32).sum();
        let sum_dy: i32 = inputs.iter().map(|(_, p, _)| p.dy as i32).sum();
        assert_eq!((sum_dx, sum_dy), (100, -50));
        let heartbeats = got.iter().filter(|(t, ..)| *t == PacketType::Heartbeat).count();
        assert!((2..=6).contains(&heartbeats), "heartbeats: {heartbeats}");
        // counters strictly increasing
        assert!(got.windows(2).all(|w| w[0].2 < w[1].2));

        link.set_active(false);
        let got = board.run_for(Duration::from_millis(150));
        assert!(got.iter().any(|(_, p, _)| p.flags & FLAG_RELEASE_ALL != 0));
        assert!(got.iter().all(|(t, ..)| *t != PacketType::Heartbeat));
    }

    #[test]
    fn large_motion_is_split() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(50));
        assert!(link.wait_connected(Duration::from_millis(500)));
        link.set_active(true);
        link.add_motion(100_000, 0, 300, 0, None);
        let got = board.run_for(Duration::from_millis(100));
        let sum: i64 = got.iter().map(|(_, p, _)| p.dx as i64).sum();
        let wheel: i64 = got.iter().map(|(_, p, _)| p.wheel as i64).sum();
        assert_eq!(sum, 100_000);
        assert_eq!(wheel, 300);
    }

    #[test]
    fn short_taps_are_not_merged() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(50));
        assert!(link.wait_connected(Duration::from_millis(500)));
        link.set_active(true);
        let a = KeyState {
            keys: [0x04, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        for _ in 0..3 {
            link.set_state(a, None);
            link.set_state(KeyState::default(), None);
        }
        let got = board.run_for(Duration::from_millis(100));
        let presses = got.iter().filter(|(_, p, _)| p.keys[0] == 0x04).count();
        assert_eq!(presses, 3);
    }

    #[test]
    fn input_ignored_while_inactive() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(50));
        assert!(link.wait_connected(Duration::from_millis(500)));
        link.set_state(
            KeyState {
                keys: [0x04, 0, 0, 0, 0, 0],
                ..Default::default()
            },
            None,
        );
        link.add_motion(5, 5, 0, 0, None);
        let got = board.run_for(Duration::from_millis(100));
        assert!(got.is_empty());
    }

    #[test]
    fn drop_sends_release_all() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(50));
        assert!(link.wait_connected(Duration::from_millis(500)));
        link.set_active(true);
        board.run_for(Duration::from_millis(20));
        drop(link);
        let got = board.run_for(Duration::from_millis(50));
        assert!(got.iter().any(|(_, p, _)| p.flags & FLAG_RELEASE_ALL != 0));
    }

    #[test]
    fn input_is_sent_by_the_calling_thread() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(50));
        assert!(link.wait_connected(Duration::from_millis(500)));
        link.set_active(true);
        board.run_for(Duration::from_millis(20));
        // Idle long enough for the rate limit: the packet must already be in
        // the board's socket when set_state returns.
        thread::sleep(Duration::from_millis(5));
        link.set_state(
            KeyState {
                keys: [0x05, 0, 0, 0, 0, 0],
                ..Default::default()
            },
            Some(clock::now_us()),
        );
        board.sock.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 256];
        let n = board.sock.recv(&mut buf).expect("packet sent synchronously");
        let (_, payload) = board.key.open(Direction::AppToBoard, &buf[..n]).unwrap();
        assert_eq!(InputPayload::decode(&payload).keys[0], 0x05);
        let lat = link.input_latency().expect("latency sample");
        assert_eq!(lat.samples, 1);
        assert!(lat.max_us < 1_000_000);
    }

    #[test]
    fn rate_limit_allows_bursts_of_three() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(50));
        assert!(link.wait_connected(Duration::from_millis(500)));
        link.set_active(true);
        board.run_for(Duration::from_millis(20));
        thread::sleep(Duration::from_millis(5));
        let start = Instant::now();
        for i in 0..6u8 {
            link.set_state(
                KeyState {
                    keys: [0x04 + i, 0, 0, 0, 0, 0],
                    ..Default::default()
                },
                None,
            );
        }
        let got = board.run_for(Duration::from_millis(30));
        // INPUT packets only: a slow machine (e.g. emulated ARM) may also
        // see a heartbeat repeating the last state within the window.
        let keys: Vec<u8> = got
            .iter()
            .filter(|(t, ..)| *t == PacketType::Input)
            .map(|(_, p, _)| p.keys[0])
            .filter(|k| *k != 0)
            .collect();
        assert_eq!(keys, vec![0x04, 0x05, 0x06, 0x07, 0x08, 0x09]);
        // Six states: three at once, then one per interval.
        assert!(start.elapsed() >= Duration::from_micros(2400));
    }

    #[test]
    fn a_1000_hz_mouse_never_waits_for_the_rate_limit() {
        let cfg = LinkConfig::new("127.0.0.1:1".parse().unwrap(), KEY);
        let start = Instant::now();
        let mut limit = RateLimit::new(cfg.min_send_interval, start);
        // Ten seconds of continuous motion from a mouse whose clock runs
        // 100 ppm fast, its reports up to 50 µs late, with a key going
        // down and up (two more packets) every 100 ms.
        let period = Duration::from_nanos(999_900);
        let mut next_key = start + Duration::from_millis(50);
        for i in 0..10_000u32 {
            let jitter = Duration::from_micros(u64::from(i * 37 % 50));
            let now = start + period * i + jitter;
            assert!(limit.allows(now), "mouse report {i} held back");
            limit.sent(now);
            if now >= next_key {
                for up in [false, true] {
                    let at = now + Duration::from_micros(if up { 300 } else { 100 });
                    assert!(
                        limit.allows(at),
                        "key {} held back",
                        if up { "up" } else { "down" }
                    );
                    limit.sent(at);
                }
                next_key += Duration::from_millis(100);
            }
        }
    }

    #[test]
    fn rate_limit_combines_what_comes_faster() {
        let start = Instant::now();
        let interval = Duration::from_micros(800);
        let mut limit = RateLimit::new(interval, start);
        // An 8000 Hz mouse: SEND_BURST packets at once, then one per interval.
        let mut sent = Vec::new();
        for i in 0..800u32 {
            let now = start + Duration::from_micros(125) * i;
            if limit.allows(now) {
                limit.sent(now);
                sent.push(now - start);
            }
        }
        let us: Vec<u128> = sent.iter().map(|d| d.as_micros()).collect();
        assert_eq!(us[..3], [0, 125, 250]);
        // Then on average one per interval: 100 ms / 0.8 ms after the burst.
        let later = us.len() - SEND_BURST as usize;
        assert!((123..=125).contains(&later), "{later} packets after the burst");
    }

    #[test]
    fn packets_are_marked_low_latency() {
        let board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        let tx = link.shared.tx.lock().unwrap();
        let mut tos: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: valid socket, int buffer and length.
        let r = unsafe {
            libc::getsockopt(
                tx.sock.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_TOS,
                (&mut tos as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        assert_eq!(r, 0);
        assert_eq!(tos, TOS_EF);
    }

    #[test]
    fn answers_to_foreign_pings_are_ignored() {
        // A recorded PONG answers a ping we never sent (other timestamp).
        let mut board = FakeBoard::new();
        board.fake_t_app_us = Some(1_000_000);
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(600));
        assert!(!link.wait_connected(Duration::from_millis(10)));
        let st = link.status();
        assert!(!st.is_connected());
        assert_eq!(st.session_id, None);
        assert!(st.stale_replies >= 2, "{}", st.stale_replies);
    }

    #[test]
    fn session_hint_leads_to_the_new_session_via_a_ping() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(50));
        assert!(link.wait_connected(Duration::from_millis(500)));
        link.set_active(true);
        board.run_for(Duration::from_millis(20));
        // The board restarts with a new session.
        board.session = SESSION + 1;
        let started = Instant::now();
        link.set_state(
            KeyState {
                keys: [0x04, 0, 0, 0, 0, 0],
                ..Default::default()
            },
            None,
        );
        let got = board.run_for(Duration::from_millis(60));
        // Hint -> ping -> PONG with the new session -> state sent again.
        assert!(
            got.iter()
                .any(|(t, p, _)| *t == PacketType::Input && p.keys[0] == 0x04),
            "state did not reach the new session"
        );
        assert_eq!(link.status().session_id, Some(SESSION + 1));
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn dropping_the_link_is_quick() {
        let mut board = FakeBoard::new();
        let link = Link::start(LinkConfig::new(board.addr(), KEY)).unwrap();
        board.run_for(Duration::from_millis(50));
        let t = Instant::now();
        drop(link);
        assert!(t.elapsed() < Duration::from_millis(50), "{:?}", t.elapsed());
    }

    #[test]
    fn latency_stats() {
        let v: Vec<u32> = (1..=100).collect();
        let s = LatencyStats::from_samples(&v, 100).unwrap();
        assert_eq!(
            (s.p50_us, s.p95_us, s.p99_us, s.max_us, s.samples),
            (50, 95, 99, 100, 100)
        );
        assert!(LatencyStats::from_samples(&[], 0).is_none());
    }
}
